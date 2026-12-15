//! The locks of the IPC path: their order, which calls stay off the global
//! lock, and the hand-over between a core that blocks a process and the core
//! that wakes it.

use super::harness::{OK, Outcome, Rig, place_destination};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::scheduler::{After, BUDGET_SLOT, Event, NONE, State, call, status};
use crate::sync::{SpinLock, rank};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const BIG: usize = 4096;

#[test]
fn locks_taken_in_rank_order_are_allowed() {
    let (a, b, c) = (SpinLock::new(0), SpinLock::new(0), SpinLock::new(0));
    let _a = a.lock_rank(rank::WORLD);
    let _b = b.lock_rank(rank::TABLE | 3);
    let _c = c.lock_rank(rank::OBJECT);
    // An unranked lock is not checked.
    let d = SpinLock::new(0);
    let _d = d.lock();
}

#[test]
#[should_panic(expected = "lock order violated")]
fn a_lock_of_a_lower_rank_after_a_higher_one_is_caught() {
    let (a, b) = (SpinLock::new(0), SpinLock::new(0));
    let _a = a.lock_rank(rank::REPLY);
    let _b = b.lock_rank(rank::OBJECT);
}

#[test]
#[should_panic(expected = "lock order violated")]
fn two_tables_must_be_taken_in_the_order_of_their_numbers() {
    let (a, b) = (SpinLock::new(0), SpinLock::new(0));
    let _a = a.lock_rank(rank::TABLE | 5);
    let _b = b.lock_rank(rank::TABLE | 2);
}

#[test]
fn a_released_lock_no_longer_counts_against_the_order() {
    let (a, b) = (SpinLock::new(0), SpinLock::new(0));
    drop(a.lock_rank(rank::REPLY));
    let _b = b.lock_rank(rank::OBJECT);
}

/// A client `c` that can send and call, a server `s` that can receive and has
/// made a reply object in slot `REPLY`, a notification they both hold, and
/// their endpoint.
fn service() -> (Rig, usize, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let notification = rig.notification();
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::GRANT),
            (notification, rights::SIGNAL | rights::WAIT),
        ],
        budget_c,
    );
    let s = rig.spawn(
        &[
            (endpoint, rights::RECEIVE),
            (notification, rights::SIGNAL | rights::WAIT),
        ],
        budget_s,
    );
    // Slot 2 is the reply object (slots 0 and 1 are the two capabilities).
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
    assert_eq!(made[1], 2);
    (rig, c, s, endpoint)
}

fn receive() -> [u64; 8] {
    [0 | 2 << 16, 0, NONE, NEVER, 0, 0, 0, 0]
}

fn message(label: u64) -> [u64; 8] {
    [0, label, NONE, NEVER, 1, 2, 3, 4]
}

fn answer(label: u64) -> [u64; 8] {
    [2, label, NONE, 0, 5, 6, 7, 8]
}

