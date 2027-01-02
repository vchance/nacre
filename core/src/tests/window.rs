//! What other cores may do while an `ALLOCATE` step holds no lock
//! (`docs/locking.md`, stage 1): each is run in the window itself
//! (`World::in_next_window`), as another core would, and after it nothing may
//! be left, charged for, or free while it is still held.

use std::cell::RefCell;
use std::rc::Rc;

use super::harness::{OK, Outcome, Rig, failed, place_destination};
use crate::arch::Arch;
use crate::cap::{ObjectId, rights};
use crate::fake::{Fake, FakeContext};
use crate::scheduler::{After, BUDGET_SLOT, Event, NO_SLOT, Scheduler, WORDS, call, status};

const BUDGET: usize = 3000;
const SUB: u64 = 1000;
const B: u64 = BUDGET_SLOT as u64;
/// Several chunks.
const PAGES: u64 = 100;
const ENTRY: u64 = crate::space::USER_BASE as u64 + 0x40;
const STACK: u64 = crate::space::USER_BASE as u64 + 0x1000;

/// Two programs on one budget, and a budget split from it that the first holds
/// in `sub` and the second in `theirs`. `t` is a second thread of the first's.
struct World {
    rig: Rig,
    p: usize,
    q: usize,
    t: usize,
    /// `p`'s capability to thread `t`.
    thread: u64,
    sub: u64,
    theirs: u64,
    budget: ObjectId,
    sub_object: ObjectId,
}

fn world() -> World {
    let mut rig = Rig::new(8192);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[], budget);
    let q = rig.spawn(&[], budget);
    let thread = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    rig.ok(p, call::THREAD_START, [thread, ENTRY, STACK, 0]);
    let object = rig.object_in(p, thread).unwrap();
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&crate::object::Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let run = rig.world.take_run(rig.scheduler.id(t)).expect("queued");
    assert!(rig.scheduler.admit(run.id(), 1).is_some());
    let sub = rig.ok(p, call::SPLIT, [B, SUB, 0, 0])[1];
    let sub_object = rig.object_in(p, sub).unwrap();
    let theirs = rig
        .scheduler
        .give(rig.domain(p), sub, rig.domain(q), rights::ALL);
    World {
        rig,
        p,
        q,
        t,
        thread,
        sub,
        theirs,
        budget,
        sub_object,
    }
}

/// A call another core makes: its answer, or `None` if it has more steps or
/// does not come back.
fn elsewhere(s: &Scheduler<Fake>, t: usize, number: u64, args: [u64; 4]) -> Option<[u64; WORDS]> {
    elsewhere_placed(s, t, number, args, true)
}

/// As `elsewhere`, with the destination exactly as given.
fn elsewhere_exact(s: &Scheduler<Fake>, t: usize, number: u64, args: [u64; 4]) -> Option<[u64; WORDS]> {
    elsewhere_placed(s, t, number, args, false)
}

fn elsewhere_placed(
    s: &Scheduler<Fake>,
    t: usize,
    number: u64,
    args: [u64; 4],
    place: bool,
) -> Option<[u64; WORDS]> {
    let mut all = [0; WORDS];
    all[..4].copy_from_slice(&args);
    let id = s.id(t);
    let placed = if place {
        place_destination(s, t, number, &mut all)
    } else {
        None
    };
    let event = Event::Syscall { number, args: all };
    match s.finish(id, FakeContext::default(), event, 1) {
        After::Continue(context) => {
            let mut result = context.result.expect("answered");
            if let (Some(slot), status::OK) = (placed, result[0]) {
                result[1] = slot;
            }
            Some(result)
        }
        After::Work(..) => None,
        After::Stop => {
            assert!(s.park(id).is_none());
            None
        }
        After::Switch(_) => panic!("not an IPC call"),
    }
}

/// The next step of `t`'s `DESTROY`, and whether it is told to wait.
fn step(s: &Scheduler<Fake>, t: usize) -> (Option<[u64; WORDS]>, bool) {
    match s.finish(s.id(t), FakeContext::default(), Event::Work, 1) {
        After::Continue(context) => (context.result, false),
        After::Work(_, waiting) => (None, waiting),
        _ => panic!("a DESTROY that stopped"),
    }
}

