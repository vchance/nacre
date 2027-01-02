//! Mappings and the deletion of capabilities (`docs/limits.md` 4.2).
//!
//! # Records
//!
//! A mapping is a record (`records`), in a page the budget of the domain
//! mapped into pays for. There is no table of them and no limit but that
//! budget. A record is on three rings: its domain's, its memory object's, and
//! the ring of the capability it goes with, of which a capability has two:
//!
//! * `OWN`: made through it by `MAP`, in its holder's domain. They go when
//!   the capability is deleted.
//! * `DERIVED`: made from it by `MAP_INTO` in another domain, or left behind
//!   when it was moved away. They are as its children: deleting it hands them
//!   to its parent (or to nobody), `REVOKE` of it or of an ancestor removes
//!   them, and so does the end of the domain they are in.
//!
//! The firsts of a capability's rings are kept by the node of the derivation
//! tree it has (`Global::heads`), so they move with it. Nothing is ever
//! searched: the end of a domain walks the domain's ring, the destruction of a
//! memory object the object's, `DELETE` and `REVOKE` the capability's.
//! Handing a ring on is constant work (`Records::splice`).
//!
//! # Deleting a capability, in steps
//!
//! One capability may carry any number of mappings, so deleting it cannot be
//! one hold of the lock (owner decision, `docs/review-2026-12-15.md` 12d).
//! `DELETE` marks the capability **being deleted** (`cap::Table`): from then
//! on every call but `DELETE` answers `GONE` for it, and nothing can be
//! mapped through it or derived from it. Then mappings are removed, at most
//! an [`Allowance`] a hold; when none stands in the way, what was derived from
//! it is handed to its parent, `DROP_STEP` of it a hold; and then the
//! capability is removed as it always was (`delete_finish`), in one hold whose
//! cost depends on neither. Whoever waits for what only this capability lets
//! its domain do is told in the first hold (`tell_deleted`), as the last may
//! never come.
//!
//! What stands in the way (`blocking`): the mappings made through it, and,
//! for the last capability to device memory that can be used, every mapping
//! of that memory anywhere.
//!
//! No cursor is kept, but for memory that a hold let go of: only the call that
//! did waits for its pages (`Deletion::owed`). A step looks at what is left, so
//! anyone may take the next: the caller's own thread between its interrupts (`Work::Delete`),
//! another thread of the domain that calls `DELETE` on the slot, a `REVOKE`
//! that reaches the capability, the end of the domain, a `DESTROY`. A thread
//! that is stopped in the middle leaves a capability that is being deleted,
//! which the next `DELETE` of the slot or the domain's end finishes.

use super::*;
use crate::object::Owed;
use crate::records::{self, RecordId};

/// The ring of what was mapped through a capability by its holder.
pub(super) const OWN: usize = 0;
/// The ring of what was mapped from a capability into other domains.
pub(super) const DERIVED: usize = 1;

/// How many mappings one hold touches at most: it bounds the hold, which owes
/// one shootdown a domain whatever their number. One
/// under loom, so that the models interleave calls between them.
pub const UNMAP_BATCH: usize = if cfg!(loom) { 1 } else { 16 };

/// How many handlers and pagers one hold of an endpoint's end closes. As
/// `UNMAP_BATCH`, which is what bounds it where they are closed by `DELETE`
/// and `REVOKE`.
pub const HANDLER_BATCH: usize = UNMAP_BATCH;

/// How many pages one hold unmaps, and how many it frees, at most.
pub const UNMAP_PAGES: usize = PAGE / 8;

/// How many pages one hold of a `MAP` maps at most.
pub const MAP_PAGES: usize = PAGE / 8;

/// How many capabilities of an ending domain one hold removes, and how many
/// capabilities derived from them it hands to their parents. A model or a test
/// that is about the steps makes it less (`Global::drop_step`).
pub const DROP_STEP: (usize, usize) = (16, 128);

/// What one hold may still do of removing an ending domain's capabilities:
/// `Global::drop_step`.
pub(super) struct Drops {
    capabilities: usize,
    children: usize,
    /// Pages of memory objects that removals may still free.
    pages: usize,
}

impl Drops {
    pub(super) fn new((capabilities, children): (usize, usize)) -> Self {
        Drops {
            capabilities,
            children,
            pages: UNMAP_PAGES,
        }
    }
}

/// What one hold of the lock may still unmap and free: pages, of at most
/// `UNMAP_BATCH` mappings. A mapping larger than what is left is unmapped
/// in part (`Record::mapped`) and found again by the next hold; freeing the
/// pages of an object dropped on the way (`Locked::drain`) is counted in the
/// same pages.
pub(super) struct Allowance {
    mappings: usize,
    pages: usize,
    /// The most of each: `Global::unmap_step`.
    most: (usize, usize),
}

impl Allowance {
    pub(super) fn new(most: (usize, usize)) -> Self {
        Allowance {
            mappings: 0,
            pages: 0,
            most,
        }
    }

    /// For where nothing runs that could be kept waiting.
    pub(super) fn unbounded() -> Self {
        Self::new((usize::MAX, usize::MAX))
    }

    /// Whether the hold has done what it may.
    pub(super) fn spent(&self) -> bool {
        self.mappings >= self.most.0 || self.pages >= self.most.1
    }

    /// How many pages it may still unmap or free.
    pub(super) fn left(&self) -> usize {
        if self.spent() { 0 } else { self.most.1 - self.pages }
    }

    /// One mapping was touched, and `pages` of it unmapped.
    pub(super) fn took(&mut self, pages: usize) {
        self.mappings += 1;
        self.pages = self.pages.saturating_add(pages);
    }

    /// `pages` pages were freed.
    pub(super) fn freed(&mut self, pages: usize) {
        self.pages = self.pages.saturating_add(pages);
    }
}

/// What a new mapping goes with.
#[derive(Clone, Copy)]
pub(super) enum Bond {
    /// The capability at this place, through which its holder mapped it.
    Own(usize),
    /// The capability at this place, from which it was mapped into another
    /// domain.
    Derived(usize),
    /// Nothing: the kernel made it, for a program it loaded.
    Nothing,
}

/// What the removal of a mapping signals (`abi::call::MAP`): `bits`, never
/// zero, in the notification `object`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Notice {
    pub(super) object: ObjectId,
    pub(super) bits: u64,
}

/// Where a thread's `MAP` or `MAP_INTO` is between two holds: the record it
/// is making (which names this thread as its `maker` for as long as this
/// does: whoever else touches the record takes this away first, `disown`),
/// the capability it maps through, to see that it is still there, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MapWork {
    record: RecordId,
    slot: u64,
    id: u64,
    kind: Access,
    /// `status::OK` while it maps; once it cannot go on, what the call will
    /// answer when what it mapped is unmapped again.
    failed: u64,
    /// A `MAP_INTO`, for the count of them.
    into: bool,
}

