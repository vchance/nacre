//! Budget teardown (`docs/teardown.md`): `DESTROY`, which takes a budget, every
//! budget split from it and everything they paid for.
//!
//! # Steps
//!
//! The work is a sequence of steps, each under the global lock with every table,
//! which is let go between them. A step is one of, in this order of preference:
//! end one domain the subtree pays for; stop one thread it pays for; destroy one
//! device a domain of the subtree made; destroy one object, deepest budget
//! first, or remove one mapping of it. Nothing is remembered between steps but
//! the budget's `dying` mark: each step looks at what is left, so any holder of
//! `DESTROY` can carry on from where another stopped, and two can work at once.
//! An `ALLOCATE` whose core is zeroing frames with no lock held cannot be taken
//! by a step: it is marked, and the `DESTROY` waits as for a running thread
//! (`allocate`).
//!
//! # What a step costs
//!
//! Fixed by the kernel's tables, whatever the budget paid for: ending a domain is
//! at most `MAX_THREADS` threads, `cap::SLOTS` capabilities (each deletion
//! hands its children in the derivation tree to its parent, at most `PLACES` of
//! them) and `MAX_MAPPINGS` mappings; a mapping is at most `PageList::MAX` pages (16 384 for device
//! memory); destroying an object looks at every table's every slot, every
//! thread and every mapping, and frees at most `PageList::MAX` pages. Finding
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

