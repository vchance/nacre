//! Fixed priorities (`docs/realtime.md`): scheduling contexts, the domain
//! ceiling, and where threads are queued because of them.

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, Placement, call, kind, status};
use crate::space::USER_BASE;

const BUDGET: usize = 300;
const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;

/// A machine of four cores and a domain with one thread, `p`, which the kernel
/// started, so with the highest ceiling.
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

/// `CONTEXT_SET` with a budget of 1 ms in 100, which every context needs.
fn set(rig: &mut Rig, p: usize, sc: u64, level: u64, core: u64) -> Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, level, core, MS, 100 * MS, 0, 0, 0])
}

fn set_ok(rig: &mut Rig, p: usize, sc: u64, level: u64, core: u64) {
    assert_eq!(set(rig, p, sc, level, core), Outcome::Reply([status::OK, 0, 0]));
}

fn context(rig: &mut Rig, p: usize, priority: u64, core: u64) -> u64 {
    let slot = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    set_ok(rig, p, slot, priority, core);
    slot
}

const MS: u64 = 1_000_000;
/// The share the tests give a child that is to bind contexts.
const SHARE: u64 = 500_000;

fn placed(priority: u16, core: usize) -> Placement {
    Placement {
        priority,
        core: Some(core),
        reserved: false,
    }
}

fn start(rig: &mut Rig, p: usize, cap: u64) {
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
}

#[test]
fn a_thread_with_nothing_set_is_best_effort_on_the_callers_core() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    rig.world.take_enqueued();
    start(&mut rig, p, cap);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    assert_eq!(rig.world.take_enqueued(), [(t, 0, 0)]);
    rig.check();
}

#[test]
fn a_bound_thread_is_queued_at_its_priority_on_its_core() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    let sc = context(&mut rig, p, 7, 2);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.scheduler.placement(t), placed(7, 2));
    rig.world.take_enqueued();
    start(&mut rig, p, cap);
    assert_eq!(rig.world.take_enqueued(), [(t, 2, 7)]);
    // Set again while queued: moved there.
    set_ok(&mut rig, p, sc, 12, 3);
    assert_eq!(rig.world.take_enqueued(), [(t, 3, 12)]);
    assert_eq!(rig.world.queued().len(), 1, "moved, not queued twice");
    // Unbound: best-effort again, on the core it last ran on.
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(rig.world.take_enqueued(), [(t, 0, 0)]);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    assert!(rig.world.take_reschedules().is_empty(), "nobody held it");
    rig.check();
}

#[test]
fn a_change_to_a_thread_a_core_holds_interrupts_that_core() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    start(&mut rig, p, cap);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some());
    assert!(rig.scheduler.admit(id, 1).is_some());
    let sc = context(&mut rig, p, 3, 2);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    // For its budget, and for its place.
    assert_eq!(rig.world.take_reschedules(), [1, 1]);
    assert!(rig.world.queued().is_empty());
    // The same again changes nothing.
    set_ok(&mut rig, p, sc, 3, 2);
    assert!(rig.world.take_reschedules().is_empty());
    // A thread setting itself: its own core is interrupted too.
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(rig.world.take_reschedules(), [1]);
    rig.check();
}

#[test]
fn what_setting_and_binding_refuse() {
    let (mut rig, p, _) = one();
    let (cap, _) = thread(&mut rig, p);
    let (other, _) = thread(&mut rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(rig.rights_in(p, sc), Some(rights::CONTROL));
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, cap, 0, 0]), failed(status::INVALID));
    for (priority, core) in [(17, 0), (u64::MAX, 0), (1, 4), (1, u64::MAX - 1)] {
        assert_eq!(
            set(&mut rig, p, sc, priority, core),
            failed(status::INVALID),
            "{priority} {core}"
        );
    }
    // No budget, which a band context and a reservation both need.
    for level in [0, 5] {
        assert_eq!(rig.call(p, call::CONTEXT_SET, [sc, level, 0, 0]), failed(status::INVALID));
    }
    set_ok(&mut rig, p, sc, 16, 3);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    // One of each.
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, other, 0, 0]), failed(status::FULL));
    let second = context(&mut rig, p, 1, 0);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [second, cap, 0, 0]), failed(status::FULL));
    // Not a context, not a thread, and no right.
    assert_eq!(set(&mut rig, p, cap, 1, 0), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, second, 0, 0]), failed(status::NO_CAPABILITY));
    let none = rig.ok(p, call::DERIVE, [sc, 0, 0, 0])[1];
    assert_eq!(set(&mut rig, p, none, 1, 0), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [none, NONE, 0, 0]), failed(status::NOT_PERMITTED));
    rig.ok(p, call::THREAD_STOP, [other, 0, 0, 0]);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [second, other, 0, 0]), failed(status::GONE));
    rig.check();
}

