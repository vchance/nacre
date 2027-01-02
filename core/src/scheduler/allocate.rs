//! `ALLOCATE` in bounded steps (`docs/realtime.md`): the pages of a large
//! memory object are taken and zeroed `CHUNK` at a time, and between chunks
//! the caller's core takes its interrupts, as in a `DESTROY` (`After::Work`).
//! No lock is held while a chunk is taken and zeroed (`docs/locking.md`,
//! stage 1), and the world lock is held only shared (stage 3).
//!
//! # A step
//!
//! 1. The first step: in a shared section of the world lock, with the caller's
//!    table, checks the call, charges the whole cost to the budget (its lock,
//!    for a constant), takes a reference to it and notes the allocation.
//!    A later step: takes the frames so far out of the thread's `making`, under
//!    that lock alone.
//! 2. With no lock: takes and zeroes the next chunk of frames (the first step
//!    also the frame that lists them). The thread's core has the only way to
//!    the frames, so nothing can free them or map them meanwhile.
//! 3. In a shared section again: records. It looks at what has happened since
//!    step 1 (below), then puts the frames back for the next step, or, when
//!    all are there, makes the object (in one hold of the budget's lock, which
//!    keeps what step 1 charged for it) and its capability.
//!
//! No object and no capability exist until the last frame is zeroed, so no
//! program can reach a page of it, zeroed or not.
//!
//! # What can happen half way
//!
//! The allocation goes, with its frames freed and its charge given back, when
//! the thread ends or is stopped, when the budget is being destroyed, when the
//! capability that named the budget leaves its slot (revoked, deleted or moved:
//! the call answers `GONE`), and when memory or the table runs out. All of
//! those but the last two are done by exclusive holders of the world lock,
//! which no shared section overlaps, so they are seen at a step and never
//! within one; two allocations from one budget are separate by what step 1
//! charged.
//!
//! What goes by another core's hand (`cancel_allocation`: the thread ended, or
//! a `DESTROY` step) frees the frames at once if they are in `making`. If
//! the thread's core has them, it only marks the allocation: the charge and
//! the reference to the budget stay, the `DESTROY` waits, and the core frees
//! everything in its step 3. So frames are never free while still being
//! zeroed, and no charge is given back while frames are held.

use super::*;
use crate::frames::PageTree;
use crate::object::Owed;
use mapping::Freeing;

/// How many pages one step takes and zeroes, and so the longest a core goes
/// without taking interrupts for it: 64 KiB. One under loom, so that the models
/// interleave calls between pages.
pub(super) const CHUNK: usize = if cfg!(loom) { 1 } else { 16 };

/// A memory object being made.
pub(super) struct Allocation {
    /// The slot the call named for the budget, and the id of the capability
    /// that was in it.
    slot: u64,
    id: u64,
    /// The slot the memory's capability goes in, free when the call began.
    destination: usize,
    pub(super) budget: ObjectId,
    /// How many pages are asked for, in a tree of frames of `1 << fan`
    /// entries, and what that costs, which the budget was charged.
    pages: usize,
    #[cfg_attr(not(any(test, feature = "fake")), allow(dead_code, reason = "read by the tests' accounting"))]
    fan: u32,
    cost: usize,
    /// How many the last record found taken.
    taken: usize,
    /// It is to go, but its frames were with the thread's core.
    pub(super) cancelled: bool,
}

/// The frames of an allocation between steps, and how many it asks for.
pub(super) struct Half<H: Host> {
    list: PageTree<H>,
    pages: usize,
}

/// An `ALLOCATE` that waits for memory of its budget's that is being freed:
/// the call, to make again, and what is to be freed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reclaim {
    slot: u64,
    pages: u64,
    destination: u64,
    pub(super) owed: Owed,
}

/// Why an `ALLOCATE` did not begin.
enum Refused {
    /// The call's answer.
    Status(u64),
    /// The budget cannot pay, but has memory being freed, up to this.
    Reclaim(Owed),
}

/// What a thread has of an `ALLOCATE` in progress.
pub(super) struct Making<H: Host> {
    pub(super) allocation: Option<Allocation>,
    /// The frames so far, while no core is zeroing more.
    pub(super) half: Option<Half<H>>,
}

