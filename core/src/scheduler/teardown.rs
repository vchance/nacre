//! Budget teardown (`docs/teardown.md`): `DESTROY`, which takes a budget, every
//! budget split from it and everything they paid for.
//!
//! # Steps
//!
//! The work is a sequence of steps, each under the global lock with every table,
//! which is let go between them. A step is one of, in this order of preference:
//! end one domain the subtree pays for; stop one thread it pays for; destroy one
//! device a domain of the subtree made; destroy one object, deepest budget
//! first, or unmap a hold's pages of one mapping of it; free a hold's pages
//! of memory a budget of the subtree has **being freed** (`object.rs`), which
//! comes before the budget itself can go. Between steps the budget remembers its
//! `dying` mark and the thread how far its pass over the domains and threads has
//! come (`Sweep`), and no more: any holder of `DESTROY` can carry on from where
//! another stopped, with a pass of its own, and two can work at once.
//! An `ALLOCATE` whose core is zeroing frames with no lock held cannot be taken
//! by a step: it is marked, and the `DESTROY` waits as for a running thread
//! (`allocate`).
//!
//! # What a step costs
//!
//! Fixed by the kernel's tables, whatever the budget paid for: ending a domain is
//! at most `MAX_THREADS` threads and `cap::SLOTS` capabilities marked, of which
//! a hold removes `DROP_STEP.0` and hands `DROP_STEP.1` of what was derived
//! from them to their parents (the rest, and those with mappings, are left
//! being deleted for later steps); a step at a mapping unmaps at most `UNMAP_PAGES` pages of it,
//! found by the object's ring of records, whatever its size and whether it
//! is memory or a device's; destroying an object makes `DEAD_BATCH` of the
//! capabilities to it dead, found by its own list of holders, looks at every
//! thread, and frees at most 513 frames (a memory object of
//! more than 512 pages is left being freed, and later steps free it
//! `UNMAP_PAGES` pages each). An endpoint's fault handlers and pagers are on
//! rings of its own, and a step closes `HANDLER_BATCH` of them. Finding
//! the next object follows budgets down at most `abi::budget::MAX_DEPTH` levels,
//! taking the first object in the first chunk, and skips only what a domain or
//! thread still being ended holds, of which there are at most `MAX_DOMAINS`
//! and `MAX_THREADS`.
//!
//! # No capability names a destroyed object
//!
//! An object is destroyed only after every capability to it in any table has
//! been made dead (`cap::Kind::Dead`, object `cap::DEAD`), every mapping,
//! binding and handler removed and every waiter woken. Nothing that refers to
//! its number is left, so the number may be used again at once: a stale
//! capability cannot name the newcomer, because it names nothing. The kernel
//! asserts that the object went with its last reference.
//!
//! # The caller
//!
//! The thread that asked does the steps, without returning to its program: after
//! each one `finish` answers `After::Work`, the core takes its interrupts and
//! may preempt the thread as it would a program, and calls `finish` with
//! `Event::Work` to go on. Its program's memory may so be unmapped under it.
//! If what is left is only what the caller itself needs, it finishes in one go:
//! the caller's domain or thread ends, and the few budgets above it go.

use super::*;
use crate::metrics::Reclaimed;
use crate::object::Table;
use allocate::Reclaim;
use mapping::{Drops, Freeing, MapWork, RegionWork};

/// How many capabilities to an object one hold makes dead, and how many
/// domains' I/O ports it changes by that. More than there are capabilities in
/// the calls that get in between two holds. One under loom, so that the models
/// interleave calls between them.
pub const DEAD_BATCH: usize = if cfg!(loom) { 1 } else { 64 };
const PORTS_BATCH: usize = if cfg!(loom) { 1 } else { 16 };

/// How many domains one hold of a `DESTROY` looks at, each with the budgets
/// above its own; and how many threads, and as many again for what they are
/// allocating. Less under loom, for the same reason, and in the tests' own rig
/// and the fuzzer (`Global::sweep_step`): with the tables they have, a pass
/// would otherwise be one batch.
pub const SWEEP_STEP: (usize, usize) = if cfg!(loom) { (1, 1) } else { (16, 64) };

/// How far a `DESTROY` has come with looking for the domains, threads and
/// allocations its budget pays for. One pass finds them all: nothing that a
/// dying budget would pay for is made (`Objects::doomed`, `refuse_dying`), so
/// none can appear behind it. It is one thread's: a `DESTROY` that another
/// left half done begins with a pass of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sweep {
    /// The next to look at: the domains, then the threads, then what each
    /// thread allocates.
    at: u16,
    /// One that another core has to let go first was passed: after this pass
    /// comes another.
    waiting: bool,
}

