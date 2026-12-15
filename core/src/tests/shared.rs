//! `ALLOCATE`, `CREATE` and `SPLIT` hold the world lock shared (stage 3 of
//! `docs/locking.md`). The same calls under the lock exclusively
//! (`Scheduler::set_shared_calls`) are the model: for any sequence of calls the
//! two give the same answers and leave the same books.

use proptest::prelude::*;

use super::harness::{Outcome, Rig};
use crate::scheduler::{BUDGET_SLOT, call, kind};

const B: u64 = BUDGET_SLOT as u64;


/// A call on the first program's budget, or on what it made.
#[derive(Clone, Debug)]
enum Op {
    Split(u64, u64),
    Create(u64, u64),
    Allocate(u64, u64),
    Delete(u64),
    Destroy(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0u64..8, 0u64..300).prop_map(|(s, n)| Op::Split(s, n)),
        (0u64..8, 0u64..6).prop_map(|(s, k)| Op::Create(s, k)),
        (0u64..8, 0u64..40).prop_map(|(s, n)| Op::Allocate(s, n)),
        (0u64..12).prop_map(Op::Delete),
        (1u64..8).prop_map(Op::Destroy),
    ]
}

/// The slot a generated number names: 7 is the program's own budget, the rest
/// are slots that what it makes fills in turn from 0.
fn slot(s: u64) -> u64 {
    if s == 7 { B } else { s }
}

/// What running `ops` on a fresh rig gave, and what was left.
fn run(ops: &[Op], shared: bool) -> (Vec<Outcome>, usize, usize, usize) {
    let mut rig = Rig::new(2048);
    rig.scheduler.set_shared_calls(shared);
    let budget = rig.budget(600);
    let p = rig.spawn(&[], budget);
    let mut answers = Vec::new();
    for op in ops {
        let (number, args) = match *op {
            // Slot 0 is the budget the program was given; the rest are what it made.
            Op::Split(s, n) => (call::SPLIT, [slot(s), n, 0, 0]),
            Op::Create(s, k) => (call::CREATE, [slot(s), k, 0, 0]),
            Op::Allocate(s, n) => (call::ALLOCATE, [slot(s), n, 0, 0]),
            Op::Delete(s) => (call::DELETE, [s, 0, 0, 0]),
            Op::Destroy(s) => (call::DESTROY, [s, 0, 0, 0]),
        };
        let outcome = rig.call(p, number, args);
        if matches!(outcome, Outcome::Blocked) {
            // Only its steps are left.
            rig.finish_work(p);
        }
        answers.push(outcome);
        rig.check();
    }
    (
        answers,
        rig.left(budget),
        rig.frames_used(),
        rig.pool_used(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 96 }))]

    #[test]
    fn the_shared_calls_give_what_the_exclusive_ones_give(
        ops in proptest::collection::vec(op(), 1..if cfg!(miri) { 8 } else { 40 })
    ) {
        let shared = run(&ops, true);
        let exclusive = run(&ops, false);
        prop_assert_eq!(shared, exclusive);
    }
}

/// The generator reaches the calls' successes, not only their refusals.
#[test]
fn a_script_of_shared_calls_is_made_and_answered_as_the_exclusive_form_does() {
    let ops = [
        Op::Split(7, 200),
        Op::Create(0, kind::ENDPOINT),
        Op::Create(7, kind::NOTIFICATION),
        Op::Allocate(0, 20),
        Op::Split(0, 50),
        Op::Delete(2),
        Op::Destroy(0),
    ];
    let (answers, left, frames, pool) = run(&ops, true);
    let oks = answers
        .iter()
        .filter(|a| matches!(a, Outcome::Reply([crate::scheduler::status::OK, ..])))
        .count();
    assert!(oks >= 5, "{answers:?}");
    assert_eq!((answers, left, frames, pool), run(&ops, false));
}

/// The three calls enter the world lock shared and take budget locks, which
/// are counted; the exclusive form is the one that is counted as a slow call.
#[test]
fn the_shared_calls_are_counted_as_shared_entries_and_budget_locks() {
    use crate::metrics::bucket;
    let mut rig = Rig::new(2048);
    let budget = rig.budget(600);
    let p = rig.spawn(&[], budget);
    let slow = rig.scheduler.slow_calls();
    let budget_locks = rig.scheduler.metrics().budget_lock_totals().acquisitions;
    for (number, args) in [
        (call::SPLIT, [B, 100, 0, 0]),
        (call::CREATE, [B, kind::ENDPOINT, 0, 0]),
        (call::ALLOCATE, [B, 3, 0, 0]),
    ] {
        let shared = rig.scheduler.metrics().shared_lock_totals(bucket(number)).acquisitions;
        rig.ok(p, number, args);
        let now = rig.scheduler.metrics().shared_lock_totals(bucket(number)).acquisitions;
        assert!(now > shared, "call {number} did not enter shared");
    }
    assert_eq!(rig.scheduler.slow_calls(), slow, "no exclusive entry");
    assert!(rig.scheduler.metrics().budget_lock_totals().acquisitions >= budget_locks + 3);
    // The exclusive form is not counted as shared, and is a slow call.
    rig.scheduler.set_shared_calls(false);
    let shared = rig.scheduler.metrics().shared_lock_totals(bucket(call::CREATE)).acquisitions;
    rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0]);
    assert_eq!(
        rig.scheduler.metrics().shared_lock_totals(bucket(call::CREATE)).acquisitions,
        shared
    );
    assert_eq!(rig.scheduler.slow_calls(), slow + 1);
}

/// A budget's lock is a leaf: nothing is taken while it is held, and it is
/// taken under every other.
#[test]
fn the_budget_lock_is_the_last_of_the_order() {
    use crate::sync::{SpinLock, rank};
    let (a, b) = (SpinLock::new(0), SpinLock::new(0));
    let _page = a.lock_rank(rank::PAGES | 3);
    let _budget = b.lock_rank(rank::BUDGET);
}

#[test]
#[should_panic(expected = "lock order violated")]
fn nothing_is_taken_under_a_budget_lock() {
    use crate::sync::{SpinLock, rank};
    let (a, b) = (SpinLock::new(0), SpinLock::new(0));
    let _budget = a.lock_rank(rank::BUDGET);
    let _page = b.lock_rank(rank::PAGES | 3);
}
