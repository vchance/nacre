//! The deadline class and the band (`docs/realtime.md` 7c): the calls, and a
//! simulator of one core that goes through the real scheduler and the real
//! queues. The simulator is only the machine and the programs: it takes work
//! as `kernel/src/process.rs` does, lets a tick pass, charges it, wakes by
//! signals, and now and then holds the core so that it cannot switch for up to
//! the L admission assumes. Everything that decides who runs is the kernel's.

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::cap::ObjectId;
use crate::fake::FakeContext;
use crate::object::Object;
use crate::queue::{Rank, RunQueues};
use crate::scheduler::{
    After, BUDGET_SLOT, DEFAULT_HOLD_NS, Event, NO_SLOT, Run, ThreadId, Yielded, call, kind, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
/// A step of the simulated clock. A hold is at most L, two of these.
const TICK: u64 = DEFAULT_HOLD_NS / 2;
const OK: Outcome = Outcome::Reply([status::OK, 0, 0]);

fn nobody(_: usize) {}

fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    rig.scheduler.set_cores(2);
    let budget = rig.budget(400);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

fn set(rig: &mut Rig, p: usize, sc: u64, level: u64, budget: u64, period: u64) -> Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, level, 1, budget, period, 0, 0, 0])
}

/// What one simulated thread does.
#[derive(Clone, Copy, Debug)]
struct Program {
    /// A band level, or 0 for a reservation.
    level: u64,
    budget: u64,
    period: u64,
    /// When it starts.
    start: u64,
    /// It runs this long and then sleeps; never sleeps if 0.
    work: u64,
    sleep: u64,
}

struct Task {
    program: Program,
    t: usize,
    id: ThreadId,
    cap: u64,
    context: u64,
    wake: u64,
    started: bool,
    /// Until when it sleeps, if it does.
    asleep: Option<u64>,
    /// What is left of its work before it sleeps.
    left: u64,
    ran: u64,
    /// When the job it is on was released: it started, or woke.
    released: u64,
    /// A server of one client: the client's task, whose job it does.
    of: Option<usize>,
    /// The donating endpoint it calls for its job, if it has a server.
    calls: Option<u64>,
    /// The endpoint and reply object it serves, if it is a server.
    serves: u64,
    /// Whether it has made this job's call.
    called: bool,
}

struct Sim {
    rig: Rig,
    p: usize,
    queues: RunQueues<'static, usize, 64>,
    tasks: Vec<Task>,
    current: Option<usize>,
    /// Ticks for which the core cannot switch.
    held: u64,
    /// The jobs that ended after their own deadline: (task, how long they
    /// took). A job is one run of `work` by a thread whose budget covers it
    /// and that sleeps a period or more between: it has a period from its
    /// release, whatever the kernel's counter says.
    late: Vec<(usize, u64)>,
}

impl Sim {
    /// The programs that admission lets in, of `wanted`, on core 1.
    fn new(wanted: &[Program]) -> Sim {
        let (mut rig, p, _) = one();
        let mut tasks = Vec::new();
        for &program in wanted {
            let context = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
            let answer = set(&mut rig, p, context, program.level, program.budget, program.period);
            if answer != OK {
                assert_eq!(answer, failed(status::NOT_ADMITTED), "{program:?}");
                rig.ok(p, call::DELETE, [context, 0, 0, 0]);
                continue;
            }
            let cap = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
            let object = rig.object_in(p, cap).expect("a capability");
            let t = match rig.scheduler.global().objects.get(object) {
                Some(&Object::Thread { slot, .. }) => slot,
                _ => panic!("not a thread"),
            };
            rig.ok(p, call::CONTEXT_BIND, [context, cap, 0, 0]);
            let wake = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
            tasks.push(Task {
                program,
                t,
                id: rig.scheduler.id(t),
                cap,
                context,
                wake,
                started: false,
                asleep: None,
                left: program.work,
                ran: 0,
                released: 0,
                of: None,
                calls: None,
                serves: 0,
                called: false,
            });
        }
        rig.world.take_enqueued();
        Sim {
            rig,
            p,
            queues: RunQueues::leaked(2, nobody),
            tasks,
            current: None,
            held: 0,
            late: Vec::new(),
        }
    }

