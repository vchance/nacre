//! Changes run under the world lock, exclusive or shared, with the caller's
//! table and the memory lock of the domain the region is in. Only exclusive
//! holders drop a region, its attachment or a source, so no table or source
//! reference can disappear between validation and publication.
use super::*;
use crate::frames::FrameBox;
use crate::memory::MemoryLocks;
use crate::pager::{Attachment, AttachmentState, Source, binding::Binding};
use crate::pager::{Refusal, Region};

/// A thread's `REGION_MAP` or `REGION_CREATE` between holds: the capability
/// it named and its arguments. The next hold checks everything again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::scheduler) struct RegionWork {
    pub(in crate::scheduler) number: u64,
    id: u64,
    args: [u64; WORDS],
}

fn status_for(error: Refusal) -> u64 {
    match error {
        Refusal::Invalid | Refusal::SplitAt(_) | Refusal::Long => status::INVALID,
        Refusal::Occupied => status::OCCUPIED,
        Refusal::Full => status::FULL,
        Refusal::NotPermitted => status::NOT_PERMITTED,
        Refusal::NoMemory => status::NO_MEMORY,
        Refusal::Gone => status::GONE,
    }
}

fn access(word: u64) -> Result<Access, u64> {
    match word {
        abi::access::READ_ONLY => Ok(Access::ReadOnly),
        abi::access::READ_WRITE => Ok(Access::Data),
        abi::access::READ_EXECUTE => Ok(Access::Code),
        _ => Err(status::INVALID),
    }
}

impl<H: Host> Global<H> {
    pub(in crate::scheduler) fn pager_child(
        &self,
        locks: &MemoryLocks<MAX_DOMAINS>,
        place: usize,
    ) -> Option<(ObjectId, Capability)> {
        let id = (*self.pager_places.get(place.checked_sub(PAGER_BASE)?)?)?;
        let state = &self.attachment(id)?.state;
        Some((id, locks.lock(state.domain()).get(state).binding.endpoint()?))
    }

    fn state(&mut self, id: ObjectId) -> &mut Option<FrameBox<H, Attachment>> {
        let Some(Object::Region { attachment, .. }) = self.objects.get_mut(id) else {
            unreachable!()
        };
        attachment
    }
}

impl<H: Host> Locked<'_, '_, H> {
    pub(in crate::scheduler) fn close_pager(&mut self, place: usize) {
        let s = self.s;
        let pager = self.g.pager_child(&s.memory_locks, place);
        let (id, child) = pager.expect("live pager child");
        let state = &self.g.attachment(id).expect("it has a pager").state;
        s.memory(state.domain()).get_mut(state).binding.close(child.id);
        self.cancel_pager_waits(place);
        self.g.tree.remove(place);
        self.g.unlink_handler(place, child.slot);
        self.release(child.object);
    }

    /// A region call by thread `t` of domain `d`. `Err` is what is left of
    /// the thread when a `REGION_MAP` or `REGION_CREATE` takes another hold.
    pub(in crate::scheduler) fn region_call(
        &mut self,
        t: usize,
        d: usize,
        number: u64,
        args: [u64; WORDS],
    ) -> Result<Reply, Flow> {
        match self.region_hold(d, number, args) {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => {
                let id = self.tables[d].get(args[0]).expect("just used").id;
                self.s.working.fetch_or(1 << t, Relaxed);
                self.s.thread(t).work = Some(Work::Region(RegionWork { number, id, args }));
                Err(Flow::Working(false))
            }
            Err(status) => Ok(Err(status)),
        }
    }

    /// The next hold of thread `t`'s region call.
    pub(in crate::scheduler) fn continue_region(&mut self, t: usize, work: RegionWork) -> Flow {
        let d = self.s.domain_of(t);
        // The slot may hold another region or domain by now.
        let reply = if self.tables[d].get(work.args[0]).map(|c| c.id) == Ok(work.id) {
            match self.region_call(t, d, work.number, work.args) {
                Ok(reply) => reply,
                Err(flow) => return flow,
            }
        } else {
            Err(status::GONE)
        };
        self.clear_work(t);
        self.s.complete(t, reply)
    }

