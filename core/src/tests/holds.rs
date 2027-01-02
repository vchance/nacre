//! Work of a hold (`docs/realtime.md` section 7): what the long holds of the
//! kernel look at, counted (`tally`) in a state chosen to be bad for each,
//! against the number written there. That section says which worse states are
//! known and not made here.
//!
//! The run queue is the fake machine's, which counts what one core's queue
//! with every runnable thread in it would do.
//!
//! Each number is a formula of `D`, `T` and `S`, the sizes of the tables of
//! domains and threads and of one capability table, so that it says whether
//! the hold grows with them (docs/plan-more-programs.md 2.3: no hold may, by
//! the time the tables grow). The same tests with other sizes:
//!
//!     cargo test -p nacre-core --lib tests::holds --features domains-64
//!
//! A number is an upper bound and a close one: a count under seven eighths of
//! it fails too, as a bound nobody reaches says nothing. It is close at every
//! size the tests run with: 16 domains and 64 threads, 64 and 64, and under
//! Miri 8 and 16, where a constant that was rounded up weighs most.

use super::harness::{OK, Outcome, Rig};
use crate::cap::{self, ObjectId, rights};
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, MAX_DOMAINS, MAX_THREADS, NO_SLOT, NONE, SWEEP_STEP, call, kind, status};
use crate::space::USER_BASE;
use crate::tally::{Tally, watch};
use crate::timer::NEVER;

const D: usize = MAX_DOMAINS;
const T: usize = MAX_THREADS;
const S: usize = cap::SLOTS;
const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
/// How many domains a step of a `DESTROY` looks at, or all there can be.
const L: usize = if D < SWEEP_STEP.0 { D } else { SWEEP_STEP.0 };

/// The most that one exclusive hold of the world lock did in `run`, each
/// count for itself.
fn longest(run: impl FnOnce()) -> Tally {
    let (_, holds) = watch(run);
    assert!(!holds.is_empty(), "no hold to measure");
    holds.iter().fold(Tally::default(), |most, hold| most.most(hold.did))
}

/// `counted`, of what `what` says, is at most `bound` and not far below it.
fn row(what: &str, counted: usize, bound: usize) {
    println!("hold: {what}: {counted}, at most {bound}");
    println!("hold-fits: {}", counted <= bound && counted >= bound - bound / 8);
}

/// A program with a budget of its own, which makes everything else.
fn one() -> (Rig, usize) {
    let mut rig = Rig::new(8192);
    rig.scheduler.set_cores(2);
    // As a kernel has it: the rig makes it less.
    rig.scheduler.global().sweep_step = SWEEP_STEP;
    let budget = rig.budget(4000);
    let p = rig.spawn(&[], budget);
    (rig, p)
}

fn made(rig: &mut Rig, p: usize, budget: u64, what: u64, flags: u64) -> u64 {
    rig.ok(p, call::CREATE, [budget, what, 0, flags])[1]
}

/// Makes domains that `budget` pays for, with no thread and nothing in their
/// tables, until `free` places of the table of domains are left: their slots.
fn domains(rig: &mut Rig, p: usize, budget: u64, free: usize) -> Vec<usize> {
    let mut made = Vec::new();
    while rig.scheduler.global().domains.iter().filter(|d| d.is_none()).count() > free {
        let cap = rig.ok(p, call::DOMAIN_CREATE, [budget, 0, 0, 0])[1];
        let object = rig.object_in(p, cap).expect("a domain");
        match rig.scheduler.global().objects.get(object) {
            Some(&Object::Domain { slot, .. }) => made.push(slot),
            _ => panic!("not a domain"),
        }
        // It lives on without the capability, whose slot is needed.
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
    }
    made
}

/// A started thread of `p`'s domain, or of the one `target` names, in a run
/// queue: its capability and its slot.
fn queued(rig: &mut Rig, p: usize, target: u64) -> (u64, usize) {
    let cap = rig.ok(p, call::THREAD_CREATE, [B, target, 0, 0])[1];
    let object = rig.object_in(p, cap).expect("a thread");
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    (cap, t)
}