impl<H: Host> Making<H> {
    pub(super) const NONE: Self = Making {
        allocation: None,
        half: None,
    };
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Scheduler<H> {
    /// Pages charged to budgets for frames not taken yet, for the tests' and
    /// fuzzer's accounting. An allocation whose core is in its second part is
    /// taken to have its chunk (which is so when `Host::allocation_filled`
    /// runs). Call with no shared section or lock held.
    pub fn charged_ahead(&self) -> usize {
        let _global = self.lock_global();
        (0..MAX_THREADS)
            .map(|t| {
                let making = self.making(t);
                let Some(a) = making.allocation.as_ref() else {
                    return 0;
                };
                let taken = match &making.half {
                    Some(half) => half.list.frames(),
                    None => {
                        let levels = PageTree::<H>::levels_for(a.pages, a.fan).expect("checked");
                        let pages = a.pages.min(a.taken + CHUNK);
                        PageTree::<H>::frames_of(pages, levels, a.fan)
                    }
                };
                a.cost - taken
            })
            .sum()
    }
}

impl<H: Host> Scheduler<H> {
    pub(super) fn making(&self, t: usize) -> Guard<'_, Making<H>> {
        tally::threads(1);
        self.making[t].lock_rank(rank::PAGES | t as u32)
    }

    /// `ALLOCATE` by thread `t`: a memory object of `pages` pages, paid for by
    /// the budget in `slot`, with a capability with the read, write and
    /// execute rights (a mapping has at most one of the last two).
    pub(super) fn allocate(&self, t: usize, slot: u64, pages: u64, destination: u64) -> Flow {
        self.allocate_once(t, slot, pages, destination, true)
    }

    /// The `ALLOCATE` of thread `t` again, now that what its budget had
    /// being freed is free: this time a budget that cannot pay is refused.
    pub(super) fn allocate_again(&self, t: usize, reclaim: Reclaim) -> Flow {
        self.allocate_once(t, reclaim.slot, reclaim.pages, reclaim.destination, false)
    }

