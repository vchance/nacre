//! CPU budgets as the scheduler keeps them (`docs/realtime.md` 7a): a thread
//! out of budget is set aside until its next period, wherever it is found to
//! be out, and comes back by `replenish`; what its context counts and
//! signals; and what unbinding, setting and ending do to one set aside.
//!
//! The tests stand for the cores: they take a thread from the fake queue,
//! `admit` it, let the fake clock pass, `charge` it and give it up, as
//! `kernel/src/process.rs` does.

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::queue::Rank;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, NO_SLOT, NONE, Placement, ThreadId, Yielded, call, kind, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const BUDGET: usize = 300;
const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
/// The budget and period of the tests' contexts.
const Q: u64 = 2 * MS;
const T: u64 = 10 * MS;

/// A machine of four cores and a domain with one thread, `p`, which the
/// kernel started, so with the highest ceiling.
fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    rig.scheduler.set_cores(4);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

/// A stopped thread of `p`'s domain: its capability's slot and its own.
fn thread(rig: &mut Rig, p: usize) -> (u64, usize) {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    let object = rig.object_in(p, slot).expect("a capability");
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    (slot, t)
}

fn set(rig: &mut Rig, p: usize, sc: u64, priority: u64, core: u64, budget: u64, period: u64) -> super::harness::Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, priority, core, budget, period, 0, 0, 0])
}

/// A context at priority 5 on core 1 with the tests' budget.
fn context(rig: &mut Rig, p: usize) -> u64 {
    let slot = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(rig, p, slot, 5, 1, Q, T), super::harness::Outcome::Reply([status::OK, 0, 0]));
    slot
}

/// What `CONTEXT_INFO` says: overruns, misses, used, periods, budget,
/// period, left.
fn info(rig: &mut Rig, p: usize, sc: u64) -> [u64; 7] {
    rig.ok(p, call::CONTEXT_INFO, [sc, 0, 0, 0]);
    let a = rig.answer(p);
    [a[1], a[2], a[3], a[4], a[5], a[6], a[7]]
}

/// A thread bound to a context of the tests' budget, started, and taken up
/// by core 1: its capability, slot and id, the context, and when its first
/// period ends.
fn running(rig: &mut Rig, p: usize) -> (u64, usize, ThreadId, u64, u64) {
    let (cap, t) = thread(rig, p);
    let sc = context(rig, p);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    let deadline = rig.world.now() + T;
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    take_up(rig, id);
    (cap, t, id, sc, deadline)
}

/// Core 1 takes `id` from its queue; the test keeps no registers.
fn take_up(rig: &mut Rig, id: ThreadId) {
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
}

/// Core 1 lets the clock pass with `id` running, charges it, and answers its
/// next event.
fn run_for(rig: &mut Rig, id: ThreadId, ns: u64) -> u64 {
    rig.world.advance(ns);
    rig.scheduler.charge(id, rig.world.now(), ns)
}

/// Core 1 gives `id` up, as at the end of a slice.
fn give_up(rig: &mut Rig, id: ThreadId) -> Yielded {
    let run = crate::scheduler::Run {
        thread: id.slot,
        generation: id.generation,
        domain: rig.scheduler.domain_of(id.slot),
        root: 0,
        context: crate::fake::FakeContext::default(),
    };
    assert!(rig.scheduler.let_go(run));
    rig.world.set_core(1);
    let yielded = rig.scheduler.yielded(id, 1);
    rig.world.set_core(0);
    yielded
}

