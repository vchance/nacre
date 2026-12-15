//! `CALL`, `REPLY`, `REPLY_RECEIVE` and reply objects: every state a reply
//! object and a caller can be in, and what moves them from one to the next,
//! driven one system call at a time.

use super::harness::{OK, Outcome, PAGE_SIZE, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::ipc::ReplyState;
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, State, call, info, status};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const BUDGET: usize = 300;
const BIG: usize = 4096;

/// The slot of the server's reply object, made by the server itself.
const REPLY: u64 = 1;

/// A client `c` that can send and call, a server `s` that can receive and has
/// made a reply object in slot `REPLY`, and their endpoint.
fn service() -> (Rig, usize, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(&[(endpoint, rights::SEND | rights::GRANT)], budget_c);
    let s = rig.spawn(&[(endpoint, rights::RECEIVE)], budget_s);
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
    assert_eq!(made[1], REPLY);
    (rig, c, s, endpoint)
}

fn slots(slots: &[u64]) -> u64 {
    (0..4).fold(0, |word, k| {
        word | slots.get(k).copied().unwrap_or(NO_SLOT) << (16 * k)
    })
}

/// The first slot of a received slots word.
fn first(word: u64) -> u64 {
    word & 0xffff
}

/// `RECEIVE` on endpoint slot 0 with the reply in `REPLY`.
fn receive(accept: u64, deadline: u64) -> [u64; 8] {
    [
        0 | REPLY << 16 | accept << 32,
        0,
        NONE,
        deadline,
        0,
        0,
        0,
        0,
    ]
}

/// A call that must be answered at once with success.
fn ok8(rig: &mut Rig, p: usize, number: u64, args: [u64; 8]) {
    match rig.call8(p, number, args) {
        Outcome::Reply(values) if values[0] == status::OK => {}
        other => panic!("call {number} gave {other:?}"),
    }
}

/// A `CALL` or `SEND` on slot 0 with a label and four words.
fn message(label: u64, words: [u64; 4]) -> [u64; 8] {
    let [a, b, c, d] = words;
    [0, label, NONE, NEVER, a, b, c, d]
}

fn with_deadline(mut args: [u64; 8], deadline: u64) -> [u64; 8] {
    args[3] = deadline;
    args
}

fn reply_state(rig: &Rig, p: usize, slot: u64) -> ReplyState {
    let id = rig.object_in(p, slot).expect("a reply object");
    rig.scheduler.reply_state(id).expect("a reply object")
}

/// `REPLY` with a label and four words.
fn answer(label: u64, words: [u64; 4]) -> [u64; 8] {
    let [a, b, c, d] = words;
    [REPLY, label, NONE, 0, a, b, c, d]
}

#[test]
fn a_call_to_a_waiting_server_is_received_with_its_words_and_waits_for_the_reply() {
    let (mut rig, c, s, _) = service();
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    assert_eq!(
        reply_state(&rig, s, REPLY),
        ReplyState::Armed(s),
        "the server waits with its reply object"
    );
    assert_eq!(
        rig.call8(c, call::CALL, message(7, [1, 2, 3, 4])),
        Outcome::Blocked
    );
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(c));
    // The server got the label with CALLED, no capabilities, no badge, and the words.
    assert!(rig.is_woken(s));
    assert_eq!(
        rig.answer(s),
        [status::OK, 7 | info::CALLED, NONE, 0, 1, 2, 3, 4]
    );
    rig.woken(s);
    assert!(!rig.is_woken(c));

    // It answers; the caller is woken with the reply's label and words.
    assert_eq!(
        rig.call8(s, call::REPLY, answer(8, [5, 6, 7, 8])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.answer(c), [status::OK, 8, NONE, 0, 5, 6, 7, 8]);
    assert_eq!(rig.state(c), State::Ready);
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    // Answering again finds no one.
    assert_eq!(
        rig.call8(s, call::REPLY, answer(9, [0; 4])),
        failed(status::GONE)
    );
    rig.check();
}