/// What a thread frees before its call is answered with `status`: memory
/// that the call dropped the last reference to (`Locked::drain`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Freeing {
    pub(super) owed: Owed,
    pub(super) status: u64,
}

/// What a call answers with `status`.
pub(super) fn reply_of(status: u64) -> Reply {
    if status == status::OK { DONE } else { Err(status) }
}

/// Where a thread's `DELETE` is: the slot, and the id of the capability that
/// was in it (see the module comment), and the memory that the last hold let
/// go of, whose pages are to be free before the call answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Deletion {
    slot: usize,
    id: u64,
    owed: Option<Owed>,
}

mod regions;
pub(super) use regions::RegionWork;

impl<H: Host> Locked<'_, '_, H> {
    /// The tag of ring `which` of the capability whose node is `node`.
    fn tag(node: u16, which: usize) -> u32 {
        u32::from(node) * 2 + which as u32
    }

    /// The first of ring `which` of the capability at `place`.
    pub(super) fn first_mapped(&self, place: usize, which: usize) -> Option<RecordId> {
        let node = self.g.tree.node(place)?;
        self.g.heads[usize::from(node)][which]
    }

    /// Records a mapping of the memory object `id` into domain `e` at
    /// `address`, which the caller has checked, with no page mapped yet: on
    /// its rings, holding a reference to the object. The record comes
    /// out of the budget of `e`. The caller maps at least a page in the same
    /// hold, removes the record, or links a pager reservation or source.
    fn map_record(
        &mut self,
        e: usize,
        id: ObjectId,
        address: usize,
        bond: Bond,
        notice: Option<Notice>,
    ) -> Result<RecordId, u64> {
        let s = self.s;
        let g = &mut *self.g;
        let pages = match g.objects.get(id).ok_or(status::NO_CAPABILITY)? {
            Object::Region { .. } => {
                let domain = g.domains[e].as_ref().expect("no such domain");
                let region = s.memory(e).get(&domain.memory).regions.find(address);
                region.expect("reserved before linking").pages
            }
            object => object.page_count(),
        };
        let domain = g.domains[e].as_mut().expect("no such domain");
        let budget = domain.budget;
        // In a page of the domain's budget's.
        let page = g.records.needs_page(&domain.records);
        if page && !g.objects.charge(budget, 1) {
            return Err(status::NO_MEMORY);
        }
        let Some(record) = g.records.insert(&mut domain.records, e, id, address, pages) else {
            g.objects.refund(budget, usize::from(page));
            return Err(status::NO_MEMORY);
        };
        s.memory(e).get_mut(&domain.memory).charged += usize::from(page);
        if let Some(notice) = notice {
            let made = g.records.get_mut(record);
            (made.notice, made.bits) = (notice.object, notice.bits);
        }
        g.records.link(records::DOMAIN, &mut domain.records.first, record);
        let first = g.objects.get_mut(id).and_then(Object::mapped_mut);
        g.records.link(records::OBJECT, first.expect("memory is mapped"), record);
        let tied = match bond {
            Bond::Own(place) => Some((place, OWN)),
            Bond::Derived(place) => Some((place, DERIVED)),
            Bond::Nothing => None,
        };
        if let Some((place, which)) = tied {
            let node = g.tree.node(place).expect("a capability has a node");
            let first = &mut g.heads[usize::from(node)][which];
            g.records.tie(first, Self::tag(node, which), record);
        }
        g.objects.hold(id);
        Ok(record)
    }

    /// Maps up to `most` more pages of the mapping `id`, from where it has
    /// got to, as `kind`. The page tables come out of the budget of its
    /// domain, which the caller has seen is not going. `Ok(true)` when every
    /// page is mapped. On an error (a table cannot be paid for, or an address
    /// is taken) what was mapped stays, counted: the caller unmaps it.
    fn map_pages(&mut self, id: RecordId, kind: Access, most: usize) -> Result<bool, u64> {
        let s = self.s;
        let g = &mut *self.g;
        let record = *g.records.get(id);
        let object = g.objects.get(record.object).expect("a mapping keeps its object");
        let domain = g.domains[usize::from(record.domain)].as_mut().expect("a mapping's domain is there");
        let budget = domain.budget;
        let mut guard = s.memory(usize::from(record.domain));
        let memory = guard.get_mut(&domain.memory);
        // Each new page table is a page of the same budget.
        let left = g.objects.left(budget);
        let before = memory.space.table_count();
        memory.space.set_limit(before + left);
        let (pages, mut at) = (record.pages as usize, record.mapped as usize);
        let end = pages.min(at.saturating_add(most));
        let mut failed = None;
        let mut end = end;
        // A reservation may have appeared since the previous batch: the batch
        // stops short of the first.
        let reserved = memory
            .regions
            .first_in(record.address + at * PAGE, record.address + end * PAGE);
        if let Some(address) = reserved {
            end = (address - record.address) / PAGE;
            failed = Some(status::BAD_ADDRESS);
        }
        if matches!(kind, Access::Code) {
            // The memory was written as data: the instruction side must see
            // that before anything can run it.
            for page in at..end {
                let frame = object.page_address(page);
                H::with_window(0, frame, |p| H::clean_code(p as usize, PAGE));
            }
            H::invalidate_code();
        }
        while at < end {
            let frame = object.page_address(at);
            if let Err(error) = memory.space.write_shared(record.address + at * PAGE, frame, kind) {
                failed = Some(match error {
                    MapError::NoMemory => status::NO_MEMORY,
                    MapError::Taken => status::BAD_ADDRESS,
                });
                break;
            }
            at += 1;
        }
        memory.space.publish();
        let used = memory.space.table_count() - before;
        memory.charged += used;
        assert!(g.objects.charge(budget, used), "budget overdrawn");
        g.records.get_mut(id).mapped = at as u32;
        match failed {
            Some(status) => Err(status),
            None => Ok(at == pages),
        }
    }

    /// Maps the whole of the memory object `id` into domain `e` at `address`
    /// in one go: for a program the kernel loads, before anything runs.
    /// Nothing is left mapped or recorded on failure; tables made on the way
    /// stay, charged.
    pub(super) fn map_whole(&mut self, e: usize, id: ObjectId, address: usize, kind: Access) -> Result<(), u64> {
        let record = self.map_record(e, id, address, Bond::Nothing, None)?;
        match self.map_pages(record, kind, usize::MAX) {
            Ok(_) => Ok(()),
            Err(status) => {
                self.unmap_some(record, &mut Allowance::unbounded());
                Err(status)
            }
        }
    }

