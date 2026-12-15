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
use crate::frames::PageList;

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
    /// How many pages are asked for.
    pages: usize,
    /// How many the last record found taken.
    taken: usize,
    /// It is to go, but its frames were with the thread's core.
    pub(super) cancelled: bool,
}

/// The frames of an allocation between steps, and how many it asks for.
pub(super) struct Half<H: Host> {
    list: PageList<H>,
    pages: usize,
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
                    Some(half) => half.list.len(),
                    None => a.pages.min(a.taken + CHUNK),
                };
                a.pages - taken
            })
            .sum()
    }
}

impl<H: Host> Scheduler<H> {
    pub(super) fn making(&self, t: usize) -> Guard<'_, Making<H>> {
        self.making[t].lock_rank(rank::PAGES | t as u32)
    }

    /// `ALLOCATE` by thread `t`: a memory object of `pages` pages, paid for by
    /// the budget in `slot`, with a capability with the read, write and
    /// execute rights (a mapping has at most one of the last two).
    pub(super) fn allocate(&self, t: usize, slot: u64, pages: u64, destination: u64) -> Flow {
        let id = self.id(t);
        let d = self.domain_of(t);
        let begun = {
            let mut hold = self.hold(t, d, metrics::bucket(call::ALLOCATE));
            let meter = hold.meter();
            let (g, table) = hold.parts(d);
            let begun = self.begin_allocation(g, table, meter, t, slot, pages, destination);
            if let Err(status) = begun {
                // As every call in the exclusive form: what it took away may
                // leave a fault without a handler.
                if self.settled(&mut hold, id) {
                    return Flow::Ended;
                }
                drop(hold);
                return self.complete(t, Err(status));
            }
            begun
        };
        let pages = begun.expect("answered above");
        self.fill_and_record(id, None, pages)
    }

    /// The next step of thread `t`'s `ALLOCATE`, on its core.
    pub(super) fn continue_allocation(&self, t: usize) -> Flow {
        let id = self.id(t);
        let half = self.making(t).half.take();
        match half {
            Some(half) => self.fill_and_record(id, Some(half.list), half.pages),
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
    /// has the frames so far; the first step makes it.
    fn fill_and_record(&self, id: ThreadId, list: Option<PageList<H>>, pages: usize) -> Flow {
        let t = id.slot;
        let mut list = list.or_else(PageList::empty);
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
    /// pages were asked for.
    fn begin_allocation(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        t: usize,
        slot: u64,
        pages: u64,
        destination: u64,
    ) -> Result<usize, u64> {
        let capability = checked_capability(table, g, slot, rights::SPEND, is_budget::<H>)?;
        let pages = usize::try_from(pages)
            .ok()
            .filter(|p| (1..=PageList::<H>::MAX).contains(p))
            .ok_or(status::INVALID)?;
        let destination = table.check_free(destination).map_err(status_of)?;
        // Only if the slot's last thread was ended while its core was in the
        // middle of one, which only the end of every domain does.
        if self.making(t).allocation.is_some() {
            return Err(status::NO_MEMORY);
        }
        let budget = capability.object;
        let cost = Object::<H>::memory_cost(pages);
        if !g.objects.charge_with(meter, budget, cost, Object::<H>::MEMORY_KERNEL) {
            return Err(status::NO_MEMORY);
        }
        g.objects.acquire(budget);
        self.making(t).allocation = Some(Allocation {
            slot,
            id: capability.id,
            destination,
            budget,
            pages,
            taken: 0,
            cancelled: false,
        });
        Ok(pages)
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
        list: Option<PageList<H>>,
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
            self.drop_allocation(g, meter, t, list);
            return self.answer_allocation(t, Err(status::GONE));
        }
        let list = match list {
            Some(list) if filled => list,
            list => {
                self.drop_allocation(g, meter, t, list);
                return self.answer_allocation(t, Err(status::NO_MEMORY));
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
        let reply = self.finish_allocation(g, table, meter, t, d, list);
        self.answer_allocation(t, reply)
    }

    fn answer_allocation(&self, t: usize, reply: Reply) -> Flow {
        // Not owed a step if it was over in the first.
        let owed = {
            let mut thread = self.thread(t);
            let owed = thread.work == Some(Work::Allocate);
            if owed {
                thread.work = None;
            }
            owed
        };
        if owed {
            self.working.fetch_and(!(1 << t), Relaxed);
        }
        self.complete(t, reply)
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
        self.answer_allocation(t, Err(status::GONE))
    }

    /// Makes the object of thread `t`'s allocation from `list`, which has all
    /// its pages, and gives the caller's table a capability to it.
    fn finish_allocation(
        &self,
        g: &Global<H>,
        table: &mut cap::Table,
        meter: Option<Meter<'_>>,
        t: usize,
        d: usize,
        list: PageList<H>,
    ) -> Reply {
        let Allocation {
            budget,
            pages,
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
        let cost = Object::<H>::memory_cost(pages);
        let kernel = Object::<H>::MEMORY_KERNEL;
        // Another thread of the domain may have put something there since the
        // call began.
        let made = if table.check_free(destination as u64).is_err() {
            drop(list);
            g.objects.refund_with(meter, budget, cost, kernel);
            Err(status::OCCUPIED)
        } else {
            let memory = Object::Memory {
                pages: list,
                budget: Some(budget),
            };
            g.objects
                .place_charged(meter, budget, cost, kernel, memory)
                .map_err(|ChargeError::NoMemory| status::NO_MEMORY)
        };
        // The object's chunk has its own reference to the budget.
        self.release_budget(g, meter, budget);
        let all = rights::READ | rights::WRITE | rights::EXECUTE;
        let capability = self.new_capability(g, made?, all);
        self.install_root(g, table, d, destination, capability)?;
        DONE
    }

    /// Ends thread `t`'s allocation: frees `list`, which has its frames, gives
    /// the budget its pages back and lets go of it.
    fn drop_allocation(
        &self,
        g: &Global<H>,
        meter: Option<Meter<'_>>,
        t: usize,
        list: Option<PageList<H>>,
    ) {
        // The frames first, so that the pages are not offered to another call
        // before they are free.
        drop(list);
        let allocation = self.making(t).allocation.take();
        if let Some(Allocation { budget, pages, .. }) = allocation {
            g.objects.refund_with(
                meter,
                budget,
                Object::<H>::memory_cost(pages),
                Object::<H>::MEMORY_KERNEL,
            );
            self.release_budget(g, meter, budget);
        }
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