    /// One hold of a region call. `Ok(None)` if it has to be made again: a
    /// `REGION_MAP` that has linked some of the tables it needs, or a
    /// `REGION_CREATE` that has freed some empty ones from its range.
    fn region_hold(
        &mut self,
        d: usize,
        number: u64,
        args: [u64; WORDS],
    ) -> Result<Option<Reply>, u64> {
        let [slot, page, source, offset, count, mode, ..] = args;
        if number == call::REGION_CREATE {
            let target = self.domain_running(d, slot, rights::CONTROL)?;
            let dest = self.tables[d].check_free(mode).map_err(status_of)?;
            let (start, pages) = (page as usize, source as usize);
            let region = match self.make_region(target, start, pages, access(offset)?, count) {
                // The range is checked: too long to read, for now.
                Err(Refusal::Long)
                    if self.free_empty_tables(target, start, start + pages * PAGE) =>
                {
                    return Ok(None);
                }
                made => made.map_err(status_for)?,
            };
            let handle = self.g.objects.retain(region.object);
            let cap = self.new_capability(handle, rights::PAGE | rights::CONTROL);
            self.install_at(d, dest, cap, None)?;
            return Ok(Some(DONE));
        }
        let (id, target, start) = region_named(self.g, &self.tables[d], slot)?;
        if number == call::REGION_ATTACH {
            let region = self.s.region_at(self.g, target, start)?;
            return Ok(Some(self.attach_region(
                d,
                target,
                region,
                [page, source],
                offset,
                count,
            )));
        }
        self.s
            .region_change(self.g, None, self.current, (id, target, start), number, args)
    }

    /// Frees some empty page tables of domain `target` within [start, end),
    /// after a shootdown, and refunds them. False if there were none to free.
    fn free_empty_tables(&mut self, target: usize, start: usize, end: usize) -> bool {
        let current = self.current;
        let domain = self.g.domains[target].as_ref().unwrap();
        let mut guard = self.s.memory(target);
        let memory = guard.get_mut(&domain.memory);
        let freed = memory.space.free_empty_tables(start, end, || {
            // No pages: only tables that held none are going.
            H::unmapped(target, current, 0);
            // Tables are about to be freed: not while this core has them.
            if current == Some(target) {
                H::deactivate_paging();
            }
        });
        memory.charged -= freed;
        self.g.objects.refund(domain.budget, freed);
        freed != 0
    }

    fn attach_region(
        &mut self,
        d: usize,
        target: usize,
        region: Region,
        slots: [u64; 2],
        endpoint: u64,
        badge: u64,
    ) -> Reply {
        let id = region.object;
        let parent = ipc_capability(&self.tables[d], endpoint, rights::SEND, Kind::Endpoint)?;
        if self.g.closed[usize::from(parent.slot)].load(Relaxed) {
            return Err(status::GONE);
        }
        self.refuse_doomed(parent.object)?;
        let child = self.derived(d, endpoint, rights::SEND, 0)?;
        let mut sources = [None; 2];
        for (i, slot) in slots.into_iter().enumerate() {
            if slot == NO_SLOT {
                continue;
            }
            let cap = self.capability(d, slot, rights::READ, |o| {
                matches!(o, Object::Memory { .. })
            })?;
            self.refuse_doomed(cap.object)?;
            self.refuse_closed(d, slot)?;
            sources[i] = Some(Source {
                object: cap.object,
                rights: cap.rights,
                pages: self.g.objects.get(cap.object).unwrap().page_count(),
            });
        }
        let s = self.s;
        let (badged, mut binding) = match self.g.attachment(id) {
            Some(attachment) => {
                let guard = s.memory(target);
                let binding = &guard.get(&attachment.state).binding;
                (Some(binding.badge()), binding.clone())
            }
            None => (None, Binding::new(region)),
        };
        let old = binding.attach(sources, child, badge).map_err(status_for)?;
        let mut links = [None; 2];
        // Reserve both links before disturbing the old attachment.
        for (i, source) in sources.into_iter().enumerate() {
            let Some(source) = source else { continue };
            let bond = Bond::Derived(slot_place(d, slots[i] as usize));
            let link = match self.map_record(target, source.object, region.start, bond, None) {
                Ok(link) => link,
                Err(error) => {
                    for link in links.into_iter().flatten() {
                        self.unlink_record(link);
                    }
                    return Err(error);
                }
            };
            let g = &mut *self.g;
            let Some(Object::Memory {
                mapped, regions, ..
            }) = g.objects.get_mut(source.object)
            else {
                unreachable!()
            };
            g.records.unlink(records::OBJECT, mapped, link);
            g.records.link(records::OBJECT, regions, link);
            let made = g.records.get_mut(link);
            (made.pages, made.source, made.notice) = (0, true, id);
            links[i] = Some(link);
        }
        let place = if let Some(state) = self.g.state(id).as_mut() {
            let place = state.place;
            let prior = state.links;
            s.memory(target).get_mut(&state.state).binding = binding;
            state.links = links;
            for link in prior.into_iter().flatten() {
                self.unlink_record(link);
            }
            place
        } else {
            match self.new_attachment(target, id, binding, links) {
                Ok(place) => place,
                Err(status) => {
                    for link in links.into_iter().flatten() {
                        self.unlink_record(link);
                    }
                    return Err(status);
                }
            }
        };
        self.g.objects.hold(child.object);
        if let Some(old) = old {
            self.g.unlink_handler(place, old.slot);
            self.g.tree.remove(place);
            self.release(old.object);
        }
        self.g
            .tree
            .insert(place, Some(slot_place(d, endpoint as usize)));
        self.g.link_handler(place, child.slot);
        // A new endpoint or badge: what waits on the old is delivered again.
        // With neither changed, the pager that has a fault may still answer it.
        if old.is_some_and(|old| old.object != child.object || badged != Some(badge)) {
            self.redeliver_pager_waits(region, child, badge);
        }
        DONE
    }

