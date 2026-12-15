//! A scheduler on the simulated machine, driven one system call at a time, so
//! tests can say which process calls what and look at the answer, at who was
//! woken, and at what the kernel did meanwhile.

use crate::cap::{ObjectId, Rights};
use crate::fake::{Fake, FakeContext, World};
use crate::mm::PAGE;
use crate::object::{Account, Object};
use std::rc::Rc;

use crate::scheduler::{After, Event, MAX_THREADS, Scheduler, State, WORDS, call, status};
use crate::space::USER_BASE;
use crate::tests::elf::{EXECUTE, image, load_segment};

/// What a system call did to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It was answered at once with these results, and runs on.
    Reply([u64; 3]),
    /// It waits to be answered by someone else's call.
    Blocked,
    /// It is gone: it exited or was killed.
    Ended,
}

pub const OK: [u64; 3] = [status::OK, 0, 0];

fn first_three([a, b, c, ..]: [u64; WORDS]) -> [u64; 3] {
    [a, b, c]
}

pub fn failed(status: u64) -> Outcome {
    Outcome::Reply([status, 0, 0])
}

pub struct Rig {
    /// First, so it is dropped before the machine it frees its frames to.
    /// Shared, so that what a test has run in an `ALLOCATE` window can hold it
    /// (`World::in_next_window`).
    pub scheduler: Rc<Scheduler<Fake>>,
    pub world: World,
    /// Frames free before the first object was made.
    pub before: usize,
    /// Every budget made, whether or not it still exists.
    pub budgets: Vec<ObjectId>,
    /// Frames held by memory the kernel made, which no budget paid for.
    pub kernel_frames: usize,
    /// Frames the kernel pool had free when the rig was made.
    pub kernel_before: usize,
    /// Page lists of memory the kernel made, in the pool.
    pub kernel_lists: usize,
    /// Per thread: the results it was woken with, until it calls again.
    woken: [Option<[u64; 3]>; MAX_THREADS],
    /// Per thread: all eight results of the last answer it was given.
    answers: [[u64; WORDS]; MAX_THREADS],
    pub core: usize,
    /// The threads the scheduler handed to the core directly, in order,
    /// instead of queueing them (`After::Switch`).
    pub switches: Vec<usize>,
    /// Leave a `DESTROY` after each step, for a test to carry on with `step`.
    pub paused: bool,
    /// Per thread: the registers of one left so.
    working: [Option<FakeContext>; MAX_THREADS],
    /// The last step found a thread still to stop on another core.
    waits: bool,
}

/// The text each program holds at `USER_BASE`.
pub const TEXT: &[u8] = b"nacre!!!";

/// A program with `TEXT` at the start of its one page.
pub fn program() -> Vec<u8> {
    image(
        USER_BASE as u64,
        183,
        &[load_segment(
            EXECUTE,
            USER_BASE,
            TEXT.len() as u64,
            TEXT.len() as u64,
        )],
        TEXT,
    )
}

impl Rig {
    pub fn new(frames: usize) -> Rig {
        // Miri takes over a millisecond for each page of the machine, and no
        // test that asks for this many comes near using them.
        let frames = if cfg!(miri) { frames.min(512) } else { frames };
        Rig::with_pool(frames, frames)
    }

    /// As `new`, with `pool` frames of kernel pool.
    pub fn with_pool(frames: usize, pool: usize) -> Rig {
        let world = World::with_pool(frames, pool);
        let before = world.free_count();
        let kernel_before = world.kernel_free_count();
        Rig {
            world,
            kernel_before,
            scheduler: Rc::new(Scheduler::new()),
            before,
            budgets: Vec::new(),
            kernel_frames: 0,
            kernel_lists: 0,
            woken: [None; MAX_THREADS],
            answers: [[0; WORDS]; MAX_THREADS],
            core: 0,
            switches: Vec::new(),
            paused: false,
            working: [None; MAX_THREADS],
            waits: false,
        }
    }

    /// An object the kernel made and keeps a reference to, so it outlives the
    /// processes that hold it.
    /// A budget the kernel makes and keeps, counted by `check`.
    pub fn kept_budget(&mut self, object: Object<Fake>) -> ObjectId {
        let id = self.kept(object);
        self.budgets.push(id);
        id
    }

    fn kept(&mut self, object: Object<Fake>) -> ObjectId {
        let id = self.scheduler.create(object);
        self.scheduler.global().objects.acquire(id);
        id
    }