    /// Gives task `client` a chain of `depth` servers of its own, on homes
    /// that have next to nothing: what they do for it is done on its context.
    /// A job's ticks are the same, split between them: one for the client to
    /// call, one for each server on the way to call the next and one to
    /// answer, what is left for the last, and one for the client to sleep.
    /// False if there is no room for their homes.
    fn serve(&mut self, client: usize, depth: usize) -> bool {
        let p = self.p;
        let mut chain = Vec::new();
        for _ in 0..depth {
            let context = self.rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
            if set(&mut self.rig, p, context, 0, MS / 8, 500 * MS) != OK {
                self.rig.ok(p, call::DELETE, [context, 0, 0, 0]);
                return false;
            }
            let cap = self.rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
            let object = self.rig.object_in(p, cap).expect("a capability");
            let t = match self.rig.scheduler.global().objects.get(object) {
                Some(&Object::Thread { slot, .. }) => slot,
                _ => panic!("not a thread"),
            };
            self.rig.ok(p, call::CONTEXT_BIND, [context, cap, 0, 0]);
            let endpoint = self.rig.ok(p, call::CREATE, [B, kind::ENDPOINT, 0, abi::endpoint::DONATING])[1];
            let reply = self.rig.ok(p, call::CREATE, [B, kind::REPLY, 0, 0])[1];
            self.rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
            let id = self.rig.scheduler.id(t);
            assert!(self.rig.world.take_run(id).is_some(), "queued");
            // Taken: left there it would be run later, waiting as it is.
            self.rig.world.take_enqueued();
            self.rig.world.set_core(1);
            assert!(self.rig.scheduler.admit(id, 1).is_some());
            self.rig.core = 1;
            let args = [endpoint | reply << 16, 0, abi::NONE, NEVER, 0, 0, 0, 0];
            assert_eq!(self.rig.call8(t, call::RECEIVE, args), Outcome::Blocked);
            self.rig.core = 0;
            self.rig.world.set_core(0);
            chain.push((self.tasks.len(), endpoint));
            self.tasks.push(Task {
                program: self.tasks[client].program,
                t,
                id,
                cap,
                context,
                wake: 0,
                started: true,
                asleep: None,
                left: 0,
                ran: 0,
                released: 0,
                of: Some(client),
                calls: None,
                serves: endpoint | reply << 16,
                called: false,
            });
        }
        let mut caller = client;
        for (server, endpoint) in chain {
            self.tasks[caller].calls = Some(endpoint);
            caller = server;
        }
        let ticks = 2 * depth as u64 + 1;
        let task = &mut self.tasks[client];
        task.program.work = task.program.work.max(ticks * TICK);
        task.left = task.program.work;
        true
    }

    /// The thread held makes a call that leaves it waiting.
    fn blocks(&mut self, number: u64, args: [u64; 8]) {
        let n = self.current.take().expect("a thread held");
        let id = self.tasks[n].id;
        self.rig.world.set_core(1);
        let after = self.rig.scheduler.finish(id, FakeContext::default(), Event::Syscall { number, args }, 1);
        match after { After::Stop => {} After::Continue(c) => panic!("task {n}, call {number}: {:?}", c.result), After::Switch(_) => panic!("switch"), After::Work(..) => panic!("work") }
        assert!(self.rig.scheduler.park(id).is_none());
        self.rig.world.set_core(0);
        self.queues.done();
    }

    /// What the program of task `n`, held and able to make a call, does next,
    /// if it has or is a server.
    fn talks(&mut self, n: usize) {
        let task = &self.tasks[n];
        let (of, calls, called, serves) = (task.of, task.calls, task.called, task.serves);
        if let (Some(endpoint), false) = (calls, called) {
            self.tasks[n].called = true;
            self.blocks(call::CALL, [endpoint, 0, abi::NONE, NEVER, 0, 0, 0, 0]);
        } else if let Some(client) = of {
            // The last works until what is left is a tick for each answer
            // on the way back and one for the client; those on the way
            // answer at once.
            let back = self.tasks.iter().filter(|t| t.of == Some(client)).count() as u64;
            if calls.is_some() || self.tasks[client].left <= back * TICK {
                self.tasks[n].called = false;
                self.blocks(call::REPLY_RECEIVE, [serves, 0, abi::NONE, NEVER, 0, 0, 0, 0]);
            }
        }
    }

    fn task_of(&self, t: usize) -> Option<usize> {
        self.tasks.iter().position(|task| task.t == t)
    }

    /// Moves what the scheduler queued into the queues, at its rank.
    fn queue(&mut self) {
        // What the harness notes of woken threads is not this test's.
        self.rig.world.take_woken_runs();
        for task in &self.tasks {
            self.rig.woken(task.t);
        }
        for (t, core, _) in self.rig.world.take_enqueued() {
            if let Some(n) = self.task_of(t) {
                assert_eq!(core, 1, "a reservation and a band thread keep to their core");
                self.queues.push_at(core, self.rig.scheduler.rank_of(t), n);
            }
        }
    }

