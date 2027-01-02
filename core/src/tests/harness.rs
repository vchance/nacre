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

/// One of the two tests a property test of few cases is made into under Miri,
/// of `cases` cases; `replay` in one of the two, so that each saved seed runs
/// once. Run by hand: `proptest!` puts `PROPTEST_CASES` (which `miri.sh` sets)
/// over whatever number its own configuration says. `file` and `name` are what
/// the macro would give, by which the saved seeds are found.
#[cfg(miri)]
pub(crate) fn half_under_miri<S: proptest::strategy::Strategy>(
    file: &'static str,
    name: &'static str,
    cases: u32,
    replay: bool,
    strategy: S,
    test: impl Fn(S::Value) -> proptest::test_runner::TestCaseResult,
) {
    let mut config = proptest::test_runner::Config { cases, ..Default::default() };
    config.source_file = Some(file);
    config.test_name = Some(name);
    if !replay {
        config.failure_persistence = None;
    }
    if let Err(failure) = proptest::test_runner::TestRunner::new(config).run(&strategy, test) {
        panic!("{failure}");
    }
}

/// Which of a walk's checks a test makes: those whose number, from 0, is
/// `this` more than a multiple of `of`.
#[derive(Clone, Copy)]
pub struct Part {
    pub this: usize,
    pub of: usize,
}

impl Part {
    pub const WHOLE: Part = Part { this: 0, of: 1 };
}