/// As `queued`, taken out of the queue as a core that runs it would.
fn worker(rig: &mut Rig, p: usize, target: u64) -> (u64, usize) {
    let (cap, t) = queued(rig, p, target);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    (cap, t)
}

/// Every thread that is left, in the domain `target` names, in a run queue and
/// each on a context of its own of level 5, whose capabilities a domain made
/// for it keeps: `p`'s table has no room.
fn all_on_contexts(rig: &mut Rig, p: usize, target: u64) -> Vec<usize> {
    let keeper = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let mut threads = Vec::new();
    for k in 0..T - 1 {
        let (cap, t) = queued(rig, p, target);
        let context = made(rig, p, B, kind::CONTEXT, 0);
        let args = [context, 5, 0, MS / 100, 1000 * MS, 0, 0, 0];
        assert_eq!(rig.call8(p, call::CONTEXT_SET, args), Outcome::Reply(OK));
        rig.ok(p, call::CONTEXT_BIND, [context, cap, 0, 0]);
        rig.ok(p, call::DOMAIN_GIVE, [keeper, context, k as u64, rights::CONTROL]);
        rig.ok(p, call::DELETE, [context, 0, 0, 0]);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        threads.push(t);
    }
    threads
}

/// `p` destroys the budget in `slot` a hold at a time: how many of `waiters`
/// one hold woke with `GONE`, at most, and the most one hold did.
fn woken_by_destroy(rig: &mut Rig, p: usize, slot: u64, waiters: &[usize]) -> (usize, Tally) {
    rig.paused = true;
    let (mut most, mut did) = (0, Tally::default());
    let mut outcome = Outcome::Blocked;
    for step in 0.. {
        let hold = longest(|| {
            outcome = if step == 0 { rig.call(p, call::DESTROY, [slot, 0, 0, 0]) } else { rig.step(p) };
        });
        did = did.most(hold);
        most = most.max(waiters.iter().filter(|&&t| rig.woken(t) == Some([status::GONE, 0, 0])).count());
        if outcome != Outcome::Blocked {
            break;
        }
    }
    assert_eq!(outcome, Outcome::Reply(OK));
    (most, did)
}

/// A budget split from `p`'s: its slot and its object.
fn split(rig: &mut Rig, p: usize, pages: u64) -> (u64, ObjectId) {
    let slot = rig.ok(p, call::SPLIT, [B, pages, 0, 0])[1];
    (slot, rig.object_in(p, slot).expect("a budget"))
}

/// Domains paid for as many budgets down as there can be, until `free` places
/// are left.
fn others_deep_down(rig: &mut Rig, p: usize, free: usize) {
    let mut deep = B;
    for k in 0..abi::budget::MAX_DEPTH {
        deep = rig.ok(p, call::SPLIT, [deep, 1000 - 20 * k, 0, 0])[1];
    }
    domains(rig, p, deep, free);
}

/// The longest hold of the `DESTROY` by `p` of the budget in `slot`.
fn destroyed(rig: &mut Rig, p: usize, slot: u64) -> Tally {
    longest(|| assert_eq!(rig.call(p, call::DESTROY, [slot, 0, 0, 0]), Outcome::Reply(OK)))
}