#[test]
fn a_call_with_no_server_waiting_queues_and_a_receive_takes_it() {
    let (mut rig, c, s, _) = service();
    assert_eq!(
        rig.call8(c, call::CALL, message(3, [9, 8, 7, 6])),
        Outcome::Blocked
    );
    assert!(matches!(rig.state(c), State::Sending(_)));
    // The server takes it at once, and the caller then waits for the answer.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Reply([status::OK, 3 | info::CALLED, NONE])
    );
    assert_eq!(rig.answer(s)[4..], [9, 8, 7, 6]);
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert!(!rig.is_woken(c));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(c));
    rig.ok(s, call::REPLY, [REPLY, 4, NONE, 0]);
    assert_eq!(rig.woken(c), Some([status::OK, 4, NONE]));
    rig.check();
}

#[test]
fn a_send_leaves_the_reply_idle_and_does_not_say_called() {
    let (mut rig, c, s, _) = service();
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(c, call::SEND, message(5, [0; 4])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(s), Some([status::OK, 5, NONE]));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    // A blocked sender received later is the same.
    assert_eq!(
        rig.call8(c, call::SEND, message(6, [0; 4])),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Reply([status::OK, 6, NONE])
    );
    assert_eq!(rig.woken(c), Some(OK));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    // There is nothing to answer.
    assert_eq!(
        rig.call8(s, call::REPLY, answer(0, [0; 4])),
        failed(status::GONE)
    );
    rig.check();
}

#[test]
fn reply_receive_answers_one_caller_and_waits_for_the_next() {
    let (mut rig, c, s, endpoint) = service();
    let budget = rig.budget(BUDGET);
    let d = rig.spawn(&[(endpoint, rights::SEND)], budget);
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(c, call::CALL, message(1, [10, 0, 0, 0])),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(d, call::CALL, message(2, [20, 0, 0, 0])),
        Outcome::Blocked
    );
    rig.woken(s).unwrap();
    // c is first; d waits in the queue, so the server takes it in the same call.
    let mut args = receive(0, NEVER);
    args[1] = 11;
    args[4] = 100;
    assert_eq!(
        rig.call8(s, call::REPLY_RECEIVE, args),
        Outcome::Reply([status::OK, 2 | info::CALLED, NONE])
    );
    assert_eq!(rig.answer(s)[4], 20);
    assert_eq!(rig.answer(c), [status::OK, 11, NONE, 0, 100, 0, 0, 0]);
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(d));
    // Nobody waits now: the server answers d and waits again.
    args[1] = 22;
    args[4] = 200;
    assert_eq!(rig.call8(s, call::REPLY_RECEIVE, args), Outcome::Blocked);
    assert_eq!(rig.answer(d)[1], 22);
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Armed(s));
    assert!(matches!(rig.state(s), State::Receiving(_)));
    // A third call finds it waiting again.
    assert_eq!(
        rig.call8(c, call::CALL, message(3, [30, 0, 0, 0])),
        Outcome::Blocked
    );
    assert_eq!(rig.answer(s)[1], 3 | info::CALLED);
    rig.check();
}

#[test]
fn reply_receive_with_no_caller_says_the_reply_was_lost() {
    let (mut rig, c, s, _) = service();
    // The caller goes at its deadline while the server handles the call.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    let deadline = rig.world.now() + 100;
    let call_args = with_deadline(message(1, [0; 4]), deadline);
    assert_eq!(rig.call8(c, call::CALL, call_args), Outcome::Blocked);
    rig.woken(s).unwrap();
    rig.advance(1_000);
    assert_eq!(rig.woken(c), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    // The server's answer finds no one: GONE for a REPLY ...
    assert_eq!(
        rig.call8(s, call::REPLY, answer(2, [0; 4])),
        failed(status::GONE)
    );
    // ... and for a REPLY_RECEIVE, the flag on what it receives next.
    assert_eq!(
        rig.call8(c, call::SEND, message(3, [0; 4])),
        Outcome::Blocked
    );
    let mut args = receive(0, NEVER);
    args[1] = 2;
    assert_eq!(
        rig.call8(s, call::REPLY_RECEIVE, args),
        Outcome::Reply([status::OK, 3 | info::REPLY_LOST, NONE])
    );
    // With nothing to receive it waits, and the flag comes with the message.
    rig.woken(c).unwrap();
    assert_eq!(rig.call8(s, call::REPLY_RECEIVE, args), Outcome::Blocked);
    assert_eq!(
        rig.call8(c, call::SEND, message(4, [0; 4])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(s), Some([status::OK, 4 | info::REPLY_LOST, NONE]));
    rig.check();
}

#[test]
fn a_caller_that_times_out_in_the_queue_leaves_it() {
    let (mut rig, c, s, _) = service();
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline)),
        Outcome::Blocked
    );
    assert!(rig.has_deadlines());
    rig.advance(99);
    assert!(!rig.is_woken(c));
    rig.advance(1);
    assert_eq!(rig.woken(c), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(rig.state(c), State::Ready);
    assert!(!rig.has_deadlines());
    // Nothing is queued: the server finds nothing to take, and waits.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    rig.check();
}