    /// Core 1 takes the next thread, if it has none.
    fn take(&mut self) {
        if self.current.is_some() {
            return;
        }
        if let Some(n) = self.queues.next(1) {
            self.run(n);
        }
    }

    fn run(&mut self, n: usize) {
        let id = self.tasks[n].id;
        self.rig.world.take_run(id);
        assert!(self.rig.scheduler.admit(id, 1).is_some(), "queued and ready");
        self.rig.world.set_core(1);
        self.rig.scheduler.charge(id, self.rig.world.now(), 0);
        self.rig.world.set_core(0);
        self.current = Some(n);
    }

    /// Core 1 gives up the thread it holds, as at a timer interrupt, and
    /// takes the next.
    fn give_up(&mut self) {
        let n = self.current.take().expect("a thread held");
        let id = self.tasks[n].id;
        let run = Run {
            thread: id.slot,
            generation: id.generation,
            domain: self.rig.scheduler.domain_of(id.slot),
            root: 0,
            context: FakeContext::default(),
        };
        assert!(self.rig.scheduler.let_go(run));
        self.rig.world.set_core(1);
        let yielded = self.rig.scheduler.yielded(id, 1);
        self.rig.world.set_core(0);
        match yielded {
            Yielded::Throttled => self.queues.set_aside(),
            Yielded::Queue { rank, .. } => {
                if let Some(next) = self.queues.requeue_at(1, rank, n) {
                    self.run(next);
                }
            }
        }
    }

    /// The thread held waits for its notification.
    fn sleep(&mut self, until: u64) {
        let n = self.current.take().expect("a thread held");
        let now = self.rig.world.now();
        let task = &mut self.tasks[n];
        let Program { work, budget, sleep, period, .. } = task.program;
        // A hold may end it late, and one may delay it: L each, and a tick.
        if work <= budget && sleep >= period && now - task.released > period + 5 * TICK {
            self.late.push((n, now - task.released));
        }
        task.asleep = Some(until);
        task.left = task.program.work;
        task.called = false;
        let (id, wake) = (task.id, task.wake);
        let after = self.rig.scheduler.finish(
            id,
            FakeContext::default(),
            Event::Syscall {
                number: call::WAIT,
                args: [wake, 0, 0, NEVER, 0, 0, 0, 0],
            },
            1,
        );
        assert!(matches!(after, After::Stop));
        assert!(self.rig.scheduler.park(id).is_none());
        self.queues.done();
    }