/// What a thread doing a `DESTROY` has left to do. It holds a reference to the
/// budget, so that the number stays the budget's while the thread has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    Destroy(ObjectId),
    /// A `REVOKE`, which holds nothing (`revoke`).
    Revoke(Revocation),
    /// An `ALLOCATE`, whose state is in `Scheduler::making` (`allocate`).
    Allocate,
    /// The budget is gone: the call is to be answered.
    Done,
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
        let mut slow = self.lock_slow_for(Some(t), metrics::LOCK_WORK);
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
        self.g.objects.acquire(budget);
        self.s.thread(t).work = Some(Work::Destroy(budget));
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
        let root = match work {
            Some(Work::Destroy(root)) => root,
            Some(Work::Revoke(revocation)) => return self.continue_revoke(t, revocation),
            Some(Work::Allocate) => unreachable!("an ALLOCATE's steps are not taken here"),
            _ => return self.answered(t),
        };
        s.metrics.teardown_step();
        let step = self.teardown_step(Some(t), root);
        match step {
            Step::More => Flow::Working(false),
            Step::Wait => Flow::Working(true),
            Step::Done => self.answered(t),
            Step::OwnDomain => {
                let d = s.domain_of(t);
                self.end(d, domain::how::ENDED, format_args!("destroyed its own budget"));
                // The caller is gone, so what is left, a domain object and the
                // budgets above it, goes now.
                while self.teardown_step(None, root) == Step::More {
                    s.metrics.teardown_step();
                }
                Flow::Ended
            }
            Step::OwnThread => {
                let paid = s.thread(t).budget.take();
                if let Some(paid) = paid {
                    self.release(paid);
                }
                while self.teardown_step(Some(t), root) == Step::More {
                    s.metrics.teardown_step();
                }
                // As `THREAD_EXIT`, which ends the domain if it was its last.
                self.clear_work(t);
                let d = s.domain_of(t);
                self.thread_exit(t, d)
            }
        }
    }

    pub(super) fn clear_work(&mut self, t: usize) {
        let work = self.s.thread(t).work.take();
        self.s.working.fetch_and(!(1 << t), Relaxed);
        if let Some(Work::Destroy(budget)) = work {
            self.release(budget);
        }
    }

    /// The budget thread `t` was destroying is gone: answers its call.
    fn answered(&mut self, t: usize) -> Flow {
        self.clear_work(t);
        self.s.answer(t, short([status::OK, 0, 0, 0]));
        Flow::Ran
    }

    /// One step of destroying `root`, by thread `worker` if it is still there.
    fn teardown_step(&mut self, worker: Option<usize>, root: ObjectId) -> Step {
        let s = self.s;
        if !matches!(self.g.objects.get(root), Some(Object::Budget { .. })) {
            return Step::Done;
        }
        let own = worker.map(|w| s.domain_of(w));
        let doomed_domain = |g: &Global<H>, d: usize| {
            g.domains[d]
                .as_ref()
                .is_some_and(|domain| g.objects.within(domain.budget, root))
        };
        // Domains first, so that nothing of them runs while the rest goes.
        for d in 0..MAX_DOMAINS {
            let running = self.g.domains[d].as_ref().is_some_and(|domain| !domain.ending);
            if own != Some(d) && running && doomed_domain(self.g, d) {
                self.end(d, domain::how::ENDED, format_args!("destroyed with its budget"));
                return Step::More;
            }
        }
        // Then threads paid for, in domains that stay; and the other threads of
        // the worker's domain, if it is to go.
        let own_doomed = own.is_some_and(|d| doomed_domain(self.g, d));
        let mut waiting = false;
        for t in 0..MAX_THREADS {
            if Some(t) == worker {
                continue;
            }
            let (alive, dying, d, paid) = {
                let thread = s.thread(t);
                (thread.alive, thread.dying, thread.domain, thread.budget)
            };
            let goes = paid.is_some_and(|paid| self.g.objects.within(paid, root))
                || (own_doomed && own == Some(d));
            if !alive || !goes {
                continue;
            }
            if dying {
                waiting = true;
                continue;
            }
            self.stop_thread(t);
            return Step::More;
        }
        // Then what is being made of memory it paid for, by threads that stay:
        // their next step finds nothing, and they are answered `GONE`. One
        // whose core is zeroing more frames cannot go until that core has
        // taken the lock again, which it does after at most one chunk.
        for t in 0..MAX_THREADS {
            let paid = s
                .making(t)
                .allocation
                .as_ref()
                .is_some_and(|a| self.g.objects.within(a.budget, root));
            if paid {
                if self.cancel_allocation(t) {
                    return Step::More;
                }
                waiting = true;
            }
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
        // Then the objects, the deepest budget's first.
        if let Some(object) = self.victim(root) {
            self.destroy_object(object);
            return Step::More;
        }
        // Nothing can go until a domain or a thread has.
        waiting |= (0..MAX_DOMAINS).any(|d| own != Some(d) && doomed_domain(self.g, d));
        if waiting {
            return Step::Wait;
        }
        if own_doomed {
            return Step::OwnDomain;
        }
        if worker.is_some_and(|w| {
            let paid = s.thread(w).budget;
            paid.is_some_and(|paid| self.g.objects.within(paid, root))
        }) {
            return Step::OwnThread;
        }
        assert!(
            self.g.objects.children(root).next().is_none() && !self.held_up(root),
            "teardown left something behind"
        );
        self.destroy_object(root);
        Step::Done
    }

    /// The first object `budget` or a budget below it paid for that can go now:
    /// not a domain object whose domain is still there, and a budget only when
    /// it is empty and nothing runs on it. Recursion is as deep as budgets are.
    fn victim(&self, budget: ObjectId) -> Option<ObjectId> {
        let objects = &self.g.objects;
        objects.children(budget).find_map(|id| match objects.get(id)? {
            Object::Budget { .. } => self.victim(id).or_else(|| {
                (objects.children(id).next().is_none() && !self.held_up(id)).then_some(id)
            }),
            &Object::Domain { slot, .. } => {
                let held = self.g.domains[slot]
                    .as_ref()
                    .is_some_and(|domain| domain.object == Some(id));
                (!held).then_some(id)
            }
            _ => Some(id),
        })
    }

    /// Whether a domain, thread or device still runs on `budget`.
    fn held_up(&self, budget: ObjectId) -> bool {
        self.g.domains.iter().flatten().any(|d| d.budget == budget)
            || self
                .g
                .device_objects
                .iter()
                .any(|d| d.is_some_and(|(_, owner)| owner == budget))
            || (0..MAX_THREADS).any(|t| self.s.thread(t).budget == Some(budget))
            || (0..MAX_THREADS).any(|t| {
                let making = self.s.making(t);
                making.allocation.as_ref().is_some_and(|a| a.budget == budget)
            })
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
        s.cancel(t, None, Filter::Any, &How::Quiet);
        if held {
            H::kick(s.thread(t).last_core);
        } else {
            self.retire_thread(t);
        }
    }

    /// Destroys object `id`, whatever refers to it, or, if it is memory that is
    /// mapped, removes one of its mappings.
    fn destroy_object(&mut self, id: ObjectId) {
        let s = self.s;
        let kind = match self.g.objects.get(id).expect("an object to destroy") {
            Object::Memory { .. } | Object::DeviceMemory { .. } => {
                let kind = match self.g.objects.get(id) {
                    Some(Object::Memory { .. }) => Reclaimed::Memory,
                    _ => Reclaimed::Device,
                };
                let mapped = (0..MAX_DOMAINS).find_map(|d| {
                    let domain = self.g.domains[d].as_ref()?;
                    let k = domain
                        .mappings
                        .iter()
                        .position(|m| m.is_some_and(|m| m.object == id))?;
                    Some((d, k))
                });
                if let Some((d, k)) = mapped {
                    self.unmap_mapping(d, k);
                    if self.g.objects.get(id).is_none() {
                        s.metrics.object_reclaimed(kind);
                    }
                    return;
                }
                Some(kind)
            }
            &Object::Endpoint(slot) => {
                self.close_endpoint(id, slot);
                Some(Reclaimed::Endpoint)
            }
            &Object::Notification(slot) => {
                for t in 0..MAX_THREADS {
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
                    state.masked = true;
                    state.bound.take()
                };
                if let Some(bound) = bound {
                    self.release(bound.object);
                }
                Some(Reclaimed::Device)
            }
            Object::Ports { .. } => Some(Reclaimed::Device),
            &Object::Context { thread, .. } => {
                if let Some(thread) = thread {
                    self.unbind(thread, id);
                }
                None
            }
            Object::Thread { .. } => Some(Reclaimed::Thread),
            Object::Domain { .. } => Some(Reclaimed::Domain),
            Object::Budget { .. } => {
                let account = self.g.objects.get(id).and_then(Object::account).expect("a budget");
                assert_eq!(
                    account.left, account.total,
                    "a destroyed budget did not get its pages back"
                );
                assert_eq!(
                    account.kernel_left, account.kernel_total,
                    "a destroyed budget did not get its kernel pages back"
                );
                // Every `DESTROY` of it, and of nothing else, is done.
                for t in 0..MAX_THREADS {
                    let works = s.thread(t).work == Some(Work::Destroy(id));
                    if works {
                        s.thread(t).work = Some(Work::Done);
                        self.release(id);
                    }
                }
                s.metrics.budget_destroyed();
                None
            }
            Object::DeviceControl => unreachable!("the kernel's own"),
        };
        self.make_dead(id);
        assert!(
            self.g.objects.get(id).is_none(),
            "a destroyed object is still referred to"
        );
        if let Some(kind) = kind {
            s.metrics.object_reclaimed(kind);
        }
    }

    /// Makes every capability to `id` dead, and lets go of what it held.
    fn make_dead(&mut self, id: ObjectId) {
        for d in 0..MAX_DOMAINS {
            let mut ports = false;
            for slot in 0..cap::SLOTS {
                let Ok(capability) = self.tables[d].get(slot as u64) else {
                    continue;
                };
                if capability.object != id {
                    continue;
                }
                ports |= capability.kind == Kind::Ports;
                self.tables[d].remove(slot);
                let dead = Capability {
                    object: cap::DEAD,
                    kind: Kind::Dead,
                    slot: 0,
                    ..capability
                };
                self.tables[d].insert_at(slot, dead).expect("just emptied");
                self.release(id);
            }
            if ports {
                self.note_ports(d, Kind::Ports);
            }
        }
    }

    /// Closes endpoint `id` in slot `slot`: whoever waits at it is told it is
    /// gone, faults queued there find another handler, and the handlers that
    /// named it are no more.
    fn close_endpoint(&mut self, id: ObjectId, slot: Slot) {
        let s = self.s;
        self.g.closed[usize::from(slot)].store(true, Relaxed);
        s.endpoint(slot).close();
        for t in 0..MAX_THREADS {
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
        for d in 0..MAX_DOMAINS {
            let handler = self.g.domains[d]
                .as_mut()
                .and_then(|domain| domain.handler.take_if(|h| h.object == id));
            if let Some(handler) = handler {
                self.drop_handler(domain_handler_place(d), handler);
            }
        }
        for t in bits(self.g.handled) {
            let handler = s.thread(t).handler.take_if(|h| h.object == id);
            if let Some(handler) = handler {
                self.g.handled &= !(1 << t);
                self.drop_handler(thread_handler_place(t), handler);
            }
        }
    }
}
