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
}

struct Sim {
    rig: Rig,
    p: usize,
    queues: RunQueues<'static, usize, 64>,
    tasks: Vec<Task>,
    current: Option<usize>,
    /// Ticks for which the core cannot switch.
    held: u64,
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
        let task = &mut self.tasks[n];
        task.asleep = Some(until);
        task.left = task.program.work;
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
                self.rig.ok(self.p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
            } else if task.asleep.is_some_and(|until| now >= until) {
                self.tasks[n].asleep = None;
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
        let sleeps = task.program.work != 0 && {
            task.left = task.left.saturating_sub(TICK);
            task.left == 0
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
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, 100_000, 0]);
    assert_eq!(set(&mut rig, q, sc, 1, MS, 10 * MS), failed(status::NOT_PERMITTED), "no level");
    assert_eq!(set(&mut rig, q, sc, 0, 2 * MS, 10 * MS), failed(status::NOT_ADMITTED), "past it");
    assert_eq!(set(&mut rig, q, sc, 0, MS, 10 * MS), OK);
    // The thread's domain pays when a context is bound, whoever made it.
    let own = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, own, 0, 2 * MS, 10 * MS), OK);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [own, cap, 0, 0]), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, p, own, 0, MS / 2, 10 * MS), OK);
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
