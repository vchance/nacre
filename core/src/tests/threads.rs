//! Threads: the four calls, a thread's end by its own call, by another's, by
//! its domain's end and by a fault, and what a core that holds a thread must
//! do before the thread's domain can go.
//!
//! The rig has no cores. A thread the rig has made a call for counts as held
//! by core 0 until its core lets go of it (a blocking call and the `park` that
//! follows). A thread started and then `take_run` and `admit`ted counts as held
//! by the core given, which is how a test makes one run "on another core".

use super::harness::{OK, Outcome, Rig, failed, place_destination};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::object::Object;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, MAX_THREADS, NO_SLOT, NONE, State, ThreadId, call, status,
};
use crate::space::{USER_BASE, USER_END};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;

/// A domain with one thread, `p`, holding a notification (slot 0).
fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[(notification, rights::SIGNAL | rights::WAIT)], budget);
    (rig, p, budget)
}

/// The thread slot and generation the thread capability in `slot` of `p`'s
/// domain names.
fn named(rig: &Rig, p: usize, slot: u64) -> ThreadId {
    let object = rig.object_in(p, slot).expect("a capability");
    match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, generation }) => ThreadId { slot, generation },
        _ => panic!("not a thread"),
    }
}

/// `p` makes a thread: its capability's slot, and the thread's slot.
fn create(rig: &mut Rig, p: usize) -> (u64, usize) {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    (slot, named(rig, p, slot).slot)
}

/// `p` makes a thread and starts it, and a core `core` takes it off its
/// queue and runs it: returns its capability slot and its slot.
fn run_on(rig: &mut Rig, p: usize, core: usize) -> (u64, usize) {
    let (slot, t) = create(rig, p);
    rig.ok(p, call::THREAD_START, [slot, ENTRY, STACK, 99]);
    let id = rig.scheduler.id(t);
    let run = rig.world.take_run(id).expect("queued by the start");
    assert!(rig.scheduler.admit(run.id(), core).is_some());
    (slot, t)
}

/// A thread's call, as its core makes it, when the result matters less than
/// what the call did: whether the thread goes on.
fn finish(rig: &mut Rig, t: usize, number: u64, mut args: [u64; 8]) -> After<FakeContext> {
    place_destination(&rig.scheduler, t, number, &mut args);
    rig.scheduler
        .finish(rig.scheduler.id(t), FakeContext::default(), Event::Syscall { number, args }, 1)
}

#[test]
fn a_thread_is_made_stopped_started_once_and_ends_by_its_own_call() {
    let (mut rig, p, budget) = one();
    let d = rig.domain(p);
    let left = rig.left(budget);
    let (cap, t) = create(&mut rig, p);
    assert_ne!(t, p);
    assert!(rig.alive(t));
    assert_eq!(rig.state(t), State::Stopped);
    assert_eq!(rig.scheduler.domain_of(t), d);
    assert_eq!(rig.rights_in(p, cap), Some(rights::CONTROL));
    assert!(rig.world.queued().is_empty(), "stopped, so queued nowhere");
    // The object is paid for like an endpoint: a share of a chunk, here the
    // one the program's own memory is in.
    assert_eq!(rig.left(budget), left);
    assert_eq!(rig.scheduler.global().objects.chunks_paid_by(budget), 1);
    rig.check();
    // Started: queued on the caller's core with what it was given.
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 99]);
    let run = rig.world.take_run(rig.scheduler.id(t)).expect("queued");
    assert_eq!(
        (run.domain, run.context.entry, run.context.stack, run.context.argument),
        (d, ENTRY as usize, STACK as usize, 99)
    );
    assert!(rig.scheduler.admit(run.id(), 1).is_some());
    assert_eq!(rig.state(t), State::Ready);
    // Twice is invalid, whether or not it has run.
    assert_eq!(rig.call(p, call::THREAD_START, [cap, ENTRY, STACK, 1]), failed(status::INVALID));
    // It ends itself; the domain, and its other thread, go on.
    assert_eq!(rig.call(t, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert!(!rig.alive(t));
    assert!(rig.alive(p));
    assert!(rig.scheduler.global().domains[d].is_some());
    // The capability stays, and reads as dead.
    assert!(rig.object_in(p, cap).is_some());
    assert_eq!(rig.call(p, call::THREAD_START, [cap, ENTRY, STACK, 1]), failed(status::GONE));
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), failed(status::GONE));
    // Its slot is free for another thread, which a capability to the first
    // does not name.
    let (again, t2) = create(&mut rig, p);
    assert_eq!(t2, t, "the slot is reused");
    assert_eq!(named(&rig, p, again).generation, named(&rig, p, cap).generation + 1);
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), failed(status::GONE));
    assert!(rig.alive(t2), "the stale capability did not end the new thread");
    rig.check();
}