    fn allocate_once(&self, t: usize, slot: u64, pages: u64, destination: u64, reclaim: bool) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let begun = {
            let mut hold = self.hold(t, d, metrics::bucket(call::ALLOCATE));
            let meter = hold.meter();
            let (g, table) = hold.parts(d);
            let begun = self.begin_allocation(g, table, meter, t, slot, pages, destination, reclaim);
            match begun {
                Ok(begun) => begun,
                Err(refused) => {
                    if let Refused::Reclaim(owed) = refused {
                        // The thread owes steps from now on (`Scheduler::work`).
                        self.thread(t).work = Some(Work::Reclaim(Reclaim {
                            slot,
                            pages,
                            destination,
                            owed,
                        }));
                        self.working.fetch_or(1 << t, Relaxed);
                    }
                    // As every call in the exclusive form: what it took away may
                    // leave a fault without a handler.
                    if self.settled(&mut hold, id) {
                        return Flow::Ended;
                    }
                    drop(hold);
                    return match refused {
                        Refused::Status(status) => self.complete(t, Err(status)),
                        Refused::Reclaim(_) => Flow::Working(false),
                    };
                }
            }
        };
        let (pages, fan) = begun;
        self.fill_and_record(id, None, pages, fan)
    }

    /// The next step of thread `t`'s `ALLOCATE`, on its core.
    pub(super) fn continue_allocation(&self, t: usize) -> Flow {
        let id = self.id(t);
        let half = self.making(t).half.take();
        match half {
            Some(half) => self.fill_and_record(id, Some(half.list), half.pages, 0),
            // Another core's call took it: a `DESTROY` of the budget.
            None => {
                let d = self.domain_of(t);
                let mut hold = self.hold(t, d, metrics::LOCK_WORK);
                let flow = self.allocation_gone(t);
                if self.settled(&mut hold, id) {
                    return Flow::Ended;
                }
                flow
            }
        }
    }

    /// The part of a step with no lock held, and the record after it. `list`
    /// has the frames so far; the first step makes it, for `pages` pages in
    /// frames of `1 << fan` entries.
    fn fill_and_record(&self, id: ThreadId, list: Option<PageTree<H>>, pages: usize, fan: u32) -> Flow {
        let t = id.slot;
        let mut list = list.or_else(|| PageTree::empty(pages, fan));
        let filled = list.as_mut().is_some_and(|list| {
            let more = CHUNK.min(pages - list.len());
            list.extend(more)
        });
        H::allocation_filled();
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::bucket(call::ALLOCATE));
        let meter = hold.meter();
        let (g, table) = hold.parts(d);
        let flow = self.record_allocation(g, table, meter, id, d, list, filled);
        if self.settled(&mut hold, id) {
            return Flow::Ended;
        }
        flow
    }

    /// Checks the call, charges the whole cost and notes an allocation of no
    /// pages yet for thread `t`, whose core is to take the first. How many
    /// pages were asked for, and the fan of their tree. With `reclaim`, a
    /// budget that cannot pay but has memory being freed is not refused: the
    /// caller frees that first.
    fn begin_allocation(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        t: usize,
        slot: u64,
        pages: u64,
        destination: u64,
        reclaim: bool,
    ) -> Result<(usize, u32), Refused> {
        let capability = checked_capability(table, g, slot, rights::SPEND, is_budget::<H>)
            .map_err(Refused::Status)?;
        let fan = g.tree_fan;
        // As many pages as a tree of three levels lists; the budget says
        // whether there is that much.
        let sized = usize::try_from(pages)
            .ok()
            .filter(|&pages| pages >= 1)
            .and_then(|pages| Some((pages, PageTree::<H>::cost(pages, fan)?)));
        let (pages, cost) = sized.ok_or(Refused::Status(status::INVALID))?;
        let destination = table
            .check_free(destination)
            .map_err(|error| Refused::Status(status_of(error)))?;
        // Only if the slot's last thread was ended while its core was in the
        // middle of one, which only the end of every domain does.
        if self.making(t).allocation.is_some() {
            return Err(Refused::Status(status::NO_MEMORY));
        }
        let budget = capability.object;
        if !g.objects.charge_with(meter, budget, cost) {
            // Memory of this budget's that is still being freed (a thread was
            // stopped in the middle of freeing it, or is at it now) is not
            // "no memory": the caller frees it, and asks again.
            return Err(match g.objects.freeing(meter, Some(budget)) {
                Some((_, newest)) if reclaim => Refused::Reclaim(Owed {
                    budget: Some(budget),
                    ticket: newest,
                }),
                _ => Refused::Status(status::NO_MEMORY),
            });
        }
        g.objects.hold(budget);
        self.making(t).allocation = Some(Allocation {
            slot,
            id: capability.id,
            destination,
            budget,
            pages,
            fan,
            cost,
            taken: 0,
            cancelled: false,
        });
        Ok((pages, fan))
    }

    /// What became of thread `id`'s allocation while its core took frames into
    /// `list` (`filled` if it got all it asked for): the answer if it is over,
    /// and otherwise the next step is owed.
    fn record_allocation(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        id: ThreadId,
        d: usize,
        list: Option<PageTree<H>>,
        filled: bool,
    ) -> Flow {
        let t = id.slot;
        let (same, dying) = {
            let thread = self.thread(t);
            (thread.is(id), thread.dying)
        };
        let seen = self
            .making(t)
            .allocation
            .as_ref()
            .map(|a| (a.slot, a.id, a.budget, a.pages, a.cancelled));
        let Some((slot, cap_id, budget, pages, cancelled)) = seen else {
            // Only `clear` takes one from under its core.
            drop(list);
            return Flow::Blocked;
        };
        if !same || dying {
            // Ended or stopped meanwhile: the call is never answered.
            self.drop_allocation(g, meter, t, list);
            return Flow::Blocked;
        }
        // The capability the call was made with is where it was: a `REVOKE`
        // that returns is not followed by an object made through it.
        if cancelled || table.get(slot).map(|c| c.id) != Ok(cap_id) || g.objects.doomed(budget) {
            let owed = self.drop_allocation(g, meter, t, list);
            return self.answer_allocation(t, owed, status::GONE);
        }
        let list = match list {
            Some(list) if filled => list,
            list => {
                let owed = self.drop_allocation(g, meter, t, list);
                return self.answer_allocation(t, owed, status::NO_MEMORY);
            }
        };
        if list.len() < pages {
            {
                let mut making = self.making(t);
                making.allocation.as_mut().expect("seen above").taken = list.len();
                making.half = Some(Half { list, pages });
            }
            // The thread owes a step from now on.
            self.thread(t).work = Some(Work::Allocate);
            self.working.fetch_or(1 << t, Relaxed);
            return Flow::Working(false);
        }
        let (status, owed) = self.finish_allocation(g, table, meter, t, d, list);
        self.answer_allocation(t, owed, status)
    }

    /// Answers thread `t`'s `ALLOCATE` with `status`, once the frames it had
    /// taken and could not keep are free: if they were too many to free in
    /// the hold that dropped them (`owed`), the thread frees them first, by
    /// steps (`Work::Free`).
    fn answer_allocation(&self, t: usize, owed: Option<Owed>, status: u64) -> Flow {
        if let Some(owed) = owed {
            self.thread(t).work = Some(Work::Free(Freeing { owed, status }));
            self.working.fetch_or(1 << t, Relaxed);
            return Flow::Working(false);
        }
        // Not owed a step if it was over in the first.
        let stepped = {
            let mut thread = self.thread(t);
            let stepped = thread.work == Some(Work::Allocate);
            if stepped {
                thread.work = None;
            }
            stepped
        };
        if stepped {
            self.working.fetch_and(!(1 << t), Relaxed);
        }
        self.complete(t, mapping::reply_of(status))
    }

    /// A step of an allocation that another call took away.
    fn allocation_gone(&self, t: usize) -> Flow {
        let (dying, work) = {
            let thread = self.thread(t);
            (thread.dying, thread.work)
        };
        if dying || work != Some(Work::Allocate) {
            return Flow::Blocked;
        }
        debug_assert!(self.making(t).allocation.is_none(), "its frames are lost");
        self.answer_allocation(t, None, status::GONE)
    }

    /// Makes the object of thread `t`'s allocation from `list`, which has all
    /// its pages, and gives the caller's table a capability to it. The call's
    /// status, and, if the object could not be made, what is left to free of
    /// its frames.
    fn finish_allocation(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        t: usize,
        d: usize,
        list: PageTree<H>,
    ) -> (u64, Option<Owed>) {
        let Allocation {
            budget,
            cost,
            destination,
            ..
        } = self
            .making(t)
            .allocation
            .take()
            .expect("found by the caller");
        // What step 1 charged is the object's: `place_charged` keeps it, in one
        // hold of the budget's lock, so no other charge comes between and the
        // object cannot fail for want of what it was charged for. If it fails,
        // the frames go first, then the charge is given back.
        // Another thread of the domain may have put something there since the
        // call began.
        let made = if table.check_free(destination as u64).is_err() {
            Err((status::OCCUPIED, self.discard(g, meter, budget, cost, Some(list))))
        } else {
            let memory = Object::Memory {
                regions: None,
                pages: list,
                budget: Some(budget),
                mapped: None,
            };
            g.objects.place_charged(meter, budget, memory).map_err(|memory| {
                let list = match memory {
                    Object::Memory { pages, .. } => Some(pages),
                    _ => None,
                };
                (status::NO_MEMORY, self.discard(g, meter, budget, cost, list))
            })
        };
        // The object's chunk, or the frames still to free, have their own
        // reference to the budget.
        self.release_budget(g, meter, budget);
        let made = match made {
            Ok(made) => made,
            Err((status, owed)) => return (status, owed),
        };
        let all = rights::READ | rights::WRITE | rights::EXECUTE;
        let capability = self.new_capability(g, made, all);
        match self.install_root(g, table, d, destination, capability) {
            Ok(()) => (status::OK, None),
            Err(status) => (status, None),
        }
    }

    /// Gives up `list`, the frames of an allocation `budget` was charged
    /// `cost` for, to which the caller holds a reference: frees them and
    /// refunds, in this hold if they are few. A tree of more than one level
    /// is left on the budget's list of memory being freed (`Objects::queue`),
    /// still charged for the frames it holds, and what it never took is
    /// refunded now; the answer says what is then owed. Allocates nothing,
    /// so it cannot fail.
    fn discard(
        &self,
        g: &Global<H>,
        meter: Option<Meter<'_>>,
        budget: ObjectId,
        cost: usize,
        list: Option<PageTree<H>>,
    ) -> Option<Owed> {
        match list {
            Some(list) if list.is_large() => {
                g.objects.refund_with(meter, budget, cost - list.frames());
                Some(g.objects.queue(meter, Some(budget), list))
            }
            list => {
                // The frames first, so that the pages are not offered to
                // another call before they are free.
                drop(list);
                g.objects.refund_with(meter, budget, cost);
                None
            }
        }
    }

    /// Ends thread `t`'s allocation: gives up `list`, which has its frames
    /// (`discard`), and lets go of the budget.
    fn drop_allocation(
        &self,
        g: &Global<H>,
        meter: Option<Meter<'_>>,
        t: usize,
        list: Option<PageTree<H>>,
    ) -> Option<Owed> {
        let allocation = self.making(t).allocation.take();
        let Some(Allocation { budget, cost, .. }) = allocation else {
            // Only `clear` takes one from under its core.
            drop(list);
            return None;
        };
        let owed = self.discard(g, meter, budget, cost, list);
        self.release_budget(g, meter, budget);
        owed
    }

    /// Cancels thread `t`'s allocation, if it has one: at once if its frames
    /// are in `making`, or, if its core has them, by marking it, for that
    /// core to do. Whether it is done.
    pub(super) fn cancel_allocation(
        &self,
        g: &Global<H>,
        meter: Option<Meter<'_>>,
        t: usize,
    ) -> bool {
        let mut making = self.making(t);
        if making.allocation.is_none() {
            return true;
        }
        match making.half.take() {
            Some(half) => {
                drop(making);
                self.drop_allocation(g, meter, t, Some(half.list));
                true
            }
            None => {
                making.allocation.as_mut().expect("seen above").cancelled = true;
                false
            }
        }
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// `Scheduler::cancel_allocation`, for the exclusive holder.
    pub(super) fn cancel_allocation(&mut self, t: usize) -> bool {
        self.s.cancel_allocation(self.g, None, t)
    }
}