    /// Starts and wakes whoever is due.
    fn arrivals(&mut self) {
        let now = self.rig.world.now();
        for n in 0..self.tasks.len() {
            let task = &self.tasks[n];
            let (cap, wake) = (task.cap, task.wake);
            if !task.started && now >= task.program.start {
                self.tasks[n].started = true;
                self.tasks[n].released = now;
                self.rig.ok(self.p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
            } else if task.asleep.is_some_and(|until| now >= until) {
                self.tasks[n].asleep = None;
                self.tasks[n].released = now;
                self.rig.ok(self.p, call::SIGNAL, [wake, 1, 0, 0]);
            }
            // In the order they arrive.
            self.queue();
        }
    }

    /// One tick. `begin` is how long a hold begins, if one does.
    fn step(&mut self, begin: u64) {
        self.rig.world.set_core(1);
        let now = self.rig.world.now();
        self.rig.scheduler.replenish(1, now);
        self.rig.world.set_core(0);
        self.queue();
        self.arrivals();
        if self.held == 0 {
            if let Some(n) = self.current {
                let rank = self.rig.scheduler.rank_of(self.tasks[n].t);
                if self.queues.set_running(1, rank) {
                    self.give_up();
                }
            }
            self.take();
            self.held = begin;
        }
        self.rig.world.advance(TICK);
        let now = self.rig.world.now();
        let Some(n) = self.current else {
            self.held = self.held.saturating_sub(1);
            return;
        };
        let task = &mut self.tasks[n];
        task.ran += TICK;
        let id = task.id;
        // A server's ticks are its client's job's.
        let job = task.of.unwrap_or(n);
        let task = &mut self.tasks[job];
        let sleeps = task.program.work != 0 && {
            task.left = task.left.saturating_sub(TICK);
            task.left == 0 && job == n
        };
        let asleep_until = now + task.program.sleep;
        self.rig.world.set_core(1);
        let event = self.rig.scheduler.charge(id, now, TICK);
        self.rig.world.set_core(0);
        self.held = self.held.saturating_sub(1);
        if self.held != 0 {
            return;
        }
        if sleeps {
            self.sleep(asleep_until);
        } else if event <= now {
            self.give_up();
        } else {
            self.talks(n);
        }
    }

    fn account(&mut self, n: usize) -> (u64, u64) {
        let context = self.tasks[n].context;
        self.rig.ok(self.p, call::CONTEXT_INFO, [context, 0, 0, 0]);
        let answer = self.rig.answer(self.p);
        (answer[2], answer[3])
    }

    /// The periods missed, task by task.
    fn misses(&mut self) -> Vec<u64> {
        (0..self.tasks.len()).map(|n| self.account(n).0).collect()
    }
}

/// A small generator, so that a case's holds are one seed.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

fn program() -> impl Strategy<Value = Program> {
    (
        prop_oneof![3 => Just(0u64), 1 => 1..=16u64],
        1..=20u64,
        1..=40u64,
        0..200u64,
        // Spinners, and threads that come and go at any point of a period.
        prop_oneof![1 => Just(0u64), 2 => 1..100u64],
        0..400u64,
    )
        .prop_map(|(level, period, budget, start, work, sleep)| Program {
            level,
            period: period * MS,
            budget: (budget * MS / 4).min(period * MS),
            start: start * TICK,
            work: work * TICK,
            sleep: sleep * TICK,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 128 }))]

    /// Whatever is admitted, band and reservations, sleeping and waking, with
    /// holds of up to L: no period is missed, a thread that never sleeps gets
    /// its budget period after period, and none gets more than its budgets.
    #[test]
    fn nothing_admitted_misses_in_the_scheduler(
        wanted in prop::collection::vec(program(), 1..9),
        seed in any::<u64>(),
        holds in any::<bool>(),
    ) {
        let mut sim = Sim::new(&wanted);
        let mut random = Random(seed | 1);
        let ticks: u64 = if cfg!(miri) { 100 } else { 2000 };
        let first = sim.rig.world.now();
        for _ in 0..ticks {
            let begin = if holds && random.below(4) == 0 { 1 + random.below(2) } else { 0 };
            sim.step(begin);
        }
        let now = sim.rig.world.now();
        let programs: Vec<Program> = sim.tasks.iter().map(|task| task.program).collect();
        prop_assert_eq!(sim.misses(), vec![0; programs.len()], "{:?}", programs);
        for task in &sim.tasks {
            let Program { budget, period, start, work, .. } = task.program;
            let whole = (now - first).saturating_sub(start) / period;
            prop_assert!(task.ran <= budget * (whole + 3), "{:?} ran {}", task.program, task.ran);
            if work == 0 {
                // A period to start, one not yet over.
                prop_assert!(
                    task.ran >= budget * whole.saturating_sub(2),
                    "{:?} ran {} of {}", task.program, task.ran, whole
                );
            }
        }
    }
}

/// A thread that does a job its budget covers and sleeps a period or more,
/// or, at times, one that never sleeps, to be in the way.
fn sporadic() -> impl Strategy<Value = Program> {
    (program(), 1..1000u64, 0..1000u64, 0..4u64).prop_map(|(mut program, work, more, spins)| {
        if spins != 0 {
            program.work = TICK * (1 + work % (program.budget / TICK));
            program.sleep = program.period + TICK * (more % (program.period / TICK));
        } else {
            program.work = 0;
        }
        program
    })
}

/// What a hold may add to a job, which is charged for what runs while the core
/// cannot switch: `L`. A job that is to meet its deadline has that to spare in
/// its budget, when there are holds.
fn spare_for_a_hold(programs: &mut [Program], holds: bool) {
    for program in programs.iter_mut().filter(|p| holds && p.work != 0) {
        program.work = program.work.min(program.budget - 2 * TICK);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 128 }))]

    /// Each job's own deadline, which the counter of missed periods does not
    /// see (it omits every period in which the thread slept): a job within
    /// the budget (by a hold, if there are holds), released a period or more after the last ended, ends
    /// within a period.
    #[test]
    fn every_job_of_an_admitted_thread_meets_its_deadline(
        wanted in prop::collection::vec(sporadic(), 1..9),
        seed in any::<u64>(),
        holds in any::<bool>(),
    ) {
        let mut programs = wanted.clone();
        spare_for_a_hold(&mut programs, holds);
        let mut sim = Sim::new(&programs);
        let mut random = Random(seed | 1);
        let ticks: u64 = if cfg!(miri) { 100 } else { 2000 };
        for _ in 0..ticks {
            let begin = if holds && random.below(4) == 0 { 1 + random.below(2) } else { 0 };
            sim.step(begin);
        }
        let programs: Vec<Program> = sim.tasks.iter().map(|task| task.program).collect();
        prop_assert_eq!(&sim.late, &vec![], "{:?}", programs);
    }
}

