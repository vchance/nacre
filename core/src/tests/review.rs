//! Holes an independent review found in stage 5 (`docs/realtime.md` 7c),
//! each through the real scheduler: what unbinding forgets, what a share
//! bounds, and the words a call does not use.

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, NO_SLOT, NONE, ThreadId, call, kind, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
const OK: Outcome = Outcome::Reply([status::OK, 0, 0]);

fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    rig.scheduler.set_cores(4);
    let budget = rig.budget(400);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

fn set(rig: &mut Rig, p: usize, sc: u64, level: u64, budget: u64, period: u64) -> Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, level, 1, budget, period, 0, 0, 0])
}

fn thread(rig: &mut Rig, p: usize) -> (u64, usize) {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    let object = rig.object_in(p, slot).expect("a capability");
    match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot: t, .. }) => (slot, t),
        _ => panic!("not a thread"),
    }
}

/// A thread on a reservation of 4 ms in 10, held by core 1.
fn running(rig: &mut Rig, p: usize) -> (u64, usize, ThreadId, u64) {
    let (cap, t) = thread(rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(rig, p, sc, 0, 4 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
    (cap, t, id, sc)
}

/// What core 1 does when it is told to look again: charges what has passed.
fn charge(rig: &mut Rig, id: ThreadId, ns: u64) -> u64 {
    rig.world.set_core(1);
    let event = rig.scheduler.charge(id, rig.world.now(), ns);
    rig.world.set_core(0);
    event
}

/// Unbinding a thread that runs forgets nothing: the time its core has not
/// yet charged counts, so binding it again gives no second budget.
#[test]
fn unbinding_a_running_thread_gives_no_second_budget() {
    let (mut rig, p, _) = one();
    let (cap, t, id, sc) = running(&mut rig, p);
    rig.world.advance(39 * MS / 10);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(charge(&mut rig, id, 39 * MS / 10), NEVER, "unbound, nothing to charge");
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.scheduler.account_of(t).left(), 0);
}

/// A domain's share bounds what it has admitted, not only what is bound at
/// once: with a tenth it admits one context of a tenth, not eight.
#[test]
fn a_share_is_charged_when_a_context_is_set() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND.into()]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let q = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| rig.alive(t) && t != p)
        .expect("the child's thread");
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, 100_000, 0]);
    let mut admitted = 0;
    for _ in 0..8 {
        let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        let answer = set(&mut rig, q, sc, 0, MS, 10 * MS);
        if answer == OK {
            admitted += 1;
        } else {
            assert_eq!(answer, failed(status::NOT_ADMITTED));
        }
    }
    assert_eq!(admitted, 1);
}

/// The words these calls do not use must be 0, so that they can be given a
/// meaning later.
#[test]
fn unused_argument_words_are_refused() {
    let (mut rig, p, _) = one();
    let (cap, _) = thread(&mut rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    for word in 5..8 {
        let mut args = [sc, 0, 1, MS, 10 * MS, 0, 0, 0];
        args[word] = 1;
        assert_eq!(rig.call8(p, call::CONTEXT_SET, args), failed(status::INVALID), "word {word}");
    }
    assert_eq!(rig.call(p, call::CREATE, [B, kind::CONTEXT, 0, 1]), failed(status::INVALID));
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, cap, 1, 0]), failed(status::INVALID));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, NONE, 0, 1]), failed(status::INVALID));
}

/// The account is of the context's new class from the call that changes it: a
/// reservation that wakes late is due a period from then, a band context keeps
/// its grid.
#[test]
fn a_change_of_class_changes_the_wake_rule_of_a_bound_context() {
    for (from, to) in [(1, 0), (0, 1)] {
        let (mut rig, p, _) = one();
        let (cap, t) = thread(&mut rig, p);
        let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        assert_eq!(set(&mut rig, p, sc, from, 2 * MS, 10 * MS), OK);
        rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
        assert_eq!(set(&mut rig, p, sc, to, 2 * MS, 10 * MS), OK);
        let start = rig.world.now();
        let wake = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
        rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let id = rig.scheduler.id(t);
        assert!(rig.world.take_run(id).is_some(), "queued");
        assert!(rig.scheduler.admit(id, 1).is_some());
        let after = rig.scheduler.finish(
            id,
            crate::fake::FakeContext::default(),
            Event::Syscall { number: call::WAIT, args: [wake, 0, 0, NEVER, 0, 0, 0, 0] },
            1,
        );
        assert!(matches!(after, After::Stop));
        assert!(rig.scheduler.park(id).is_none());
        rig.world.advance(7 * MS);
        rig.ok(p, call::SIGNAL, [wake, 1, 0, 0]);
        let due = if to == 0 { start + 17 * MS } else { start + 10 * MS };
        assert_eq!(rig.scheduler.account_of(t).deadline(), due, "from level {from} to {to}");
    }
}

/// What a domain has given to a child is not there to set.
#[test]
fn what_was_given_away_cannot_be_set() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let whole = 4 * abi::sched::SHARE_WHOLE;
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, whole - 100_000, 0]);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
}