    /// `MAP` and `MAP_INTO` by thread `t`: maps the memory object `id`, which
    /// the capability `capability` in `slot` of the caller's table names,
    /// into domain `e` at `address`, which the caller has checked. The first
    /// `Global::map_step` pages in this hold; if there are more, the thread
    /// goes on by steps (`Err`), preemptible between them. `notice` is what
    /// its removal signals, if anything.
    pub(super) fn map_begin(
        &mut self,
        t: usize,
        e: usize,
        (slot, capability): (u64, Capability),
        address: usize,
        kind: Access,
        bond: Bond,
        notice: Option<Notice>,
    ) -> Result<Reply, Flow> {
        let into = matches!(bond, Bond::Derived(_));
        let record = match self.map_record(e, capability.object, address, bond, notice) {
            Ok(record) => record,
            Err(status) => return Ok(Err(status)),
        };
        match self.map_pages(record, kind, self.g.map_step) {
            Ok(true) => {
                if into {
                    self.s.metrics.mapped_into(e);
                }
                Ok(DONE)
            }
            Ok(false) => {
                self.g.records.get_mut(record).maker = t as u16 + 1;
                self.s.working.fetch_or(1 << t, Relaxed);
                self.s.thread(t).work = Some(Work::Map(MapWork {
                    record,
                    slot,
                    id: capability.id,
                    kind,
                    failed: status::OK,
                    into,
                }));
                Err(Flow::Working(false))
            }
            // What one hold mapped, one hold unmaps: a refused mapping
            // leaves nothing. The capability holds the object, so nothing
            // is freed.
            Err(status) => {
                // The answer says it all: a mapping that never was gives
                // no notice.
                self.g.records.get_mut(record).bits = 0;
                self.unmap_some(record, &mut Allowance::unbounded());
                Ok(Err(status))
            }
        }
    }

    /// The next step of thread `t`'s `MAP`. Its record is there: had anyone
    /// else touched it, the thread's work would say so (`disown`).
    pub(super) fn continue_map(&mut self, t: usize, mut mapping: MapWork) -> Flow {
        let d = self.s.domain_of(t);
        if mapping.failed == status::OK {
            let record = *self.g.records.get(mapping.record);
            let e = usize::from(record.domain);
            // The capability it maps through is where it was, no `REVOKE` has
            // reached it, and neither the domain mapped into nor a budget
            // that pays is going.
            let held = self.tables[d].get(mapping.slot).map(|c| c.id) == Ok(mapping.id)
                && self.refuse_closed(d, mapping.slot).is_ok();
            let going = self.g.domains[e].as_ref().is_none_or(|domain| domain.ending)
                || self.refuse_dying(e).is_err()
                || self.refuse_doomed(record.object).is_err();
            let step = if held && !going {
                self.map_pages(mapping.record, mapping.kind, self.g.map_step)
            } else {
                Err(status::GONE)
            };
            match step {
                Ok(true) => {
                    self.g.records.get_mut(mapping.record).maker = 0;
                    if mapping.into {
                        self.s.metrics.mapped_into(e);
                    }
                    self.clear_work(t);
                    return self.s.complete(t, DONE);
                }
                Ok(false) => return Flow::Working(false),
                Err(status) => {
                    mapping.failed = status;
                    self.s.thread(t).work = Some(Work::Map(mapping));
                    // The answer says it all: no notice besides.
                    self.g.records.get_mut(mapping.record).bits = 0;
                }
            }
        }
        // It cannot go on: what it mapped is unmapped, in steps, and then
        // the call is answered. Freeing the object, if this was the last to
        // hold it, is the caller's too.
        let mut allowance = Allowance::new(self.g.unmap_step);
        self.g.queued = None;
        if !self.unmap_some(mapping.record, &mut allowance) {
            return Flow::Working(false);
        }
        self.clear_work(t);
        self.answer_freed(t, mapping.failed, &mut allowance)
    }

    /// Thread `t`'s call is done but for freeing what it dropped, if it
    /// dropped the last reference to a large memory object in this hold
    /// (`Global::queued`): frees what `allowance` still lets it, and answers
    /// `status` if that was all; else the thread goes on freeing
    /// (`Work::Free`). The thread has no other work.
    pub(super) fn answer_freed(&mut self, t: usize, status: u64, allowance: &mut Allowance) -> Flow {
        match self.g.queued.take() {
            Some(owed) if !self.drain(owed, allowance) => {
                self.s.working.fetch_or(1 << t, Relaxed);
                self.s.thread(t).work = Some(Work::Free(Freeing { owed, status }));
                Flow::Working(false)
            }
            _ => self.s.complete(t, reply_of(status)),
        }
    }

    /// The next step of a thread that frees what its call dropped.
    pub(super) fn continue_free(&mut self, t: usize, freeing: Freeing) -> Flow {
        let mut allowance = Allowance::new(self.g.unmap_step);
        if !self.drain(freeing.owed, &mut allowance) {
            return Flow::Working(false);
        }
        self.clear_work(t);
        self.s.complete(t, reply_of(freeing.status))
    }

    /// Frees memory that is being freed, as far as `allowance` lets: the
    /// trees on the list `owed` names, first come first, up to the one with
    /// its ticket. True when none of those is left.
    pub(super) fn drain(&mut self, owed: Owed, allowance: &mut Allowance) -> bool {
        while self.g.objects.owed(owed) {
            let most = allowance.left();
            if most == 0 {
                return false;
            }
            let freed = self.g.objects.free_step(owed.budget, most);
            allowance.freed(freed.max(1));
        }
        true
    }

    /// The thread that is still making the mapping `id`, if one is, is told
    /// that somebody else has taken the mapping in hand: its `MAP` answers
    /// `GONE` (or what it had failed with) at its next step, and does not
    /// name the record again.
    fn disown(&mut self, id: RecordId) {
        let maker = core::mem::take(&mut self.g.records.get_mut(id).maker);
        if maker == 0 {
            return;
        }
        // The call that was making it answers for it: no notice besides.
        self.g.records.get_mut(id).bits = 0;
        let mut thread = self.s.thread(usize::from(maker) - 1);
        if let Some(Work::Map(mapping)) = thread.work {
            let status = if mapping.failed == status::OK { status::GONE } else { mapping.failed };
            thread.work = Some(Work::Reply(status));
        }
    }

    /// Thread `t`, which is ending, was making a mapping: the mapping stays
    /// as far as it got, and nobody is making it.
    pub(super) fn forget_mapping(&mut self, work: Option<Work>) {
        if let Some(Work::Map(mapping)) = work {
            self.g.records.get_mut(mapping.record).maker = 0;
        }
    }