#[test]
fn the_deadline_of_a_call_runs_on_through_the_wait_for_the_reply() {
    let (mut rig, c, s, _) = service();
    let deadline = rig.world.now() + 1_000;
    // Queued first, and taken after 400 ns: the same deadline still counts.
    assert_eq!(
        rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline)),
        Outcome::Blocked
    );
    rig.advance(400);
    ok8(&mut rig, s, call::RECEIVE, receive(0, NEVER));
    assert!(matches!(rig.state(c), State::Calling(_)));
    rig.advance(599);
    assert!(!rig.is_woken(c));
    rig.advance(1);
    assert_eq!(rig.woken(c), Some([status::TIMED_OUT, 0, 0]));
    // The reply object is the server's to use again, and answers no one.
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    assert_eq!(
        rig.call8(s, call::REPLY, answer(0, [0; 4])),
        failed(status::GONE)
    );
    rig.check();
    drop(rig);

    // A call delivered to a waiting server has its deadline from then.
    let (mut rig, c, s, _) = service();
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    let deadline = rig.world.now() + 50;
    assert_eq!(
        rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline)),
        Outcome::Blocked
    );
    assert!(rig.has_deadlines());
    rig.advance(50);
    assert_eq!(rig.woken(c), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    rig.check();
}

#[test]
fn a_reply_before_the_deadline_wins_and_the_deadline_then_does_nothing() {
    let (mut rig, c, s, _) = service();
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    let deadline = rig.world.now() + 100;
    rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline));
    rig.woken(s).unwrap();
    rig.ok(s, call::REPLY, [REPLY, 2, NONE, 0]);
    assert_eq!(rig.woken(c), Some([status::OK, 2, NONE]));
    assert!(!rig.has_deadlines());
    // The caller calls again, with no deadline; the old one must not touch it.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(c, call::CALL, message(3, [0; 4])),
        Outcome::Blocked
    );
    rig.advance(1_000);
    assert!(!rig.is_woken(c));
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(c));
    rig.check();
}

#[test]
fn a_deadline_that_has_come_does_not_wait() {
    let (mut rig, c, s, _) = service();
    let past = rig.world.now();
    // A call that is late is not made at all, even to a server that waits.
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    for deadline in [0, past] {
        assert_eq!(
            rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline)),
            failed(status::TIMED_OUT)
        );
    }
    assert!(!rig.is_woken(s));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Armed(s));
    // A send with deadline 0 delivers to the server that waits ...
    assert_eq!(
        rig.call8(c, call::SEND, with_deadline(message(2, [0; 4]), 0)),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(s), Some([status::OK, 2, NONE]));
    // ... and times out where it would have to wait.
    assert_eq!(
        rig.call8(c, call::SEND, with_deadline(message(3, [0; 4]), 0)),
        failed(status::TIMED_OUT)
    );
    assert_eq!(rig.state(c), State::Ready);
    // Receiving with deadline 0 takes what is there, and times out otherwise.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, 0)),
        failed(status::TIMED_OUT)
    );
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    rig.call8(c, call::SEND, message(4, [0; 4]));
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, 0)),
        Outcome::Reply([status::OK, 4, NONE])
    );
    rig.check();
}