/// Each test on a thread with a stack large enough to build a scheduler of any
/// size on, as a debug build does: a test's own thread has 2 MiB.
macro_rules! on_a_large_stack {
    ($($(#[$about:meta])* fn $name:ident() $body:block)*) => {$(
        $(#[$about])*
        fn $name() {
            let thread = std::thread::Builder::new().stack_size(64 << 20);
            let ended = thread.spawn(|| $body).expect("a thread").join();
            ended.unwrap_or_else(|why| std::panic::resume_unwind(why));
        }
    )*};
}

on_a_large_stack! {
/// Every call that is not plain IPC takes the lock of every capability table,
/// each of which may have to wait for a message in progress; and looks at
/// every thread for what is pending. At no domain: none owes a shootdown.
#[test]
fn a_call_that_finds_nothing_to_do() {
    let (mut rig, p) = one();
    let did = longest(|| {
        rig.call(p, call::CONTEXT_INFO, [40, 0, 0, 0]);
    });
    row("the smallest hold: locks", did.locks, D + 4);
    row("the smallest hold: threads", did.threads, 4 * T + 6);
    row("the smallest hold: domains", did.domains, 0);
}

/// Every slot of every table is read to find who holds the object.
#[test]
fn destroying_one_object() {
    let (mut rig, p) = one();
    domains(&mut rig, p, B, 0);
    let (sub, _) = split(&mut rig, p, 20);
    made(&mut rig, p, sub, kind::REPLY, 0);
    let did = destroyed(&mut rig, p, sub);
    // One holder: what it names, and the budget's own.
    println!("hold: destroying one object: places: {}, at most 8", did.places);
    assert!(did.places <= 8, "destroying one object: {} places", did.places);
}

/// An object that every table is full of capabilities to: a batch a hold.
#[test]
fn destroying_an_object_everybody_holds() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 20);
    let object = made(&mut rig, p, sub, kind::NOTIFICATION, 0);
    let others = domains(&mut rig, p, B, 0);
    let mine = rig.domain(p);
    for &d in &others {
        for _ in 0..S {
            rig.scheduler.give(mine, object, d, rights::SIGNAL);
        }
    }
    let id = rig.object_in(p, object).expect("made");
    let did = destroyed(&mut rig, p, sub);
    assert!(!rig.exists(id));
    row("destroying an object everybody holds: places", did.places, 68);
    rig.check();
}

/// What was derived from a deleted capability is handed to its parent, 128 a
/// hold, each taken out of one list and put into the other.
#[test]
fn deleting_a_capability_with_many_children() {
    let (mut rig, p) = one();
    let others = domains(&mut rig, p, B, 0);
    let root = made(&mut rig, p, B, kind::NOTIFICATION, 0);
    let middle = rig.ok(p, call::DERIVE, [root, rights::ALL.into(), 0, 0])[1];
    let mine = rig.domain(p);
    let mut children = 0;
    for &d in &others {
        for _ in 0..S {
            rig.scheduler.give(mine, middle, d, rights::SIGNAL);
            children += 1;
        }
    }
    let did = longest(|| assert_eq!(rig.call(p, call::DELETE, [middle, 0, 0, 0]), Outcome::Reply(OK)));
    assert_eq!(children, (D - 1) * S);
    row("deleting a capability: links", did.links, 2 * 128 + 24);
}

/// A `REVOKE` of one branch through every other table, each derived from the
/// one before: what a hold that only closes looks at is the same however many
/// there are. The hold that ends the first pass goes on to the leaf, which is
/// as many links away as the branch is long, as the first hold always was.
#[test]
fn a_revoke_of_a_long_branch() {
    const CORES: usize = 6;
    let (mut rig, p) = one();
    rig.scheduler.set_cores(CORES);
    let others = domains(&mut rig, p, B, 0);
    let root = made(&mut rig, p, B, kind::NOTIFICATION, 0);
    let (mut from, mut at) = (rig.domain(p), root);
    for &d in &others {
        for _ in 0..S {
            at = rig.scheduler.give(from, at, d, rights::ALL);
            from = d;
        }
    }
    let branch = (D - 1) * S;
    rig.paused = true;
    let (mut closing, mut taking) = (Tally::default(), Tally::default());
    let (mut outcome, mut holds) = (Outcome::Blocked, 0);
    while outcome == Outcome::Blocked {
        let taken = rig.scheduler.metrics().capabilities_revoked();
        let hold = longest(|| {
            outcome = if holds == 0 { rig.call(p, call::REVOKE, [root, 0, 0, 0]) } else { rig.step(p) };
        });
        holds += 1;
        if rig.scheduler.metrics().capabilities_revoked() == taken {
            closing = closing.most(hold);
        } else {
            taking = taking.most(hold);
        }
    }
    assert_eq!(outcome, Outcome::Reply([status::OK, branch as u64, 0]));
    let marks = 32 * CORES + 64;
    // Four links for each mark it may make, and the mark.
    row("a REVOKE that closes: links", closing.links, 5 * marks + 16);
    println!("hold: a REVOKE that takes: links: {}, at most {}", taking.links, branch + 5 * marks + 200);
    assert!(taking.links <= branch + 5 * marks + 200, "{} links", taking.links);
}

/// New numbers for a context forget the record of those before, which is in one
/// of the 4 places of the domain that pays, and not in any other's.
#[test]
fn new_numbers_for_a_context() {
    let (mut rig, p) = one();
    let context = made(&mut rig, p, B, kind::CONTEXT, 0);
    let mut set = |budget| {
        let args = [context, 0, 0, budget, 10 * MS, 0, 0, 0];
        longest(|| assert_eq!(rig.call8(p, call::CONTEXT_SET, args), Outcome::Reply(OK)))
    };
    set(MS);
    row("new numbers for a context: links", set(2 * MS).links, 4);
}

/// The contexts a domain paid for are looked for in every table when it ends.
#[test]
fn the_end_of_a_domain_that_pays_for_a_context() {
    let (mut rig, p) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (_, t) = worker(&mut rig, p, child);
    let context = made(&mut rig, p, B, kind::CONTEXT, 0);
    rig.ok(p, call::DOMAIN_GIVE, [child, context, 9, rights::CONTROL.into()]);
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 500_000, 0]);
    let args = [9, 0, 0, 3 * MS, 10 * MS, 0, 0, 0];
    assert_eq!(rig.call8(t, call::CONTEXT_SET, args), Outcome::Reply(OK));
    domains(&mut rig, p, B, 0);
    let did = longest(|| assert_eq!(rig.call(t, call::EXIT, [0; 4]), Outcome::Ended));
    // Its own table is read a few times besides.
    row("a payer's end: places", did.places, D * S + 6 * S + 8);
}