#[test]
fn what_start_refuses() {
    let (mut rig, p, _) = one();
    let (cap, _) = create(&mut rig, p);
    for (entry, stack) in [
        (0, STACK),
        (USER_END as u64, STACK),
        (ENTRY, 0),
        (ENTRY, USER_BASE as u64),
        (ENTRY, USER_END as u64 + 1),
        (u64::MAX, u64::MAX),
    ] {
        assert_eq!(
            rig.call(p, call::THREAD_START, [cap, entry, stack, 0]),
            failed(status::INVALID),
            "{entry:#x} {stack:#x}"
        );
    }
    // The end of the space is a stack's top.
    let (top, _) = create(&mut rig, p);
    rig.ok(p, call::THREAD_START, [top, ENTRY, USER_END as u64, 0]);
    // Not a thread, no capability, and no right.
    assert_eq!(rig.call(p, call::THREAD_START, [0, ENTRY, STACK, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::THREAD_START, [20, ENTRY, STACK, 0]), failed(status::NO_CAPABILITY));
    let none = rig.ok(p, call::DERIVE, [cap, 0, 0, 0])[1];
    assert_eq!(rig.call(p, call::THREAD_START, [none, ENTRY, STACK, 0]), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::THREAD_STOP, [none, 0, 0, 0]), failed(status::NOT_PERMITTED));
    // A budget that cannot pay, and a table that is full.
    assert_eq!(rig.call(p, call::THREAD_CREATE, [0, 0, 0, 0]), failed(status::NO_CAPABILITY));
    rig.check();
}

#[test]
fn a_thread_capability_is_the_authority_to_start_it_but_not_to_stop_it_from_outside() {
    let (mut rig, p, _) = one();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    let q = rig.spawn(&[(notification, rights::ALL)], budget);
    let (cap, _) = create(&mut rig, p);
    let given = rig.scheduler.give(rig.domain(p), cap, rig.domain(q), rights::CONTROL);
    // Starting it starts it in its own domain, not the caller's.
    rig.ok(q, call::THREAD_START, [given, ENTRY, STACK, 0]);
    assert_eq!(rig.world.queued().len(), 1);
    assert_eq!(rig.call(q, call::THREAD_STOP, [given, 0, 0, 0]), failed(status::INVALID));
    assert!(rig.alive(q) && rig.alive(p));
    rig.check();
}