/// A ready reservation given numbers that put it first is queued again, and
/// taken: the queue, not only the rank the scheduler would give it.
#[test]
fn new_numbers_move_a_queued_reservation_in_the_queue() {
    let mut sim = Sim::new(&[spinner(0, 100 * MS, 200 * MS, 0), spinner(0, 100 * MS, 1000 * MS, 0)]);
    for _ in 0..4 {
        sim.step(0);
    }
    assert_eq!(sim.current, Some(0));
    let (p, context) = (sim.p, sim.tasks[1].context);
    assert_eq!(set(&mut sim.rig, p, context, 0, MS, 10 * MS), OK);
    for _ in 0..2 {
        sim.step(0);
    }
    assert_eq!(sim.current, Some(1));
}

/// Moving a context that has had some of its period does not give its budget
/// again on the other core: its new period starts at the zero-lag time.
#[test]
fn a_moved_context_waits_for_its_zero_lag_time() {
    let mut sim = Sim::new(&[spinner(0, 4 * MS, 10 * MS, 0)]);
    let start = sim.rig.world.now();
    for _ in 0..MS / TICK {
        sim.step(0);
    }
    let (p, context, t) = (sim.p, sim.tasks[0].context, sim.tasks[0].t);
    let used = sim.account(0).1;
    assert_eq!(sim.rig.call8(p, call::CONTEXT_SET, [context, 0, 0, 4 * MS, 10 * MS, 0, 0, 0]), OK);
    // Its old core charges what had not been, and then it is known.
    sim.step(0);
    let account = sim.rig.scheduler.account_of(t);
    assert_eq!((account.left(), account.deadline()), (0, start + used * 10 / 4));
}

fn spinner(level: u64, budget: u64, period: u64, start: u64) -> Program {
    Program { level, budget, period, start, work: 0, sleep: 0 }
}

/// Runs for `ms` and answers the periods missed.
fn missed(wanted: &[Program], ms: u64) -> Vec<u64> {
    let mut sim = Sim::new(wanted);
    assert_eq!(sim.tasks.len(), wanted.len(), "all admitted");
    for _ in 0..ms * MS / TICK {
        sim.step(0);
    }
    sim.misses()
}

/// Earliest deadline first: a long reservation that began first gives way to
/// a short one, which any other order makes wait past its deadline.
#[test]
fn the_earliest_deadline_runs_first() {
    let long = spinner(0, 30 * MS, 60 * MS, 0);
    let short = spinner(0, 3 * MS, 10 * MS, MS);
    assert_eq!(missed(&[long, short], 200), [0, 0]);
}

/// The wake rule. `early` is due 10 ms after it starts and sleeps at once; it
/// wakes 4 ms before that with all its budget. Kept, deadline and budget would
/// have it run its budget now and again as the next period begins, and `late`,
/// which wakes with it and whose deadline is after both, would miss. With the
/// rule `early` is due a whole period from its wake.
#[test]
fn a_thread_that_wakes_late_does_not_run_two_budgets_together() {
    // Sleeps after its first tick, for 6 ms.
    let early = Program {
        level: 0,
        budget: 4 * MS,
        period: 10 * MS,
        start: 0,
        work: TICK,
        sleep: 6 * MS - TICK,
    };
    let late = spinner(0, 7 * MS + MS / 2, 15 * MS, 6 * MS);
    let mut sim = Sim::new(&[early, late]);
    assert_eq!(sim.tasks.len(), 2, "both admitted");
    sim.step(0);
    // From here it spins.
    sim.tasks[0].program.work = 0;
    for _ in 0..25 * MS / TICK {
        sim.step(0);
    }
    assert_eq!(sim.misses(), [0, 0]);
}

/// The band is above every reservation, by level, and a reservation above
/// best effort: what a core takes, in order.
#[test]
fn the_band_runs_before_any_deadline_and_by_level() {
    assert!(Rank::band(1) > Rank::deadline(0));
    assert!(Rank::band(2) > Rank::band(1));
    assert!(Rank::deadline(1) > Rank::deadline(2));
    assert!(Rank::deadline(NEVER) > Rank::BEST_EFFORT);
    let mut sim = Sim::new(&[
        spinner(0, MS, 32 * MS, 0),
        spinner(1, MS, 16 * MS, 0),
        spinner(2, MS, 32 * MS, 0),
    ]);
    assert_eq!(sim.tasks.len(), 3);
    let mut order = Vec::new();
    for _ in 0..3 * MS / TICK {
        sim.step(0);
        if order.last() != sim.current.as_ref() {
            order.extend(sim.current);
        }
    }
    assert_eq!(order, [2, 1, 0]);
}