#[test]
fn a_receive_with_a_deadline_gives_up_and_disarms_the_reply() {
    let (mut rig, c, s, _) = service();
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, deadline)),
        Outcome::Blocked
    );
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Armed(s));
    rig.advance(100);
    assert_eq!(rig.woken(s), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    // It is not in the queue: a send finds no receiver, and waits.
    assert_eq!(
        rig.call8(c, call::SEND, message(1, [0; 4])),
        Outcome::Blocked
    );
    // And the reply object works again.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Reply([status::OK, 1, NONE])
    );
    rig.check();
}

#[test]
fn a_server_that_deletes_its_reply_object_wakes_the_caller_with_gone() {
    let (mut rig, c, s, _) = service();
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    let deadline = rig.world.now() + 100;
    rig.call8(c, call::CALL, with_deadline(message(1, [0; 4]), deadline));
    rig.woken(s).unwrap();
    let object = rig.object_in(s, REPLY).unwrap();
    assert_eq!(
        rig.call(s, call::DELETE, [REPLY, 0, 0, 0]),
        Outcome::Reply(OK)
    );
    assert!(!rig.exists(object));
    assert_eq!(rig.woken(c), Some([status::GONE, 0, 0]));
    assert_eq!(rig.state(c), State::Ready);
    // The deadline comes to a caller that is not waiting.
    rig.advance(1_000);
    assert!(!rig.is_woken(c));
    rig.check();
}

#[test]
fn a_server_that_dies_while_handling_a_call_wakes_the_caller_with_gone() {
    let (mut rig, c, s, _) = service();
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.woken(s).unwrap();
    assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(c), Some([status::GONE, 0, 0]));
    // It calls again: the endpoint has no server left, so it fails at once.
    assert_eq!(
        rig.call8(c, call::CALL, message(2, [0; 4])),
        Outcome::Reply([status::GONE, 0, 0])
    );
    rig.check();
    drop(rig);

    // A fault is the same.
    let (mut rig, c, s, _) = service();
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.woken(s).unwrap();
    assert_eq!(rig.fault(s), Outcome::Ended);
    assert_eq!(rig.woken(c), Some([status::GONE, 0, 0]));
}

#[test]
fn a_server_that_dies_waiting_is_removed_and_the_caller_is_refused() {
    let (mut rig, c, s, _) = service();
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.scheduler.end(s, format_args!("killed"));
    rig.world.take_runs();
    // No receiver is left in the queue for the call to meet, and no capability
    // to receive: the endpoint is closed.
    assert_eq!(
        rig.call8(c, call::CALL, message(1, [0; 4])),
        Outcome::Reply([status::GONE, 0, 0])
    );
    assert_eq!(rig.state(c), State::Ready);
    rig.check();
}

#[test]
fn a_caller_that_dies_leaves_the_reply_object_ready_for_the_next() {
    let (mut rig, c, s, endpoint) = service();
    let budget = rig.budget(BUDGET);
    let d = rig.spawn(&[(endpoint, rights::SEND)], budget);
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.woken(s).unwrap();
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(c));
    // The caller is ended while it waits for the answer.
    rig.scheduler.end(c, format_args!("killed"));
    assert!(!rig.alive(c));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    assert_eq!(
        rig.call8(s, call::REPLY, answer(2, [0; 4])),
        failed(status::GONE)
    );
    // The same reply object serves the next caller, which takes the dead one's
    // place in the process table.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(d, call::CALL, message(3, [0; 4])),
        Outcome::Blocked
    );
    assert_eq!(rig.answer(s)[1], 3 | info::CALLED);
    rig.ok(s, call::REPLY, [REPLY, 4, NONE, 0]);
    assert_eq!(rig.woken(d), Some([status::OK, 4, NONE]));
    // A new process in the dead one's index is not reached by anything old.
    let budget = rig.budget(BUDGET);
    let e = rig.spawn(&[(endpoint, rights::SEND)], budget);
    assert_eq!(e, c);
    assert_eq!(
        rig.call8(e, call::SEND, message(5, [0; 4])),
        Outcome::Blocked
    );
    rig.check();
}