#[test]
fn the_last_started_thread_to_exit_ends_the_domain_and_a_stopped_one_does_not_count() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    // A thread never started does not keep the domain.
    let (_, never) = create(&mut rig, p);
    assert_eq!(rig.call(p, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert!(!rig.alive(p));
    assert!(!rig.alive(never));
    assert!(rig.scheduler.global().domains[d].is_none());
    assert!(rig.world.log().iter().any(|line| line.contains("exited")));
    rig.check();
}

#[test]
fn threads_exiting_one_by_one_end_the_domain_with_the_last() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (_, t) = run_on(&mut rig, p, 1);
    let (_, u) = run_on(&mut rig, p, 1);
    // `p` goes first: the domain lives on, and `p`'s slot is free once its
    // core has parked it, which the rig does.
    assert_eq!(rig.call(p, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert!(!rig.alive(p));
    assert!(rig.scheduler.global().domains[d].is_some());
    assert_eq!(rig.call(t, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_some());
    assert!(rig.alive(u));
    assert_eq!(rig.call(u, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_none());
    rig.check();
}

#[test]
fn a_thread_that_stops_itself_exits() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (cap, t) = run_on(&mut rig, p, 1);
    // Its own capability: derived from the creator's, as it could be sent.
    let given = rig.scheduler.give(d, cap, d, rights::CONTROL);
    assert_eq!(rig.call(t, call::THREAD_STOP, [given, 0, 0, 0]), Outcome::Ended);
    assert!(!rig.alive(t));
    assert!(rig.alive(p));
    rig.check();
}

#[test]
fn stopping_a_thread_that_was_never_started_frees_it_at_once() {
    let (mut rig, p, _) = one();
    let (cap, t) = create(&mut rig, p);
    rig.ok(p, call::THREAD_STOP, [cap, 0, 0, 0]);
    assert!(!rig.alive(t));
    assert_eq!(rig.call(p, call::THREAD_START, [cap, ENTRY, STACK, 0]), failed(status::GONE));
    rig.check();
}

#[test]
fn stopping_a_blocked_thread_cancels_its_wait() {
    let (mut rig, p, _) = one();
    let (cap, t) = run_on(&mut rig, p, 1);
    // The thread waits on the notification; its core has parked it.
    assert_eq!(rig.call(t, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    assert!(matches!(rig.state(t), State::Waiting(_)));
    // Stopped: ended on the spot, no core holds it.
    rig.world.take_kicks();
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Reply(OK));
    assert!(!rig.alive(t));
    assert!(rig.world.take_kicks().is_empty(), "no core to kick");
    // Nobody waits on the notification any more: a signal is kept, not
    // delivered to a ghost, and `check` finds no thread in its queue.
    assert_eq!(rig.call(p, call::SIGNAL, [0, 0, 0, 0]), Outcome::Reply(OK));
    assert!(rig.world.take_woken_runs().is_empty());
    rig.check();
}

#[test]
fn stopping_a_thread_waiting_to_receive_releases_its_reply_object() {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[(endpoint, rights::RECEIVE | rights::SEND)], budget);
    let reply = rig.ok(p, call::CREATE, [B, 2, 0, 0])[1];
    let reply_object = rig.object_in(p, reply).unwrap();
    let (cap, t) = run_on(&mut rig, p, 1);
    // The thread receives, armed with the reply object, and waits.
    assert_eq!(
        rig.call8(t, call::RECEIVE, [reply << 16, 0, NONE, NEVER, 0, 0, 0, 0]),
        Outcome::Blocked
    );
    assert!(matches!(rig.scheduler.reply_state(reply_object), Some(crate::ipc::ReplyState::Armed(_))));
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Reply(OK));
    assert!(!rig.alive(t));
    assert_eq!(
        rig.scheduler.reply_state(reply_object),
        Some(crate::ipc::ReplyState::Idle),
        "released, for another thread of the server to use"
    );
    rig.check();
}

#[test]
fn stopping_a_queued_thread_takes_it_off_its_queue() {
    let (mut rig, p, _) = one();
    let (cap, t) = create(&mut rig, p);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    assert_eq!(rig.world.queued(), [rig.scheduler.id(t)]);
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Reply(OK));
    assert!(!rig.alive(t));
    assert!(rig.world.queued().is_empty());
    rig.check();
}

#[test]
fn a_core_that_took_a_thread_just_before_it_was_stopped_finds_it_gone() {
    let (mut rig, p, _) = one();
    let (cap, t) = create(&mut rig, p);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    // A core has taken the entry off the queue, and has not looked at the
    // thread yet.
    let run = rig.world.take_run(rig.scheduler.id(t)).unwrap();
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Reply(OK));
    assert!(rig.scheduler.admit(run.id(), 1).is_none(), "it must not run: it ended");
    // Not even once its slot holds another thread.
    let (_, again) = create(&mut rig, p);
    assert_eq!(again, t);
    assert!(rig.scheduler.admit(run.id(), 1).is_none());
    rig.check();
}

#[test]
fn stopping_a_thread_that_runs_on_another_core_waits_for_that_core() {
    let (mut rig, p, _) = one();
    let (cap, t) = run_on(&mut rig, p, 1);
    rig.world.take_kicks();
    // The caller blocks, the target's core is kicked, the target is marked.
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.world.take_kicks(), [1]);
    assert!(rig.alive(t), "its core still holds it");
    assert!(matches!(rig.state(p), State::Stopping(id) if id == rig.scheduler.id(t)));
    assert!(!rig.is_woken(p));
    // Its core next enters the kernel, with a call: it is not made, the core
    // stops the thread, and the caller wakes.
    assert_eq!(rig.call(t, call::SIGNAL, [0, 0, 0, 0]), Outcome::Ended);
    assert!(!rig.alive(t));
    assert_eq!(rig.woken(p), Some(OK));
    assert_eq!(rig.state(p), State::Ready);
    rig.check();
}

#[test]
fn a_thread_kicked_while_in_user_mode_is_ended_by_the_interrupt() {
    let (mut rig, p, _) = one();
    let (cap, t) = run_on(&mut rig, p, 1);
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
    // The interrupt arrives: the core, in the kernel's tables, says so.
    let id = rig.scheduler.id(t);
    assert!(!rig.scheduler.interrupted(id));
    assert!(!rig.alive(t));
    rig.collect();
    assert_eq!(rig.woken(p), Some(OK));
    rig.check();
}