/// A reservation woken or started with an earlier deadline than the one that
/// runs is queued above it, and its core interrupted.
#[test]
fn a_reservation_is_queued_at_its_deadline() {
    let mut sim = Sim::new(&[spinner(0, MS, 20 * MS, 0), spinner(0, MS, 5 * MS, 0)]);
    let at = sim.rig.world.now();
    let caps = [sim.tasks[0].cap, sim.tasks[1].cap];
    for cap in caps {
        sim.rig.ok(sim.p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    }
    let ranks: Vec<Rank> = sim.tasks.iter().map(|task| sim.rig.scheduler.rank_of(task.t)).collect();
    assert_eq!(ranks, [Rank::deadline(at + 20 * MS), Rank::deadline(at + 5 * MS)]);
    for task in &sim.tasks {
        let placement = sim.rig.scheduler.placement(task.t);
        assert!(placement.reserved && placement.priority == 0 && placement.core == Some(1));
    }
}

/// A level 0 context is a reservation: it needs no ceiling, and a share that
/// covers it, without which a sandbox could fill a core.
#[test]
fn a_reservation_needs_a_share_and_no_level() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, crate::cap::rights::SPEND.into()]);
    rig.ok(p, call::DOMAIN_GIVE, [child, child, 0, crate::cap::rights::CONTROL.into()]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let q = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| rig.alive(t) && t != p)
        .expect("the child's thread");
    let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, q, sc, 0, MS, 10 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(rig.scheduler.load_of(1), crate::admit::CoreLoad::EMPTY);
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, 110_000, 0]);
    assert_eq!(set(&mut rig, q, sc, 1, MS, 10 * MS), failed(status::NOT_PERMITTED), "no level");
    assert_eq!(set(&mut rig, q, sc, 0, 2 * MS, 10 * MS), failed(status::NOT_ADMITTED), "past it");
    assert_eq!(set(&mut rig, q, sc, 0, MS, 10 * MS), OK);
    // Set by the parent, the parent pays, whichever domain's thread it runs.
    let own = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, own, 0, 2 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [own, cap, 0, 0]);
    assert!(rig.scheduler.placement(q).reserved);
    rig.check();
}