/// Has `what` run in the window of `p`'s `ALLOCATE`'s step `at` (1 is the
/// call itself), starts it, and drives it to its end.
fn in_window_of(
    w: &mut World,
    p: usize,
    slot: u64,
    at: usize,
    what: impl FnOnce(&Scheduler<Fake>) + 'static,
) -> Outcome {
    let s = w.rig.scheduler.clone();
    let what = move || what(&s);
    let mut outcome;
    if at == 1 {
        w.rig.world.in_next_window(what);
        w.rig.paused = true;
        outcome = w.rig.call(p, call::ALLOCATE, [slot, PAGES, 0, 0]);
    } else {
        w.rig.paused = true;
        outcome = w.rig.call(p, call::ALLOCATE, [slot, PAGES, 0, 0]);
        for _ in 2..at {
            assert_eq!(outcome, Outcome::Blocked);
            outcome = w.rig.step(p);
        }
        assert_eq!(outcome, Outcome::Blocked);
        w.rig.world.in_next_window(what);
        outcome = w.rig.step(p);
    }
    while outcome == Outcome::Blocked {
        outcome = w.rig.step(p);
    }
    w.rig.paused = false;
    outcome
}

fn nothing_left(w: &World, frames: usize, left: usize) {
    assert_eq!(w.rig.scheduler.charged_ahead(), 0);
    assert_eq!(w.rig.left(w.sub_object), left);
    assert_eq!(w.rig.frames_used(), frames);
    w.rig.check();
}

/// The first step, one in the middle, and the last.
const WHEN: [usize; 3] = [1, 3, 7];

#[test]
fn a_destroy_waits_for_the_core_that_is_zeroing() {
    for at in WHEN {
        let mut w = world();
        w.rig.whole_pass();
        let total = w.rig.left(w.budget) + SUB as usize;
        let (q, theirs, sub_object) = (w.q, w.theirs, w.sub_object);
        let waited = Rc::new(RefCell::new(false));
        let seen = waited.clone();
        let (who, slot) = (w.p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            let free = Fake::frames().free_count();
            // Nothing else is left of the budget, so only the allocation
            // holds it up, and its frames stay where they are.
            assert_eq!(elsewhere(s, q, call::DESTROY, [theirs, 0, 0, 0]), None);
            assert_eq!(step(s, q), (None, true));
            assert_eq!(Fake::frames().free_count(), free);
            assert!(s.global().objects.get(sub_object).is_some());
            *seen.borrow_mut() = true;
        });
        assert!(*waited.borrow());
        assert_eq!(outcome, failed(status::GONE), "step {at}");
        let s = w.rig.scheduler.clone();
        let answer = loop {
            if let (Some(answer), _) = step(&s, w.q) {
                break answer;
            }
        };
        assert_eq!(answer[0], status::OK);
        assert!(!w.rig.exists(w.sub_object));
        assert!(w.rig.left(w.budget) >= total);
        assert_eq!(w.rig.scheduler.charged_ahead(), 0);
        w.rig.check();
    }
}

#[test]
fn a_revocation_in_the_window_answers_gone() {
    for at in WHEN {
        let mut w = world();
        // `q` lends `p` a capability to the budget, and takes it back.
        let lent = w
            .rig
            .scheduler
            .give(w.rig.domain(w.q), w.theirs, w.rig.domain(w.p), rights::ALL);
        let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
        let (q, theirs) = (w.q, w.theirs);
        let (who, slot) = (w.p, lent);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            let answer = elsewhere(s, q, call::REVOKE, [theirs, 0, 0, 0]).unwrap();
            assert_eq!(answer[..2], [status::OK, 1]);
        });
        assert_eq!(outcome, failed(status::GONE), "step {at}");
        nothing_left(&w, frames, left);
    }
}