#[test]
fn a_caller_that_dies_in_the_queue_is_not_served() {
    let (mut rig, c, s, _) = service();
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.scheduler.end(c, format_args!("killed"));
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Blocked
    );
    rig.check();
}

#[test]
fn the_server_sees_the_badge_of_the_endpoint_capability_the_caller_used() {
    let (mut rig, c, s, endpoint) = service();
    let budget = rig.budget(BUDGET);
    let d = rig.spawn(&[(endpoint, rights::SEND)], budget);
    let badged = rig.ok(c, call::DERIVE, [0, rights::SEND, 0xb0b, 0])[1];
    let other = rig.ok(d, call::DERIVE, [0, rights::SEND, 0xd0d, 0])[1];
    // Received, as a call that waited ...
    rig.call8(c, call::CALL, {
        let mut args = message(1, [0; 4]);
        args[0] = badged;
        args
    });
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        Outcome::Reply([status::OK, 1 | info::CALLED, NONE])
    );
    assert_eq!(rig.answer(s)[3], 0xb0b);
    // ... as a call that found the server waiting, through REPLY_RECEIVE ...
    let mut args = receive(0, NEVER);
    args[1] = 9;
    assert_eq!(rig.call8(s, call::REPLY_RECEIVE, args), Outcome::Blocked);
    rig.call8(d, call::CALL, {
        let mut args = message(2, [0; 4]);
        args[0] = other;
        args
    });
    assert_eq!(rig.answer(s)[3], 0xd0d);
    // ... and as a send, and unbadged.
    assert_eq!(rig.call8(s, call::REPLY_RECEIVE, args), Outcome::Blocked);
    rig.call8(c, call::SEND, message(3, [0; 4]));
    assert_eq!(rig.answer(s)[3], 0);
    // The reply to the caller carries no badge.
    assert_eq!(rig.answer(c)[3], 0);
}

#[test]
fn a_message_with_more_capabilities_than_accepted_is_refused_to_the_sender() {
    let (mut rig, c, s, _) = service();
    // c holds two notifications, in slots 1 and 2.
    for _ in 0..2 {
        rig.ok(c, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0]);
    }
    let two = [0, 7, slots(&[1, 2]), NEVER, 0, 0, 0, 0];
    // The server accepts one: the sender is refused, the server waits on.
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(1, NEVER)),
        Outcome::Blocked
    );
    for number in [call::SEND, call::CALL] {
        assert_eq!(rig.call8(c, number, two), failed(status::REFUSED));
    }
    assert!(!rig.is_woken(s));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Armed(s));
    assert_eq!(rig.state(c), State::Ready);
    // One is taken, and lands in the lowest free slot of the server.
    let one = [0, 7, slots(&[2]), NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, one), Outcome::Reply(OK));
    assert_eq!(rig.woken(s), Some([status::OK, 7, slots(&[2])]));
    // With accept 0, even one is refused, also when the sender had to wait.
    assert_eq!(rig.call8(c, call::SEND, one), Outcome::Blocked);
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, 0)),
        failed(status::TIMED_OUT)
    );
    assert_eq!(rig.woken(c), Some([status::REFUSED, 0, 0]));
    // A caller that waited is refused the same way.
    assert_eq!(rig.call8(c, call::CALL, one), Outcome::Blocked);
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, 0)),
        failed(status::TIMED_OUT)
    );
    assert_eq!(rig.woken(c), Some([status::REFUSED, 0, 0]));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Idle);
    rig.check();
}

#[test]
fn accept_is_at_most_four() {
    let (mut rig, c, s, _) = service();
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(5, NEVER)),
        failed(status::INVALID)
    );
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(4, NEVER)),
        Outcome::Blocked
    );
    let mut args = message(1, [0; 4]);
    args[0] |= 5 << 32;
    assert_eq!(rig.call8(c, call::CALL, args), failed(status::INVALID));
}