#[test]
fn a_thread_out_of_budget_is_set_aside_until_its_next_period() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    rig.world.take_enqueued();
    assert_eq!(rig.scheduler.charge(id, rig.world.now(), 0), rig.world.now() + Q);
    let event = run_for(&mut rig, id, MS);
    assert_eq!(event, rig.world.now() + MS, "half of it left");
    // Given up with budget left: back on its queue.
    assert_eq!(give_up(&mut rig, id), Yielded::Queue { core: 1, rank: Rank::band(5) });
    assert!(rig.scheduler.admit(id, 1).is_some());
    // The rest of it, and a little the core could not prevent.
    let event = run_for(&mut rig, id, MS + 7);
    assert_eq!(event, rig.world.now(), "out: the core must give it up now");
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    assert!(rig.world.queued().is_empty() && rig.world.take_enqueued().is_empty());
    assert!(rig.scheduler.has_throttled());
    assert_eq!(rig.scheduler.next_replenishment(1), Some(deadline));
    assert_eq!(rig.scheduler.next_replenishment(0), None);
    assert!(rig.world.take_kicks().is_empty(), "its own core set it aside");
    // Nothing runs and nothing is queued, but the machine is not stuck.
    assert!(!rig.scheduler.end_if_stuck(|| true, format_args!("stuck")));
    assert_eq!(info(&mut rig, p, sc), [1, 0, Q + 7, 1, Q, T, 0]);
    // Not before its period ends, even on an idle core.
    rig.world.advance(deadline - rig.world.now() - 1);
    assert!(!rig.scheduler.replenish(1, rig.world.now()));
    assert!(rig.world.queued().is_empty());
    rig.world.advance(1);
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    assert!(!rig.scheduler.has_throttled());
    assert_eq!(rig.scheduler.next_replenishment(1), None);
    // What it ran beyond its budget came out of the new period.
    assert_eq!(info(&mut rig, p, sc), [1, 0, Q + 7, 2, Q, T, Q - 7]);
    assert_eq!(rig.scheduler.metrics().budget_totals(), (1, 0, 1));
    rig.check();
}

#[test]
fn a_period_that_ends_with_budget_left_is_a_miss_if_the_thread_was_ready_throughout() {
    let (mut rig, p, _) = one();
    let (_, _, id, sc, deadline) = running(&mut rig, p);
    // Its first period began before it was started: not counted. It runs
    // half its budget in the second, is preempted, and waits out the rest.
    rig.world.advance(deadline - rig.world.now());
    rig.scheduler.charge(id, rig.world.now(), 0);
    run_for(&mut rig, id, MS);
    assert_eq!(give_up(&mut rig, id), Yielded::Queue { core: 1, rank: Rank::band(5) });
    rig.world.advance(T);
    assert!(rig.scheduler.admit(id, 1).is_some());
    rig.scheduler.charge(id, rig.world.now(), 0);
    let [overruns, misses, used, periods, ..] = info(&mut rig, p, sc);
    assert_eq!((overruns, misses, used, periods), (0, 1, MS, 3));
    assert_eq!(rig.scheduler.metrics().budget_totals(), (0, 1, 0));
    rig.check();
}

#[test]
fn a_thread_woken_out_of_budget_is_set_aside_and_its_overrun_signalled() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    let wake = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
    let over = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
    rig.ok(p, call::CONTEXT_NOTIFY, [sc, over, 4, 0]);
    // It waits, having used all its budget in the call.
    let args = [wake, 0, 0, NEVER, 0, 0, 0, 0];
    let after = rig.scheduler.finish(
        id,
        crate::fake::FakeContext::default(),
        Event::Syscall { number: call::WAIT, args },
        1,
    );
    assert!(matches!(after, After::Stop));
    run_for(&mut rig, id, Q);
    assert!(rig.scheduler.park(id).is_none());
    rig.world.take_enqueued();
    rig.world.take_kicks();
    // Woken from core 0: not queued, and core 1 is told when it is due.
    rig.ok(p, call::SIGNAL, [wake, 0, 0, 0]);
    assert!(rig.world.take_enqueued().is_empty());
    assert_eq!(rig.world.take_kicks(), [1]);
    assert_eq!(rig.scheduler.next_replenishment(1), Some(deadline));
    assert_eq!(info(&mut rig, p, sc)[0], 1);
    // The overrun is signalled by the next core that passes, with no lock.
    assert_eq!(
        rig.call8(p, call::WAIT, [over, 0, 0, rig.world.now(), 0, 0, 0, 0]),
        failed(status::TIMED_OUT)
    );
    assert!(!rig.scheduler.replenish(0, rig.world.now()));
    assert_eq!(rig.ok(p, call::WAIT, [over, 0, 0, 0])[1], 4);
    rig.world.advance(T);
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    // Unbound: no more signals, and the notification is let go.
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    rig.ok(p, call::DELETE, [over, 0, 0, 0]);
    rig.ok(p, call::DELETE, [wake, 0, 0, 0]);
    rig.check();
}

#[test]
fn what_ends_a_budget_puts_a_thread_set_aside_back() {
    // Unbinding, and deleting the context. (A budget cannot be taken away
    // since ABI 5.0.)
    for how in 0..2 {
        let (mut rig, p, _) = one();
        let (_, t, id, sc, _) = running(&mut rig, p);
        run_for(&mut rig, id, Q);
        assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
        rig.world.take_enqueued();
        let expect = match how {
            0 => {
                rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
                (t, 1, 0)
            }
            _ => {
                rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
                (t, 1, 0)
            }
        };
        assert_eq!(rig.world.take_enqueued(), [expect], "{how}");
        assert!(!rig.scheduler.has_throttled());
        // Its time comes and nothing is put back twice.
        rig.world.advance(T);
        assert!(!rig.scheduler.replenish(1, rig.world.now()));
        assert_eq!(rig.world.queued().len(), 1);
        assert_eq!(rig.scheduler.charge(id, rig.world.now(), MS), NEVER, "no budget now");
        rig.check();
    }
}

