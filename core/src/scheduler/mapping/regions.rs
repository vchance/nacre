//! All changes run under the exclusive world lock. No table or source
//! reference can disappear between validation and publication.
use super::*;
use crate::frames::FrameBox;
use crate::pager::{Attachment, Source, binding::Binding};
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
    pub(in crate::scheduler) fn pager_child(&self, place: usize) -> Option<(ObjectId, Capability)> {
        let id = (*self.pager_places.get(place.checked_sub(PAGER_BASE)?)?)?;
        Some((id, self.attachment(id)?.binding.endpoint()?))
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
        let (id, child) = self.g.pager_child(place).expect("live pager child");
        self.g.state(id).as_mut().unwrap().binding.close(child.id);
        self.cancel_pager_waits(id);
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
        let id = self
            .capability(d, slot, rights::PAGE, |o| {
                matches!(o, Object::Region { .. })
            })?
            .object;
        // `mapped` is there for as long as the region is.
        let (target, start) = match self.g.objects.get(id) {
            Some(&Object::Region {
                mapped: Some(_),
                domain,
                start,
                ..
            }) => (usize::from(domain), start),
            _ => return Err(status::GONE),
        };
        if self.domain(target).ending {
            return Err(status::GONE);
        }
        let region = self
            .g
            .pager_region(target, start)
            .ok_or(status::GONE)?;
        if number == call::REGION_ATTACH {
            return Ok(Some(self.attach_region(
                d,
                target,
                region,
                [page, source],
                offset,
                count,
            )));
        }
        let mut state = self.g.state(id).take().ok_or(status::GONE)?;
        let current = self.current;
        let domain = self.g.domains[target].as_mut().unwrap();
        let shoot = |pages| H::unmapped(target, current, pages);
        let result = if number == call::REGION_MAP {
            access(mode).and_then(|kind| {
                // The tables the run lacks are paid for before any is taken,
                // and what is not used is given back: another call may spend
                // the budget meanwhile once this one is made in a shared
                // section.
                let need = region.lacking_tables(&domain.space, page as usize, count as usize);
                let reserved = self.g.objects.charge_up_to(domain.budget, need);
                let before = domain.space.table_count();
                domain.space.set_limit(before + reserved);
                let result = state.binding.map_pages(
                    &mut domain.space,
                    &self.g.objects,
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
                    domain
                        .space
                        .link_region_tables(region.start + page as usize * PAGE, count as usize)
                } else {
                    result
                };
                let used = domain.space.table_count() - before;
                self.g.objects.refund(domain.budget, reserved - used);
                domain.charged += used;
                result.map_err(status_for)?;
                Ok((!split).then_some(DONE))
            })
        } else {
            let range = (page as usize, source as usize);
            let before = domain.space.table_count();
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
                .and_then(|()| state.binding.unmap_step(&mut domain.space, shoot))
                .map(|done| {
                    state.unmap = (!done).then_some(range);
                    Some(Ok(Some([status::OK, u64::from(done), 0, 0, 0, 0, 0, 0])))
                })
                .map_err(status_for);
            let freed = before - domain.space.table_count();
            domain.charged -= freed;
            self.g.objects.refund(domain.budget, freed);
            result
        };
        *self.g.state(id) = Some(state);
        result
    }

    /// Frees some empty page tables of domain `target` within [start, end),
    /// after a shootdown, and refunds them. False if there were none to free.
    fn free_empty_tables(&mut self, target: usize, start: usize, end: usize) -> bool {
        let current = self.current;
        let domain = self.g.domains[target].as_mut().unwrap();
        let freed = domain.space.free_empty_tables(start, end, || {
            // No pages: only tables that held none are going.
            H::unmapped(target, current, 0);
            // Tables are about to be freed: not while this core has them.
            if current == Some(target) {
                H::deactivate_paging();
            }
        });
        domain.charged -= freed;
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
        let child = self.derived(d, endpoint, rights::SEND, 0)?;
        let mut sources = [None; 2];
        for (i, slot) in slots.into_iter().enumerate() {
            if slot == NO_SLOT {
                continue;
            }
            let cap = self.capability(d, slot, rights::READ, |o| {
                matches!(o, Object::Memory { .. })
            })?;
            sources[i] = Some(Source {
                object: cap.object,
                rights: cap.rights,
                pages: self.g.objects.get(cap.object).unwrap().page_count(),
            });
        }
        let badged = self.g.attachment(id).map(|a| a.binding.badge());
        let mut binding = self
            .g
            .attachment(id)
            .map_or_else(|| Binding::new(region), |a| a.binding.clone());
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
            state.binding = binding;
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
    /// for it, at a free pager place. `FULL` if there is none.
    fn new_attachment(
        &mut self,
        target: usize,
        id: ObjectId,
        binding: Binding,
        links: [Option<crate::records::RecordId>; 2],
    ) -> Result<usize, u64> {
        let index = self
            .g
            .pager_places
            .iter()
            .position(Option::is_none)
            .ok_or(status::FULL)?;
        let place = PAGER_BASE + index;
        let budget = self.domain(target).budget;
        if !self.g.objects.charge(budget, 1) {
            return Err(status::NO_MEMORY);
        }
        let Some(frame) = FrameBox::new(Attachment {
            binding,
            links,
            place,
            unmap: None,
        }) else {
            self.g.objects.refund(budget, 1);
            return Err(status::NO_MEMORY);
        };
        *self.g.state(id) = Some(frame);
        self.g.pager_places[index] = Some(id);
        let domain = self.domain(target);
        domain.regions.attached += 1;
        domain.charged += 1;
        Ok(place)
    }

    pub(super) fn detach_step(
        &mut self,
        d: usize,
        id: ObjectId,
        allowance: &mut Allowance,
    ) -> bool {
        let Some(mut state) = self.g.state(id).take() else {
            return true;
        };
        if !state.binding.draining() {
            self.cancel_pager_waits(id);
            let source = state
                .binding
                .sources()
                .into_iter()
                .flatten()
                .next()
                .unwrap();
            state.binding.lose_source(source.object);
        }
        if state.binding.pending() {
            let current = self.current;
            let space = &mut self.domain(d).space;
            let before = space.table_count();
            let done = state
                .binding
                .unmap_within(space, allowance.left(), |pages| {
                    H::unmapped(d, current, pages);
                    // As `REGION_UNMAP` does.
                    if current == Some(d) {
                        H::deactivate_paging();
                    }
                })
                .expect("valid region");
            let freed = before - self.domain(d).space.table_count();
            self.domain(d).charged -= freed;
            let budget = self.domain(d).budget;
            self.g.objects.refund(budget, freed);
            allowance.took(UNMAP_PAGES);
            if !done {
                *self.g.state(id) = Some(state);
                return false;
            }
        } else {
            allowance.took(0);
        }
        if let Some(child) = state.binding.finish_detach().unwrap() {
            self.g.tree.remove(state.place);
            self.g.unlink_handler(state.place, child.slot);
            self.release(child.object);
        }
        for link in state.links.into_iter().flatten() {
            self.unlink_record(link);
        }
        self.g.pager_places[state.place - PAGER_BASE] = None;
        drop(state);
        self.domain(d).regions.attached -= 1;
        self.domain(d).charged -= 1;
        let budget = self.domain(d).budget;
        self.g.objects.refund(budget, 1);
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
                    waiters: None,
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
        let result = self.g.reserve_region(d, region).and_then(|()| {
            if self
                .map_record(d, object, start, Bond::Nothing, None)
                .is_err()
            {
                assert!(self.g.release_region(d, region));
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
    fn reserve_region(&mut self, d: usize, region: Region) -> Result<(), Refusal> {
        let domain = self
            .domains
            .get_mut(d)
            .and_then(Option::as_mut)
            .filter(|d| !d.ending)
            .ok_or(Refusal::Gone)?;
        let frames = domain.regions.check(&domain.space, &region)?;
        let budget = domain.budget;
        if !self.objects.charge(budget, frames) {
            return Err(Refusal::NoMemory);
        }
        if let Err(error) = domain.regions.insert(region) {
            self.objects.refund(budget, frames);
            return Err(error);
        }
        domain.charged += frames;
        Ok(())
    }

    /// Called after the last shootdown. A stale object cannot release a reused range.
    pub(super) fn release_region(&mut self, d: usize, region: Region) -> bool {
        let Some(domain) = self.domains.get_mut(d).and_then(Option::as_mut) else {
            return false;
        };
        if domain.regions.find(region.start) != Some(region) {
            return false;
        }
        let (_, freed) = domain.regions.remove(region.start).expect("found above");
        domain.charged -= freed;
        self.objects.refund(domain.budget, freed);
        true
    }
}

impl<H: Host> Global<H> {
    pub(in crate::scheduler) fn pager_region(&self, d: usize, address: usize) -> Option<Region> {
        self.domains.get(d)?.as_ref()?.regions.find(address)
    }

    pub(super) fn attachment(&self, id: ObjectId) -> Option<&crate::pager::Attachment> {
        match self.objects.get(id)? {
            Object::Region { attachment, .. } => attachment.as_deref(),
            _ => None,
        }
    }

    pub(in crate::scheduler) fn pager_delivery(
        &self,
        d: usize,
        address: usize,
        mode: u64,
        now: u64,
    ) -> Option<crate::pager::binding::Delivery> {
        let region = self.pager_region(d, address)?;
        self.attachment(region.object)?
            .binding
            .delivery(address, mode, now)
    }
}