    /// A budget of `pages`, the kernel's.
    pub fn budget(&mut self, pages: usize) -> ObjectId {
        let id = self.kept(Object::budget(pages, pages));
        self.budgets.push(id);
        id
    }

    /// The device control.
    pub fn control(&mut self) -> ObjectId {
        self.kept(Object::DeviceControl)
    }

    pub fn endpoint(&mut self) -> ObjectId {
        self.kept(Object::endpoint())
    }

    pub fn notification(&mut self) -> ObjectId {
        self.kept(Object::notification())
    }

    pub fn reply(&mut self) -> ObjectId {
        self.kept(Object::reply())
    }

    pub fn memory(&mut self, pages: usize) -> ObjectId {
        self.kernel_frames += Object::<Fake>::memory_cost(pages);
        self.kernel_lists += Object::<Fake>::MEMORY_KERNEL;
        self.kept(Object::memory(pages, None).expect("memory"))
    }

    pub fn try_spawn(
        &mut self,
        capabilities: &[(ObjectId, Rights)],
        budget: ObjectId,
    ) -> Result<usize, &'static str> {
        self.try_spawn_image(&program(), capabilities, budget)
    }

    pub fn try_spawn_image(
        &mut self,
        bytes: &[u8],
        capabilities: &[(ObjectId, Rights)],
        budget: ObjectId,
    ) -> Result<usize, &'static str> {
        // A process, to the tests, is named by its thread's slot, which is not
        // its domain's.
        let started = self.world.started().len();
        let unbadged: std::vec::Vec<_> = capabilities
            .iter()
            .map(|&(object, rights)| (object, rights, 0))
            .collect();
        let thread = self
            .scheduler
            .spawn("fake", bytes, 7, &unbadged, budget)?;
        let domain = self.world.started()[started];
        // Its first run, which the tests do not model.
        let run = self
            .world
            .take_run(self.scheduler.id(thread))
            .expect("its first run is queued");
        assert_eq!(run.domain, domain);
        assert_eq!(self.scheduler.domain_of(thread), domain);
        assert_ne!(thread, domain, "thread and domain slots are kept apart");
        assert_eq!(run.context.argument, 7);
        Ok(thread)
    }

    /// The domain of process `p`.
    pub fn domain(&self, p: usize) -> usize {
        self.scheduler.domain_of(p)
    }

    pub fn spawn(&mut self, capabilities: &[(ObjectId, Rights)], budget: ObjectId) -> usize {
        self.try_spawn(capabilities, budget).expect("spawn")
    }

    /// Process `p` makes system call `number`, with the other four words zero.
    pub fn call(&mut self, p: usize, number: u64, args: [u64; 4]) -> Outcome {
        let [a, b, c, d] = args;
        self.call8(p, number, [a, b, c, d, 0, 0, 0, 0])
    }

    /// Process `p` makes system call `number` with all eight words.
    pub fn call8(&mut self, p: usize, number: u64, args: [u64; WORDS]) -> Outcome {
        self.event(p, Event::Syscall { number, args })
    }

    /// All eight results of the last answer `p` was given, by a call that
    /// returned at once or by a wake-up.
    pub fn answer(&self, p: usize) -> [u64; WORDS] {
        self.answers[p]
    }

    /// Process `p` faults.
    pub fn fault(&mut self, p: usize) -> Outcome {
        self.event(p, Event::Fault("boom"))
    }

    /// Process `p` takes the fault `what` (see `Fake::report_fault`) with the
    /// registers `context`.
    pub fn fault_as(&mut self, p: usize, what: &'static str, context: FakeContext) -> Outcome {
        self.event_with(p, Event::Fault(what), context)
    }

    fn event(&mut self, p: usize, event: Event<&'static str>) -> Outcome {
        self.event_with(p, event, FakeContext::default())
    }

    fn event_with(
        &mut self,
        p: usize,
        event: Event<&'static str>,
        context: FakeContext,
    ) -> Outcome {
        assert!(self.scheduler.alive(p));
        assert_eq!(
            self.scheduler.state(p),
            State::Ready,
            "a blocked process makes no call"
        );
        self.woken[p] = None;
        let is_split = matches!(
            event,
            Event::Syscall {
                number: call::SPLIT,
                ..
            }
        );
        let outcome = match self
            .scheduler
            .finish(self.scheduler.id(p), context, event, self.core)
        {
            After::Continue(context) => {
                let result = context.result.expect("answered");
                self.answers[p] = result;
                Outcome::Reply(first_three(result))
            }
            After::Switch(run) => {
                // The caller waits, and its core runs the partner at once:
                // after its tables are left, which activating the partner's
                // does, the caller is parked, and was not woken meanwhile.
                assert!(self.scheduler.park(self.scheduler.id(p)).is_none());
                self.switched(run);
                Outcome::Blocked
            }
            After::Work(context, waiting) => {
                self.working[p] = Some(context);
                if self.paused || waiting {
                    Outcome::Blocked
                } else {
                    self.finish_work(p)
                }
            }
            After::Stop => {
                // Its core has switched away from its tables. Nothing else
                // runs meanwhile in a test, so nobody woke it before. A thread
                // that ended is ended by this (or was, by the call).
                assert!(self.scheduler.park(self.scheduler.id(p)).is_none());
                if self.scheduler.alive(p) {
                    Outcome::Blocked
                } else {
                    Outcome::Ended
                }
            }
        };
        if let (true, Outcome::Reply([status::OK, slot, _])) = (is_split, outcome) {
            let object = self.object_in(p, slot).expect("a new budget");
            self.budgets.push(object);
        }
        self.collect();
        outcome
    }

    /// The next step of `p`'s `DESTROY`, as its core takes it: the answer once
    /// it is done, `Ended` if the caller went with it, else `Blocked`.
    pub fn step(&mut self, p: usize) -> Outcome {
        let context = self.working[p].take().expect("in the middle of a DESTROY");
        let id = self.scheduler.id(p);
        assert!(self.scheduler.is_working(id));
        let outcome = match self.scheduler.finish(id, context, Event::Work, self.core) {
            After::Continue(context) => {
                let result = context.result.expect("answered");
                self.answers[p] = result;
                Outcome::Reply(first_three(result))
            }
            After::Work(context, waiting) => {
                self.working[p] = Some(context);
                self.waits = waiting;
                Outcome::Blocked
            }
            After::Stop => {
                assert!(self.scheduler.park(id).is_none());
                if self.scheduler.alive(p) {
                    Outcome::Blocked
                } else {
                    Outcome::Ended
                }
            }
            After::Switch(_) => panic!("a step switched"),
        };
        self.collect();
        outcome
    }

    /// Steps `p`'s `DESTROY` until it is done, unless it waits for a thread
    /// that a core holds.
    pub fn finish_work(&mut self, p: usize) -> Outcome {
        for _ in 0..100_000 {
            let outcome = self.step(p);
            if outcome != Outcome::Blocked || self.working[p].is_none() || self.waits {
                return outcome;
            }
        }
        panic!("a DESTROY that does not end");
    }

    /// Notes who the scheduler made runnable, and with what.
    pub fn collect(&mut self) {
        for run in self.world.take_woken_runs() {
            self.note_run(run);
        }
    }

    fn note_run(&mut self, run: crate::scheduler::Run<FakeContext>) {
        assert!(self.woken[run.thread].is_none(), "woken twice");
        assert_eq!(self.scheduler.state(run.thread), State::Ready);
        let result = run.context.result.expect("woken with a result");
        self.answers[run.thread] = result;
        self.woken[run.thread] = Some(first_three(result));
    }

    /// The scheduler handed this partner to the core directly. It counts as
    /// woken, and was never on a queue.
    fn switched(&mut self, run: crate::scheduler::Run<FakeContext>) {
        self.switches.push(run.thread);
        self.note_run(run);
    }

    /// Lets `nanoseconds` pass, and wakes whoever's deadline has come.
    pub fn advance(&mut self, nanoseconds: u64) {
        self.world.advance(nanoseconds);
        for (thread, epoch) in self.world.take_due() {
            self.scheduler.timeout(thread, epoch);
        }
        self.collect();
    }

    /// The results process `p` was woken with, if it was; it then runs again.
    pub fn woken(&mut self, p: usize) -> Option<[u64; 3]> {
        self.woken[p].take()
    }

    /// Whether `p` was woken and has not called since.
    pub fn is_woken(&self, p: usize) -> bool {
        self.woken[p].is_some()
    }

    /// Calls that must be answered at once with success; returns the results.
    pub fn ok(&mut self, p: usize, number: u64, args: [u64; 4]) -> [u64; 3] {
        match self.call(p, number, args) {
            Outcome::Reply(values) if values[0] == status::OK => values,
            other => panic!("call {number} {args:?} gave {other:?}"),
        }
    }

    /// Whether some process waits with a deadline.
    pub fn has_deadlines(&self) -> bool {
        self.scheduler.has_deadlines()
    }

    pub fn alive(&self, p: usize) -> bool {
        self.scheduler.alive(p)
    }

    pub fn state(&self, p: usize) -> State {
        assert!(self.scheduler.alive(p));
        self.scheduler.state(p)
    }

    pub fn left(&self, budget: ObjectId) -> usize {
        self.scheduler.global().objects.left(budget)
    }

    /// The object in `p`'s slot.
    pub fn object_in(&self, p: usize, slot: u64) -> Option<ObjectId> {
        self.scheduler.capability_of(self.domain(p), slot).map(|c| c.object)
    }

    /// The rights of the capability in `p`'s slot.
    pub fn rights_in(&self, p: usize, slot: u64) -> Option<Rights> {
        self.scheduler.capability_of(self.domain(p), slot).map(|c| c.rights)
    }

    /// The badge of the capability in `p`'s slot.
    pub fn badge_in(&self, p: usize, slot: u64) -> Option<u64> {
        self.scheduler.capability_of(self.domain(p), slot).map(|c| c.badge)
    }

    /// Whether `p` can read memory at `address`.
    pub fn can_read(&self, p: usize, address: usize) -> bool {
        let global = self.scheduler.global();
        let domain = global.domains[self.domain(p)].as_ref().expect("alive");
        domain.space.read(address, &mut [0u8; 1])
    }

    /// Frames in use: taken from the machine since the rig was made.
    pub fn frames_used(&self) -> usize {
        self.before - self.world.free_count() + self.kernel_before
            - self.world.kernel_free_count()
    }

    /// Frames of the kernel pool in use since the rig was made.
    pub fn pool_used(&self) -> usize {
        self.kernel_before - self.world.kernel_free_count()
    }

    pub fn kernel_left(&self, budget: ObjectId) -> usize {
        self.scheduler.global().objects.kernel_left(budget)
    }

    pub fn exists(&self, object: ObjectId) -> bool {
        self.scheduler.global().objects.get(object).is_some()
    }

    /// Checks what must hold between system calls, whatever they were:
    /// every domain's charge matches its address space; and the machine's
    /// frames in use are exactly what the live budgets say they paid for,
    /// plus the kernel's own chunks and directories.
    pub fn check(&self) {
        self.scheduler.check_waits();
        // Charged for an `ALLOCATE` in progress, not yet taken.
        let ahead = self.scheduler.charged_ahead();
        let global = self.scheduler.global();
        for domain in global.domains.iter().flatten() {
            assert_eq!(domain.charged, domain.space.frame_count());
        }
        let mut paid = -(ahead as isize);
        let mut kernel_paid = 0usize;
        let mut chunks = 0usize;
        // An object's number may be reused once it is gone, so a budget may
        // be listed twice.
        let mut budgets: Vec<_> = self.budgets.iter().map(|id| id.0).collect();
        budgets.sort_unstable();
        budgets.dedup();
        for id in budgets.into_iter().map(ObjectId) {
            if let Some(Account {
                left,
                total,
                kernel_left,
                kernel_total,
                parent,
                ..
            }) = global.objects.get(id).and_then(Object::account)
            {
                assert!(left <= total, "a budget holds more than it was given");
                assert!(kernel_left <= kernel_total, "as above, of the pool");
                paid += (total - left) as isize;
                kernel_paid = kernel_paid.wrapping_add(kernel_total - kernel_left);
                if parent.is_some() {
                    // Its total was taken from its parent's left.
                    kernel_paid = kernel_paid.wrapping_sub(kernel_total);
                }
                if parent.is_some() {
                    // Its total is not frames, but pages its parent gave away.
                    paid -= total as isize;
                }
                chunks += global.objects.chunks_paid_by(id);
            }
        }
        // Every process's address space and every object is paid for; what
        // is not paid for is the kernel's own chunks and the directories.
        let kernel = global.objects.frames_used() - chunks;
        assert_eq!(
            self.frames_used(),
            paid as usize + kernel + self.kernel_frames,
            "frames in use differ from what budgets paid for"
        );
        // And the same of the pool: what is held of it is what budgets were
        // charged for it, plus what the kernel made for itself.
        assert_eq!(
            self.pool_used(),
            kernel_paid + kernel + self.kernel_lists,
            "pool frames in use differ from what budgets paid for"
        );
    }
}
pub const PAGE_SIZE: usize = PAGE;