/// Another thread of the domain deletes the capability, and another lands in
/// its slot.
#[test]
fn a_capability_that_left_its_slot_in_the_window_answers_gone() {
    for at in WHEN {
        let mut w = world();
        let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
        let (t, sub) = (w.t, w.sub);
        let (who, slot) = (w.p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            assert_eq!(elsewhere(s, t, call::DELETE, [sub, 0, 0, 0]).unwrap()[0], status::OK);
            let again = elsewhere(s, t, call::DERIVE, [B, rights::ALL, 0, 0]).unwrap();
            assert_eq!(again[..2], [status::OK, sub]);
        });
        assert_eq!(outcome, failed(status::GONE), "step {at}");
        nothing_left(&w, frames, left);
    }
}

#[test]
fn a_thread_stopped_in_the_window_is_never_answered() {
    for at in WHEN {
        let mut w = world();
        let left = w.rig.left(w.sub_object);
        let (p, t, thread) = (w.p, w.t, w.thread);
        let free = Fake::frames().free_count();
        // `t` allocates from its domain's capability, and `p` stops it.
        let (who, slot) = (t, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            assert_eq!(elsewhere(s, p, call::THREAD_STOP, [thread, 0, 0, 0]), None);
        });
        assert_eq!(outcome, Outcome::Ended, "step {at}");
        assert_eq!(w.rig.left(w.sub_object), left);
        assert_eq!(Fake::frames().free_count(), free);
        w.rig.check();
    }
}

#[test]
fn a_domain_ended_in_the_window_leaves_nothing() {
    for at in WHEN {
        let mut w = world();
        let left = w.rig.left(w.sub_object);
        let p = w.p;
        let (who, slot) = (p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            s.end(p, format_args!("ended by the test"));
        });
        assert_eq!(outcome, Outcome::Ended, "step {at}");
        assert_eq!(w.rig.scheduler.charged_ahead(), 0);
        assert_eq!(w.rig.left(w.sub_object), left);
        w.rig.check();
    }
}

/// The one way a thread is retired while its core is zeroing: the frames are
/// still the core's, and go when it takes the lock.
#[test]
fn every_domain_ended_in_the_window_leaves_nothing() {
    // What is free once every domain is gone, with no allocation at all.
    let expected = {
        let w = world();
        w.rig.scheduler.end_all(format_args!("ended by the test"));
        Fake::frames().free_count()
    };
    for at in WHEN {
        let mut w = world();
        let (who, slot) = (w.p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            s.end_all(format_args!("ended by the test"));
            // The core's frames are not free yet.
            assert!(Fake::frames().free_count() + 16 * (at - 1) <= expected);
        });
        assert_eq!(outcome, Outcome::Ended, "step {at}");
        assert_eq!(Fake::frames().free_count(), expected);
        assert_eq!(w.rig.scheduler.charged_ahead(), 0);
    }
}

#[test]
fn two_threads_allocate_from_one_budget_at_once() {
    for at in WHEN {
        let mut w = world();
        let left = w.rig.left(w.sub_object);
        let (t, sub) = (w.t, w.sub);
        let (who, slot) = (w.p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            // Its own destination: the first call chose the lowest free slot
            // when it began, and would find it taken.
            let other = elsewhere_exact(s, t, call::ALLOCATE, [sub, 8, 29, 0]);
            assert_eq!(other.unwrap()[0], status::OK);
        });
        assert!(matches!(outcome, Outcome::Reply([status::OK, ..])), "{outcome:?}");
        // Both, each with its page list, and the chunk they sit in.
        assert!(left - w.rig.left(w.sub_object) >= PAGES as usize + 1 + 9);
        assert_eq!(w.rig.scheduler.charged_ahead(), 0);
        w.rig.check();
    }
}

#[test]
fn a_table_filled_in_the_window_answers_full() {
    for at in WHEN {
        let mut w = world();
        let (frames, left) = (w.rig.frames_used(), w.rig.left(w.sub_object));
        let t = w.t;
        let (who, slot) = (w.p, w.sub);
        let outcome = in_window_of(&mut w, who, slot, at, move |s| {
            while elsewhere(s, t, call::DERIVE, [B, rights::ALL, 0, 0]).unwrap()[0] == status::OK {}
        });
        assert_eq!(outcome, failed(status::OCCUPIED), "step {at}");
        nothing_left(&w, frames, left);
    }
}