    /// Unmaps the mapping `id` as far as `allowance` lets, from its end, and
    /// removes it when no page is left: out of its rings, and then its
    /// reference to its object goes, which may free the memory or leave it
    /// being freed (`Global::queued`). True if it is gone. Whoever was
    /// making it is told first.
    pub(super) fn unmap_within(&mut self, id: RecordId, allowance: &mut Allowance) -> bool {
        self.disown(id);
        self.unmap_some(id, allowance)
    }

    /// `unmap_within`, without telling its maker: for the maker itself.
    fn unmap_some(&mut self, id: RecordId, allowance: &mut Allowance) -> bool {
        let g = &mut *self.g;
        let record = *g.records.get(id);
        let d = usize::from(record.domain);
        if let Some(region) = record.source_region() {
            return self.detach_step(d, region, allowance);
        }
        if matches!(g.objects.get(record.object), Some(Object::Region { .. })) {
            if !self.detach_step(d, record.object, allowance) {
                return false;
            }
            let g = &mut *self.g;
            let domain = g.domains[d].as_ref().expect("a mapping's domain is there");
            let region = self.s.memory(d).get(&domain.memory).regions.find(record.address);
            let region = region.expect("linked region");
            assert_eq!(region.object, record.object);
            assert!(g.release_region(&self.s.memory_locks, d, region));
            allowance.took(0);
        }
        let g = &mut *self.g;
        let mapped = record.mapped as usize;
        let take = mapped.min(allowance.left());
        if take != 0 {
            let domain = g.domains[d].as_mut().expect("a mapping's domain is there");
            self.s
                .memory(d)
                .get_mut(&domain.memory)
                .space
                .unmap_range(record.address + (mapped - take) * PAGE, take);
            g.records.get_mut(id).mapped = (mapped - take) as u32;
            allowance.took(take);
            // Before the pages can be freed, or the addresses used again, no
            // core may still reach them: owed until `flush_shootdowns`.
            g.unflushed[d] += take as u32;
            g.owing |= 1 << d;
        }
        if take < mapped {
            return false;
        }
        self.unlink_record(id);
        true
    }

    fn unlink_record(&mut self, id: RecordId) {
        let record = *self.g.records.get(id);
        let d = usize::from(record.domain);
        let g = &mut *self.g;
        let domain = g.domains[d].as_mut().expect("a mapping's domain is there");
        g.records.unlink(records::DOMAIN, &mut domain.records.first, id);
        let first = match g.objects.get_mut(record.object) {
            Some(Object::Memory { regions, .. }) if record.source_region().is_some() => Some(regions),
            object => object.and_then(Object::mapped_mut),
        };
        g.records.unlink(records::OBJECT, first.expect("a linked mapping object"), id);
        if let Some((tag, first)) = g.records.untie(id) {
            g.heads[(tag / 2) as usize][(tag % 2) as usize] = first;
        }
        let budget = domain.budget;
        if g.records.remove(&mut domain.records, id) {
            // The frame is back before the budget is told it has it.
            self.s.memory(d).get_mut(&domain.memory).charged -= 1;
            g.objects.refund(budget, 1);
        }
        // Whoever took the last page out, the mapper's own `DELETE`
        // included (owner, `docs/review-2026-12-15.md` 12u): a removal that
        // another began and the mapper finished is told like any other.
        if record.bits != 0 {
            self.notify_unmapped(record.notice, record.bits);
        }
        self.release(record.object);
    }

    /// A mapping with an unmap notice has gone: sets `bits` in the
    /// notification `notice` named when it was mapped, if that is still
    /// there, and serves its waiters as `SIGNAL` does. The name is weak
    /// (`Record::notice`): an id whose object has gone names nothing, and
    /// one that names something else by now cannot be, since ids carry
    /// generations. No lock of an IPC object is held by any caller: the
    /// notification's ranks above all that is.
    fn notify_unmapped(&mut self, notice: ObjectId, bits: u64) {
        // Whoever is told may take the memory to be out of the domain's reach.
        self.flush_shootdowns();
        let Some(&Object::Notification(slot)) = self.g.objects.get(notice) else {
            return;
        };
        let s = self.s;
        let mut notification = s.notification(slot);
        notification.signal(bits);
        while let Some((waiter, bits)) = notification.next_waiter(&s.threads) {
            s.wake(waiter, short([status::OK, bits, 0, 0]));
        }
    }

    /// Hands what was mapped from the capability at `place` into other
    /// domains to the capability whose node is `parent`, or to nobody.
    /// Constant work.
    fn hand_up(&mut self, node: u16, parent: Option<u16>) {
        let g = &mut *self.g;
        let mut from = g.heads[usize::from(node)][DERIVED].take();
        match parent {
            Some(parent) => {
                let mut to = g.heads[usize::from(parent)][DERIVED];
                g.records.splice(&mut from, Some((&mut to, Self::tag(parent, DERIVED))));
                g.heads[usize::from(parent)][DERIVED] = to;
            }
            None => g.records.splice(&mut from, None),
        }
    }

    /// The capability at `place` is about to change hands (`MOVE`): what its
    /// holder mapped through it stays mapped, and from now on goes with the
    /// capability as what was mapped from it into another domain does.
    /// Constant work, so that delivering a message stays bounded however much
    /// the sender mapped.
    pub(super) fn leave_mapped(&mut self, place: usize) {
        let g = &mut *self.g;
        let node = g.tree.node(place).expect("a capability has a node");
        let heads = &mut g.heads[usize::from(node)];
        let mut from = heads[OWN].take();
        let mut to = heads[DERIVED];
        g.records.splice(&mut from, Some((&mut to, Self::tag(node, DERIVED))));
        g.heads[usize::from(node)][DERIVED] = to;
    }

    /// Whether a capability that can be used, other than the one in `slot` of
    /// domain `d`, names `object`. From the object's count, which includes
    /// that one unless it is being deleted.
    pub(super) fn held_elsewhere(&self, d: usize, slot: usize, object: ObjectId) -> bool {
        let own = self.counted(d, slot, object).is_some();
        self.g.objects.held(object).0 > u32::from(own)
    }

    /// As `held_elsewhere`, counting only capabilities with `CONTROL`.
    fn controlled_elsewhere(&self, d: usize, slot: usize, object: ObjectId) -> bool {
        let own = self
            .counted(d, slot, object)
            .is_some_and(|c| c.rights & rights::CONTROL != 0);
        self.g.objects.held(object).1 > u32::from(own)
    }

    /// The capability in `slot` of domain `d`, if the count of `object`
    /// includes it.
    fn counted(&self, d: usize, slot: usize, object: ObjectId) -> Option<Capability> {
        self.tables[d]
            .get(slot as u64)
            .ok()
            .filter(|c| c.object == object)
    }