    /// The attachment of region `id`, of domain `target`, which pays a frame
    /// for it, at a free pager place. `FULL` if there is none, or the domain
    /// has `abi::region::MAX_ATTACHED` already.
    fn new_attachment(
        &mut self,
        target: usize,
        id: ObjectId,
        binding: Binding,
        links: [Option<crate::records::RecordId>; 2],
    ) -> Result<usize, u64> {
        // Counts up here and down in `detach_step`, the only end of one. The
        // world lock is held exclusively from this check to the count.
        let attached = {
            let s = self.s;
            let domain = self.g.domains[target].as_ref().expect("no such domain");
            s.memory(target).get(&domain.memory).regions.attached
        };
        if attached >= abi::region::MAX_ATTACHED {
            return Err(status::FULL);
        }
        let index = self
            .g
            .pager_places
            .iter()
            .inspect(|_| crate::tally::links(1))
            .position(Option::is_none)
            .ok_or(status::FULL)?;
        let place = PAGER_BASE + index;
        let budget = self.domain(target).budget;
        if !self.g.objects.charge(budget, 1) {
            return Err(status::NO_MEMORY);
        }
        let state = DomainCell::new(
            target,
            AttachmentState {
                binding,
                unmap: None,
            },
        );
        let Some(frame) = FrameBox::new(Attachment {
            state,
            links,
            place,
        }) else {
            self.g.objects.refund(budget, 1);
            return Err(status::NO_MEMORY);
        };
        *self.g.state(id) = Some(frame);
        self.g.pager_places[index] = Some(id);
        let s = self.s;
        let domain = self.g.domains[target].as_ref().expect("no such domain");
        let mut guard = s.memory(target);
        let memory = guard.get_mut(&domain.memory);
        memory.regions.attached += 1;
        memory.charged += 1;
        #[cfg(feature = "slots-report")]
        self.g.objects.note_pool(budget, crate::object::PAGER_POOL, true);
        Ok(place)
    }