#[test]
fn a_thread_set_aside_can_be_stopped_and_its_slot_starts_clean() {
    let (mut rig, p, _) = one();
    let (cap, t, id, sc, _) = running(&mut rig, p);
    run_for(&mut rig, id, Q);
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    rig.ok(p, call::THREAD_STOP, [cap, 0, 0, 0]);
    assert!(!rig.scheduler.has_throttled());
    assert!(!rig.alive(t));
    rig.world.advance(T);
    assert!(!rig.scheduler.replenish(1, rig.world.now()));
    assert!(rig.world.queued().is_empty());
    // The context is free, and remembers that its period was used.
    let (next, t2) = thread(&mut rig, p);
    assert_eq!(t2, t);
    assert_eq!(rig.scheduler.placement(t2), Placement::default());
    assert_eq!(rig.scheduler.charge(rig.scheduler.id(t2), rig.world.now(), MS), NEVER);
    rig.ok(p, call::CONTEXT_BIND, [sc, next, 0, 0]);
    assert_eq!(info(&mut rig, p, sc)[6], Q, "that period is over");
    rig.check();
}

#[test]
fn unbinding_and_binding_again_gives_no_second_budget_in_a_period() {
    let (mut rig, p, _) = one();
    let (cap, t, id, sc, deadline) = running(&mut rig, p);
    run_for(&mut rig, id, MS);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(info(&mut rig, p, sc), [0, 0, 0, 0, Q, T, 0], "what is left is given up");
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(info(&mut rig, p, sc)[6], 0);
    // The core that holds it finds it out of budget at its next charge.
    assert_eq!(rig.world.take_reschedules(), [1, 1, 1]);
    assert_eq!(rig.scheduler.charge(id, rig.world.now(), 0), rig.world.now());
    rig.world.take_enqueued();
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    assert_eq!(rig.scheduler.next_replenishment(1), Some(deadline));
    rig.world.advance(deadline - rig.world.now());
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    assert_eq!(info(&mut rig, p, sc)[6], Q);
    rig.check();
}

#[test]
fn a_new_budget_takes_effect_at_the_zero_lag_time() {
    let (mut rig, p, _) = one();
    let (_, _, id, sc, deadline) = running(&mut rig, p);
    let start = deadline - T;
    run_for(&mut rig, id, MS);
    // Refused while both would not fit: the old stays counted till its
    // zero-lag time beside the new.
    assert_eq!(set(&mut rig, p, sc, 5, 1, 4 * MS, 20 * MS), failed(status::NOT_ADMITTED));
    rig.world.take_reschedules();
    assert_eq!(set(&mut rig, p, sc, 5, 1, MS, 20 * MS), super::harness::Outcome::Reply([status::OK, 0, 0]));
    assert_eq!(rig.world.take_reschedules(), [1], "its core looks again");
    // Its core may have time not yet charged: until it says, the period's end.
    assert_eq!(info(&mut rig, p, sc), [0, 0, MS, 1, MS, 20 * MS, 0]);
    assert_eq!(rig.scheduler.account_of(id.slot).deadline(), deadline);
    // It says: 1 ms of 2 in 10 is paid for at 5 ms.
    let event = run_for(&mut rig, id, 0);
    assert_eq!(event, rig.world.now());
    assert_eq!(rig.scheduler.account_of(id.slot).deadline(), start + 5 * MS);
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    rig.world.advance(start + 5 * MS - rig.world.now());
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(info(&mut rig, p, sc), [1, 0, MS, 2, MS, 20 * MS, MS]);
    assert_eq!(rig.scheduler.account_of(id.slot).deadline(), start + 25 * MS);
    rig.check();
}