/// A step of a `DESTROY` looks at 16 domains, and at the budgets above each,
/// for the ones that go: 17 objects each where all are as deep as can be. To end
/// one looks at every domain twice besides, for what it asked and what it gave.
#[test]
fn a_step_of_a_destroy() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 200);
    others_deep_down(&mut rig, p, 1);
    domains(&mut rig, p, sub, 0);
    let did = destroyed(&mut rig, p, sub);
    row("a step of a DESTROY: domains", did.domains, 2 * D + L);
    row("a step of a DESTROY: objects", did.objects, 17 * (L + 1));
}

/// The same where nothing runs on the budget: the pass over the domains, then
/// its objects.
#[test]
fn a_step_of_a_destroy_that_ends_nothing() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 20);
    made(&mut rig, p, sub, kind::REPLY, 0);
    others_deep_down(&mut rig, p, 0);
    let did = destroyed(&mut rig, p, sub);
    row("a step of a DESTROY that ends nothing: domains", did.domains, L);
    row("a step of a DESTROY that ends nothing: objects", did.objects, 17 * (L + 1) + 9);
}

/// A program destroys a budget, runs on one as far below it as can be, and
/// ends; who destroys that smaller budget takes the last step of its domain,
/// and with it destroys all the budgets between, in one hold.
#[test]
fn a_destroy_of_a_smaller_budget_that_finishes_a_larger_one() {
    let (mut rig, p) = one();
    let (outer, object) = split(&mut rig, p, 1000);
    let mut inner = outer;
    for k in 1..abi::budget::MAX_DEPTH {
        inner = rig.ok(p, call::SPLIT, [inner, 1000 - 20 * k, 0, 0])[1];
    }
    let below = rig.object_in(p, inner).expect("a budget");
    let q = rig.spawn(&[(object, rights::DESTROY)], below);
    let memory = rig.ok(q, call::ALLOCATE, [B, 1, 0, 0])[1];
    for k in 2..14 {
        rig.ok(q, call::MAP, [memory, USER_BASE as u64 + (k << 30), abi::access::READ_WRITE, 0]);
    }
    // So that its domain is not gone in the hold that ends it.
    rig.scheduler.global().table_step = (8, 2);
    assert_eq!(rig.call(q, call::DESTROY, [0, 0, 0, 0]), Outcome::Ended);
    assert!(rig.exists(object), "it waits for the domain");
    let did = destroyed(&mut rig, p, inner);
    assert!(!rig.exists(object));
    // The domain's last step is 12T, as without the larger one. One budget, the
    // caller's own, adds 2T for who else destroys it: the others go with their
    // last capability and look at no thread.
    row("a DESTROY that finishes a larger one: threads", did.threads, 14 * T + 24);
    row("a DESTROY that finishes a larger one: domains", did.domains, D + 1);
    row("a DESTROY that finishes a larger one: objects", did.objects, 740);
}