/// A ready reservation given new numbers, or moved, is queued by the
/// deadline it then has.
#[test]
fn new_numbers_rank_a_queued_reservation_anew() {
    let mut sim = Sim::new(&[spinner(0, 4 * MS, 10 * MS, 0)]);
    let (cap, context, t) = (sim.tasks[0].cap, sim.tasks[0].context, sim.tasks[0].t);
    let at = sim.rig.world.now();
    sim.rig.ok(sim.p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    sim.rig.world.take_enqueued();
    // 5 ms on, 4 ms left in 5 is more than 4 in 10: a new period.
    sim.rig.world.advance(5 * MS);
    assert_eq!(sim.rig.scheduler.rank_of(t), Rank::deadline(at + 10 * MS));
    assert_eq!(set(&mut sim.rig, sim.p, context, 0, 4 * MS, 11 * MS), OK);
    assert_eq!(sim.rig.scheduler.rank_of(t), Rank::deadline(at + 5 * MS + 11 * MS));
}

impl Sim {
    /// The thread of task `n` gets a new context of these numbers, if one is
    /// admitted: its old one is deleted by another thread first. False if
    /// refused, and the task has none until the next try.
    fn replace_context(&mut self, n: usize, budget: u64, period: u64) -> bool {
        let p = self.p;
        if self.tasks[n].context != NO_SLOT {
            self.rig.ok(p, call::DELETE, [self.tasks[n].context, 0, 0, 0]);
            self.tasks[n].context = NO_SLOT;
        }
        let context = self.rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        if set(&mut self.rig, p, context, 0, budget, period) != OK {
            self.rig.ok(p, call::DELETE, [context, 0, 0, 0]);
            return false;
        }
        self.rig.ok(p, call::CONTEXT_BIND, [context, self.tasks[n].cap, 0, 0]);
        self.tasks[n].context = context;
        true
    }

    /// What `CONTEXT_INFO` says is left of task `n`'s budget.
    fn left(&mut self, n: usize) -> u64 {
        let context = self.tasks[n].context;
        self.rig.ok(self.p, call::CONTEXT_INFO, [context, 0, 0, 0]);
        self.rig.answer(self.p)[7]
    }
}

/// Deleting a context that ran ahead of its rate and making another gives no
/// more than the rate: a neighbour on the core misses nothing.
#[test]
fn replacing_a_context_that_ran_ahead_takes_nothing_from_a_neighbour() {
    let x = spinner(0, 4 * MS, 9 * MS, 0);
    let victim = spinner(0, 4 * MS, 10 * MS, 0);
    let mut sim = Sim::new(&[x, victim]);
    assert_eq!(sim.tasks.len(), 2, "both admitted");
    let mut next = [(7 * MS / 4, 4 * MS), (4 * MS, 9 * MS)].into_iter().cycle();
    let mut wanted = next.next().expect("a pair");
    for _ in 0..200 * MS / TICK {
        sim.step(0);
        if sim.current != Some(0) {
            continue;
        }
        if sim.tasks[0].context == NO_SLOT || sim.left(0) <= 2 * TICK {
            if sim.replace_context(0, wanted.0, wanted.1) {
                wanted = next.next().expect("a pair");
            }
        }
    }
    assert_eq!(sim.account(1).0, 0, "the neighbour missed periods");
}

/// A rate of a quarter to 55% of a core, in a period of 3 to 14 ms.
fn large() -> impl Strategy<Value = (u64, u64)> {
    (3..15u64, 25..56u64).prop_map(|(period, part)| (period * MS * part / 100 / TICK * TICK, period * MS))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 128 }))]

    /// A context replaced or given new numbers again and again, each time it
    /// has all but used its budget, takes no more than it is admitted for: a
    /// neighbour that never sleeps misses no period. This fails if an old
    /// rate is let go before its zero-lag time.
    #[test]
    fn a_neighbour_of_a_context_that_is_changed_misses_nothing(
        first in large(),
        neighbour in large(),
        then in prop::collection::vec((large(), any::<bool>()), 1..4),
    ) {
        let x = spinner(0, first.0, first.1, 0);
        let mut sim = Sim::new(&[x, spinner(0, neighbour.0, neighbour.1, 0)]);
        prop_assume!(sim.tasks.len() == 2);
        let back = (first, true);
        let mut next = then.iter().chain([&back]).copied().cycle();
        let mut wanted = next.next().expect("one");
        let ticks: u64 = if cfg!(miri) { 100 } else { 150 * MS / TICK };
        for _ in 0..ticks {
            sim.step(0);
            if sim.current != Some(0) {
                continue;
            }
            if sim.tasks[0].context == NO_SLOT || sim.left(0) <= 2 * TICK {
                let ((budget, period), replace) = wanted;
                let done = if replace || sim.tasks[0].context == NO_SLOT {
                    sim.replace_context(0, budget, period)
                } else {
                    let context = sim.tasks[0].context;
                    set(&mut sim.rig, sim.p, context, 0, budget, period) == OK
                };
                // Refused, it is asked again at the next chance, or given up.
                if done || sim.tasks[0].context != NO_SLOT {
                    wanted = next.next().expect("one");
                }
            }
        }
        prop_assert_eq!(sim.account(1).0, 0, "{:?} {:?} {:?}", first, neighbour, then);
    }
}

/// A change to a lower rate does not let another be admitted beside the old
/// budget that is still to be had: whoever is admitted gets its own.
#[test]
fn lowering_a_rate_promises_the_room_to_nobody_before_it_is_free() {
    let mut sim = Sim::new(&[spinner(0, 8 * MS, 16 * MS, 0)]);
    for _ in 0..4 {
        sim.step(0);
    }
    let a = sim.tasks[0].context;
    assert_eq!(set(&mut sim.rig, sim.p, a, 0, 8 * MS, 1000 * MS), OK);
    let p = sim.p;
    let b = sim.rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    if set(&mut sim.rig, p, b, 0, 12 * MS, 16 * MS) != OK {
        return;
    }
    let cap = sim.rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    let object = sim.rig.object_in(p, cap).expect("a capability");
    let Some(&Object::Thread { slot: t, .. }) = sim.rig.scheduler.global().objects.get(object) else {
        panic!("not a thread")
    };
    sim.rig.ok(p, call::CONTEXT_BIND, [b, cap, 0, 0]);
    let wake = sim.rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
    let id = sim.rig.scheduler.id(t);
    let program = spinner(0, 12 * MS, 16 * MS, 0);
    sim.tasks.push(Task { program, t, id, cap, context: b, wake, started: false, asleep: None, left: 0, ran: 0, released: 0, of: None, calls: None, serves: 0, called: false });
    // B's first period, which begins as it is bound: it gets its budget.
    for _ in 0..16 * MS / TICK {
        sim.step(0);
    }
    let got = sim.tasks[1].ran;
    assert!(got >= 12 * MS - TICK, "B was admitted and got {got} by its first deadline");
}