    pub(super) fn detach_step(
        &mut self,
        d: usize,
        id: ObjectId,
        allowance: &mut Allowance,
    ) -> bool {
        let Some(state) = self.g.state(id).take() else {
            return true;
        };
        let s = self.s;
        let draining = s.memory(d).get(&state.state).binding.draining();
        if !draining {
            self.cancel_pager_waits(state.place);
            let mut guard = s.memory(d);
            let binding = &mut guard.get_mut(&state.state).binding;
            let source = binding.sources().into_iter().flatten().next().unwrap();
            binding.lose_source(source.object);
        }
        let pending = s.memory(d).get(&state.state).binding.pending();
        if pending {
            let current = self.current;
            let domain = self.g.domains[d].as_ref().expect("no such domain");
            let done = {
                let mut guard = s.memory(d);
                let (memory, attached) = guard.pair(&domain.memory, &state.state);
                let before = memory.space.table_count();
                let done = attached
                    .binding
                    .unmap_within(&mut memory.space, allowance.left(), |pages| {
                        H::unmapped(d, current, pages);
                        // As `REGION_UNMAP` does.
                        if current == Some(d) {
                            H::deactivate_paging();
                        }
                    })
                    .expect("valid region");
                let freed = before - memory.space.table_count();
                memory.charged -= freed;
                self.g.objects.refund(domain.budget, freed);
                done
            };
            allowance.took(UNMAP_PAGES);
            if !done {
                *self.g.state(id) = Some(state);
                return false;
            }
        } else {
            allowance.took(0);
        }
        let child = s.memory(d).get_mut(&state.state).binding.finish_detach();
        if let Some(child) = child.unwrap() {
            self.g.tree.remove(state.place);
            self.g.unlink_handler(state.place, child.slot);
            self.release(child.object);
        }
        for link in state.links.into_iter().flatten() {
            self.unlink_record(link);
        }
        self.g.pager_places[state.place - PAGER_BASE] = None;
        drop(state);
        let domain = self.g.domains[d].as_ref().expect("no such domain");
        let mut guard = s.memory(d);
        let memory = guard.get_mut(&domain.memory);
        memory.regions.attached -= 1;
        memory.charged -= 1;
        #[cfg(feature = "slots-report")]
        self.g.objects.note_pool(domain.budget, crate::object::PAGER_POOL, false);
        self.g.objects.refund(domain.budget, 1);
        true
    }
}

impl<H: Host> Locked<'_, '_, H> {
    fn make_region(
        &mut self,
        d: usize,
        start: usize,
        pages: usize,
        ceiling: Access,
        deadline: u64,
    ) -> Result<Region, Refusal> {
        let budget = self
            .g
            .domains
            .get(d)
            .and_then(Option::as_ref)
            .filter(|domain| !domain.ending)
            .ok_or(Refusal::Gone)?
            .budget;
        u32::try_from(pages).map_err(|_| Refusal::Invalid)?;
        let handle = self
            .create_charged(budget, 0, |_| {
                Some(Object::Region {
                    mapped: None,
                    domain: d as u8,
                    start,
                    attachment: None,
                })
            })
            .map_err(|_| Refusal::NoMemory)?;
        let object = handle.keep();
        let region = Region {
            start,
            pages,
            ceiling,
            deadline,
            object,
        };
        let locks = &self.s.memory_locks;
        let result = self.g.reserve_region(locks, d, region).and_then(|()| {
            if self
                .map_record(d, object, start, Bond::Nothing, None)
                .is_err()
            {
                assert!(self.g.release_region(locks, d, region));
                return Err(Refusal::NoMemory);
            }
            Ok(region)
        });
        self.release(object);
        result
    }
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Scheduler<H> {
    /// Internal creation before capability publication. The returned name
    /// is weak. The domain ring holds the reference, even for an empty range.
    pub fn create_region(
        &self,
        d: usize,
        start: usize,
        pages: usize,
        ceiling: Access,
        deadline: u64,
    ) -> Result<Region, Refusal> {
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        locked.make_region(d, start, pages, ceiling, deadline)
    }

    /// Remove an unattached region by its generational name.
    pub fn remove_region(&self, object: ObjectId) -> bool {
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        let Some(&Object::Region {
            mapped: Some(record),
            ..
        }) = locked.g.objects.get(object)
        else {
            return false;
        };
        locked.unmap_within(record, &mut Allowance::new((1, 1)))
    }
}

impl<H: Host> Global<H> {
    /// Reserve the range for a caller-owned region object under the world lock.
    /// The caller is responsible for the object's own charge and lifetime.
    fn reserve_region(
        &mut self,
        locks: &MemoryLocks<MAX_DOMAINS>,
        d: usize,
        region: Region,
    ) -> Result<(), Refusal> {
        let domain = self
            .domains
            .get(d)
            .and_then(Option::as_ref)
            .filter(|d| !d.ending)
            .ok_or(Refusal::Gone)?;
        let mut guard = locks.lock(d);
        let memory = guard.get_mut(&domain.memory);
        let frames = memory.regions.check(&memory.space, &region)?;
        if !self.objects.charge(domain.budget, frames) {
            return Err(Refusal::NoMemory);
        }
        if let Err(error) = memory.regions.insert(region) {
            self.objects.refund(domain.budget, frames);
            return Err(error);
        }
        memory.charged += frames;
        Ok(())
    }