    /// Marks the capability in `slot` of domain `d` as being deleted: from
    /// now on it is of no use, and is not counted.
    pub(super) fn set_deleting(&mut self, d: usize, slot: usize) {
        if let Ok(capability) = self.tables[d].get(slot as u64) {
            self.g.uncount_capability(d, &capability);
        }
        self.tables[d].set_deleting(slot);
    }

    /// A mapping that must go before the capability in `slot` of domain `d`
    /// can: one made through it, or, if it is the last capability that can be
    /// used to device memory, any mapping of that memory (`MAP_INTO`'s in
    /// other domains among them). `None` when nothing stands in the way.
    pub(super) fn blocking(&self, d: usize, slot: usize) -> Option<RecordId> {
        let capability = self.tables[d].peek(slot)?;
        if let Some(own) = self.first_mapped(slot_place(d, slot), OWN) {
            return Some(own);
        }
        match self.g.objects.get(capability.object) {
            // The region goes with the last capability that controls it.
            Some(Object::Region { mapped, .. })
                if capability.rights & rights::CONTROL != 0
                    && !self.controlled_elsewhere(d, slot, capability.object) =>
            {
                return *mapped;
            }
            Some(Object::Memory { regions: Some(record), .. }) if !self.held_elsewhere(d, slot, capability.object) => return Some(*record),
            _ => {}
        }
        if capability.kind != Kind::DeviceMemory {
            return None;
        }
        let mapped = self.g.objects.get(capability.object)?.mapped()?;
        (!self.held_elsewhere(d, slot, capability.object)).then_some(mapped)
    }

    /// Deletes the capability in `slot` of domain `d`, if there is one, as far
    /// as `allowance` lets it: it is being deleted from now on, mappings that
    /// stand in the way are removed while the allowance lasts, what was derived
    /// from it is handed to its parent, `Global::drop_step` of it a hold, and
    /// then it is removed. True if it is gone (or there was none).
    pub(super) fn delete_within(&mut self, d: usize, slot: usize, allowance: &mut Allowance) -> bool {
        if self.tables[d].peek(slot).is_none() {
            return true;
        }
        // A later hold may never come: the thread may be stopped (`THREAD_STOP`,
        // or a `DESTROY` of what pays for it alone). So a hold that leaves
        // work leaves nobody waiting for the next, and no right, except to
        // what is still mapped, for the domain or for a device.
        if !self.unblock_within(d, slot, allowance) {
            self.tell_deleted(d, slot);
            return false;
        }
        // Nothing more is derived from it. A child that is deleted meanwhile
        // leaves it its own children, of which there are fewer places each
        // time: it comes to an end.
        let most = self.g.drop_step.1;
        if self.g.tree.shed_children(slot_place(d, slot), most).1 {
            self.make_dead_in_place(d, slot);
            return false;
        }
        self.delete_finish(d, slot);
        true
    }

    /// The capability in `slot` of domain `d` is being deleted, and mappings
    /// or pagers are left for a later hold. Whoever waits for what it let the
    /// domain do is told now, as if it were gone: the domain's own threads
    /// first, then those at an endpoint that nobody can receive from any more.
    /// Again in a later hold, it finds nobody.
    fn tell_deleted(&mut self, d: usize, slot: usize) {
        let capability = self.tables[d].peek(slot).expect("it stays");
        self.wake_unheld(d, &capability);
        self.close_deleted(d, slot, &mut Allowance::new((0, 0)));
    }

    /// The capability in `slot` of domain `d` is being deleted, nothing stands
    /// in its way, and only children are left to hand up. It lets go of all
    /// that `delete_finish` would and is dead from now on, as after a
    /// `DESTROY`: its slot and its node are all that is left of it. So
    /// whatever the kind, no right outlasts this hold, and the object goes
    /// with the last of the others.
    fn make_dead_in_place(&mut self, d: usize, slot: usize) {
        let capability = self.tables[d].peek(slot).expect("it stays");
        let object = capability.object;
        if capability.kind == Kind::Dead {
            return;
        }
        let place = slot_place(d, slot);
        let node = self.g.tree.node(place).expect("a capability has a node");
        self.hand_up(node, self.g.tree.parent(node));
        self.g.leave_holders(place, object);
        let dead = Capability {
            object: cap::DEAD,
            kind: Kind::Dead,
            slot: 0,
            ..capability
        };
        self.tables[d].replace(slot, dead);
        self.let_go(d, &capability);
    }

    /// The first part of `delete_within`, of the capability in `slot`, which
    /// is there: true once nothing stands in the way of removing it.
    fn unblock_within(&mut self, d: usize, slot: usize, allowance: &mut Allowance) -> bool {
        self.set_deleting(d, slot);
        while let Some(record) = self.blocking(d, slot) {
            if allowance.spent() {
                return false;
            }
            self.unmap_within(record, allowance);
        }
        while self.dma_blocks(d, slot) {
            if allowance.spent() {
                return false;
            }
            self.dma_unblock(d, slot, allowance);
        }
        while let Some(endpoint) = self.pagers_block(d, slot) {
            if allowance.spent() {
                return false;
            }
            self.close_blocking_pager(d, slot, endpoint);
            allowance.took(0);
        }
        true
    }

    /// Whether the capability in `slot` of the ending domain `d` can be
    /// removed with no step before it: there is one, nothing mapped, attached
    /// or paged stands in its way, and it is not to a large memory object,
    /// whose pages are freed by the steps that free the domain.
    pub(super) fn droppable(&self, d: usize, slot: usize) -> bool {
        let Some(capability) = self.tables[d].peek(slot) else {
            return false;
        };
        let large = matches!(
            self.g.objects.get(capability.object),
            Some(Object::Memory { pages, .. }) if pages.is_large()
        );
        !large
            && self.blocking(d, slot).is_none()
            && !self.dma_blocks(d, slot)
            && self.pagers_block(d, slot).is_none()
    }

    /// `delete_finish` for an ending domain, as far as `drops` lets it: what
    /// was derived from the capability is first handed to its parent, a number
    /// at a time, while the capability stays, being deleted. True if it is
    /// gone.
    pub(super) fn drop_finish(&mut self, d: usize, slot: usize, drops: &mut Drops) -> bool {
        if drops.capabilities == 0 {
            self.domain(d).stripping = true;
            return false;
        }
        let (moved, left) = self.g.tree.shed_children(slot_place(d, slot), drops.children);
        drops.children -= moved;
        if left {
            self.domain(d).stripping = true;
            return false;
        }
        // Memory that goes with its last capability is freed there and then
        // (a large object is left to the steps): a hold frees `UNMAP_PAGES`
        // pages of such, or one object more than that.
        let pages = self.tables[d].peek(slot).map_or(0, |c| {
            match self.g.objects.get(c.object) {
                Some(object @ Object::Memory { pages, .. })
                    if !pages.is_large() && self.g.objects.references(c.object) == 1 =>
                {
                    object.page_count()
                }
                _ => 0,
            }
        });
        if pages > drops.pages && drops.pages < UNMAP_PAGES {
            self.domain(d).stripping = true;
            return false;
        }
        drops.pages = drops.pages.saturating_sub(pages);
        drops.capabilities -= 1;
        self.delete_finish(d, slot);
        true
    }