/// A domain's end asks who else holds its devices, which it does by reading
/// the tables of the domains that a `DESTROY` is about to end.
#[test]
fn the_end_of_a_domain_during_a_destroy() {
    let (mut rig, p) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (_, t) = worker(&mut rig, p, child);
    let space = rig.ok(p, call::DMA_CREATE, [B, 0, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, space, 9, rights::ALL.into()]);
    let (sub, _) = split(&mut rig, p, 400);
    let doomed = domains(&mut rig, p, sub, 0).len();
    rig.paused = true;
    // The first step ends one of them.
    assert_eq!(rig.call(p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Blocked);
    let did = longest(|| assert_eq!(rig.call(t, call::EXIT, [0; 4]), Outcome::Ended));
    assert_eq!(doomed, D - 2);
    row("a domain's end with devices: places", did.places, (doomed - 1) * S + 7 * S + 8);
}

/// A program whose fault is queued at a handler that does not receive: each
/// hold of anybody's then looks once at each thread for who could answer it,
/// however many capabilities to receive there are, and at no table.
#[test]
fn a_call_while_a_fault_waits() {
    let (mut rig, p) = one();
    let endpoint = made(&mut rig, p, B, kind::ENDPOINT, 0);
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (_, t) = worker(&mut rig, p, child);
    rig.ok(p, call::FAULT_HANDLER, [child, endpoint, 0, 0]);
    let others = domains(&mut rig, p, B, 0);
    let mine = rig.domain(p);
    for &d in &others {
        for _ in 0..S {
            rig.scheduler.give(mine, endpoint, d, rights::RECEIVE);
        }
    }
    assert_eq!(rig.fault(t), Outcome::Blocked);
    let did = longest(|| {
        rig.call(p, call::CONTEXT_INFO, [40, 0, 0, 0]);
    });
    row("a fault waits: places", did.places, 1);
    row("a fault waits: threads", did.threads, 7 * T + 6);
}

/// The same with a fault in every other domain, each of which only the next
/// domain can answer, and the last one the caller: all are good, and the
/// search has to go through every domain to find it.
#[test]
fn a_call_while_a_chain_of_faults_waits() {
    let (mut rig, p) = one();
    let mut handler = made(&mut rig, p, B, kind::ENDPOINT, 0);
    let mut threads = Vec::new();
    for k in 0..D - 1 {
        let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        let (cap, t) = worker(&mut rig, p, child);
        rig.ok(p, call::FAULT_HANDLER, [child, handler, 0, 0]);
        // What it alone receives from is the next one's handler.
        let next = made(&mut rig, p, B, kind::ENDPOINT, 0);
        rig.ok(p, call::DOMAIN_GIVE, [child, next, 9, rights::RECEIVE]);
        if k > 0 {
            rig.ok(p, call::DELETE, [handler, 0, 0, 0]);
        }
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        rig.ok(p, call::DELETE, [child, 0, 0, 0]);
        threads.push(t);
        handler = next;
    }
    for &t in &threads {
        assert_eq!(rig.fault(t), Outcome::Blocked);
    }
    let did = longest(|| {
        rig.call(p, call::CONTEXT_INFO, [40, 0, 0, 0]);
    });
    row("a chain of faults: places", did.places, 1);
    row("a chain of faults: threads", did.threads, 9 * T + 9);
    // The square turned round, and each domain taken once.
    row("a chain of faults: domains", did.domains, D / 2 * D.ilog2() as usize + D);
    assert!(threads.iter().all(|&t| rig.alive(t)), "each can be answered");
}

/// The end of a domain that has every thread there is, each of them waiting:
/// each that goes looks at every other three times, for whose calls it took,
/// who owes its account time, and who waits for it to stop.
#[test]
fn the_end_of_a_domain_of_many_threads() {
    let (mut rig, p) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let notification = made(&mut rig, p, B, kind::NOTIFICATION, 0);
    rig.ok(p, call::DOMAIN_GIVE, [child, notification, 9, rights::WAIT.into()]);
    for _ in 0..T - 1 {
        let (cap, t) = worker(&mut rig, p, child);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        assert_eq!(rig.call(t, call::WAIT, [9, 0, 0, NEVER]), Outcome::Blocked);
    }
    let did = longest(|| assert_eq!(rig.call(p, call::DOMAIN_END, [child, 0, 0, 0]), Outcome::Reply(OK)));
    row("a domain's end: threads", did.threads, 3 * T * T + 33 * T);
}

/// The same with each of them in a run queue, which it is looked for in.
#[test]
fn the_end_of_a_domain_of_many_runnable_threads() {
    let (mut rig, p) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    for _ in 0..T - 1 {
        let (cap, _) = queued(&mut rig, p, child);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
    }
    let did = longest(|| assert_eq!(rig.call(p, call::DOMAIN_END, [child, 0, 0, 0]), Outcome::Reply(OK)));
    row("a domain's end, runnable: threads", did.threads, 3 * T * T + 27 * T);
    row("a domain's end, runnable: links", did.links, T * (T - 1) / 2);
}

/// Every thread's own handler goes at once, and each fault is delivered again
/// to its domain's, which does not receive: two searches for each, in one
/// hold. The worst known is more: see `docs/realtime.md`.
#[test]
fn many_faults_lose_their_handler_at_once() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 20);
    let first = made(&mut rig, p, sub, kind::ENDPOINT, 0);
    let second = made(&mut rig, p, B, kind::ENDPOINT, 0);
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    rig.ok(p, call::FAULT_HANDLER, [child, second, 0, 0]);
    for _ in 0..T - 1 {
        let (cap, t) = worker(&mut rig, p, child);
        rig.ok(p, call::FAULT_HANDLER, [cap, first, 0, 0]);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        assert_eq!(rig.fault(t), Outcome::Blocked);
    }
    let did = destroyed(&mut rig, p, sub);
    // Those of the step of the `DESTROY` alone: the searches read none.
    println!("hold: faults lose their handler: places: {}, at most 2", did.places);
    assert!(did.places <= 2, "{} places", did.places);
    row("faults lose their handler: threads", did.threads, 11 * T * T + 50 * T);
}