    /// Called after the last shootdown. A stale object cannot release a reused range.
    pub(super) fn release_region(
        &mut self,
        locks: &MemoryLocks<MAX_DOMAINS>,
        d: usize,
        region: Region,
    ) -> bool {
        let Some(domain) = self.domains.get(d).and_then(Option::as_ref) else {
            return false;
        };
        let mut guard = locks.lock(d);
        let memory = guard.get_mut(&domain.memory);
        if memory.regions.find(region.start) != Some(region) {
            return false;
        }
        let (_, freed) = memory.regions.remove(region.start).expect("found above");
        memory.charged -= freed;
        self.objects.refund(domain.budget, freed);
        true
    }
}

impl<H: Host> Global<H> {
    pub(in crate::scheduler) fn attachment(&self, id: ObjectId) -> Option<&crate::pager::Attachment> {
        match self.objects.get(id)? {
            Object::Region { attachment, .. } => attachment.as_deref(),
            _ => None,
        }
    }

    /// The fault to send for `address`, of `region`, which is in the domain
    /// whose memory lock `guard` is: none if it has no pager to send it to.
    pub(in crate::scheduler) fn pager_delivery(
        &self,
        guard: &MemoryGuard<'_>,
        region: Region,
        address: usize,
        mode: u64,
        now: u64,
    ) -> Option<crate::pager::binding::Delivery> {
        let state = &self.attachment(region.object)?.state;
        guard.get(state).binding.delivery(address, mode, now)
    }
}

/// The region the capability in `slot` of `table` names, with `PAGE`: its
/// object, its domain and where it starts there.
fn region_named<H: Host>(
    g: &Global<H>,
    table: &cap::Table,
    slot: u64,
) -> Result<(ObjectId, usize, usize), u64> {
    let id = checked_capability(table, g, slot, rights::PAGE, |o| {
        matches!(o, Object::Region { .. })
    })?
    .object;
    // `mapped` is there for as long as the region is.
    match g.objects.get(id) {
        Some(&Object::Region {
            mapped: Some(_),
            domain,
            start,
            ..
        }) => Ok((id, usize::from(domain), start)),
        _ => Err(status::GONE),
    }
}

impl<H: Host> Scheduler<H> {
    /// The region at `start` of domain `target`: `GONE` if the domain is
    /// ending or has none there.
    fn region_at(&self, g: &Global<H>, target: usize, start: usize) -> Result<Region, u64> {
        let domain = g.domains[target]
            .as_ref()
            .filter(|domain| !domain.ending)
            .ok_or(status::GONE)?;
        let guard = self.memory(target);
        guard.get(&domain.memory).regions.find(start).ok_or(status::GONE)
    }