    /// `delete_within` for an ending domain, within `drops` too.
    pub(super) fn drop_within(
        &mut self,
        d: usize,
        slot: usize,
        allowance: &mut Allowance,
        drops: &mut Drops,
    ) -> bool {
        if self.tables[d].peek(slot).is_none() {
            return true;
        }
        if drops.capabilities == 0 {
            self.domain(d).stripping = true;
            return false;
        }
        self.unblock_within(d, slot, allowance) && self.drop_finish(d, slot, drops)
    }

    /// The capability of the ending domain `d` to remove next.
    pub(super) fn next_to_drop(&self, d: usize) -> Option<usize> {
        (0..cap::SLOTS).find(|&slot| self.tables[d].peek(slot).is_some())
    }

    /// Does at once what others are told by the removal of the ending domain
    /// `d`'s capabilities, which may wait for a later hold: an endpoint that
    /// only it receives from closes, and a reply object that nobody else can
    /// use is dropped. A caller queued there is answered `GONE` in the hold that ends
    /// the domain, and `settle` finds no receiver or holder that is not one.
    /// At most `cap::SLOTS` of either, and each thread woken once. Every
    /// capability is marked as being deleted.
    pub(super) fn close_ending(&mut self, d: usize, allowance: &mut Allowance) {
        for slot in 0..cap::SLOTS {
            if self.tables[d].peek(slot).is_some() {
                self.close_deleted(d, slot, allowance);
            }
        }
    }

    /// Closes what only the capability in `slot` of domain `d`, which is being
    /// deleted, kept open: an endpoint or a reply object. No thread of `d`
    /// waits to receive there. The pagers that name such an endpoint are
    /// closed first, within `allowance`; if any are left the endpoint closes
    /// all the same, and is counted as received from until the last of them
    /// has gone.
    fn close_deleted(&mut self, d: usize, slot: usize, allowance: &mut Allowance) {
        let capability = self.tables[d].peek(slot).expect("one being deleted");
        match capability.kind {
            Kind::Endpoint if capability.rights & rights::RECEIVE != 0 => {
                while let Some(endpoint) = self.pagers_block(d, slot) {
                    if allowance.spent() {
                        break;
                    }
                    self.close_blocking_pager(d, slot, endpoint);
                    allowance.took(0);
                }
                if self.pagers_block(d, slot).is_none() {
                    self.note_unreceived(&capability);
                    // So that its removal does not count it again.
                    self.tables[d].narrow(slot, rights::RECEIVE);
                } else {
                    // The pagers that are left go in later steps, as in
                    // a `DESTROY`; nobody waits for them to.
                    self.shut_endpoint(capability.slot);
                }
            }
            // None that can be used is left, in any table (this domain's
            // are marked). Dropping it again finds it idle.
            Kind::Reply if self.g.objects.held(capability.object).0 == 0 => {
                self.drop_reply(capability.slot);
            }
            _ => {}
        }
    }

    /// Marks every capability of the ending domain `d` as being deleted, so
    /// that none can be used from now on, closes what they keep open
    /// (`close_ending`, pagers aside), and removes what of them is
    /// `droppable`, as far as `drops` lets it.
    pub(super) fn drop_capabilities(&mut self, d: usize, drops: &mut Drops) {
        for slot in 0..cap::SLOTS {
            if self.tables[d].peek(slot).is_some() {
                self.set_deleting(d, slot);
            }
        }
        self.close_ending(d, &mut Allowance::new((0, 0)));
        for slot in 0..cap::SLOTS {
            if self.droppable(d, slot) && !self.drop_finish(d, slot, drops) {
                return;
            }
        }
    }

    /// Whether domain `d` is ending, one hold could not remove what it was to
    /// of its capabilities, and some of those are still `droppable`.
    pub(super) fn unstripped(&self, d: usize) -> bool {
        self.g.domains[d].as_ref().is_some_and(|domain| domain.ending && domain.stripping)
            && (0..cap::SLOTS).any(|slot| self.droppable(d, slot))
    }

    /// `DELETE` by thread `t` of domain `d`: drops the capability in `slot`.
    /// What was derived from it stays, as if derived from its parent; what
    /// its holder mapped through it is unmapped; the object goes if nothing
    /// else refers to it, and what it was charged goes back to its budget.
    /// `Err` is what is left of the thread if one hold was not enough.
    pub(super) fn delete(&mut self, t: usize, d: usize, slot: u64) -> Result<Reply, Flow> {
        let found = usize::try_from(slot)
            .ok()
            .and_then(|slot| Some((slot, self.tables[d].peek(slot)?)));
        let Some((slot, capability)) = found else {
            return Ok(Err(status::NO_CAPABILITY));
        };
        let mut allowance = Allowance::new(self.g.unmap_step);
        self.g.queued = None;
        if self.delete_within(d, slot, &mut allowance) {
            // Gone; what is left is to free the memory, if this dropped it.
            return match self.g.queued.take() {
                Some(owed) if !self.drain(owed, &mut allowance) => {
                    self.s.metrics.deletion_preempted();
                    self.s.working.fetch_or(1 << t, Relaxed);
                    self.s.thread(t).work = Some(Work::Free(Freeing { owed, status: status::OK }));
                    Err(Flow::Working(false))
                }
                _ => Ok(DONE),
            };
        }
        self.s.metrics.deletion_preempted();
        self.s.working.fetch_or(1 << t, Relaxed);
        self.s.thread(t).work = Some(Work::Delete(Deletion {
            slot,
            id: capability.id,
            owed: self.g.queued.take(),
        }));
        Err(Flow::Working(false))
    }