#[test]
fn capabilities_travel_both_ways_and_the_reply_may_carry_what_the_caller_accepts() {
    let (mut rig, c, s, _) = service();
    // c lends a notification to the server, which gives its own back.
    let given = rig.ok(c, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0])[1];
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0])[1];
    rig.call8(s, call::RECEIVE, receive(1, NEVER));
    let mut args = message(1, [0; 4]);
    args[0] |= 1 << 32;
    args[2] = slots(&[given]);
    assert_eq!(rig.call8(c, call::CALL, args), Outcome::Blocked);
    let there = first(rig.answer(s)[2]);
    assert_eq!(rig.object_in(s, there), rig.object_in(c, given));
    rig.woken(s).unwrap();
    // The reply carries one back; the caller said it takes one.
    let mut reply = answer(2, [0; 4]);
    reply[2] = slots(&[made]);
    assert_eq!(rig.call8(s, call::REPLY, reply), Outcome::Reply(OK));
    let back = first(rig.answer(c)[2]);
    assert_eq!(rig.object_in(c, back), rig.object_in(s, made));
    rig.check();
}

#[test]
fn a_reply_with_more_than_the_caller_accepts_is_refused_and_the_caller_keeps_waiting() {
    let (mut rig, c, s, _) = service();
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0])[1];
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    // The caller takes no capabilities.
    assert_eq!(
        rig.call8(c, call::CALL, message(1, [0; 4])),
        Outcome::Blocked
    );
    rig.woken(s).unwrap();
    let mut reply = answer(2, [0; 4]);
    reply[2] = slots(&[made]);
    assert_eq!(rig.call8(s, call::REPLY, reply), failed(status::REFUSED));
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert!(!rig.is_woken(c));
    assert_eq!(reply_state(&rig, s, REPLY), ReplyState::Bound(c));
    // REPLY_RECEIVE is refused the same way and does not receive.
    let mut both = receive(0, NEVER);
    both[2] = slots(&[made]);
    assert_eq!(
        rig.call8(s, call::REPLY_RECEIVE, both),
        failed(status::REFUSED)
    );
    assert!(matches!(rig.state(s), State::Ready));
    // Without the capability it is answered.
    rig.ok(s, call::REPLY, [REPLY, 3, NONE, 0]);
    assert_eq!(rig.woken(c), Some([status::OK, 3, NONE]));
    rig.check();
}

#[test]
fn capabilities_need_the_grant_right_and_distinct_slots() {
    let (mut rig, c, s, endpoint) = service();
    let budget = rig.budget(BUDGET);
    let plain = rig.spawn(&[(endpoint, rights::SEND)], budget);
    rig.ok(plain, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0]);
    rig.call8(s, call::RECEIVE, receive(4, NEVER));
    // Without GRANT on the endpoint capability nothing may be carried.
    let args = [0, 1, slots(&[1]), NEVER, 0, 0, 0, 0];
    for number in [call::SEND, call::CALL] {
        assert_eq!(
            rig.call8(plain, number, args),
            failed(status::NOT_PERMITTED)
        );
    }
    // The same capability twice in one message.
    rig.ok(c, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0]);
    let twice = [0, 1, slots(&[1, 1]), NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, twice), failed(status::INVALID));
    // A slot that is empty.
    let empty = [0, 1, slots(&[1, 9]), NEVER, 0, 0, 0, 0];
    assert_eq!(
        rig.call8(c, call::SEND, empty),
        failed(status::NO_CAPABILITY)
    );
    assert!(!rig.is_woken(s));
    // Positions are kept: the first two fields are empty, the third is the
    // capability, and lands where the server has room.
    let apart = [0, 1, slots(&[NO_SLOT, NO_SLOT, 1]), NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, apart), Outcome::Reply(OK));
    let word = rig.woken(s).unwrap()[2];
    // The window starts at the lowest run of free slots the harness found
    // (slot 2): the capability is in position 2, so it lands in slot 4.
    assert_eq!(word >> 32 & 0xffff, 4);
    assert_eq!(word & 0xffff, NO_SLOT);
    assert_eq!(word >> 16 & 0xffff, NO_SLOT);
    assert_eq!(word >> 48, NO_SLOT);
    rig.check();
}