/// The test `$name` of a walk, `$walk(part)`, too long for one test under
/// Miri, where there are four in its place (`$name::checks_1_of_4` and so
/// on). Each does every step and, of the checks of the whole walk that
/// `check_step` makes, every fourth, so that together they make each once.
/// Natively one test makes every check.
macro_rules! in_parts {
    ($(#[$about:meta])* $name:ident, $walk:ident) => {
        $(#[$about])*
        #[cfg(not(miri))]
        #[test]
        fn $name() {
            $walk($crate::tests::harness::Part::WHOLE);
        }

        $(#[$about])*
        #[cfg(miri)]
        mod $name {
            use $crate::tests::harness::Part;

            #[test]
            fn checks_1_of_4() {
                super::$walk(Part { this: 0, of: 4 });
            }

            #[test]
            fn checks_2_of_4() {
                super::$walk(Part { this: 1, of: 4 });
            }

            #[test]
            fn checks_3_of_4() {
                super::$walk(Part { this: 2, of: 4 });
            }

            #[test]
            fn checks_4_of_4() {
                super::$walk(Part { this: 3, of: 4 });
            }
        }
    };
}
pub(crate) use in_parts;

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
    pub working: [Option<FakeContext>; MAX_THREADS],
    /// The last step found a thread still to stop on another core.
    waits: bool,
    /// Per thread: the slot the harness chose for a capability its call in
    /// progress makes, which the answer reports as the old interface did.
    placed: [Option<u64>; MAX_THREADS],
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
        // test that asks for this many comes near using them. A test that does
        // (it maps or allocates more than this many pages at once) uses `large`.
        let frames = if cfg!(miri) { frames.min(512) } else { frames };
        Rig::with_pool(frames, frames)
    }

    /// As `new`, for a test that holds more than 512 pages at once (a mapping
    /// of two leaf tables, a window of 513 pages, a program with 700 pages of
    /// data): under Miri `new` would leave it out of memory, though it passes
    /// natively, where the machine is as big as asked.
    pub fn large(frames: usize) -> Rig {
        let frames = if cfg!(miri) { frames.min(2048) } else { frames };
        Rig::with_pool(frames, frames)
    }

    /// As `new`, with `pool` frames of kernel pool.
    pub fn with_pool(frames: usize, pool: usize) -> Rig {
        let world = World::with_pool(frames, pool);
        let before = world.free_count();
        let kernel_before = world.kernel_free_count();
        let scheduler = Rc::new(Scheduler::new());
        // So that a `DESTROY` leaves its pass over them part way, and other
        // calls come in between.
        scheduler.global().sweep_step = (3, 7);
        Rig {
            world,
            kernel_before,
            scheduler,
            before,
            budgets: Vec::new(),
            kernel_frames: 0,
            woken: [None; MAX_THREADS],
            answers: [[0; WORDS]; MAX_THREADS],
            core: 0,
            switches: Vec::new(),
            paused: false,
            working: [None; MAX_THREADS],
            waits: false,
            placed: [None; MAX_THREADS],
        }
    }

    /// A `DESTROY` looks at as many domains and threads a hold as in a kernel,
    /// which here is all there are: for a test that counts its other steps.
    pub fn whole_pass(&self) {
        self.scheduler.global().sweep_step = crate::scheduler::SWEEP_STEP;
    }

    /// An object the kernel made and keeps a reference to, so it outlives the
    /// processes that hold it.
    /// A budget the kernel makes and keeps, counted by `check`.
    pub fn kept_budget(&mut self, object: Object<Fake>) -> ObjectId {
        let id = self.kept(object);
        self.budgets.push(id);
        id
    }

    pub(super) fn kept(&mut self, object: Object<Fake>) -> ObjectId {
        let id = self.scheduler.create_unowned(object);
        self.scheduler.global().objects.acquire_id(id);
        id
    }

    /// A budget of `pages`, the kernel's.
    pub fn budget(&mut self, pages: usize) -> ObjectId {
        let id = self.kept(Object::budget(pages));
        self.budgets.push(id);
        id
    }

    /// The device control.
    pub fn control(&mut self) -> ObjectId {
        self.kept(Object::DeviceControl)
    }

    /// One of the kernel's services (`docs/entropy-and-time.md`).
    pub fn service(&mut self, which: crate::object::Service) -> ObjectId {
        self.kept(Object::Service(which))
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

    /// Process `p` makes system call `number` with all eight words. A call
    /// that makes a capability in `p`'s table is given the lowest free slot of
    /// it as its destination, wherever the test left the word (the tests were
    /// written when the kernel chose), and the slot is put in the second
    /// result as the old interface gave it. `call_exact8` is the call as the
    /// kernel sees it.
    pub fn call8(&mut self, p: usize, number: u64, mut args: [u64; WORDS]) -> Outcome {
        let placed = place_destination(&self.scheduler, p, number, &mut args);
        self.placed[p] = placed;
        let outcome = self.call_exact8(p, number, args);
        self.reported(p, outcome)
    }

    /// `outcome` of `p`'s call with the slot the harness chose as the second
    /// result, if the call made a capability and succeeded.
    fn reported(&mut self, p: usize, outcome: Outcome) -> Outcome {
        match (self.placed[p], outcome) {
            (Some(slot), Outcome::Reply([status::OK, 0, c])) => {
                self.placed[p] = None;
                Outcome::Reply([status::OK, slot, c])
            }
            (_, outcome @ Outcome::Reply(_)) => {
                self.placed[p] = None;
                outcome
            }
            (_, outcome) => outcome,
        }
    }

    /// As `call`, with the destination exactly as given.
    pub fn call_exact(&mut self, p: usize, number: u64, args: [u64; 4]) -> Outcome {
        let [a, b, c, d] = args;
        self.call_exact8(p, number, [a, b, c, d, 0, 0, 0, 0])
    }

    /// As `call8`, with the destination exactly as given.
    pub fn call_exact8(&mut self, p: usize, number: u64, args: [u64; WORDS]) -> Outcome {
        let outcome = self.event(p, Event::Syscall { number, args });
        if let (call::SPLIT, Outcome::Reply([status::OK, ..])) = (number, outcome) {
            let object = self.object_in(p, args[2]).expect("a new budget");
            self.budgets.push(object);
        }
        outcome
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
        let id = self.scheduler.id(p);
        let faulted = matches!(event, Event::Fault(_));
        // The core the call is made on is the one its code runs on.
        self.world.set_core(self.core);
        let outcome = match self.scheduler.finish(id, context, event, self.core) {
            After::Continue(context) => {
                // A fault that needs no handler is answered with nothing.
                let result = context.result.unwrap_or_else(|| {
                    assert!(faulted, "answered");
                    [u64::MAX; WORDS]
                });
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
                // runs meanwhile in a test, so nobody else woke it. A thread
                // that ended is ended by this (or was, by the call). One
                // whose fault failed and was recovered while it was taken was
                // woken, and runs on.
                if let Some(run) = self.scheduler.park(id) {
                    // It has no result: it runs the instruction again.
                    assert!(faulted, "only its own fault wakes it here");
                    self.switches.push(run.thread);
                }
                // The slot may hold another thread already: one the kernel
                // made to free the domain this one ended.
                if self.scheduler.alive(p) && self.scheduler.id(p) == id {
                    Outcome::Blocked
                } else {
                    Outcome::Ended
                }
            }
        };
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
                if self.scheduler.alive(p) && self.scheduler.id(p) == id {
                    Outcome::Blocked
                } else {
                    Outcome::Ended
                }
            }
            After::Switch(_) => panic!("a step switched"),
        };
        self.collect();
        self.reported(p, outcome)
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

    /// A core takes from its queue a thread the kernel made to free an ending
    /// domain, if one is queued: it has no program, and is stepped as a
    /// `DESTROY` is (`step`, `finish_work`). Its slot.
    pub fn undertaker(&mut self) -> Option<usize> {
        let id = self
            .world
            .queued()
            .into_iter()
            .find(|&id| self.scheduler.is_working(id))?;
        let queued = self.world.take_run(id).expect("found in the queue");
        assert_eq!(queued.root, 0, "it runs on no program's tables");
        let run = self.scheduler.admit(id, self.core).expect("just queued");
        self.working[id.slot] = Some(run.context);
        Some(id.slot)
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

    /// A second thread in the domain of `p`, running on core 1: `p`'s
    /// capability to it, and its slot.
    pub fn second_thread(&mut self, p: usize) -> (u64, usize) {
        let budget = crate::scheduler::BUDGET_SLOT as u64;
        let cap = self.ok(p, call::THREAD_CREATE, [budget, crate::scheduler::NO_SLOT, 0, 0])[1];
        let base = USER_BASE as u64;
        self.ok(p, call::THREAD_START, [cap, base, base + (1 << 24), 5]);
        let object = self.object_in(p, cap).expect("just made");
        let t = match self.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        let run = self.world.take_run(self.scheduler.id(t)).expect("queued by the start");
        assert!(self.scheduler.admit(run.id(), 1).is_some());
        (cap, t)
    }

    /// Thread `thread` of `p`'s domain (`second_thread`) deletes `slot`, which
    /// takes more than one hold, and is stopped after the first. `look` runs
    /// between the two. Nobody carries on.
    pub fn delete_and_stop(
        &mut self,
        p: usize,
        (cap, thread): (u64, usize),
        slot: u64,
        look: impl FnOnce(&mut Self),
    ) {
        self.paused = true;
        self.core = 1;
        assert_eq!(self.call(thread, call::DELETE, [slot, 0, 0, 0]), Outcome::Blocked);
        self.core = 0;
        self.check();
        look(self);
        let id = self.scheduler.id(thread);
        assert_eq!(self.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
        self.scheduler.interrupted(id);
        self.collect();
        assert_eq!(self.woken(p), Some([status::OK, 0, 0]));
        self.paused = false;
        assert!(self.object_in(p, slot).is_some(), "nobody carries on");
        self.check();
    }

    /// Derives more from `slot` of `p` than one hold of a `DELETE` hands up,
    /// into the tables of three other programs, which are returned with the
    /// slots they got.
    pub fn derive_many(&mut self, p: usize, slot: u64, keep: Rights) -> Vec<(usize, Vec<u64>)> {
        let from = self.domain(p);
        let others = (0..3).map(|_| {
            let budget = self.budget(300);
            let q = self.spawn(&[], budget);
            let to = self.domain(q);
            let given = (0..50).map(|_| self.scheduler.give(from, slot, to, keep));
            (q, given.collect::<Vec<u64>>())
        });
        others.collect()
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
        let read = self.scheduler.inspect(self.domain(p), |m| m.space.read(address, &mut [0u8; 1]));
        read.expect("alive")
    }

    /// Frames in use: taken from the machine since the rig was made.
    pub fn frames_used(&self) -> usize {
        self.before - self.world.free_count() + self.kernel_before
            - self.world.kernel_free_count()
    }

    /// Frames of the kernel pool (the floor) in use since the rig was made.
    pub fn pool_used(&self) -> usize {
        self.kernel_before - self.world.kernel_free_count()
    }

    /// Frames of sandbox memory in use since the rig was made, whether
    /// programs map them or the kernel took them for its own use because the
    /// pool was empty.
    pub fn sandbox_used(&self) -> usize {
        self.before - self.world.free_count()
    }

    pub fn exists(&self, object: ObjectId) -> bool {
        self.scheduler.global().objects.get(object).is_some()
    }

    /// Checks what must hold between system calls, whatever they were:
    /// every domain's charge matches its address space; and the machine's
    /// frames in use are exactly what the live budgets say they paid for,
    /// plus the kernel's own chunks.
    /// `check`, for the loop of a test that does a step and then checks: under
    /// Miri, where one check costs seconds, the first three and every eighth
    /// of them (the check is a read of everything, and the steps are what
    /// Miri is there to run); natively, every one.
    pub fn check_step(&self, step: usize) {
        self.check_part(step, Part::WHOLE);
    }

    /// `check_step` for one part of a walk (`in_parts!`): under Miri, of the
    /// checks it would make, those that are this part's.
    pub fn check_part(&self, step: usize, part: Part) {
        let selected = step < 3 || step % 8 == 0;
        // Which of the selected steps (0, 1, 2, then every eighth) `step` is.
        let nth = if step < 3 { step } else { step / 8 + 2 };
        if !cfg!(miri) || (selected && nth % part.of == part.this) {
            self.check();
        }
    }

    pub fn check(&self) {
        self.scheduler.check_waits();
        // Charged for an `ALLOCATE` in progress, not yet taken.
        let ahead = self.scheduler.charged_ahead();
        let global = self.scheduler.global();
        for (d, domain) in global.domains.iter().enumerate() {
            let Some(domain) = domain else { continue };
            let guard = self.scheduler.memory(d);
            let memory = guard.get(&domain.memory);
            let owed = memory.space.table_count() + domain.records.pages() + memory.regions.frames();
            assert_eq!(memory.charged, owed);
        }
        let mut paid = -(ahead as isize);
        let mut chunks = 0usize;
        // A budget may be listed twice; one that is gone finds nothing.
        let mut budgets: Vec<_> = self.budgets.to_vec();
        budgets.sort_unstable_by_key(|id| (id.index(), id.generation()));
        budgets.dedup();
        for id in budgets {
            if let Some(Account {
                left,
                total,
                parent,
                ..
            }) = global.objects.get(id).and_then(Object::account)
            {
                assert!(left <= total, "a budget holds more than it was given");
                paid += (total - left) as isize;
                if parent.is_some() {
                    // Its total is not frames, but pages its parent gave away.
                    paid -= total as isize;
                }
                chunks += global.objects.chunks_paid_by(id);
            }
        }
        // Every process's address space and every object is paid for; what
        // is not paid for is the kernel's own chunks.
        let kernel = global.objects.frames_used() - chunks;
        assert_eq!(
            self.frames_used(),
            paid as usize + kernel + self.kernel_frames,
            "frames in use differ from what budgets paid for"
        );
        // And one pool: the frames of sandbox memory in use are all covered
        // by pages that budgets were charged (the floor of the kernel pool
        // holds some of the kernel's frames, at no page of sandbox memory), so
        // a budget with pages left can always get a frame.
        assert!(
            self.sandbox_used() <= paid as usize + kernel + self.kernel_frames,
            "sandbox frames in use exceed what budgets paid for"
        );
    }
}
pub const PAGE_SIZE: usize = PAGE;

/// How many batches of mappings a test of the bound of a hold makes (a hold
/// does at most `UNMAP_BATCH`): `k` natively; under Miri, where each is a
/// call of seconds, at most two, which is a full hold and one more.
pub fn batches(k: usize) -> usize {
    if cfg!(miri) { k.min(2) } else { k }
}

/// What a test leaves to the kernel, now that the kernel chooses nothing:
///
/// - If call `number` makes a capability in the caller's table, sets its
///   destination word in `args` to the lowest slot of `p`'s table that holds
///   nothing (one that is taken if there is none, so that the call answers
///   `OCCUPIED`), and returns it.
/// - If it receives (`CALL`, `RECEIVE`, `REPLY_RECEIVE`), sets the base of the
///   window its `accept` names to the lowest run of that many free slots.
///
/// The tests were written when the kernel took the lowest free slot; this keeps
/// them reading the same. The tests of the new interface give both exactly
/// (`Rig::call_exact`).
pub fn place_destination(
    s: &Scheduler<Fake>,
    p: usize,
    number: u64,
    args: &mut [u64; WORDS],
) -> Option<u64> {
    let domain = s.domain_of(p);
    // One lock for all the slots: a lock a slot, under Miri, costs more than
    // the call being placed.
    let free_slots = s.free_slots(domain);
    let free = |slot: u64| free_slots & 1 << slot != 0;
    if matches!(number, call::CALL | call::RECEIVE | call::REPLY_RECEIVE) {
        let accept = (args[0] >> abi::ACCEPT_SHIFT) & 0xffff;
        if accept <= abi::MAX_ACCEPT {
            let base = (0..=crate::cap::SLOTS as u64 - accept)
                .find(|&base| (base..base + accept).all(free))
                .unwrap_or(0);
            args[0] = args[0] & !(0xffff << abi::RECEIVE_BASE_SHIFT) | base << abi::RECEIVE_BASE_SHIFT;
        }
        return None;
    }
    let word = abi::destination_word(number)?;
    let slot = (0..crate::cap::SLOTS as u64).find(|&slot| free(slot)).unwrap_or(0);
    args[word] = slot;
    Some(slot)
}