#[test]
fn the_context_goes_with_its_last_capability_and_with_its_thread() {
    let (mut rig, p, budget) = one();
    let left = rig.left(budget);
    let (cap, t) = thread(&mut rig, p);
    let sc = context(&mut rig, p, 5, 1);
    let copy = rig.ok(p, call::DERIVE, [sc, rights::CONTROL, 0, 0])[1];
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    assert_eq!(rig.scheduler.placement(t), placed(5, 1), "a capability is left");
    rig.ok(p, call::DELETE, [copy, 0, 0, 0]);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    // The thread ends: the context is free for another, which starts clean.
    let sc = context(&mut rig, p, 5, 1);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_STOP, [cap, 0, 0, 0]);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    let (next, t2) = thread(&mut rig, p);
    assert_eq!(t2, t, "the slot is reused");
    assert_eq!(rig.scheduler.placement(t2), Placement::default());
    rig.ok(p, call::CONTEXT_BIND, [sc, next, 0, 0]);
    assert_eq!(rig.scheduler.placement(t2), placed(5, 1));
    rig.ok(p, call::THREAD_STOP, [next, 0, 0, 0]);
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    assert!(rig.left(budget) <= left);
    rig.check();
}

#[test]
fn destroying_the_budget_that_paid_for_a_context_unbinds_it() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    let child = rig.ok(p, call::SPLIT, [B, 8, 0, 0])[1];
    let sc = rig.ok(p, call::CREATE, [child, kind::CONTEXT, 0, 0])[1];
    set_ok(&mut rig, p, sc, 5, 0);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::DESTROY, [child, 0, 0, 0]);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    assert_eq!(set(&mut rig, p, sc, 5, 0), failed(status::GONE));
    rig.check();
}

#[test]
fn a_domain_gets_no_priority_until_given_one_and_never_more_than_its_givers() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    let sc = context(&mut rig, p, 10, 0);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, cap, 0, 0]), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 17, 0, 0]), failed(status::INVALID));
    rig.ok(p, call::DOMAIN_CEILING, [child, 10, SHARE, 0]);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    let t = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| rig.alive(t) && t != p)
        .expect("the child's thread");
    assert_eq!(rig.scheduler.placement(t), placed(10, 0));
    // A bound context cannot be raised past the thread's ceiling.
    assert_eq!(set(&mut rig, p, sc, 11, 0), failed(status::NOT_PERMITTED));
    // Lowered ceiling: the thread comes down at once, and back up with it.
    rig.ok(p, call::DOMAIN_CEILING, [child, 4, SHARE, 0]);
    assert_eq!(rig.scheduler.placement(t), placed(4, 0));
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, SHARE, 0]);
    assert_eq!(rig.scheduler.placement(t), Placement::default());
    rig.ok(p, call::DOMAIN_CEILING, [child, 16, SHARE, 0]);
    assert_eq!(rig.scheduler.placement(t), placed(10, 0));
    rig.check();
}

#[test]
fn a_domain_cannot_give_or_set_more_than_it_has() {
    let (mut rig, p, _) = one();
    // A child with a ceiling of 10, which holds its budget and itself.
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    rig.ok(p, call::DOMAIN_CEILING, [child, 10, SHARE, 0]);
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND]);
    rig.ok(p, call::DOMAIN_GIVE, [child, child, 0, rights::CONTROL]);
    start(&mut rig, p, cap);
    let q = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| rig.alive(t) && t != p)
        .expect("the child's thread");
    let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, q, sc, 11, 0), failed(status::NOT_PERMITTED));
    set_ok(&mut rig, q, sc, 10, 0);
    assert_eq!(rig.call(q, call::DOMAIN_CEILING, [0, 11, SHARE, 0]), failed(status::NOT_PERMITTED));
    // It can lower itself, and not raise itself back.
    rig.ok(q, call::DOMAIN_CEILING, [0, 5, SHARE, 0]);
    assert_eq!(rig.call(q, call::DOMAIN_CEILING, [0, 10, SHARE, 0]), failed(status::NOT_PERMITTED));
    assert_eq!(set(&mut rig, q, sc, 6, 0), failed(status::NOT_PERMITTED));
    // A domain it makes starts with none.
    let grand = rig.ok(q, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    assert_eq!(rig.call(q, call::DOMAIN_CEILING, [grand, 6, 0, 0]), failed(status::NOT_PERMITTED));
    rig.ok(q, call::DOMAIN_CEILING, [grand, 5, 0, 0]);
    rig.check();
}