/// A new, shorter period counts from the moment the old budget is paid for
/// (its zero-lag time), not from the end of the old period.
#[test]
fn a_shorter_period_is_served_from_the_zero_lag_time() {
    let mut sim = Sim::new(&[spinner(0, 400 * MS, 1000 * MS, 0)]);
    for _ in 0..100 * MS / TICK {
        sim.step(0);
    }
    let a = sim.tasks[0].context;
    let used = sim.account(0).1;
    assert_eq!(set(&mut sim.rig, sim.p, a, 0, 4 * MS, 10 * MS), OK);
    // 100 ms of 400 in 1000 are paid for 250 ms after the period began.
    let ran = sim.tasks[0].ran;
    for _ in 0..(used * 1000 / 400 - used + 40 * MS) / TICK {
        sim.step(0);
    }
    let got = sim.tasks[0].ran - ran;
    assert!(got >= 12 * MS && got <= 20 * MS, "ran {got} in the 40 ms after it was due");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 256 }))]

    /// `docs/realtime.md` 9: a thread whose job is done for it by servers of
    /// its own, on its context, meets the deadlines it would have met doing
    /// it itself, whatever else is admitted; and they and it get no more than
    /// its budgets between them.
    #[test]
    fn every_job_done_by_a_server_on_the_loan_meets_its_deadline(
        wanted in prop::collection::vec((sporadic(), 0..3usize), 1..7),
        seed in any::<u64>(),
        holds in any::<bool>(),
    ) {
        let mut programs: Vec<Program> = wanted.iter().map(|w| w.0).collect();
        spare_for_a_hold(&mut programs, holds);
        let mut sim = Sim::new(&programs);
        let mut served = 0;
        // Which of `wanted` admission let in, in order.
        let mut from = 0;
        for client in 0..sim.tasks.len() {
            if sim.tasks[client].of.is_some() {
                break;
            }
            let program = sim.tasks[client].program;
            let found = from + wanted[from..].iter().position(|w| {
                (w.0.budget, w.0.period, w.0.level, w.0.start) == (program.budget, program.period, program.level, program.start)
            }).expect("admitted");
            from = found + 1;
            // A call or an answer that a hold delays costs the ticks of
            // the hold, two at most: a job is given to servers only if its
            // budget has that to spare for each, beside what every job keeps
            // spare, else the job may rightly be late.
            let depth = wanted[found].1 as u64;
            let ticks = program.work.max((2 * depth + 1) * TICK)
                + 4 * depth * TICK
                + if holds { 2 * TICK } else { 0 };
            if program.work != 0 && depth != 0 && ticks <= program.budget {
                served += u32::from(sim.serve(client, wanted[found].1));
            }
        }
        let mut random = Random(seed | 1);
        let ticks: u64 = if cfg!(miri) { 100 } else { 2000 };
        let first = sim.rig.world.now();
        for _ in 0..ticks {
            let begin = if holds && random.below(4) == 0 { 1 + random.below(2) } else { 0 };
            sim.step(begin);
            sim.rig.scheduler.check_loans();
        }
        let now = sim.rig.world.now();
        if std::env::var_os("SERVED").is_some() {
            eprintln!("SERVED {served}");
        }
        prop_assert_eq!(&sim.late, &vec![], "{:?}", wanted);
        // Nor is a job still unanswered past its deadline.
        for task in sim.tasks.iter().filter(|task| task.of.is_none()) {
            let Program { work, budget, period, sleep, .. } = task.program;
            if task.started && task.asleep.is_none() && work != 0 && work <= budget && sleep >= period {
                prop_assert!(now - task.released <= period + 5 * TICK, "{:?} never ended its job", wanted);
            }
        }
        for (n, task) in sim.tasks.iter().enumerate().filter(|(_, task)| task.of.is_none()) {
            let Program { budget, period, start, .. } = task.program;
            let whole = (now - first).saturating_sub(start) / period;
            let ran: u64 = sim.tasks.iter().enumerate()
                .filter(|(m, other)| *m == n || other.of == Some(n))
                .map(|(_, other)| other.ran)
                .sum();
            prop_assert!(ran <= budget * (whole + 3), "{:?} ran {}", task.program, ran);
        }
    }
}