#[test]
fn a_thread_kicked_while_its_call_blocks_it_is_ended_when_its_core_parks_it() {
    let (mut rig, p, _) = one();
    let (cap, t) = run_on(&mut rig, p, 1);
    // The thread's call blocks it; its core has yet to park it.
    assert!(matches!(finish(&mut rig, t, call::WAIT, [0, 0, 0, NEVER, 0, 0, 0, 0]), After::Stop));
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
    // Marked, and out of the wait: `check` finds it in no queue.
    assert_eq!(rig.state(t), State::Ready);
    rig.check();
    // The core parks it: that ends it, and wakes the caller.
    assert!(rig.scheduler.park(rig.scheduler.id(t)).is_none());
    assert!(!rig.alive(t));
    rig.collect();
    assert_eq!(rig.woken(p), Some(OK));
    rig.check();
}

#[test]
fn two_threads_stopping_each_other_do_not_wait_for_ever() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (cap, t) = run_on(&mut rig, p, 1);
    // `t`'s capability to `p`, as a third thread, which `t` would have been
    // sent, could make it: here, a thread `u` of the domain that `t` stops.
    let theirs = rig.scheduler.give(d, cap, d, rights::CONTROL);
    // `p` stops `t`, which runs on core 1: `p` blocks.
    assert_eq!(rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
    // `t`, which has been marked, makes the call that stops another thread
    // before its core sees the mark: nothing is made, it ends, and `p` is
    // woken, though `p` is the thread `t` would have waited for.
    assert!(matches!(
        finish(&mut rig, t, call::THREAD_STOP, [theirs, 0, 0, 0, 0, 0, 0, 0]),
        After::Stop
    ));
    assert!(rig.scheduler.park(rig.scheduler.id(t)).is_none());
    assert!(!rig.alive(t));
    rig.collect();
    assert_eq!(rig.woken(p), Some(OK));
    rig.check();
}