/// Everybody who waits on a notification is woken in the hold that destroys it.
#[test]
fn destroying_what_every_thread_waits_on() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 20);
    let notification = made(&mut rig, p, sub, kind::NOTIFICATION, 0);
    let mut waiters = Vec::new();
    for _ in 0..T - 1 {
        let (cap, t) = worker(&mut rig, p, NO_SLOT);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        assert_eq!(rig.call(t, call::WAIT, [notification, 0, 0, NEVER]), Outcome::Blocked);
        waiters.push(t);
    }
    let (woken, did) = woken_by_destroy(&mut rig, p, sub, &waiters);
    row("destroying a notification: threads woken", woken, T - 1);
    row("destroying a notification: links", did.links, (T - 1) * (T - 2) / 2 + 8);
}

/// The same for an endpoint, whose senders are told by other code.
#[test]
fn destroying_what_every_thread_sends_to() {
    let (mut rig, p) = one();
    let (sub, _) = split(&mut rig, p, 20);
    let endpoint = made(&mut rig, p, sub, kind::ENDPOINT, 0);
    let mut senders = Vec::new();
    for _ in 0..T - 1 {
        let (cap, t) = worker(&mut rig, p, NO_SLOT);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        assert_eq!(rig.call(t, call::SEND, [endpoint, 1, NONE, NEVER]), Outcome::Blocked);
        senders.push(t);
    }
    let (woken, did) = woken_by_destroy(&mut rig, p, sub, &senders);
    row("destroying an endpoint: threads woken", woken, T - 1);
    row("destroying an endpoint: links", did.links, (T - 1) * (T - 2) / 2 + 8);
}