#[test]
fn calls_without_capabilities_never_take_the_global_lock() {
    let (mut rig, c, s, _) = service();
    let before = rig.scheduler.slow_calls();
    // A receiver waits, a send is delivered, a sender waits, a receiver takes it.
    assert_eq!(rig.call8(s, call::RECEIVE, receive()), Outcome::Blocked);
    assert_eq!(rig.call8(c, call::SEND, message(1)), Outcome::Reply(OK));
    rig.woken(s).unwrap();
    assert_eq!(rig.call8(c, call::SEND, message(2)), Outcome::Blocked);
    assert!(matches!(
        rig.call8(s, call::RECEIVE, receive()),
        Outcome::Reply([status::OK, 2, _])
    ));
    rig.woken(c).unwrap();
    // A call, answered by REPLY_RECEIVE, answered once more by REPLY.
    assert_eq!(rig.call8(c, call::CALL, message(3)), Outcome::Blocked);
    assert!(matches!(rig.call8(s, call::RECEIVE, receive()), Outcome::Reply([status::OK, ..])));
    assert_eq!(rig.call8(s, call::REPLY, answer(4)), Outcome::Reply(OK));
    rig.woken(c).unwrap();
    assert_eq!(rig.call8(c, call::CALL, message(5)), Outcome::Blocked);
    assert!(matches!(rig.call8(s, call::RECEIVE, receive()), Outcome::Reply([status::OK, ..])));
    assert_eq!(
        rig.call8(s, call::REPLY_RECEIVE, [receive()[0], 6, NONE, NEVER, 0, 0, 0, 0]),
        Outcome::Blocked
    );
    rig.woken(c).unwrap();
    assert_eq!(rig.call8(c, call::SEND, message(9)), Outcome::Reply(OK));
    rig.woken(s).unwrap();
    // A signal, a wait that finds it, a wait that waits, a signal that wakes it.
    assert_eq!(rig.call(c, call::SIGNAL, [1, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(
        rig.call(s, call::WAIT, [1, 0, 0, NEVER]),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.call(s, call::WAIT, [1, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(rig.call(c, call::SIGNAL, [1, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(rig.woken(s), Some([status::OK, 1, 0]));
    // A wait that gives up, and a call that times out.
    assert_eq!(rig.call(s, call::WAIT, [1, 0, 0, rig.world.now() + 10]), Outcome::Blocked);
    rig.advance(100);
    assert_eq!(rig.woken(s), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(
        rig.scheduler.slow_calls(),
        before,
        "none of these took the global lock"
    );
    rig.check();
}

#[test]
fn a_message_with_capabilities_takes_the_global_lock_and_so_does_its_receiver() {
    let (mut rig, c, s, _) = service();
    // Queued: the sender carries a capability, so the send takes the lock.
    let before = rig.scheduler.slow_calls();
    let mut args = message(1);
    args[2] = 1 | 0xffff << 16 | 0xffff << 32 | 0xffff << 48;
    assert_eq!(rig.call8(c, call::SEND, args), Outcome::Blocked);
    assert_eq!(rig.scheduler.slow_calls(), before + 1);
    // A receive finds the queued sender carries something, and is made again
    // with the lock: one more.
    let mut take = receive();
    take[0] |= 1 << 32;
    let outcome = rig.call8(s, call::RECEIVE, take);
    assert!(matches!(outcome, Outcome::Reply([status::OK, 1, _])), "{outcome:?}");
    assert_eq!(rig.scheduler.slow_calls(), before + 2);
    assert_eq!(rig.woken(c), Some(OK));
    rig.check();
}

#[test]
fn a_receive_with_a_queued_call_that_carries_nothing_stays_off_the_lock_even_after_a_carrying_one_left()
{
    let (mut rig, c, s, _) = service();
    let mut args = message(1);
    args[2] = 1 | 0xffff << 16 | 0xffff << 32 | 0xffff << 48;
    assert_eq!(rig.call8(c, call::SEND, args), Outcome::Blocked);
    // The server's table is too small to take it (accept 0): refused, and
    // the next sender is tried.
    let before = rig.scheduler.slow_calls();
    assert_eq!(rig.call8(s, call::RECEIVE, receive()), Outcome::Blocked);
    assert_eq!(rig.woken(c), Some([status::REFUSED, 0, 0]));
    assert_eq!(rig.scheduler.slow_calls(), before + 1);
    // Now a plain one.
    let before = rig.scheduler.slow_calls();
    assert_eq!(rig.call8(c, call::SEND, message(2)), Outcome::Reply(OK));
    assert_eq!(rig.scheduler.slow_calls(), before);
    rig.check();
}

/// What a core does with a call: the system call itself, without stopping the
/// process, which is the kernel's to do next.
fn call_only(rig: &mut Rig, p: usize, number: u64, mut args: [u64; 8]) -> After<FakeContext> {
    place_destination(&rig.scheduler, p, number, &mut args);
    rig.scheduler
        .finish(rig.scheduler.id(p), FakeContext::default(), Event::Syscall { number, args }, 0)
}

#[test]
fn a_wake_up_before_the_core_has_parked_the_process_is_handed_back_to_it() {
    let (mut rig, c, s, _) = service();
    // The server's core blocks it, and is yet to switch away from its tables.
    assert!(matches!(
        call_only(&mut rig, s, call::RECEIVE, receive()),
        After::Stop
    ));
    assert_eq!(rig.state(s), State::Receiving(rig.object_in(s, 0).unwrap()));
    // Another core's client delivers a message meanwhile.
    assert_eq!(rig.call8(c, call::SEND, message(7)), Outcome::Reply(OK));
    assert_eq!(rig.state(s), State::Ready);
    // Nothing was queued: the process's own core is still on its way out.
    assert!(rig.world.take_runs().is_empty());
    // When it has, it is handed the process, with its results, to run on.
    let run = rig.scheduler.park(rig.scheduler.id(s)).expect("woken before it was parked");
    assert_eq!(run.thread, s);
    assert_eq!(run.domain, rig.domain(s));
    assert_eq!(run.context.result.unwrap()[..3], [status::OK, 7, NONE]);
    assert!(rig.world.take_runs().is_empty());
    // And only once: it runs, calls again, and blocks as usual.
    assert_eq!(rig.call8(s, call::RECEIVE, receive()), Outcome::Blocked);
    rig.check();
}

#[test]
fn a_process_parked_before_the_wake_up_is_queued_by_it() {
    let (mut rig, c, s, _) = service();
    assert!(matches!(
        call_only(&mut rig, s, call::RECEIVE, receive()),
        After::Stop
    ));
    assert!(rig.scheduler.park(rig.scheduler.id(s)).is_none());
    assert!(rig.world.take_runs().is_empty());
    assert_eq!(rig.call8(c, call::SEND, message(7)), Outcome::Reply(OK));
    assert_eq!(rig.woken(s), Some([status::OK, 7, NONE]));
    rig.check();
}

#[test]
fn a_deadline_that_comes_before_the_core_has_parked_the_process_is_handed_back_too() {
    let (mut rig, _, s, _) = service();
    let deadline = rig.world.now() + 100;
    let mut args = receive();
    args[3] = deadline;
    assert!(matches!(
        call_only(&mut rig, s, call::RECEIVE, args),
        After::Stop
    ));
    rig.world.advance(1_000);
    for (thread, epoch) in rig.world.take_due() {
        rig.scheduler.timeout(thread, epoch);
    }
    let run = rig.scheduler.park(rig.scheduler.id(s)).expect("timed out before it was parked");
    assert_eq!(run.context.result.unwrap()[0], status::TIMED_OUT);
    assert!(!rig.has_deadlines());
    rig.check();
}

#[test]
fn an_object_slot_is_free_again_when_its_object_goes_and_is_found_clean() {
    let (mut rig, _, s, _) = service();
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 0, 0, 0]);
    let slot = made[1];
    let first = rig.scheduler.capability_of(rig.domain(s), slot).unwrap();
    assert_eq!(rig.ok(s, call::DELETE, [slot, 0, 0, 0])[0], status::OK);
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 0, 0, 0]);
    let second = rig.scheduler.capability_of(rig.domain(s), made[1]).unwrap();
    assert_eq!(second.slot, first.slot, "the slot is reused");
    // And it is a new endpoint: nobody is in it, and it works.
    assert_eq!(
        rig.call8(s, call::SEND, [made[1], 0, NONE, 0, 0, 0, 0, 0]),
        Outcome::Reply([status::TIMED_OUT, 0, 0])
    );
    rig.check();
}


/// The scene of the generation tests: thread `old` has been stopped by its
/// core, which has yet to `park` it, waiting on a notification; its domain is
/// ended, as if by another core, which leaves the thread to its own core to
/// end; that core parks it, which ends it; and a new domain's thread, `new`,
/// takes the same slot. What the tests then send to the slot are what was
/// still on its way for `old`: a second `park`, a deadline, a `finish`.
/// Returns the rig, the client `c`, the old thread's id, and the
/// new thread's slot, which is the old one's.
fn reused_slot() -> (Rig, usize, crate::scheduler::ThreadId, usize) {
    let (mut rig, c, s, _) = service();
    let notification = rig.object_in(s, 1).unwrap();
    let old = rig.scheduler.id(s);
    assert!(matches!(
        call_only(&mut rig, s, call::WAIT, [1, 0, 0, NEVER, 0, 0, 0, 0]),
        After::Stop
    ));
    rig.scheduler.end(s, format_args!("ended by the test"));
    assert!(rig.alive(s), "its core holds it: it is ended when that core parks it");
    assert!(rig.scheduler.park(old).is_none());
    assert!(!rig.alive(s));
    let budget = rig.budget(BUDGET);
    let new = rig.spawn(&[(notification, rights::SIGNAL | rights::WAIT)], budget);
    assert_eq!(new, s, "the new thread takes the slot the old one left");
    assert_eq!(rig.scheduler.id(new).slot, old.slot);
    assert_eq!(rig.scheduler.id(new).generation, old.generation + 1);
    (rig, c, old, new)
}

#[test]
fn a_late_park_of_an_ended_thread_does_not_mark_the_new_thread_in_its_slot_parked() {
    let (mut rig, c, old, new) = reused_slot();
    // The new thread blocks, and its own core has yet to park it.
    assert!(matches!(
        call_only(&mut rig, new, call::WAIT, [0, 0, 0, NEVER, 0, 0, 0, 0]),
        After::Stop
    ));
    // The old thread's core parks it, late: nothing happens.
    assert!(rig.scheduler.park(old).is_none());
    // Had that marked the new thread parked, this wake-up would queue it
    // while its core still holds it, and the fast path would hand off to it.
    assert_eq!(rig.call(c, call::SIGNAL, [1, 0, 0, 0]), Outcome::Reply(OK));
    assert!(rig.world.take_runs().is_empty(), "queued while its core held it");
    let run = rig
        .scheduler
        .park(rig.scheduler.id(new))
        .expect("woken before it was parked");
    assert_eq!(run.id(), rig.scheduler.id(new));
    assert_eq!(run.context.result.unwrap()[0], status::OK);
    rig.check();
}

#[test]
fn a_late_finish_of_an_ended_thread_does_nothing_to_the_new_thread_in_its_slot() {
    let (mut rig, c, old, new) = reused_slot();
    // The old thread's core hands back what brought it into the kernel: a
    // call that would block the thread that now has the slot.
    let event = Event::Syscall {
        number: call::WAIT,
        args: [1, 0, 0, NEVER, 0, 0, 0, 0],
    };
    assert!(matches!(
        rig.scheduler.finish(old, FakeContext::default(), event, 0),
        After::Stop
    ));
    assert_eq!(rig.state(new), State::Ready);
    assert!(rig.world.take_runs().is_empty());
    assert!(rig.scheduler.park(old).is_none());
    // The new thread is as it was: it blocks and is woken as usual.
    assert_eq!(rig.call(new, call::WAIT, [0, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(rig.call(c, call::SIGNAL, [1, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(rig.woken(new), Some([status::OK, 1, 0]));
    rig.check();
}

#[test]
fn a_late_deadline_of_an_ended_thread_does_not_wake_the_new_thread_in_its_slot() {
    let (mut rig, _, old, new) = reused_slot();
    // The new thread waits with a deadline. Its wait has an epoch of its own
    // (epochs are never reset), but the stale entry is given that epoch too,
    // so that only the generation can tell them apart.
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call(new, call::WAIT, [0, 0, 0, deadline]),
        Outcome::Blocked
    );
    let asked = rig.world.deadlines();
    assert_eq!(asked.len(), 1);
    let (_, id, epoch, _) = asked[0];
    assert_eq!(id, rig.scheduler.id(new));
    rig.scheduler.timeout(old, epoch);
    assert_eq!(rig.state(new), State::Waiting(rig.object_in(new, 0).unwrap()));
    assert!(rig.world.take_runs().is_empty());
    // The real one still works, once the time has come.
    rig.advance(1_000);
    assert_eq!(rig.woken(new), Some([status::TIMED_OUT, 0, 0]));
    rig.check();
}
