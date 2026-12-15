//! `ALLOCATE` in bounded steps (`docs/realtime.md`): the pages of a large
//! memory object are taken and zeroed `CHUNK` at a time, and between chunks
//! the caller's core takes its interrupts, as in a `DESTROY` (`After::Work`).
//! No lock is held while a chunk is taken and zeroed (`docs/locking.md`,
//! stage 1).
//!
//! # A step
//!
//! 1. The first step: under the global lock, checks the call, charges the whole
//!    cost to the budget, takes a reference to it and notes the allocation.
//!    A later step: takes the frames so far out of the thread's
//!    `Scheduler::half_made`, under that lock alone.
//! 2. With no lock: takes and zeroes the next chunk of frames (the first step
//!    also the frame that lists them). The thread's core has the only way to
//!    the frames, so nothing can free them or map them meanwhile.
//! 3. Under the global lock: records. It looks at what has happened since
//!    step 1 (below), then puts the frames back for the next step, or, when
//!    all are there, makes the object and its capability.
//!
//! No object and no capability exist until the last frame is zeroed, so no
//! program can reach a page of it, zeroed or not.
//!
//! # What can happen half way
//!
//! The allocation goes, with its frames freed and its charge given back, when
//! the thread ends or is stopped, when the budget is being destroyed, when the
//! capability that named the budget leaves its slot (revoked, deleted or moved:
//! the call answers `GONE`), and when memory or the table runs out.
//!
//! What goes by another core's hand (`cancel_allocation`: the thread ended, or
//! a `DESTROY` step) frees the frames at once if they are in `half_made`. If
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

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Scheduler<H> {
    /// Pages charged to budgets for frames not taken yet, for the tests' and
    /// fuzzer's accounting. An allocation whose core is in its second part is
    /// taken to have its chunk (which is so when `Host::allocation_filled`
    /// runs). Call without the global lock.
    pub fn charged_ahead(&self) -> usize {
        let global = self.lock_global();
        let allocations = global.allocating.iter().enumerate();
        allocations
            .filter_map(|(t, a)| Some((t, a.as_ref()?)))
            .map(|(t, a)| {
                let taken = match &*self.half_made(t) {
                    Some(half) => half.list.len(),
                    None => a.pages.min(a.taken + CHUNK),
                };
                a.pages - taken
            })
            .sum()
    }
}