    /// One hold of a `REGION_MAP` or `REGION_UNMAP` of the region `id` at
    /// `start` of domain `target`, by the domain `current`, which holds its
    /// table and the world lock in one of its ways. `Ok(None)` if a
    /// `REGION_MAP` has linked some of the tables it needs and is to be made
    /// again.
    ///
    /// Lock order, after the world and the table: the target's memory lock,
    /// held throughout, a shootdown included (it waits only for cores in
    /// programs), then the budget's lock for the charge and the refunds.
    fn region_change(
        &self,
        g: &Global<H>,
        meter: Option<Meter<'_>>,
        current: Option<usize>,
        (id, target, start): (ObjectId, usize, usize),
        number: u64,
        args: [u64; WORDS],
    ) -> Result<Option<Reply>, u64> {
        let [_, page, source, offset, count, mode, ..] = args;
        // Ends only under the world lock held exclusively.
        let domain = g.domains[target]
            .as_ref()
            .filter(|domain| !domain.ending)
            .ok_or(status::GONE)?;
        let mut guard = self.memory(target);
        let found = guard.get(&domain.memory).regions.find(start);
        let region = found.ok_or(status::GONE)?;
        let attachment = g.attachment(id).ok_or(status::GONE)?;
        let (memory, state) = guard.pair(&domain.memory, &attachment.state);
        let shoot = |pages| H::unmapped(target, current, pages);
        if number == call::REGION_MAP {
            access(mode).and_then(|kind| {
                // The tables the run lacks are paid for before any is taken,
                // and what is not used is given back: another call may spend
                // the budget meanwhile.
                let need = region.lacking_tables(&memory.space, page as usize, count as usize);
                let reserved = g.objects.charge_up_to(meter, domain.budget, need);
                let before = memory.space.table_count();
                memory.space.set_limit(before + reserved);
                let result = state.binding.map_pages(
                    &mut memory.space,
                    &g.objects,
                    source as usize,
                    page as usize,
                    offset as usize,
                    count as usize,
                    kind,
                    shoot,
                );
                // More tables than one hold links: link some, and go again.
                let split = matches!(result, Err(Refusal::SplitAt(_)));
                let result = if split {
                    memory
                        .space
                        .link_region_tables(region.start + page as usize * PAGE, count as usize)
                } else {
                    result
                };
                let used = memory.space.table_count() - before;
                g.objects.refund_with(meter, domain.budget, reserved - used);
                memory.charged += used;
                result.map_err(status_for)?;
                Ok((!split).then_some(DONE))
            })
        } else {
            let range = (page as usize, source as usize);
            let before = memory.space.table_count();
            let shoot = |pages| {
                H::unmapped(target, current, pages);
                // Tables are about to be freed: not while this core has them.
                if current == Some(target) {
                    H::deactivate_paging();
                }
            };
            let begin = match state.unmap {
                Some(old) if old == range && !state.binding.draining() => Ok(()),
                Some(_) => Err(Refusal::Occupied),
                None => state.binding.begin_unmap(range.0, range.1),
            };
            let result = begin
                .and_then(|()| state.binding.unmap_step(&mut memory.space, shoot))
                .map(|done| {
                    state.unmap = (!done).then_some(range);
                    Some(Ok(Some([status::OK, u64::from(done), 0, 0, 0, 0, 0, 0])))
                })
                .map_err(status_for);
            let freed = before - memory.space.table_count();
            memory.charged -= freed;
            g.objects.refund_with(meter, domain.budget, freed);
            result
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// `REGION_MAP` or `REGION_UNMAP` by thread `t`, with the world lock held
    /// shared (`docs/design-fault-locking.md` F4), or exclusively if
    /// `set_shared_calls` says so.
    pub(in crate::scheduler) fn region_change_call(
        &self,
        t: usize,
        number: u64,
        args: [u64; WORDS],
    ) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(number));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let step = self.region_step(g, table, meter, d, number, args);
        // A `REGION_MAP` that goes on remembers the capability it named.
        if matches!(step, Ok(None)) {
            let named = table.get(args[0]).expect("just used").id;
            self.working.fetch_or(1 << t, Relaxed);
            self.thread(t).work = Some(Work::Region(RegionWork {
                number,
                id: named,
                args,
            }));
        }
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        match step {
            Ok(Some(reply)) => self.complete(t, reply),
            Ok(None) => Flow::Working(false),
            Err(status) => self.complete(t, Err(status)),
        }
    }

    /// The next hold of thread `t`'s `REGION_MAP`, shared.
    pub(in crate::scheduler) fn continue_region_shared(&self, t: usize, work: RegionWork) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(work.number));
        // Stopped, or its domain ended, since its core looked: the core lets
        // it go. Only an exclusive holder sets this.
        if self.thread(t).dying {
            return Flow::Working(false);
        }
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        // The slot may hold another region or domain by now.
        let step = if table.get(work.args[0]).map(|c| c.id) == Ok(work.id) {
            self.region_step(g, table, meter, d, work.number, work.args)
        } else {
            Err(status::GONE)
        };
        if !matches!(step, Ok(None)) {
            self.thread(t).work = None;
            self.working.fetch_and(!(1 << t), Relaxed);
        }
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        drop(hold);
        match step {
            Ok(Some(reply)) => self.complete(t, reply),
            Ok(None) => Flow::Working(false),
            Err(status) => self.complete(t, Err(status)),
        }
    }

    fn region_step(
        &self,
        g: &Global<H>,
        table: &cap::Table,
        meter: Option<Meter<'_>>,
        d: usize,
        number: u64,
        args: [u64; WORDS],
    ) -> Result<Option<Reply>, u64> {
        let named = region_named(g, table, args[0])?;
        self.region_change(g, meter, Some(d), named, number, args)
    }
}