impl Sweep {
    const START: Sweep = Sweep { at: 0, waiting: false };
    const THREADS: usize = MAX_DOMAINS;
    const ALLOCATIONS: usize = Self::THREADS + MAX_THREADS;
    const END: usize = Self::ALLOCATIONS + MAX_THREADS;
    /// Nothing is left but what the worker itself needs.
    const DONE: Sweep = Sweep { at: Self::END as u16, waiting: false };
}

/// What a thread doing a `DESTROY` has left to do. It holds a reference to the
/// budget, so that the number stays the budget's while the thread has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    /// A `DESTROY`, and how far its look for what runs on the budget has come.
    Destroy(ObjectId, Sweep),
    /// A `REVOKE`, which holds nothing (`revoke`).
    Revoke(Revocation),
    /// A `DELETE` of a capability with much mapped through it, which holds
    /// nothing either (`mapping`).
    Delete(Deletion),
    /// An `ALLOCATE`, whose state is in `Scheduler::making` (`allocate`).
    Allocate,
    /// Freeing an ending domain, by a thread the kernel made for it
    /// (`Locked::undertake`), which ends when the domain is gone.
    End(End),
    /// The rest of a `DOMAIN_END`: the ended domain's capabilities that one
    /// hold could not remove.
    Strip(End),
    /// A `MAP` or `MAP_INTO` of more pages than one hold maps (`mapping`).
    Map(MapWork),
    /// A `REGION_MAP` or `REGION_CREATE` that one hold could not finish,
    /// which holds nothing: it is made again from its arguments (`mapping`).
    Region(RegionWork),
    /// Freeing memory the thread's call dropped the last reference to,
    /// before the call is answered (`mapping`).
    Free(Freeing),
    /// An `ALLOCATE` that its budget could not pay while memory of the
    /// budget's was being freed: it frees that first (`allocate`).
    Reclaim(Reclaim),
    /// The call is to be answered with this status at the thread's next
    /// step: a `MAP` whose mapping somebody else removed.
    Reply(u64),
    /// The budget is gone: the call is to be answered.
    Done,
}

/// What a thread made to free an ending domain works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct End {
    /// The domain's slot, and which use of it.
    pub(super) domain: usize,
    pub(super) generation: u64,
}

/// What a step of a `DESTROY` takes next (`Locked::victim`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Victim {
    /// An object to destroy.
    Object(ObjectId),
    /// A budget with memory being freed: a step of that.
    Freeing(ObjectId),
}

/// The budgets the thread doing a `DESTROY` runs on itself: its domain's and
/// its own. They go last.
#[derive(Clone, Copy)]
struct Needs {
    domain: Option<ObjectId>,
    thread: Option<ObjectId>,
}

/// How a step left things.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    More,
    /// Some thread the subtree pays for still runs on another core.
    Wait,
    Done,
    /// Only the worker's own domain is left of what is to go.
    OwnDomain,
    /// Only the worker's own thread is.
    OwnThread,
}

impl<H: Host> Scheduler<H> {
    /// Whether thread `id` is in the middle of a `DESTROY` or `REVOKE`, so that its core
    /// calls `finish` with `Event::Work` rather than running its program.
    pub fn is_working(&self, id: ThreadId) -> bool {
        self.working.load(Relaxed) & (1 << id.slot) != 0
    }