#[test]
fn move_hands_over_the_capability_itself_and_keeps_its_place_in_the_tree() {
    let (mut rig, c, s, _) = service();
    // c makes a notification and a child of it, and moves the child.
    let given = rig.ok(c, call::CREATE, [BUDGET_SLOT as u64, 1, 0, 0])[1];
    let child = rig.ok(c, call::DERIVE, [given, rights::ALL, 0, 0])[1];
    rig.call8(s, call::RECEIVE, receive(1, NEVER));
    let args = [0, info::MOVE | 5, slots(&[child]), NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, args), Outcome::Reply(OK));
    let there = first(rig.woken(s).unwrap()[2]);
    // It left the sender's table: the same capability is the server's.
    assert_eq!(rig.object_in(c, child), None);
    assert_eq!(rig.object_in(s, there), rig.object_in(c, given));
    // The flag is not passed on, and the label is.
    assert_eq!(rig.answer(s)[1], 5);
    // It is still a child of `given`, so revoking that takes it from the server.
    assert_eq!(
        rig.call(c, call::REVOKE, [given, 0, 0, 0]),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.object_in(s, there), None);
    rig.check();
}

/// What the sender mapped through a capability it moves stays mapped, and
/// goes with the capability (`tests/mapping.rs` has the whole of it).
#[test]
fn moving_a_mapped_memory_capability_leaves_the_mapping_to_its_new_holder() {
    let mut rig = Rig::new(BIG);
    let (endpoint, memory) = (rig.endpoint(), rig.memory(1));
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::GRANT),
            (memory, rights::READ | rights::WRITE),
        ],
        budget_c,
    );
    let s = rig.spawn(&[(endpoint, rights::RECEIVE)], budget_s);
    rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
    let at = USER_BASE as u64 + 64 * PAGE_SIZE as u64;
    rig.ok(c, call::MAP, [1, at, 0, 0]);
    assert!(rig.can_read(c, at as usize));
    rig.call8(s, call::RECEIVE, receive(1, NEVER));
    let args = [0, info::MOVE, slots(&[1]), NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, args), Outcome::Reply(OK));
    let there = first(rig.woken(s).unwrap()[2]);
    assert!(rig.can_read(c, at as usize), "the sender's mapping stays");
    assert_eq!(rig.object_in(c, 1), None);
    rig.ok(s, call::MAP, [there, at, 0, 0]);
    assert!(rig.can_read(s, at as usize));
    // Revoking it takes what the sender kept, and leaves the holder's own.
    rig.ok(s, call::REVOKE, [there, 0, 0, 0]);
    assert!(!rig.can_read(c, at as usize), "the sender lost the mapping");
    assert!(rig.can_read(s, at as usize));
    rig.check();
}

#[test]
fn a_reply_object_is_only_ever_moved() {
    let (mut rig, _, s, _) = service();
    // A second endpoint, to send on.
    let line = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 0, 0, 0])[1];
    // It cannot be derived ...
    assert_eq!(
        rig.call(s, call::DERIVE, [REPLY, rights::ALL, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    // ... or sent as a copy.
    let copy = [line, 0, slots(&[REPLY]), NEVER, 0, 0, 0, 0];
    assert_eq!(
        rig.call8(s, call::SEND, copy),
        failed(status::NOT_PERMITTED)
    );
    assert!(rig.object_in(s, REPLY).is_some());
}

#[test]
fn the_reply_moved_to_another_process_answers_the_caller() {
    let mut rig = Rig::new(BIG);
    let (service, line) = (rig.endpoint(), rig.endpoint());
    let budgets = [rig.budget(BUDGET), rig.budget(BUDGET), rig.budget(BUDGET)];
    let c = rig.spawn(&[(service, rights::SEND)], budgets[0]);
    // The front end receives calls, and passes the work on through `line`.
    let s = rig.spawn(
        &[
            (service, rights::RECEIVE),
            (line, rights::SEND | rights::GRANT),
        ],
        budgets[1],
    );
    let w = rig.spawn(&[(line, rights::RECEIVE)], budgets[2]);
    let front = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0])[1];
    let spare = rig.ok(w, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0])[1];
    assert_eq!((front, spare), (2, 1));

    rig.call8(s, call::RECEIVE, [front << 16, 0, NONE, NEVER, 0, 0, 0, 0]);
    assert_eq!(
        rig.call8(c, call::CALL, message(1, [41, 0, 0, 0])),
        Outcome::Blocked
    );
    rig.woken(s).unwrap();
    // The worker waits; the front end hands it the request and the reply.
    assert_eq!(
        rig.call8(
            w,
            call::RECEIVE,
            [spare << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0]
        ),
        Outcome::Blocked
    );
    let pass = [1, info::MOVE | 2, slots(&[front]), NEVER, 41, 0, 0, 0];
    assert_eq!(rig.call8(s, call::SEND, pass), Outcome::Reply(OK));
    assert_eq!(rig.object_in(s, front), None, "the front end let go of it");
    let at = first(rig.woken(w).unwrap()[2]);
    // The caller is still waiting; the worker answers it.
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert_eq!(
        rig.call8(w, call::REPLY, [at, 42, NONE, 0, 42, 0, 0, 0]),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.answer(c), [status::OK, 42, NONE, 0, 42, 0, 0, 0]);
    rig.check();
}