/// A message that moves four notifications away looks at who waits on them:
/// one lock each where nobody does, and every thread for each where some do.
#[test]
fn moving_away_what_threads_wait_on() {
    for waiting in [false, true] {
        let (mut rig, p) = one();
        let endpoint = made(&mut rig, p, B, kind::ENDPOINT, 0);
        let moved: [u64; 4] = core::array::from_fn(|_| made(&mut rig, p, B, kind::NOTIFICATION, 0));
        let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        rig.ok(p, call::DOMAIN_GIVE, [child, endpoint, 9, rights::RECEIVE]);
        let (cap, taker) = worker(&mut rig, p, child);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND]);
        let reply = made(&mut rig, taker, B, kind::REPLY, 0);
        for k in 0..T - 2 {
            let (cap, t) = worker(&mut rig, p, NO_SLOT);
            rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
            if waiting {
                assert_eq!(rig.call(t, call::WAIT, [moved[k % 4], 0, 0, NEVER]), Outcome::Blocked);
            }
        }
        let receive = [9 | reply << 16 | 4 << abi::ACCEPT_SHIFT, 0, NONE, NEVER];
        assert_eq!(rig.call(taker, call::RECEIVE, receive), Outcome::Blocked);
        let slots = moved.iter().enumerate().fold(0, |word, (k, slot)| word | slot << (16 * k));
        let message = [endpoint, abi::info::MOVE, slots, NEVER];
        let did = longest(|| assert_eq!(rig.call(p, call::SEND, message), Outcome::Reply(OK)));
        if waiting {
            row("moving four, all waiting: threads", did.threads, 27 * T);
        } else {
            row("moving four, nobody waiting: threads", did.threads, 4 * T + 8);
        }
    }
}

/// A new ceiling places every thread of the domain anew: each leaves the run
/// queue and enters it again.
#[test]
fn a_new_ceiling() {
    let (mut rig, p) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 0, 0]);
    all_on_contexts(&mut rig, p, child);
    let did = longest(|| assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 3, 0, 0]), Outcome::Reply(OK)));
    row("a new ceiling: threads", did.threads, 10 * T + 8);
    row("a new ceiling: links", did.links, 3 * (T - 1) * (T - 1));
}

/// A server on a donating endpoint that receives again looks at every thread
/// for the calls it took: on the path of a message, with no world lock.
#[test]
fn a_server_receives_again() {
    let (mut rig, p) = one();
    let endpoint = made(&mut rig, p, B, kind::ENDPOINT, abi::endpoint::DONATING);
    let reply = made(&mut rig, p, B, kind::REPLY, 0);
    let bound = |rig: &mut Rig| {
        let (cap, t) = worker(rig, p, NO_SLOT);
        let context = made(rig, p, B, kind::CONTEXT, 0);
        let args = [context, 2, 0, MS / 2, 10 * MS, 0, 0, 0];
        assert_eq!(rig.call8(p, call::CONTEXT_SET, args), Outcome::Reply(OK));
        rig.ok(p, call::CONTEXT_BIND, [context, cap, 0, 0]);
        t
    };
    let (server, client) = (bound(&mut rig), bound(&mut rig));
    let receive = [endpoint | reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(server, call::RECEIVE, receive), Outcome::Blocked);
    assert_eq!(rig.call8(client, call::CALL, [endpoint, 7, NONE, NEVER, 1, 0, 0, 0]), Outcome::Blocked);
    assert!(rig.woken(server).is_some(), "it has the call");
    assert_eq!(rig.call8(server, call::REPLY, [reply, 9, NONE, 0, 5, 0, 0, 0]), Outcome::Reply(OK));
    let (did, holds) = watch(|| assert_eq!(rig.call8(server, call::RECEIVE, receive), Outcome::Blocked));
    assert!(holds.is_empty(), "no world lock");
    row("a server receives again: threads", did.threads, T + 14);
}