    /// The next step of thread `t`'s `DELETE`. If the capability has left the
    /// slot, whoever took the last step (another `DELETE`, a `REVOKE`) did
    /// what was asked.
    pub(super) fn continue_delete(&mut self, t: usize, deletion: Deletion) -> Flow {
        let d = self.s.domain_of(t);
        let there = self.tables[d]
            .peek(deletion.slot)
            .is_some_and(|c| c.id == deletion.id);
        let mut allowance = Allowance::new(self.g.unmap_step);
        // First what the hold before let go of: this one may let go of more.
        if let Some(owed) = deletion.owed
            && !self.drain(owed, &mut allowance)
        {
            self.s.metrics.deletion_preempted();
            return Flow::Working(false);
        }
        self.g.queued = None;
        if there && !self.delete_within(d, deletion.slot, &mut allowance) {
            self.s.metrics.deletion_preempted();
            let owed = self.g.queued.take();
            self.s.thread(t).work = Some(Work::Delete(Deletion { owed, ..deletion }));
            return Flow::Working(false);
        }
        self.clear_work(t);
        self.answer_freed(t, status::OK, &mut allowance)
    }

    /// Removes the capability in `slot` of domain `d`, which has one and
    /// nothing mapped that stands in its way (`blocking`). What was derived
    /// from it becomes its parent's, capabilities and mappings alike, so this
    /// takes time in the number of capabilities derived from it, and otherwise
    /// in the fixed tables; not in how much is mapped.
    pub(super) fn delete_finish(&mut self, d: usize, slot: usize) {
        let place = slot_place(d, slot);
        let node = self.g.tree.node(place).expect("a capability has a node");
        debug_assert!(self.g.heads[usize::from(node)][OWN].is_none(), "still mapped through");
        self.hand_up(node, self.g.tree.parent(node));
        let counted = !self.tables[d].is_deleting(slot);
        let capability = self.tables[d].remove(slot).expect("a capability to delete");
        if counted {
            self.g.uncount_capability(d, &capability);
        }
        self.g.leave_holders(place, capability.object);
        self.g.tree.remove(place);
        self.let_go(d, &capability);
    }

    /// `capability` is no longer in domain `d`'s table, or dead there: ends
    /// all that it alone let the domain do or kept for it, and its reference
    /// to the object.
    fn let_go(&mut self, d: usize, capability: &Capability) {
        match capability.kind {
            Kind::Interrupt => self.unbind_through(capability.slot, capability.id),
            Kind::Ports => self.note_ports(d, capability.kind),
            _ => {}
        }

        // Before the object can go.
        self.wake_unheld(d, capability);
        // The last capability to receive from an endpoint closes it, waking
        // every sender and caller still queued.
        self.note_unreceived(capability);
        // The last capability to a reply object: whoever waits on it, to be
        // armed or answered, will wait for ever.
        if capability.kind == Kind::Reply && self.g.objects.references(capability.object) == 1 {
            self.drop_reply(capability.slot);
        }
        // A dead capability holds nothing.
        if capability.kind != Kind::Dead {
            self.release(capability.object);
        }
    }

    /// `capability` has left domain `d`'s table, deleted or moved to another
    /// domain: the threads of `d` that wait for what they now have no
    /// capability to wait for are woken with `GONE`. No object is locked.
    pub(super) fn wake_unheld(&mut self, d: usize, capability: &Capability) {
        // A thread waiting on an object its domain no longer holds would wait
        // forever. It leaves the queue before the object can go: a waiter's
        // domain holds a capability, so the object outlives the waiter until
        // here. What it waits for is read from where it waits, which says the
        // same as its state does and cannot change under this. A sender also
        // leaves when the capability it sends through goes, even if its domain
        // holds another to the same endpoint: its message carries this one's
        // badge, which must not be delivered once the capability is revoked.
        let s = self.s;
        // Mostly nobody waits, which one lock says.
        let idle = match capability.kind {
            Kind::Endpoint => s.endpoint(capability.slot).is_idle(),
            Kind::Notification => s.notification(capability.slot).is_idle(),
            _ => true,
        };
        if idle {
            return;
        }
        for t in threads_of(s, d) {
            // A faulted thread's wait is on its handler, not on anything
            // its domain holds.
            if s.thread(t).fault.is_some() {
                continue;
            }
            let Some(wait) = s.threads.wait(t) else {
                continue;
            };
            let holds = self.tables[d].holds(capability.object);
            // A receiver or a waiter needs a capability with that right, not
            // just one to the same object: it must not outlive the last.
            let may = |right: Rights| {
                let mut left = self.tables[d].iter();
                left.any(|(_, c)| c.object == capability.object && c.rights & right != 0)
            };
            let waits_here = match (wait.on, capability.kind) {
                (Queued::Senders, Kind::Endpoint) => {
                    wait.slot == capability.slot
                        && (!holds || self.s.threads.parcel(t).via == capability.id)
                }
                (Queued::Receivers, Kind::Endpoint) => {
                    wait.slot == capability.slot && !may(rights::RECEIVE)
                }
                (Queued::Waiters, Kind::Notification) => {
                    wait.slot == capability.slot && !may(rights::WAIT)
                }
                _ => false,
            };
            if waits_here {
                self.s.cancel(
                    t,
                    Some(wait.epoch),
                    Filter::Any,
                    &How::Wake(short([status::GONE, 0, 0, 0])),
                );
            }
        }
    }
}

/// A mapping as the tests see it.
#[cfg(any(test, feature = "fake"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub address: usize,
    pub pages: usize,
    pub object: ObjectId,
    pub tie: Tie,
}