impl<H: Host> Scheduler<H> {
    fn half_made(&self, t: usize) -> Guard<'_, Option<Half<H>>> {
        self.half_made[t].lock_rank(rank::PAGES | t as u32)
    }

    /// `ALLOCATE` by thread `t`: a memory object of `pages` pages, paid for by
    /// the budget in `slot`, with a capability with the read, write and
    /// execute rights (a mapping has at most one of the last two).
    pub(super) fn allocate(&self, t: usize, slot: u64, pages: u64) -> Flow {
        let id = self.id(t);
        let begun = {
            let mut slow = self.lock_slow_for(Some(t), metrics::bucket(call::ALLOCATE));
            let mut locked = slow.view();
            let d = self.domain_of(t);
            let begun = locked.begin_allocation(t, d, slot, pages);
            if let Err(status) = begun {
                // As every call: what it took away may leave a fault without
                // a handler.
                locked.settle();
                if !self.thread(t).is(id) {
                    return Flow::Ended;
                }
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
        let half = self.half_made(t).take();
        match half {
            Some(half) => self.fill_and_record(id, Some(half.list), half.pages),
            // Another core's call took it: a `DESTROY` of the budget.
            None => {
                let mut slow = self.lock_slow_for(Some(t), metrics::LOCK_WORK);
                let mut locked = slow.view();
                let flow = locked.allocation_gone(t);
                locked.settle();
                if !self.thread(t).is(id) {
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
        let mut slow = self.lock_slow_for(Some(t), metrics::bucket(call::ALLOCATE));
        let mut locked = slow.view();
        let flow = locked.record_allocation(id, list, filled);
        locked.settle();
        if !self.thread(t).is(id) {
            return Flow::Ended;
        }
        flow
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// Checks the call, charges the whole cost and notes an allocation of no
    /// pages yet for thread `t`, whose core is to take the first. How many
    /// pages were asked for.
    fn begin_allocation(&mut self, t: usize, d: usize, slot: u64, pages: u64) -> Result<usize, u64> {
        let capability = self.capability(d, slot, rights::SPEND, is_budget::<H>)?;
        let pages = usize::try_from(pages)
            .ok()
            .filter(|p| (1..=PageList::<H>::MAX).contains(p))
            .ok_or(status::INVALID)?;
        if self.tables[d].is_full() {
            return Err(status::FULL);
        }
        // Only if the slot's last thread was ended while its core was in the
        // middle of one, which only the end of every domain does.
        if self.g.allocating[t].is_some() {
            return Err(status::NO_MEMORY);
        }
        let budget = capability.object;
        let cost = Object::<H>::memory_cost(pages);
        if !self.g.objects.charge(budget, cost, Object::<H>::MEMORY_KERNEL) {
            return Err(status::NO_MEMORY);
        }
        self.g.objects.acquire(budget);
        self.g.allocating[t] = Some(Allocation {
            slot,
            id: capability.id,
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
        &mut self,
        id: ThreadId,
        list: Option<PageList<H>>,
        filled: bool,
    ) -> Flow {
        let t = id.slot;
        let (same, dying, d) = {
            let thread = self.s.thread(t);
            (thread.is(id), thread.dying, thread.domain)
        };
        let Some(allocation) = self.g.allocating[t].as_ref() else {
            // Only `clear` takes one from under its core.
            drop(list);
            return Flow::Blocked;
        };
        let (slot, cap_id, budget, pages, cancelled) = (
            allocation.slot,
            allocation.id,
            allocation.budget,
            allocation.pages,
            allocation.cancelled,
        );
        if !same || dying {
            // Ended or stopped meanwhile: the call is never answered.
            self.drop_allocation(t, list);
            return Flow::Blocked;
        }
        // The capability the call was made with is where it was: a `REVOKE`
        // that returns is not followed by an object made through it.
        if cancelled
            || self.tables[d].get(slot).map(|c| c.id) != Ok(cap_id)
            || self.g.objects.doomed(budget)
        {
            self.drop_allocation(t, list);
            return self.answer_allocation(t, Err(status::GONE));
        }
        let list = match list {
            Some(list) if filled => list,
            list => {
                self.drop_allocation(t, list);
                return self.answer_allocation(t, Err(status::NO_MEMORY));
            }
        };
        if list.len() < pages {
            self.g.allocating[t].as_mut().expect("seen above").taken = list.len();
            *self.s.half_made(t) = Some(Half { list, pages });
            // The thread owes a step from now on.
            self.s.thread(t).work = Some(Work::Allocate);
            self.s.working.fetch_or(1 << t, Relaxed);
            return Flow::Working(false);
        }
        let reply = self.finish_allocation(t, d, list);
        self.answer_allocation(t, reply)
    }

    fn answer_allocation(&mut self, t: usize, reply: Reply) -> Flow {
        // Not owed a step if it was over in the first.
        if self.s.thread(t).work == Some(Work::Allocate) {
            self.clear_work(t);
        }
        self.s.complete(t, reply)
    }

    /// A step of an allocation that another call took away.
    fn allocation_gone(&mut self, t: usize) -> Flow {
        let (dying, work) = {
            let thread = self.s.thread(t);
            (thread.dying, thread.work)
        };
        if dying || work != Some(Work::Allocate) {
            return Flow::Blocked;
        }
        debug_assert!(self.g.allocating[t].is_none(), "its frames are lost");
        self.answer_allocation(t, Err(status::GONE))
    }

    /// Makes the object of thread `t`'s allocation from `list`, which has all
    /// its pages, and gives domain `d` a capability to it.
    fn finish_allocation(&mut self, t: usize, d: usize, list: PageList<H>) -> Reply {
        let Allocation { budget, pages, .. } =
            self.g.allocating[t].take().expect("found by the caller");
        // Given back and charged again at once, under one hold of the lock, by
        // `create_charged`; if it fails, the frames go with `list`.
        let cost = Object::<H>::memory_cost(pages);
        let kernel = Object::<H>::MEMORY_KERNEL;
        self.g.objects.refund(budget, cost, kernel);
        let made = self.create_charged(d, budget, cost, kernel, |budget| {
            Some(Object::Memory {
                pages: list,
                budget: Some(budget),
            })
        });
        // The object's chunk has its own reference to the budget.
        self.release(budget);
        let all = rights::READ | rights::WRITE | rights::EXECUTE;
        let capability = self.new_capability(made?, all);
        let slot = self.install(d, capability, None)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// Ends thread `t`'s allocation: frees `list`, which has its frames, gives
    /// the budget its pages back and lets go of it.
    fn drop_allocation(&mut self, t: usize, list: Option<PageList<H>>) {
        drop(list);
        if let Some(Allocation { budget, pages, .. }) = self.g.allocating[t].take() {
            self.g.objects.refund(
                budget,
                Object::<H>::memory_cost(pages),
                Object::<H>::MEMORY_KERNEL,
            );
            self.release(budget);
        }
    }

    /// Cancels thread `t`'s allocation, if it has one: at once if its frames
    /// are in `half_made`, or, if its core has them, by marking it, for that
    /// core to do. Whether it is done.
    pub(super) fn cancel_allocation(&mut self, t: usize) -> bool {
        if self.g.allocating[t].is_none() {
            return true;
        }
        let half = self.s.half_made(t).take();
        match half {
            Some(half) => {
                self.drop_allocation(t, Some(half.list));
                true
            }
            None => {
                self.g.allocating[t].as_mut().expect("seen above").cancelled = true;
                false
            }
        }
    }
}