#[test]
fn receive_and_reply_check_their_slots_and_the_state_of_the_reply() {
    let (mut rig, c, s, _) = service();
    // The reply slot must hold a reply object, the endpoint an endpoint.
    for target in [0 | 0 << 16, 0 | 9 << 16, 1 | REPLY << 16, 0 | 31 << 16] {
        assert_eq!(
            rig.call8(s, call::RECEIVE, [target, 0, NONE, NEVER, 0, 0, 0, 0]),
            failed(status::NO_CAPABILITY),
            "{target:#x}"
        );
    }
    // The endpoint needs the receive right.
    assert_eq!(
        rig.call8(c, call::RECEIVE, [0, 0, NONE, NEVER, 0, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    // REPLY wants a reply object.
    assert_eq!(
        rig.call8(s, call::REPLY, [0, 0, NONE, 0, 0, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    // A reply object that is bound to a caller is not receivable with.
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.woken(s).unwrap();
    assert_eq!(
        rig.call8(s, call::RECEIVE, receive(0, NEVER)),
        failed(status::INVALID)
    );
    // Calling needs the send right.
    assert_eq!(
        rig.call8(s, call::CALL, message(1, [0; 4])),
        failed(status::NOT_PERMITTED)
    );
    rig.check();
}

#[test]
fn a_reply_object_is_paid_for_by_its_creators_budget_and_given_back() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[], budget);
    let start = rig.left(budget);
    let slot = BUDGET_SLOT as u64;
    let made = rig.ok(p, call::CREATE, [slot, 2, 0, 0]);
    // A share of the chunk the program's own memory is in: no page more.
    assert_eq!(start - rig.left(budget), 0);
    assert_eq!(rig.scheduler.global().objects.chunks_paid_by(budget), 1);
    let object = rig.object_in(p, made[1]).unwrap();
    rig.ok(p, call::CREATE, [slot, 2, 0, 0]);
    assert_eq!(start - rig.left(budget), 0);
    rig.check();
    // Deleting the last capability destroys it.
    rig.ok(p, call::DELETE, [made[1], 0, 0, 0]);
    assert!(!rig.exists(object));
    rig.ok(p, call::DELETE, [made[1] + 1, 0, 0, 0]);
    assert_eq!(rig.left(budget), start);
}

#[test]
fn ending_everything_with_calls_in_flight_frees_every_frame() {
    let (mut rig, c, s, endpoint) = service();
    let budget = rig.budget(BUDGET);
    let d = rig.spawn(&[(endpoint, rights::SEND)], budget);
    let e = rig.spawn(&[(endpoint, rights::SEND)], budget);
    rig.call8(s, call::RECEIVE, receive(0, NEVER));
    rig.call8(c, call::CALL, message(1, [0; 4]));
    rig.call8(d, call::CALL, message(2, [0; 4]));
    rig.call8(
        e,
        call::CALL,
        with_deadline(message(3, [0; 4]), rig.world.now() + 5),
    );
    rig.scheduler.end_all(format_args!("stopped"));
    assert!(rig.world.take_runs().is_empty());
    rig.check();
    rig.scheduler.clear();
    assert_eq!(rig.world.free_count(), rig.before);
}