#[test]
fn a_replenishment_follows_a_thread_to_its_new_core() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    run_for(&mut rig, id, Q);
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    rig.world.take_kicks();
    assert_eq!(set(&mut rig, p, sc, 5, 3, Q, T), super::harness::Outcome::Reply([status::OK, 0, 0]));
    assert_eq!(rig.scheduler.next_replenishment(3), Some(deadline));
    assert_eq!(rig.world.take_kicks(), [3]);
    rig.world.advance(T);
    rig.world.take_enqueued();
    // Whichever core's time comes first puts it back, on its own core.
    assert!(rig.scheduler.replenish(3, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 3, 5)]);
    assert!(!rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.queued().len(), 1);
    rig.check();
}

#[test]
fn what_setting_a_budget_and_a_notification_refuse() {
    let (mut rig, p, _) = one();
    let (cap, _) = thread(&mut rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    let min = abi::sched::PERIOD_MIN_NS;
    let max = abi::sched::PERIOD_MAX_NS;
    let small = abi::sched::BUDGET_MIN_NS;
    for (budget, period) in [
        (small, 0),
        (0, min),
        (small, min - 1),
        (small - 1, min),
        (min + 1, min),
        (small, max + 1),
        (u64::MAX, u64::MAX),
        (1 << 32, 1 << 32),
    ] {
        assert_eq!(set(&mut rig, p, sc, 1, 0, budget, period), failed(status::INVALID), "{budget} {period}");
    }
    // What a core can promise (`tests/admission.rs` has what it cannot).
    for (budget, period) in [(small, min), (min / 4, min), (max / 4, max), (small, max)] {
        assert_eq!(
            set(&mut rig, p, sc, 1, 0, budget, period),
            super::harness::Outcome::Reply([status::OK, 0, 0]),
            "{budget} {period}"
        );
        assert_eq!(info(&mut rig, p, sc), [0, 0, 0, 0, budget, period, budget]);
    }
    // A notification is bound to a bound context only, with bits its
    // capability allows.
    let n = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, n, 1, 0]), failed(status::INVALID));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, n, 0, 0]), failed(status::INVALID));
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, sc, 1, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [n, n, 1, 0]), failed(status::NO_CAPABILITY));
    let badged = rig.ok(p, call::DERIVE, [n, rights::SIGNAL, 2, 0])[1];
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, badged, 1, 0]), failed(status::NOT_PERMITTED));
    let waiting = rig.ok(p, call::DERIVE, [n, rights::WAIT, 0, 0])[1];
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, waiting, 1, 0]), failed(status::NOT_PERMITTED));
    let reader = rig.ok(p, call::DERIVE, [sc, 0, 0, 0])[1];
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [reader, n, 1, 0]), failed(status::NOT_PERMITTED));
    rig.ok(p, call::CONTEXT_NOTIFY, [sc, badged, 2, 0]);
    rig.ok(p, call::CONTEXT_NOTIFY, [sc, n, 1, 0]);
    rig.ok(p, call::CONTEXT_NOTIFY, [sc, NONE, 0, 0]);
    // Any capability reads the account; none but `CONTROL` sets it.
    assert_eq!(info(&mut rig, p, reader)[4], small);
    assert_eq!(set(&mut rig, p, reader, 1, 0, small, min), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::CONTEXT_INFO, [n, 0, 0, 0]), failed(status::NO_CAPABILITY));
    rig.check();
}

#[test]
fn a_destroyed_notification_is_signalled_no_more() {
    let (mut rig, p, _) = one();
    let (_, _, id, sc, _) = running(&mut rig, p);
    let child = rig.ok(p, call::SPLIT, [B, 8, 0, 0])[1];
    let n = rig.ok(p, call::CREATE, [child, kind::NOTIFICATION, 0, 0])[1];
    rig.ok(p, call::CONTEXT_NOTIFY, [sc, n, 1, 0]);
    rig.ok(p, call::DESTROY, [child, 0, 0, 0]);
    // Its slot is free for another, which an overrun must not signal.
    let other = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
    run_for(&mut rig, id, Q);
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    assert_eq!(
        rig.call8(p, call::WAIT, [other, 0, 0, rig.world.now(), 0, 0, 0, 0]),
        failed(status::TIMED_OUT)
    );
    rig.check();
}

#[test]
fn started_threads_go_to_the_cores_in_turn() {
    let (mut rig, p, _) = one();
    rig.world.take_enqueued();
    let mut cores = Vec::new();
    for _ in 0..6 {
        let (cap, t) = thread(&mut rig, p);
        rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let queued = rig.world.take_enqueued();
        assert_eq!(queued.len(), 1);
        assert_eq!((queued[0].0, queued[0].2), (t, 0));
        cores.push(queued[0].1);
    }
    assert_eq!(cores, [0, 1, 2, 3, 0, 1]);
}