/// A signal that satisfies many waiters behind many it does not: each is
/// found by a pass from the front.
#[test]
fn a_signal_for_many_waiters() {
    let (mut rig, p) = one();
    let plain = made(&mut rig, p, B, kind::NOTIFICATION, 0);
    let notification = rig.ok(p, call::DERIVE, [plain, rights::ALL.into(), u64::MAX >> 1, 0])[1];
    let waiters = T - 1;
    let idle = waiters / 2;
    let mut woken = Vec::new();
    for n in 0..waiters {
        let (cap, t) = worker(&mut rig, p, NO_SLOT);
        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        // The first half wait for a bit that is not signalled.
        let mask = if n < idle { 1 << 63 } else { 1 << (n - idle) % 63 };
        assert_eq!(rig.call(t, call::WAIT, [notification, mask, 0, NEVER]), Outcome::Blocked);
        if n >= idle {
            woken.push(t);
        }
    }
    let (did, holds) = watch(|| assert_eq!(rig.call(p, call::SIGNAL, [notification, 0, 0, 0]), Outcome::Reply(OK)));
    assert!(holds.is_empty(), "no world lock");
    for &t in &woken {
        assert!(rig.woken(t).is_some());
    }
    // Two looks at each waiter passed over, for its mask and its link.
    row("a signal: threads", did.threads, 2 * idle * woken.len() + 9 * woken.len() + 6);
}

/// Every thread is due back from its period at once: one core puts each in its
/// run queue, with interrupts off throughout.
#[test]
fn every_thread_due_back() {
    let (mut rig, p) = one();
    let threads = all_on_contexts(&mut rig, p, NO_SLOT);
    for &t in &threads {
        let id = rig.scheduler.id(t);
        assert!(rig.world.take_run(id).is_some(), "queued");
        rig.world.advance(MS / 100);
        rig.scheduler.charge(id, rig.world.now(), MS / 100);
        assert_eq!(rig.scheduler.yielded(id, 0), crate::scheduler::Yielded::Throttled);
    }
    rig.world.advance(1100 * MS);
    let now = rig.world.now();
    let (did, _) = watch(|| assert!(rig.scheduler.replenish(0, now)));
    assert!(!rig.scheduler.has_throttled(), "all of them");
    row("threads due back: threads", did.threads, 4 * T);
    row("threads due back: links", did.links, (T - 1) * (T - 2));
}

/// Putting a thread in a core's run queue, or its deadline in a core's timer
/// queue, compares and moves as many entries as there are.
#[test]
fn a_queue_of_every_thread() {
    let mut queue = Box::new(crate::queue::Queue::<usize, T>::new());
    for t in 0..T - 1 {
        queue.push(t);
    }
    let (did, _) = watch(|| {
        queue.remove_where(|&t| t == T - 2);
        queue.push_at(crate::queue::Rank::band(1), T - 2);
    });
    row("a run queue: entries", did.links, 2 * T);
    let mut queue = Box::new(crate::timer::Queue::<T>::new());
    let entry = |thread, deadline| crate::timer::Entry { deadline, thread, generation: 1, epoch: 1 };
    for t in 0..T - 1 {
        queue.insert(entry(t, 1000 + t as u64));
    }
    let (did, _) = watch(|| queue.insert(entry(T - 2, 1)));
    row("a timer queue: entries", did.links, 2 * T);
}
}