/// Random calls by the other program and the other thread in random windows of
/// a series of allocations; after each call the accounts must balance, and
/// at the end the budget has all its pages back.
#[test]
fn random_calls_in_the_windows_lose_nothing() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let rounds = if cfg!(miri) { 2 } else { 200 };
    for round in 0..rounds {
        let mut w = world();
        let total = w.rig.left(w.budget) + SUB as usize;
        let mut destroying = false;
        for _ in 0..6 {
            let (q, t, sub, theirs) = (w.q, w.t, w.sub, w.theirs);
            let what = random(if destroying { 3 } else { 7 });
            let pages = 1 + random(PAGES);
            let at = 1 + random(pages.div_ceil(16)) as usize;
            let destroyed = Rc::new(RefCell::new(false));
            let seen = destroyed.clone();
            let s = w.rig.scheduler.clone();
            let hook = move || match what {
                0 => drop(elsewhere(&s, t, call::ALLOCATE, [sub, 3, 0, 0])),
                1 => drop(elsewhere(&s, t, call::SPLIT, [B, 5, 0, 0])),
                2 => drop(elsewhere(&s, q, call::ALLOCATE, [B, 40, 0, 0])),
                3 => drop(elsewhere(&s, t, call::DELETE, [sub, 0, 0, 0])),
                4 => drop(elsewhere(&s, q, call::REVOKE, [theirs, 0, 0, 0])),
                5 => {
                    elsewhere(&s, q, call::DESTROY, [theirs, 0, 0, 0]);
                    *seen.borrow_mut() = true;
                }
                _ => {}
            };
            w.rig.paused = true;
            let mut hook = Some(hook);
            if at == 1 {
                w.rig.world.in_next_window(hook.take().unwrap());
            }
            let (p, sub) = (w.p, w.sub);
            let mut outcome = w.rig.call(p, call::ALLOCATE, [sub, pages, 0, 0]);
            let mut step_number = 1;
            while outcome == Outcome::Blocked {
                step_number += 1;
                if step_number == at {
                    w.rig.world.in_next_window(hook.take().unwrap());
                }
                outcome = w.rig.step(w.p);
                let s = w.rig.scheduler.clone();
                if *destroyed.borrow() && s.is_working(s.id(w.q)) {
                    step(&s, w.q);
                }
            }
            w.rig.paused = false;
            destroying |= *destroyed.borrow();
            match outcome {
                Outcome::Reply([status::OK, slot, _]) => {
                    w.rig.ok(w.p, call::DELETE, [slot, 0, 0, 0]);
                }
                Outcome::Reply([status, ..]) => assert!(
                    [status::GONE, status::NO_CAPABILITY, status::NO_MEMORY, status::OCCUPIED]
                        .contains(&status),
                    "round {round}: {status}"
                ),
                other => panic!("round {round}: {other:?}"),
            }
            let s = w.rig.scheduler.clone();
            while s.is_working(s.id(w.q)) {
                step(&s, w.q);
            }
            assert_eq!(s.charged_ahead(), 0);
        }
        let s = w.rig.scheduler.clone();
        if w.rig.exists(w.sub_object) && !destroying {
            elsewhere(&s, w.q, call::DESTROY, [w.theirs, 0, 0, 0]);
            while s.is_working(s.id(w.q)) {
                step(&s, w.q);
            }
        }
        if !w.rig.exists(w.sub_object) {
            assert!(w.rig.left(w.budget) <= total);
        }
    }
}

#[test]
fn the_window_only_opens_for_a_call_that_is_allowed() {
    let mut w = world();
    let opened = Rc::new(RefCell::new(false));
    let seen = opened.clone();
    w.rig.world.in_next_window(move || *seen.borrow_mut() = true);
    assert_eq!(w.rig.call(w.p, call::ALLOCATE, [w.sub, 0, 0, 0]), failed(status::INVALID));
    assert_eq!(w.rig.call(w.p, call::ALLOCATE, [20, 1, 0, 0]), failed(status::NO_CAPABILITY));
    assert!(!*opened.borrow());
    assert_eq!(w.rig.call(w.q, call::DESTROY, [w.theirs, 0, 0, 0]), Outcome::Reply(OK));
}