    /// Takes one step of thread `t`'s `DESTROY` or `REVOKE`.
    pub(super) fn work(&self, t: usize) -> Flow {
        // An `ALLOCATE`'s steps let go of the lock, so they are their own.
        let (work, dying) = {
            let thread = self.thread(t);
            (thread.work, thread.dying)
        };
        if work == Some(Work::Allocate) && !dying {
            return self.continue_allocation(t);
        }
        let id = self.id(t);
        if let (Some(Work::Reclaim(reclaim)), false) = (work, dying) {
            // What its budget has being freed, up to what was there when it
            // asked; then the call again, which does not come back here.
            {
                let mut slow = self.lock_slow_for(Some(t), metrics::LOCK_WORK);
                let mut locked = slow.view();
                let mut allowance = Allowance::new(locked.g.unmap_step);
                let done = locked.drain(reclaim.owed, &mut allowance);
                locked.settle();
                if !self.thread(t).is(id) {
                    return Flow::Ended;
                }
                if !done {
                    return Flow::Working(false);
                }
                locked.clear_work(t);
            }
            return self.allocate_again(t, reclaim);
        }
        if let (Some(Work::Region(work)), false) = (work, dying) {
            if work.number == call::REGION_MAP && self.shared_calls.load(Relaxed) {
                return self.continue_region_shared(t, work);
            }
        }
        // A later hold of a region call is counted with its first.
        let kind = match work {
            Some(Work::Region(work)) => metrics::bucket(work.number),
            _ => metrics::LOCK_WORK,
        };
        let mut slow = self.lock_slow_for(Some(t), kind);
        let mut locked = slow.view();
        let flow = locked.advance(t);
        locked.settle();
        if !self.thread(t).is(id) {
            return Flow::Ended;
        }
        flow
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// `DESTROY` by thread `t` of domain `d`: marks the budget in `slot` dying
    /// and does the first step.
    pub(super) fn destroy(&mut self, t: usize, d: usize, slot: u64) -> Result<Flow, u64> {
        let budget = self
            .capability(d, slot, rights::DESTROY, is_budget::<H>)?
            .object;
        match self.g.objects.get(budget) {
            Some(Object::Budget {
                parent: Some(_),
                dying,
                ..
            }) => dying.store(true, Release),
            // Not split from any other: the root budget, or another the kernel
            // made.
            _ => return Err(status::NOT_PERMITTED),
        }
        self.g.objects.hold(budget);
        self.s.thread(t).work = Some(Work::Destroy(budget, Sweep::START));
        self.s.working.fetch_or(1 << t, Relaxed);
        Ok(self.advance(t))
    }

    /// Thread `t`'s next step, and what it leaves the thread doing.
    fn advance(&mut self, t: usize) -> Flow {
        let s = self.s;
        // A step of another's may have ended this thread while it waited for
        // the lock: it takes none, or two that destroy each other's domains
        // could leave nothing to finish.
        if s.thread(t).dying {
            return Flow::Blocked;
        }
        let work = s.thread(t).work;
        let (root, mut sweep) = match work {
            Some(Work::Destroy(root, sweep)) => (root, sweep),
            Some(Work::Revoke(revocation)) => return self.continue_revoke(t, revocation),
            Some(Work::Delete(deletion)) => return self.continue_delete(t, deletion),
            Some(Work::Allocate) => unreachable!("an ALLOCATE's steps are not taken here"),
            // One whose thread was marked as ending just as its core came
            // here is stopped by the check above, at this step or the next.
            Some(Work::Reclaim(_)) => return Flow::Working(false),
            Some(Work::End(end)) => return self.continue_end(t, end),
            Some(Work::Strip(end)) => return self.continue_strip(t, end),
            Some(Work::Map(mapping)) => return self.continue_map(t, mapping),
            Some(Work::Region(work)) => return self.continue_region(t, work),
            Some(Work::Free(freeing)) => return self.continue_free(t, freeing),
            Some(Work::Reply(status)) => {
                self.clear_work(t);
                return self.s.complete(t, Err(status));
            }
            _ => return self.answered(t),
        };
        s.metrics.teardown_step();
        let step = self.teardown_step(Some(t), root, &mut sweep);
        // Not if the step was the last: then it is `Work::Done`.
        if let Some(Work::Destroy(_, kept)) = &mut s.thread(t).work {
            *kept = sweep;
        }
        match step {
            Step::More => Flow::Working(false),
            Step::Wait => Flow::Working(true),
            Step::Done => self.answered(t),
            Step::OwnDomain => {
                let d = s.domain_of(t);
                self.end(d, domain::how::ENDED, format_args!("destroyed its own budget"));
                // The caller is gone. If its domain went with it, what is
                // left, a domain object and the budgets above it, goes now.
                // If the domain is still being freed (in steps, or a core
                // holds a thread of it), the budget waits for that: whoever
                // takes the domain's last step finishes this (`Freed::Done`).
                if self.g.domains[d].is_some() {
                    let held = self.g.objects.hold(root);
                    let before = self.domain(d).finish.replace(held);
                    debug_assert!(before.is_none(), "a domain that had ended made a call");
                } else {
                    self.finish_teardown(root);
                }
                Flow::Ended
            }
            Step::OwnThread => {
                self.release_payer(t);
                while self.teardown_step(Some(t), root, &mut { Sweep::DONE }) == Step::More {
                    s.metrics.teardown_step();
                }
                // As `THREAD_EXIT`, which ends the domain if it was its last.
                self.clear_work(t);
                let d = s.domain_of(t);
                self.thread_exit(t, d)
            }
        }
    }

    /// Thread `t` lets go of the budget that pays for it before it ends,
    /// because that budget goes first: its slot of the thread table is given
    /// back with it.
    fn release_payer(&mut self, t: usize) {
        let (paid, slot_paid) = {
            let mut thread = self.s.thread(t);
            (thread.budget.take(), core::mem::take(&mut thread.slot_paid))
        };
        if let Some(paid) = paid {
            if slot_paid {
                self.g.objects.refund_slot(paid, Table::Threads);
            }
            self.release(paid);
        }
    }

    pub(super) fn clear_work(&mut self, t: usize) {
        let work = self.s.thread(t).work.take();
        self.g.tree.stop_closing(t);
        self.s.working.fetch_and(!(1 << t), Relaxed);
        match work {
            Some(Work::Destroy(budget, _)) => self.release(budget),
            _ => {}
        }
    }

    /// The rest of a `DESTROY` of `root` whose caller has ended: what is left
    /// when only the caller's domain kept it from finishing, a domain object
    /// and the budgets above it, at most about 17 objects. All in this hold, so
    /// without another pass over the domains and threads.
    pub(super) fn finish_teardown(&mut self, root: ObjectId) {
        while self.teardown_step(None, root, &mut { Sweep::DONE }) == Step::More {
            self.s.metrics.teardown_step();
        }
    }

    /// A step of thread `t`, which the kernel made to free an ending domain
    /// (`undertake`): one step of freeing it, and, when it is gone, the end of
    /// the thread.
    fn continue_end(&mut self, t: usize, end: End) -> Flow {
        let d = end.domain;
        let there = self.g.domains[d].is_some() && self.g.domain_generation[d] == end.generation;
        let mut finish = None;
        if there {
            match self.free_domain_step(d, &mut Drops::new(self.g.drop_step)) {
                Freed::More => return Flow::Working(false),
                Freed::Wait => return Flow::Working(true),
                Freed::Done(owed) => finish = owed,
            }
        }
        // Its budget's `DESTROY`, if the domain's end held one up.
        if let Some(root) = finish {
            self.release(root);
            // This thread is paid for by what goes: it lets go first, as a
            // thread that destroys the budget that paid for it does.
            self.release_payer(t);
            self.finish_teardown(root);
        }
        self.clear_work(t);
        self.retire_thread(t);
        Flow::Ended
    }

    /// The next step of thread `t`'s `DOMAIN_END`: more of the capabilities
    /// that need no step before they go, as at the start. What something is
    /// mapped or attached through is left to the steps that free the domain,
    /// whose unmapping and freeing are on the domain's time, not the caller's.
    /// Those steps, or a `DESTROY`, may take the rest meanwhile.
    fn continue_strip(&mut self, t: usize, end: End) -> Flow {
        let d = end.domain;
        if self.g.domain_generation[d] == end.generation && self.unstripped(d) {
            self.drop_capabilities(d, &mut Drops::new(self.g.drop_step));
            if self.unstripped(d) {
                return Flow::Working(false);
            }
        }
        self.answered(t)
    }

    /// The budget thread `t` was destroying is gone: answers its call.
    fn answered(&mut self, t: usize) -> Flow {
        self.clear_work(t);
        self.s.answer(t, short([status::OK, 0, 0, 0]));
        Flow::Ran
    }

    /// Whether the budget of domain `d` is `root` or was split from it.
    fn paid_within(&self, d: usize, root: ObjectId) -> bool {
        let domain = self.g.domains[d].as_ref();
        domain.is_some_and(|domain| self.g.objects.within(domain.budget, root))
    }

    /// Goes on with the pass over what runs on `root` and the budgets below
    /// it: ends the next it finds, or takes a step of that, and leaves the
    /// pass there, so that the next hold sees what became of it. None once the
    /// pass is through.
    fn sweep(&mut self, worker: Option<usize>, root: ObjectId, sweep: &mut Sweep) -> Option<Step> {
        let s = self.s;
        let own = worker.map(|w| s.domain_of(w));
        // Domains first, so that nothing of them runs while the rest goes.
        // One that is ending is freed a step at a time, once no core holds a
        // thread that ran its program.
        let (domains_batch, threads_batch) = self.g.sweep_step;
        let mut looks = domains_batch;
        while usize::from(sweep.at) < Sweep::THREADS {
            if looks == 0 {
                return Some(Step::More);
            }
            looks -= 1;
            crate::tally::domains(1);
            let d = usize::from(sweep.at);
            if own == Some(d) || !self.paid_within(d, root) {
                sweep.at += 1;
                continue;
            }
            let running = self.g.domains[d].as_ref().is_some_and(|domain| !domain.ending);
            if running {
                self.end(d, domain::how::ENDED, format_args!("destroyed with its budget"));
                return Some(Step::More);
            }
            match self.free_domain_step(d, &mut Drops::new(self.g.drop_step)) {
                Freed::More | Freed::Done(None) => return Some(Step::More),
                Freed::Wait => {
                    sweep.waiting = true;
                    sweep.at += 1;
                }
                // The domain's end held up a `DESTROY` whose caller is gone. Of
                // this budget or of one below it: this one covers it. Of one
                // above: only this domain was left of what ran on that, so
                // the rest of it goes now, this budget too, which answers
                // this `DESTROY`.
                Freed::Done(Some(other)) => {
                    let covered = self.g.objects.within(other, root);
                    self.release(other);
                    if !covered {
                        self.finish_teardown(other);
                    }
                    return Some(Step::More);
                }
            }
        }
        // Then threads paid for, in domains that stay; and the other threads of
        // the worker's domain, if it is to go.
        let own_doomed = own.is_some_and(|d| self.paid_within(d, root));
        let mut looks = threads_batch;
        while usize::from(sweep.at) < Sweep::ALLOCATIONS {
            if looks == 0 {
                return Some(Step::More);
            }
            looks -= 1;
            crate::tally::threads(1);
            let t = usize::from(sweep.at) - Sweep::THREADS;
            if Some(t) == worker {
                sweep.at += 1;
                continue;
            }
            let (alive, dying, d, paid, frees) = {
                let thread = s.thread(t);
                let frees = matches!(thread.work, Some(Work::End(_)));
                (thread.alive, thread.dying, thread.domain, thread.budget, frees)
            };
            let goes = paid.is_some_and(|paid| self.g.objects.within(paid, root))
                || (own_doomed && own == Some(d));
            // A thread made to free a domain goes with that domain, which is
            // paid for as the thread is, by the steps above.
            let leaves = alive && goes && !frees;
            if leaves && !dying {
                self.stop_thread(t);
                return Some(Step::More);
            }
            sweep.waiting |= leaves;
            sweep.at += 1;
        }
        // Then what is being made of memory it paid for, by threads that stay:
        // their next step finds nothing, and they are answered `GONE`. One
        // whose core is zeroing more frames cannot go until that core has
        // taken the lock again, which it does after at most one chunk.
        let mut looks = threads_batch;
        while usize::from(sweep.at) < Sweep::END {
            if looks == 0 {
                return Some(Step::More);
            }
            looks -= 1;
            crate::tally::threads(1);
            let t = usize::from(sweep.at) - Sweep::ALLOCATIONS;
            let paid = s
                .making(t)
                .allocation
                .as_ref()
                .is_some_and(|a| self.g.objects.within(a.budget, root));
            if paid {
                if self.cancel_allocation(t) {
                    return Some(Step::More);
                }
                sweep.waiting = true;
            }
            sweep.at += 1;
        }
        None
    }

    /// One step of destroying `root`, by thread `worker` if it is still there,
    /// whose pass over what runs on it has come to `sweep`.
    fn teardown_step(&mut self, worker: Option<usize>, root: ObjectId, sweep: &mut Sweep) -> Step {
        let s = self.s;
        if !matches!(self.g.objects.get(root), Some(Object::Budget { .. })) {
            return Step::Done;
        }
        if let Some(step) = self.sweep(worker, root, sweep) {
            return step;
        }
        // Then the devices its domains made, which sit in the kernel's chunks.
        for slot in 0..DEVICE_SLOTS {
            if let Some((object, owner)) = self.g.device_objects[slot] {
                if self.g.objects.within(owner, root) {
                    self.destroy_object(object);
                    return Step::More;
                }
            }
        }
        // What another core has to let go may still use the rest: look again.
        if sweep.waiting {
            *sweep = Sweep::START;
            return Step::Wait;
        }
        #[cfg(any(test, feature = "fake"))]
        self.check_sweep(worker, root);
        // Then the objects, the deepest budget's first; and what memory a
        // budget has being freed, a step of it (`Objects::free_step`): its
        // objects went before, but their pages go in steps.
        let needs = Needs {
            domain: worker.and_then(|w| self.g.domains[s.domain_of(w)].as_ref()).map(|d| d.budget),
            thread: worker.and_then(|w| s.thread(w).budget),
        };
        match self.victim(root, needs) {
            Some(Victim::Object(object)) => {
                self.destroy_object(object);
                return Step::More;
            }
            Some(Victim::Freeing(budget)) => {
                self.g.objects.free_step(Some(budget), self.g.unmap_step.1);
                return Step::More;
            }
            None => {}
        }
        if needs.domain.is_some_and(|paid| self.g.objects.within(paid, root)) {
            return Step::OwnDomain;
        }
        if needs.thread.is_some_and(|paid| self.g.objects.within(paid, root)) {
            return Step::OwnThread;
        }
        assert!(self.g.objects.children(root).next().is_none(), "teardown left something behind");
        self.destroy_object(root);
        // More capabilities name it than one hold makes dead.
        if self.g.objects.get(root).is_some() { Step::More } else { Step::Done }
    }

    /// The first object `budget` or a budget below it paid for that can go now:
    /// not a domain object whose domain is still there, and a budget only when
    /// it is empty, the worker does not run on it and none of its memory is
    /// still being freed; or such memory, of a budget that has nothing else
    /// left. Nothing but the worker runs on any of them (`sweep`).
    /// Recursion is as deep as budgets are.
    fn victim(&self, budget: ObjectId, needs: Needs) -> Option<Victim> {
        let objects = &self.g.objects;
        let found = objects.children(budget).find_map(|id| match objects.get(id)? {
            Object::Budget { .. } => self.victim(id, needs).or_else(|| {
                let needed = needs.domain == Some(id) || needs.thread == Some(id);
                (objects.children(id).next().is_none() && !needed).then_some(Victim::Object(id))
            }),
            &Object::Domain { slot, .. } => {
                let held = self.g.domains[slot]
                    .as_ref()
                    .is_some_and(|domain| domain.object == Some(id));
                (!held).then_some(Victim::Object(id))
            }
            _ => Some(Victim::Object(id)),
        });
        found.or_else(|| {
            objects
                .freeing(None, Some(budget))
                .map(|_| Victim::Freeing(budget))
        })
    }

    /// The look at every domain, thread and device that each step took before
    /// `Sweep`, as the reference: a pass that is through has left nothing but
    /// what the worker needs. For tests and the fuzzer.
    #[cfg(any(test, feature = "fake"))]
    fn check_sweep(&self, worker: Option<usize>, root: ObjectId) {
        #[cfg(all(test, not(loom)))]
        let _aside = crate::tally::Aside::new();
        let own = worker.map(|w| self.s.domain_of(w));
        let objects = &self.g.objects;
        for d in (0..MAX_DOMAINS).filter(|&d| own != Some(d)) {
            assert!(!self.paid_within(d, root), "the pass missed domain {d}");
        }
        for (_, owner) in self.g.device_objects.iter().flatten() {
            assert!(!objects.within(*owner, root), "a device was left");
        }
        for t in (0..MAX_THREADS).filter(|&t| worker != Some(t)) {
            let paid = self.s.thread(t).budget;
            assert!(!paid.is_some_and(|paid| objects.within(paid, root)), "the pass missed thread {t}");
            let making = self.s.making(t);
            let pays = making.allocation.as_ref().map(|a| a.budget);
            assert!(!pays.is_some_and(|paid| objects.within(paid, root)), "the pass missed what thread {t} makes");
        }
    }

    /// Ends thread `t` as `THREAD_STOP` does, without waiting: at once if no
    /// core holds it, else its core is told.
    fn stop_thread(&mut self, t: usize) {
        let s = self.s;
        let held = {
            let mut thread = s.thread(t);
            thread.dying = true;
            thread.running
        };
        self.g.tree.stop_closing(t);
        s.cancel(t, None, Filter::Any, &How::Quiet);
        if held {
            H::kick(s.thread(t).last_core);
        } else {
            self.retire_thread(t);
        }
    }

    /// Destroys object `id`, whatever refers to it, or does a hold's worth of
    /// it: removes one of the mappings of memory, closes some of an endpoint's
    /// handlers, makes `DEAD_BATCH` of the capabilities to it dead. The object
    /// is then still there, and the next step comes back to it.
    fn destroy_object(&mut self, id: ObjectId) {
        let s = self.s;
        if let Some(account) = self.g.objects.get(id).and_then(Object::account) {
            // It is empty when it comes here, and dying, so it stays so.
            assert_eq!(
                account.left, account.total,
                "a destroyed budget did not get its pages back"
            );
            // Its capabilities first: what follows answers every `DESTROY` of
            // it, which must be true when it does.
            let dead = self.make_dead(id);
            if self.g.objects.get(id).is_none() {
                s.metrics.budget_destroyed();
            }
            if !dead || self.g.objects.get(id).is_none() {
                return;
            }
        }
        let kind = match self.g.objects.get(id).expect("an object to destroy") {
            Object::Memory { .. } | Object::DeviceMemory { .. } => {
                let kind = match self.g.objects.get(id) {
                    Some(Object::Memory { .. }) => Reclaimed::Memory,
                    _ => Reclaimed::Device,
                };
                let mapped = match self.g.objects.get(id) {
                    Some(Object::Memory { regions: Some(record), .. }) => Some(*record),
                    object => object.and_then(Object::mapped),
                };
                if let Some(record) = mapped {
                    let mut allowance = Allowance::new(self.g.unmap_step);
                    self.unmap_within(record, &mut allowance);
                    if self.g.objects.get(id).is_none() {
                        s.metrics.object_reclaimed(kind);
                    }
                    return;
                }
                // And a window a device reaches it through.
                if self.dma_destroy_window(id) {
                    if self.g.objects.get(id).is_none() {
                        s.metrics.object_reclaimed(kind);
                    }
                    return;
                }
                Some(kind)
            }
            &Object::Endpoint(slot) => {
                if !self.close_endpoint(id, slot) {
                    return;
                }
                Some(Reclaimed::Endpoint)
            }
            &Object::Notification(slot) => {
                for t in every_thread() {
                    let waits = s
                        .threads
                        .wait(t)
                        .is_some_and(|w| w.on == Queued::Waiters && w.slot == slot);
                    if waits {
                        s.cancel(t, None, Filter::Any, &How::Wake(short([status::GONE, 0, 0, 0])));
                    }
                }
                for line in 0..DEVICE_SLOTS {
                    let bound = {
                        let mut state = s.line(line);
                        if !state.bound.is_some_and(|b| b.object == id) {
                            continue;
                        }
                        H::mask_line(state.number);
                        state.masked = true;
                        state.bound.take()
                    };
                    if bound.is_some() {
                        self.release(id);
                    }
                }
                self.forget_overruns(id);
                Some(Reclaimed::Notification)
            }
            &Object::Reply(slot) => {
                self.drop_reply(slot);
                Some(Reclaimed::Reply)
            }
            &Object::Interrupt { slot, .. } => {
                let bound = {
                    let mut state = s.line(usize::from(slot));
                    H::mask_line(state.number);
                    H::pci_message_drop(state.number);
                    state.masked = true;
                    state.bound.take()
                };
                if let Some(bound) = bound {
                    self.release(bound.object);
                }
                Some(Reclaimed::Device)
            }
            Object::Ports { .. } | Object::Function { .. } => Some(Reclaimed::Device),
            // Emptied in steps before it goes.
            &Object::Dma { slot } => {
                if self.dma_destroy(slot) {
                    return;
                }
                None
            }
            context @ Object::Context { .. } => {
                if let Some(thread) = context.bound_thread() {
                    self.unbind(thread, id);
                }
                // What its core admitted goes with its last reference
                // (`release`), which is the caller's next step.
                None
            }
            Object::Thread { .. } => Some(Reclaimed::Thread),
            Object::Domain { .. } => Some(Reclaimed::Domain),
            Object::Budget { .. } => {
                // Every `DESTROY` of it, and of nothing else, is done.
                for t in every_thread() {
                    let work = s.thread(t).work;
                    match work {
                        Some(Work::Destroy(budget, _)) if budget == id => {
                            s.thread(t).work = Some(Work::Done);
                            self.release(id);
                        }
                        _ => {}
                    }
                }
                s.metrics.budget_destroyed();
                None
            }
            Object::Region { mapped, .. } => {
                if let Some(record) = *mapped {
                    self.unmap_within(record, &mut Allowance::new(self.g.unmap_step));
                    return;
                }
                None
            }
            Object::Range { .. } => None,
            Object::DeviceControl | Object::Service(_) => unreachable!("the kernel's own"),
        };
        // A holder may have copied its capability, or used it, since the last
        // step: what is above was done again in this hold, and what it finds
        // is bounded as it was the first time.
        if !self.make_dead(id) {
            return;
        }
        assert!(
            self.g.objects.get(id).is_none(),
            "a destroyed object is still referred to"
        );
        if let Some(kind) = kind {
            s.metrics.object_reclaimed(kind);
        }
    }

    /// Makes the capabilities to `id` dead, and lets go of what each held, at
    /// most `DEAD_BATCH` of them in this hold: along the object's own list, so
    /// nothing else is read. True if none is left.
    ///
    /// Why it gets to the end: a copy needs a free slot. A dead capability
    /// keeps its slot until its holder deletes it, one a call, and between two
    /// steps each other core gets one call in: so once the free slots are used
    /// up, the holders gain at most one a core for the `DEAD_BATCH` they lose.
    fn make_dead(&mut self, id: ObjectId) -> bool {
        // The domains whose ports change: each costs a look at its table and a
        // wait for the other cores, so a hold has few.
        let mut ports = [None; PORTS_BATCH];
        let mut count = 0;
        let mut left = true;
        for _ in 0..DEAD_BATCH {
            let list = self.g.objects.holders(id);
            let Some(place) = list.and_then(|list| self.g.tree.first_holder(list)) else {
                left = false;
                break;
            };
            let (d, slot) = (place / cap::SLOTS, place % cap::SLOTS);
            // One that is being deleted too: it holds a reference.
            let capability = self.tables[d].peek(slot).expect("a holder is in its table");
            debug_assert_eq!(capability.object, id);
            if capability.kind == Kind::Ports && !ports[..count].contains(&Some(d)) {
                if count == PORTS_BATCH {
                    break;
                }
                ports[count] = Some(d);
                count += 1;
            }
            let dead = Capability {
                object: cap::DEAD,
                kind: Kind::Dead,
                slot: 0,
                ..capability
            };
            if !self.tables[d].is_deleting(slot) {
                self.g.uncount_capability(d, &capability);
            }
            self.g.leave_holders(place, id);
            self.tables[d].replace(slot, dead);
            self.release(id);
        }
        for d in ports.into_iter().flatten() {
            self.note_ports(d, Kind::Ports);
        }
        // The last of a full batch may have been the last there was.
        let list = self.g.objects.holders(id);
        let none = !left || list.is_none_or(|list| self.g.tree.first_holder(list).is_none());
        #[cfg(any(test, feature = "fake"))]
        self.check_dead(id, none);
        none
    }

    /// Panics unless a sweep of every table, which this once was, agrees on
    /// whether a capability still names `id`. For tests.
    #[cfg(any(test, feature = "fake"))]
    fn check_dead(&self, id: ObjectId, none: bool) {
        #[cfg(all(test, not(loom)))]
        let _aside = tally::Aside::new();
        let named = self.tables.iter().any(|table| table.iter_all().any(|(_, c)| c.object == id));
        assert_eq!(named, !none, "the list of holders of {id:?} and the tables");
    }

    /// Closes endpoint `id` in slot `slot`: whoever waits at it is told it is
    /// gone, faults queued there find another handler, and the handlers and
    /// pagers that named it are no more, at most `HANDLER_BATCH` of those a
    /// hold. False if some are left: the object stays, closed, and the next
    /// step comes back to it.
    fn close_endpoint(&mut self, id: ObjectId, slot: Slot) -> bool {
        let s = self.s;
        self.g.closed[usize::from(slot)].store(true, Relaxed);
        s.endpoint(slot).close();
        for t in every_thread() {
            let Some(wait) = s.threads.wait(t) else {
                continue;
            };
            if wait.slot != slot || !matches!(wait.on, Queued::Senders | Queued::Receivers) {
                continue;
            }
            if wait.on == Queued::Senders && s.thread(t).fault.is_some() {
                s.cancel(t, None, Filter::Any, &How::Quiet);
                self.g.pending[t] = Some(Pending::Redeliver);
            } else {
                s.cancel(t, None, Filter::Any, &How::Wake(short([status::GONE, 0, 0, 0])));
            }
        }
        for _ in 0..HANDLER_BATCH {
            let ring = |which| self.g.ring_head(slot, which);
            let Some(place) = ring(PAGERS).or_else(|| ring(HANDLERS)) else {
                break;
            };
            if place >= PAGER_BASE {
                self.close_pager(place);
                continue;
            }
            let handler = if place < TABLE_PLACES + MAX_DOMAINS {
                self.domain(place - TABLE_PLACES).handler.take()
            } else {
                s.thread(place - TABLE_PLACES - MAX_DOMAINS).handler.take()
            };
            let handler = handler.expect("a ring names a handler");
            debug_assert_eq!(handler.object, id);
            self.drop_handler(place, handler);
        }
        [PAGERS, HANDLERS].iter().all(|&which| self.g.ring_head(slot, which).is_none())
    }
}