#[test]
fn a_thread_that_ran_far_past_its_budget_waits_until_it_has_paid() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    // Its core could not stop it for two budgets and a half beyond its own.
    run_for(&mut rig, id, Q + 2 * Q + Q / 2);
    rig.world.take_enqueued();
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    // The next two periods' budgets go to the debt: it stays set aside, and
    // its core is told of the period after each.
    for k in 0..2 {
        rig.world.advance(deadline + k * T - rig.world.now());
        assert!(!rig.scheduler.replenish(1, rig.world.now()));
        assert!(rig.world.take_enqueued().is_empty());
        assert_eq!(rig.scheduler.next_replenishment(1), Some(deadline + (k + 1) * T));
    }
    rig.world.advance(T);
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    // Half a budget in the third, and one overrun counted for it all.
    assert_eq!(info(&mut rig, p, sc), [1, 0, 3 * Q + Q / 2, 4, Q, T, Q / 2]);
    rig.check();
}

/// The hosted matrix found this on six machines (2026-12-16): a context
/// whose account had counted a missed period was unbound, the account went
/// back to nothing, and the count of new misses was taken as a difference
/// below zero.
#[test]
fn unbinding_a_context_that_has_missed_periods_counts_no_miss_and_does_not_fail() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    // Ready for a whole period, and not run in it: one miss.
    rig.world.advance(deadline - rig.world.now());
    rig.scheduler.charge(id, rig.world.now(), 0);
    run_for(&mut rig, id, MS);
    assert_eq!(give_up(&mut rig, id), Yielded::Queue { core: 1, rank: Rank::band(5) });
    rig.world.advance(T);
    assert!(rig.scheduler.admit(id, 1).is_some());
    rig.scheduler.charge(id, rig.world.now(), 0);
    assert_eq!(info(&mut rig, p, sc)[1], 1);
    assert_eq!(rig.scheduler.metrics().budget_totals().1, 1);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(rig.scheduler.metrics().budget_totals().1, 1, "no new miss");
    assert_eq!(rig.scheduler.account_of(t), crate::reserve::Account::NONE);
    rig.check();
}

/// The hang of the hosted matrix (2026-12-16, four machines): the reserve
/// test reads `CONTEXT_INFO` and unbinds while its thread is set aside. If
/// the period had ended and the thread's core had not yet put it back, the
/// look began the new period in the account, which then no longer said
/// "set aside": the core's replenishment passed the thread by, the unbind
/// found nothing to release, and the thread was on no queue for good.
#[test]
fn looking_at_an_account_after_its_period_ended_does_not_lose_the_thread_set_aside() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    run_for(&mut rig, id, Q);
    rig.world.take_enqueued();
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    // The period ends; the core is late, and another looks first.
    rig.world.advance(deadline + 3 - rig.world.now());
    assert_eq!(info(&mut rig, p, sc), [1, 0, Q, 2, Q, T, Q]);
    assert!(rig.scheduler.has_throttled(), "still set aside: nobody queued it");
    assert!(rig.world.take_enqueued().is_empty());
    assert!(rig.scheduler.replenish(1, rig.world.now()));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    assert!(!rig.scheduler.has_throttled());
    rig.check();
}

/// The same, put back by the unbind, as the test program does it.
#[test]
fn unbinding_after_such_a_look_queues_the_thread() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    run_for(&mut rig, id, Q);
    rig.world.take_enqueued();
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    rig.world.advance(deadline + 3 - rig.world.now());
    info(&mut rig, p, sc);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 0)], "best-effort, on the core it last ran on");
    assert!(!rig.scheduler.has_throttled());
    // The replenishment that was due finds nothing to do.
    assert!(!rig.scheduler.replenish(1, rig.world.now()));
    assert!(rig.world.take_enqueued().is_empty());
    rig.check();
}

/// The same, put back by a new budget.
#[test]
fn a_new_budget_after_such_a_look_queues_the_thread() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc, deadline) = running(&mut rig, p);
    run_for(&mut rig, id, Q);
    rig.world.take_enqueued();
    assert_eq!(give_up(&mut rig, id), Yielded::Throttled);
    rig.world.advance(deadline + 3 - rig.world.now());
    info(&mut rig, p, sc);
    assert_eq!(set(&mut rig, p, sc, 5, 1, Q / 2, T), Outcome::Reply([status::OK, 0, 0]));
    assert_eq!(rig.world.take_enqueued(), [(t, 1, 5)]);
    assert!(!rig.scheduler.has_throttled());
    rig.check();
}