#[test]
fn exit_ends_every_thread_and_frees_the_space_when_the_last_core_lets_go() {
    let (mut rig, p, budget) = one();
    let d = rig.domain(p);
    let (_, running) = run_on(&mut rig, p, 1);
    let (_, also) = run_on(&mut rig, p, 2);
    let (cap, queued) = create(&mut rig, p);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let (_, blocked) = run_on(&mut rig, p, 3);
    assert_eq!(rig.call(blocked, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    let (_, unstarted) = create(&mut rig, p);
    rig.world.take_kicks();
    let space = rig.scheduler.inspect(d, |m| m.space.table_count()).unwrap();
    // `p` exits the program: its core is the caller's, the other two cores
    // hold threads of it.
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    let mut kicks = rig.world.take_kicks();
    kicks.sort();
    assert_eq!(kicks, [1, 2], "the cores that run its threads were kicked");
    // What no core holds is gone; what a core holds is marked.
    assert!(!rig.alive(blocked) && !rig.alive(queued) && !rig.alive(unstarted));
    assert!(rig.world.queued().is_empty());
    assert!(!rig.alive(p), "the caller's core had left the tables: ended");
    assert!(rig.alive(running) && rig.alive(also));
    // The domain's capabilities are gone, and its address space is not.
    assert!(rig.scheduler.capability_of(d, 0).is_none());
    assert_eq!(
        rig.scheduler.inspect(d, |m| m.space.table_count()),
        Some(space),
        "the space is still there"
    );
    {
        let global = rig.scheduler.global();
        let domain = global.domains[d].as_ref().unwrap();
        assert!(domain.ending);
    }
    // The first of those cores to stop its thread frees nothing.
    assert!(matches!(finish(&mut rig, running, call::CLOCK, [0; 8]), After::Stop));
    assert!(rig.scheduler.park(rig.scheduler.id(running)).is_none());
    assert!(!rig.alive(running));
    assert!(rig.scheduler.global().domains[d].is_some(), "a thread still runs in it");
    // The last does.
    let id = rig.scheduler.id(also);
    assert!(!rig.scheduler.interrupted(id));
    assert!(!rig.alive(also));
    assert!(rig.scheduler.global().domains[d].is_none());
    assert!(rig.left(budget) == BUDGET, "everything charged to the domain was given back");
    assert_eq!(rig.scheduler.global().objects.references(budget), 1, "the kernel's own");
    rig.check();
}

#[test]
fn a_fault_in_one_thread_ends_the_domain_and_every_thread_in_it() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (_, t) = run_on(&mut rig, p, 1);
    let (_, u) = run_on(&mut rig, p, 2);
    // `p` waits, parked; `u` runs on core 2.
    assert_eq!(rig.call(p, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(rig.fault(t), Outcome::Ended);
    assert!(!rig.alive(t) && !rig.alive(p));
    assert!(rig.alive(u), "held by its core, which is kicked");
    assert!(rig.world.log().iter().any(|line| line.contains("killed")));
    assert!(rig.scheduler.global().domains[d].is_some());
    assert!(matches!(finish(&mut rig, u, call::CLOCK, [0; 8]), After::Stop));
    assert!(rig.scheduler.park(rig.scheduler.id(u)).is_none());
    assert!(!rig.alive(u));
    assert!(rig.scheduler.global().domains[d].is_none());
    rig.check();
}

#[test]
fn threads_of_one_domain_share_its_capabilities() {
    let (mut rig, p, _) = one();
    let (_, t) = run_on(&mut rig, p, 1);
    // `p` waits on the notification; `t` signals it through the same slot.
    assert_eq!(rig.call(p, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(rig.call(t, call::SIGNAL, [0, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(rig.woken(p), Some([status::OK, 1, 0]));
    // A capability `t` derives is in the table `p` sees.
    let derived = rig.ok(t, call::DERIVE, [0, rights::SIGNAL, 0, 0])[1];
    assert_eq!(rig.rights_in(p, derived), Some(rights::SIGNAL));
    // And a deletion by `p` is seen by `t`.
    rig.ok(p, call::DELETE, [derived, 0, 0, 0]);
    assert_eq!(rig.call(t, call::SIGNAL, [derived, 0, 0, 0]), failed(status::NO_CAPABILITY));
    rig.check();
}

/// Two threads of a client domain call a server at once; each is answered
/// the answer to its own message.
#[test]
fn two_threads_of_one_domain_call_a_server_at_the_same_time() {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(&[(endpoint, rights::SEND)], budget_c);
    let s = rig.spawn(&[(endpoint, rights::RECEIVE)], budget_s);
    let reply = rig.ok(s, call::CREATE, [B, 2, 0, 0])[1];
    let (_, t) = run_on(&mut rig, c, 1);
    let receive = reply << 16;
    let message = |label: u64| [0, label, NONE, NEVER, label * 10, 0, 0, 0];
    // Both call, and wait.
    assert_eq!(rig.call8(c, call::CALL, message(1)), Outcome::Blocked);
    assert_eq!(rig.call8(t, call::CALL, message(2)), Outcome::Blocked);
    // The server takes the first.
    let first = rig.call8(s, call::RECEIVE, [receive, 0, NONE, NEVER, 0, 0, 0, 0]);
    assert!(matches!(first, Outcome::Reply([status::OK, ..])), "{first:?}");
    assert_eq!(rig.answer(s)[1] & abi::info::LABEL, 1);
    assert_eq!(rig.answer(s)[4], 10);
    // It answers the first and takes the second, in one call.
    let second = rig.call8(s, call::REPLY_RECEIVE, [receive, 7, NONE, NEVER, 70, 0, 0, 0]);
    assert!(matches!(second, Outcome::Reply([status::OK, ..])), "{second:?}");
    assert_eq!(rig.answer(s)[1] & abi::info::LABEL, 2);
    assert_eq!(rig.answer(s)[4], 20);
    assert_eq!(rig.woken(c).map(|r| r[0]), Some(status::OK));
    assert_eq!(rig.answer(c)[1], 7);
    assert_eq!(rig.answer(c)[4], 70);
    assert!(!rig.is_woken(t), "the second is not answered yet");
    // The answer to the second.
    assert_eq!(rig.call8(s, call::REPLY, [reply, 8, NONE, 0, 80, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(rig.woken(t).map(|r| r[0]), Some(status::OK));
    assert_eq!(rig.answer(t)[1], 8);
    assert_eq!(rig.answer(t)[4], 80);
    rig.check();
}

#[test]
fn thread_slots_are_a_fixed_table_and_ending_the_domain_frees_them() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let mut made = 0;
    loop {
        let result = rig.call(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0]);
        match result {
            Outcome::Reply([status::OK, slot, _]) => {
                made += 1;
                rig.ok(p, call::DELETE, [slot, 0, 0, 0]);
            }
            other => {
                assert_eq!(other, failed(status::NO_MEMORY));
                break;
            }
        }
    }
    assert_eq!(made, MAX_THREADS - 1, "every slot but the caller's");
    rig.check();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_none());
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    rig.spawn(&[(notification, rights::ALL)], budget);
    rig.check();
}

#[test]
fn threads_are_a_feature_of_the_abi() {
    assert_eq!(abi::feature::ALL & abi::feature::THREADS, abi::feature::THREADS);
    assert_eq!(
        [call::THREAD_CREATE, call::THREAD_START, call::THREAD_EXIT, call::THREAD_STOP],
        [20, 21, 22, 23]
    );
}