/// What a mapping goes with, besides its domain, as the tests see it.
#[cfg(any(test, feature = "fake"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tie {
    /// Made through the capability with this id, of the domain's own table.
    Capability(u64),
    /// Mapping from the capability with this id into another domain, or left
    /// behind when it moved; `None` once there is none, or if the kernel made
    /// the mapping for a program it loaded.
    Derived(Option<u64>),
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Locked<'_, '_, H> {
    /// The records of the ring whose first is `first`.
    fn ring(&self, ring: usize, first: Option<RecordId>) -> Vec<RecordId> {
        let mut found = Vec::new();
        let Some(first) = first else {
            return found;
        };
        let mut at = first;
        loop {
            found.push(at);
            assert!(found.len() <= 1 << 20, "a ring of mappings does not close");
            at = self.g.records.next(ring, at);
            if at == first {
                return found;
            }
        }
    }

    /// Every mapping of domain `d`, with what it goes with.
    pub(super) fn mappings(&self, d: usize) -> Vec<Mapping> {
        let ties = self.ties();
        let first = self.g.domains[d].as_ref().and_then(|domain| domain.records.first);
        let ring = self.ring(records::DOMAIN, first);
        ring.into_iter()
            .map(|id| {
                let record = self.g.records.get(id);
                let tie = ties.get(&id).copied().unwrap_or(Tie::Derived(None));
                Mapping {
                    address: record.address,
                    pages: record.pages as usize,
                    object: record.object,
                    tie,
                }
            })
            .collect()
    }

    /// The finished mappings of domain `d` that have an unmap notice: the
    /// address, the notification named and the bits.
    pub(super) fn notices(&self, d: usize) -> Vec<(usize, ObjectId, u64)> {
        let first = self.g.domains[d].as_ref().and_then(|domain| domain.records.first);
        self.ring(records::DOMAIN, first)
            .into_iter()
            .map(|id| *self.g.records.get(id))
            .filter(|record| record.bits != 0 && record.maker == 0)
            .map(|record| (record.address, record.notice, record.bits))
            .collect()
    }

    /// The address, mapped pages and pages of every mapping of domain `d`.
    pub(super) fn progress(&self, d: usize) -> Vec<(usize, usize, usize)> {
        let first = self.g.domains[d].as_ref().and_then(|domain| domain.records.first);
        self.ring(records::DOMAIN, first)
            .into_iter()
            .map(|id| {
                let record = self.g.records.get(id);
                (record.address, record.mapped as usize, record.pages as usize)
            })
            .collect()
    }

    /// What each mapping that goes with a capability goes with.
    fn ties(&self) -> std::collections::HashMap<RecordId, Tie> {
        let mut ties = std::collections::HashMap::new();
        for place in 0..PLACES {
            let Some(node) = self.g.tree.node(place) else {
                continue;
            };
            let id = self.capability_at(place).expect("a node has a capability").id;
            for (which, tie) in [(OWN, Tie::Capability(id)), (DERIVED, Tie::Derived(Some(id)))] {
                for record in self.ring(records::TIE, self.g.heads[usize::from(node)][which]) {
                    assert!(ties.insert(record, tie).is_none(), "a mapping on two rings");
                }
            }
        }
        ties
    }

    /// Panics unless the records, the rings and the page tables agree: every
    /// domain's ring holds exactly its pool's records, each of them mapped
    /// where it says and on its object's ring; a capability's rings have
    /// their tag on the first record and nowhere else, belong to a capability
    /// that is there, and hold what its holder mapped only in its domain; a
    /// free node has none; and a domain is charged for its tables and its
    /// pages of records. For tests.
    pub(super) fn check_mappings(&self) {
        let mut all = std::collections::HashSet::new();
        let mut by_object = std::collections::HashMap::<ObjectId, usize>::new();
        let mut places = 0;
        for (d, domain) in self.g.domains.iter().enumerate() {
            let Some(domain) = domain else { continue };
            // Taken and let go around the walk, which locks threads.
            let guard = self.s.memory(d);
            let memory = guard.get(&domain.memory);
            let ring = self.ring(records::DOMAIN, domain.records.first);
            let attached = ring
                .iter()
                .filter(|&&id| {
                    let record = self.g.records.get(id);
                    record.source_region().is_none() && self.g.attachment(record.object).is_some()
                })
                .count();
            assert_eq!(memory.regions.attached, attached, "domain {d}'s attached regions");
            assert!(attached <= abi::region::MAX_ATTACHED, "domain {d} is over its ceiling");
            places += attached;
            assert_eq!(ring.len(), domain.records.len(), "domain {d}'s ring and its pool");
            assert_eq!(
                memory.charged,
                memory.space.table_count() + domain.records.pages() + memory.regions.frames(),
                "domain {d} is charged for its tables and records"
            );
            for id in ring {
                let record = self.g.records.get(id);
                assert_eq!(usize::from(record.domain), d);
                let object = self.g.objects.get(record.object).expect("a mapping keeps its object");
                if let Some(region) = record.source_region() {
                    let Object::Memory { regions, .. } = object else { panic!("region source") };
                    assert!(self.ring(records::OBJECT, *regions).contains(&id));
                    assert!(self.g.attachment(region).unwrap().links.contains(&Some(id)));
                    assert!(all.insert(id));
                    continue;
                }
                if let Object::Region { mapped, .. } = object {
                    let region = memory.regions.find(record.address).unwrap();
                    assert_eq!(region.object, record.object);
                    assert_eq!(region.pages, record.pages as usize);
                    assert_eq!(*mapped, Some(id));
                    assert_eq!(record.mapped, 0);
                    assert!(all.insert(id));
                    *by_object.entry(record.object).or_default() += 1;
                    continue;
                }
                assert_eq!(object.page_count(), record.pages as usize);
                assert!((1..=record.pages).contains(&record.mapped), "a mapping of no page, or of too many");
                let making = record.maker != 0;
                if making {
                    let work = self.s.thread(usize::from(record.maker) - 1).work;
                    assert!(
                        matches!(work, Some(Work::Map(m)) if m.record == id),
                        "a mapping names a maker that is not making it"
                    );
                }
                for k in [0, record.mapped as usize - 1] {
                    assert!(
                        memory.space.entry(record.address + k * PAGE).is_some(),
                        "a recorded mapping is not in the tables"
                    );
                }
                *by_object.entry(record.object).or_default() += 1;
                assert!(all.insert(id));
            }
        }
        for (object, count) in by_object {
            let first = self.g.objects.get(object).and_then(Object::mapped);
            let ring = self.ring(records::OBJECT, first);
            assert_eq!(ring.len(), count, "an object's ring and its mappings");
            assert!(ring.iter().all(|&id| self.g.records.get(id).object == object));
        }
        let ties = self.ties();
        assert!(ties.keys().all(|id| all.contains(id)), "a ring holds a record no domain has");
        let mut used = [false; PLACES];
        for place in 0..PLACES {
            let Some(node) = self.g.tree.node(place) else {
                continue;
            };
            used[usize::from(node)] = true;
            for which in [OWN, DERIVED] {
                let first = self.g.heads[usize::from(node)][which];
                let ring = self.ring(records::TIE, first);
                for (k, &id) in ring.iter().enumerate() {
                    let tag = (k == 0).then_some(Self::tag(node, which));
                    assert_eq!(self.g.records.tag(id), tag, "place {place}, ring {which}");
                    if which == OWN {
                        let d = usize::from(self.g.records.get(id).domain);
                        assert_eq!(d, place / cap::SLOTS, "mapped through another's capability");
                        assert!(place < TABLE_PLACES);
                    }
                    let capability = self.capability_at(place).expect("a node has a capability");
                    assert_eq!(self.g.records.get(id).object, capability.object);
                }
            }
        }
        for (node, heads) in self.g.heads.iter().enumerate() {
            assert!(used[node] || heads.iter().all(Option::is_none), "a free node has mappings");
        }
        let taken = self.g.pager_places.iter().flatten().count();
        assert_eq!(taken, places, "a pager place without its attached region");
        // A record that goes with no capability carries no tag.
        for &id in &all {
            assert!(ties.contains_key(&id) || self.g.records.tag(id).is_none());
        }
    }
}
