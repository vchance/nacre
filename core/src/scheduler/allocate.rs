//! `ALLOCATE` in bounded steps (`docs/realtime.md`): the pages of a large
//! memory object are taken and zeroed `CHUNK` at a time, and between chunks
//! the global lock is let go and the caller's core takes its interrupts, as in
//! a `DESTROY` (`After::Work`).
//!
//! # What is held between steps
//!
//! One `Allocation` for the thread: the frames so far, the whole cost, already
//! charged to the budget, and a reference to the budget. No object and no
//! capability exist until the last frame is zeroed, so no program can reach a
//! page of it, zeroed or not. The frames are zeroed as they are taken.
//!
//! The allocation goes, with its frames freed and its charge given back, when
//! the thread ends (`retire_thread`), when the budget is being destroyed (a
//! step of the `DESTROY`, or the thread's own next step), when the capability
//! that named the budget leaves its slot (revoked, deleted or moved: the call
//! answers `GONE`), and when memory or the table runs out at the end.

use super::*;

/// How many pages one hold of the lock takes and zeroes: 64 KiB. One under
/// loom, so that the models interleave calls between pages.
pub(super) const CHUNK: usize = if cfg!(loom) { 1 } else { 16 };

/// A memory object being made.
pub(super) struct Allocation<H: Host> {
    /// The slot the call named for the budget, and the id of the capability
    /// that was in it.
    slot: u64,
    id: u64,
    pub(super) budget: ObjectId,
    /// How many pages are asked for; `list` has those taken so far.
    pages: usize,
    list: PageList<H>,
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Global<H> {
    /// Pages charged to budgets for frames not taken yet, for the tests' and
    /// fuzzer's accounting.
    pub fn charged_ahead(&self) -> usize {
        let allocations = self.allocating.iter().flatten();
        allocations.map(|a| a.pages - a.list.len()).sum()
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// `ALLOCATE` by thread `t` of domain `d`: a memory object of `pages`
    /// pages, paid for by the budget in `slot`, with a capability with the
    /// read, write and execute rights (a mapping has at most one of the last
    /// two). `Err` is what is left of the thread if it took more than one
    /// chunk.
    pub(super) fn allocate(
        &mut self,
        t: usize,
        d: usize,
        slot: u64,
        pages: u64,
    ) -> Result<Reply, Flow> {
        match self.begin_allocation(t, d, slot, pages) {
            Err(status) => Ok(Err(status)),
            Ok(()) => match self.allocation_step(t, d) {
                Some(reply) => Ok(reply),
                None => {
                    self.s.thread(t).work = Some(Work::Allocate);
                    self.s.working.fetch_or(1 << t, Relaxed);
                    Err(Flow::Working(false))
                }
            },
        }
    }

    /// Checks the call, charges the whole cost and keeps an allocation of no
    /// pages yet for thread `t`.
    fn begin_allocation(&mut self, t: usize, d: usize, slot: u64, pages: u64) -> Result<(), u64> {
        let capability = self.capability(d, slot, rights::SPEND, is_budget::<H>)?;
        let pages = usize::try_from(pages)
            .ok()
            .filter(|p| (1..=PageList::<H>::MAX).contains(p))
            .ok_or(status::INVALID)?;
        if self.tables[d].is_full() {
            return Err(status::FULL);
        }
        let budget = capability.object;
        if !self.g.objects.charge(budget, Object::<H>::memory_cost(pages)) {
            return Err(status::NO_MEMORY);
        }
        let Some(list) = PageList::<H>::empty() else {
            self.g
                .objects
                .refund(budget, Object::<H>::memory_cost(pages));
            return Err(status::NO_MEMORY);
        };
        self.g.objects.acquire(budget);
        self.g.allocating[t] = Some(Allocation {
            slot,
            id: capability.id,
            budget,
            pages,
            list,
        });
        Ok(())
    }

    /// The next chunk of thread `t`'s `ALLOCATE`.
    pub(super) fn continue_allocation(&mut self, t: usize) -> Flow {
        let d = self.s.domain_of(t);
        match self.allocation_step(t, d) {
            Some(reply) => {
                self.clear_work(t);
                self.s.complete(t, reply)
            }
            None => Flow::Working(false),
        }
    }

    /// Takes a chunk of thread `t`'s allocation, or, when it is the last, makes
    /// the object. The call's reply when the allocation is over, and `None`
    /// until then.
    fn allocation_step(&mut self, t: usize, d: usize) -> Option<Reply> {
        let Some(allocation) = self.g.allocating[t].as_mut() else {
            // A `DESTROY` of the budget took it.
            return Some(Err(status::GONE));
        };
        let (slot, id, budget) = (allocation.slot, allocation.id, allocation.budget);
        // The capability the call was made with is where it was: a `REVOKE`
        // that returns is not followed by an object made through it.
        if self.tables[d].get(slot).map(|c| c.id) != Ok(id) || self.g.objects.doomed(budget) {
            self.cancel_allocation(t);
            return Some(Err(status::GONE));
        }
        let allocation = self.g.allocating[t].as_mut().expect("still here");
        let more = CHUNK.min(allocation.pages - allocation.list.len());
        if !allocation.list.extend(more) {
            self.cancel_allocation(t);
            return Some(Err(status::NO_MEMORY));
        }
        if allocation.list.len() < allocation.pages {
            return None;
        }
        Some(self.finish_allocation(t, d))
    }

    /// Makes the object of thread `t`'s allocation, which has all its pages,
    /// and gives domain `d` a capability to it.
    fn finish_allocation(&mut self, t: usize, d: usize) -> Reply {
        let Allocation {
            budget,
            pages,
            list,
            ..
        } = self.g.allocating[t].take().expect("found by the caller");
        // Given back and charged again at once, under one hold of the lock, by
        // `create_charged`; if it fails, the frames go with `list`.
        let cost = Object::<H>::memory_cost(pages);
        self.g.objects.refund(budget, cost);
        let made = self.create_charged(d, budget, cost, |budget| {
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

    /// Drops thread `t`'s allocation, if it has one: the frames are free, the
    /// budget has its pages back.
    pub(super) fn cancel_allocation(&mut self, t: usize) {
        if let Some(Allocation {
            budget,
            pages,
            list,
            ..
        }) = self.g.allocating[t].take()
        {
            drop(list);
            self.g
                .objects
                .refund(budget, Object::<H>::memory_cost(pages));
            self.release(budget);
        }
    }
}
