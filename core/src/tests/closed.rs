//! An endpoint closes when the last capability with `RECEIVE` to it goes
//! (`docs/ipc.md` section 4.16): whoever waits for a receiver wakes with
//! `GONE`, and later sends fail at once.

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, call, info, status};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const BIG: usize = 4096;
const GONE: [u64; 3] = [status::GONE, 0, 0];

fn slots(slots: &[u64]) -> u64 {
    (0..4).fold(0, |word, k| {
        word | slots.get(k).copied().unwrap_or(NO_SLOT) << (16 * k)
    })
}

/// A new process with `capabilities`, and a reply object in the slot after them.
fn process(rig: &mut Rig, capabilities: &[(ObjectId, u64)]) -> usize {
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(capabilities, budget);
    let made = rig.ok(p, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
    assert_eq!(made[1], capabilities.len() as u64);
    p
}

fn call_on(rig: &mut Rig, p: usize, number: u64, deadline: u64) -> Outcome {
    rig.call(p, number, [0, 7, NONE, deadline])
}

/// Asserts that every new `CALL` and `SEND` by `p` answers `GONE` at once.
fn refused(rig: &mut Rig, p: usize) {
    for deadline in [NEVER, 0, u64::MAX - 1] {
        assert_eq!(call_on(rig, p, call::CALL, deadline), failed(status::GONE));
        assert_eq!(call_on(rig, p, call::SEND, deadline), failed(status::GONE));
    }
    rig.check();
}

/// Two clients wait, one in a `CALL`, one in a `SEND`, for the server `s`.
fn queue(rig: &mut Rig, endpoint: ObjectId) -> (usize, usize) {
    let a = process(rig, &[(endpoint, rights::SEND)]);
    let b = process(rig, &[(endpoint, rights::SEND)]);
    assert_eq!(call_on(rig, a, call::CALL, NEVER), Outcome::Blocked);
    assert_eq!(call_on(rig, b, call::SEND, NEVER), Outcome::Blocked);
    (a, b)
}

#[test]
fn a_server_that_ends_wakes_everyone_queued_and_later_calls_fail_at_once() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let s = process(&mut rig, &[(endpoint, rights::RECEIVE)]);
    let (a, b) = queue(&mut rig, endpoint);
    assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(a), Some(GONE));
    assert_eq!(rig.woken(b), Some(GONE));
    refused(&mut rig, a);
    refused(&mut rig, b);
    // A client with a deadline that comes later finds nothing left of it.
    let c = process(&mut rig, &[(endpoint, rights::SEND)]);
    assert_eq!(call_on(&mut rig, c, call::CALL, 1 << 40), failed(status::GONE));
    assert!(!rig.has_deadlines());
}

#[test]
fn an_old_deadline_cannot_reach_a_wait_after_the_wake_up() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let s = process(&mut rig, &[(endpoint, rights::RECEIVE)]);
    let a = process(&mut rig, &[(endpoint, rights::SEND)]);
    let soon = rig.world.now() + 50;
    assert_eq!(call_on(&mut rig, a, call::CALL, soon), Outcome::Blocked);
    assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(a), Some(GONE));
    // It waits again, elsewhere, past the old deadline.
    let notification = rig.notification();
    let t = process(&mut rig, &[(notification, rights::WAIT)]);
    assert_eq!(rig.call(t, call::WAIT, [0, !0, 0, NEVER]), Outcome::Blocked);
    rig.advance(100);
    assert_eq!(rig.woken(t), None);
    rig.check();
}

#[test]
fn dropping_the_capability_to_receive_closes_the_endpoint_while_the_server_lives() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let s = process(&mut rig, &[(endpoint, rights::RECEIVE)]);
    let (a, b) = queue(&mut rig, endpoint);
    assert_eq!(rig.call(s, call::DELETE, [0, 0, 0, 0]), Outcome::Reply([status::OK, 0, 0]));
    assert!(rig.alive(s));
    assert_eq!(rig.woken(a), Some(GONE));
    assert_eq!(rig.woken(b), Some(GONE));
    refused(&mut rig, a);
}

#[test]
fn revoking_the_servers_capability_closes_the_endpoint_when_the_last_goes() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    // `o` made the endpoint and holds the root; the server holds a child.
    let o = process(&mut rig, &[(endpoint, rights::ALL)]);
    let s = process(&mut rig, &[]);
    let given = rig.scheduler.give(rig.domain(o), 0, rig.domain(s), rights::RECEIVE);
    assert_eq!(given, 1, "after its reply object");
    let (a, b) = queue(&mut rig, endpoint);
    // The server's is revoked; `o` still can receive, so the endpoint stays.
    assert_eq!(rig.call(o, call::REVOKE, [0, 0, 0, 0]), Outcome::Reply([status::OK, 1, 0]));
    assert!(rig.alive(s));
    assert_eq!(rig.woken(a), None);
    assert_eq!(rig.woken(b), None);
    // Then the root goes.
    assert_eq!(rig.call(o, call::DELETE, [0, 0, 0, 0]), Outcome::Reply([status::OK, 0, 0]));
    assert_eq!(rig.woken(a), Some(GONE));
    assert_eq!(rig.woken(b), Some(GONE));
    refused(&mut rig, a);
}

#[test]
fn a_second_receiver_keeps_the_endpoint_open_until_both_go() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let s1 = process(&mut rig, &[(endpoint, rights::RECEIVE)]);
    let s2 = process(&mut rig, &[(endpoint, rights::RECEIVE | rights::SEND)]);
    let (a, b) = queue(&mut rig, endpoint);
    assert_eq!(rig.call(s1, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(a), None);
    assert_eq!(rig.woken(b), None);
    // Still open: a new sender queues too, and the second server gets the first.
    let c = process(&mut rig, &[(endpoint, rights::SEND)]);
    assert_eq!(call_on(&mut rig, c, call::SEND, NEVER), Outcome::Blocked);
    assert_eq!(rig.call(s2, call::RECEIVE, [1 << 16, 0, 0, NEVER]), Outcome::Reply([status::OK, 7 | info::CALLED, NONE]));
    // The second server, holding a send capability too, goes as well.
    assert_eq!(rig.call(s2, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(b), Some(GONE));
    assert_eq!(rig.woken(c), Some(GONE));
    // `a` was delivered to s2, a call bound to its reply object, which went too.
    assert_eq!(rig.woken(a), Some(GONE));
    refused(&mut rig, c);
}

#[test]
fn a_capability_to_receive_sent_in_a_message_keeps_the_endpoint_open() {
    for moving in [false, true] {
        let mut rig = Rig::new(BIG);
        let (target, channel) = (rig.endpoint(), rig.endpoint());
        let a = process(&mut rig, &[(target, rights::ALL), (channel, rights::SEND | rights::GRANT)]);
        let b = process(&mut rig, &[(channel, rights::RECEIVE)]);
        let client = process(&mut rig, &[(target, rights::SEND)]);
        assert_eq!(call_on(&mut rig, client, call::CALL, NEVER), Outcome::Blocked);
        // b receives (with room for one capability) the right to receive.
        assert_eq!(rig.call(b, call::RECEIVE, [1 << 32 | 1 << 16, 0, 0, NEVER]), Outcome::Blocked);
        let derived = rig.ok(a, call::DERIVE, [0, rights::RECEIVE, 0, 0])[1];
        let flags = if moving { info::MOVE } else { 0 };
        let sent = [1, flags, slots(&[derived]), NEVER];
        assert_eq!(rig.call(a, call::SEND, sent), Outcome::Reply([status::OK, 0, 0]));
        assert!(rig.woken(b).is_some());
        // The sender goes, and the endpoint is open still, held by `b`.
        assert_eq!(rig.call(a, call::EXIT, [0; 4]), Outcome::Ended);
        assert_eq!(rig.woken(client), None);
        assert_eq!(rig.call(b, call::EXIT, [0; 4]), Outcome::Ended);
        assert_eq!(rig.woken(client), Some(GONE));
        rig.check();
    }
}

#[test]
fn a_server_that_ends_with_a_call_delivered_still_wakes_the_caller() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let s = process(&mut rig, &[(endpoint, rights::RECEIVE)]);
    let c = process(&mut rig, &[(endpoint, rights::SEND)]);
    // The server waits with its reply object (slot 1), and a call is delivered.
    assert_eq!(rig.call(s, call::RECEIVE, [1 << 16, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(call_on(&mut rig, c, call::CALL, NEVER), Outcome::Blocked);
    assert!(rig.woken(s).is_some());
    assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.woken(c), Some(GONE));
    refused(&mut rig, c);
}

#[test]
fn a_receiver_waiting_with_only_a_send_capability_left_is_woken() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let o = process(&mut rig, &[(endpoint, rights::ALL)]);
    let receiving = rig.ok(o, call::DERIVE, [0, rights::RECEIVE, 0, 0])[1];
    let s = process(&mut rig, &[]);
    let (to_receive, to_send) = (
        rig.scheduler.give(rig.domain(o), receiving, rig.domain(s), rights::RECEIVE),
        rig.scheduler.give(rig.domain(o), 0, rig.domain(s), rights::SEND),
    );
    assert_eq!((to_receive, to_send), (1, 2));
    assert_eq!(rig.call(s, call::RECEIVE, [to_receive, 0, 0, NEVER]), Outcome::Blocked);
    // Its capability to receive is revoked, though one to send to the same
    // endpoint stays: it must not wait for ever. `o` can still receive, so the
    // endpoint is open.
    assert_eq!(rig.call(o, call::REVOKE, [receiving, 0, 0, 0]), Outcome::Reply([status::OK, 1, 0]));
    assert_eq!(rig.woken(s), Some(GONE));
    assert_eq!(rig.call(s, call::SEND, [to_send, 1, NONE, 0]), failed(status::TIMED_OUT));
    rig.check();
}

/// A second thread of `q`'s domain, started: its slot.
fn beside(rig: &mut Rig, q: usize) -> usize {
    let cap = rig.ok(q, call::THREAD_CREATE, [BUDGET_SLOT as u64, NO_SLOT, 0, 0])[1];
    let object = rig.object_in(q, cap).expect("a thread");
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&crate::object::Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let entry = crate::space::USER_BASE as u64 + 0x40;
    rig.ok(q, call::THREAD_START, [cap, entry, entry + 0x10_0000, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    t
}

/// `q` moves the capability in its slot `moved` to `r` over the endpoint both
/// have in slot 0, and `r`, whose reply object is in slot 1, deletes it.
fn moved_and_deleted(rig: &mut Rig, q: usize, r: usize, moved: u64) {
    assert_eq!(rig.call(r, call::RECEIVE, [1 << 16 | 1 << 32, 0, NONE, NEVER]), Outcome::Blocked);
    let sent = rig.call(q, call::SEND, [0, info::MOVE, slots(&[moved]), NEVER]);
    assert!(matches!(sent, Outcome::Reply([status::OK, ..])), "{sent:?}");
    rig.check();
    assert!(rig.woken(r).is_some(), "it has the capability");
    let landed = rig.answer(r)[2] & 0xffff;
    rig.ok(r, call::DELETE, [landed, 0, 0, 0]);
    rig.check();
}

/// Domain `q`, with a reply object in slot 1, makes an object of kind `what`;
/// its other thread makes the call `wait` says of the object's slot, and
/// blocks; and the one capability to the object is moved away and deleted.
/// What the thread was woken with.
fn moved_away(what: u64, wait: impl Fn(u64) -> (u64, [u64; 4])) -> Option<[u64; 3]> {
    let mut rig = Rig::new(BIG);
    let way = rig.endpoint();
    let r = process(&mut rig, &[(way, rights::RECEIVE)]);
    let q = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
    let object = rig.ok(q, call::CREATE, [BUDGET_SLOT as u64, what, 0, 0])[1];
    let t = beside(&mut rig, q);
    let (number, args) = wait(object);
    assert_eq!(rig.call(t, number, args), Outcome::Blocked);
    moved_and_deleted(&mut rig, q, r, object);
    rig.woken(t)
}

#[test]
fn a_thread_waits_on_a_notification_that_its_domain_moves_away() {
    let woken = moved_away(abi::kind::NOTIFICATION, |slot| (call::WAIT, [slot, 0, 0, NEVER]));
    assert_eq!(woken, Some(GONE));
}

#[test]
fn a_thread_receives_from_an_endpoint_that_its_domain_moves_away() {
    let woken = moved_away(abi::kind::ENDPOINT, |slot| (call::RECEIVE, [slot | 1 << 16, 0, NONE, NEVER]));
    assert_eq!(woken, Some(GONE));
}

#[test]
fn a_thread_sends_to_an_endpoint_that_its_domain_moves_away() {
    let woken = moved_away(abi::kind::ENDPOINT, |slot| (call::SEND, [slot, 1, NONE, NEVER]));
    assert_eq!(woken, Some(GONE));
}

#[test]
fn a_thread_receives_with_a_reply_object_that_its_domain_moves_away() {
    let mut rig = Rig::new(BIG);
    let (way, own) = (rig.endpoint(), rig.endpoint());
    let r = process(&mut rig, &[(way, rights::RECEIVE)]);
    let q = process(&mut rig, &[(way, rights::SEND | rights::GRANT), (own, rights::RECEIVE)]);
    let t = beside(&mut rig, q);
    assert_eq!(rig.call(t, call::RECEIVE, [1 | 2 << 16, 0, NONE, NEVER]), Outcome::Blocked);
    moved_and_deleted(&mut rig, q, r, 2);
    assert_eq!(rig.woken(t), Some(GONE));
}

/// One thread is enough: its answer moves away the endpoint it then receives
/// from, in one call.
#[test]
fn a_server_that_answers_with_the_endpoint_it_receives_from_is_told() {
    for (queued, deadline) in [(false, NEVER), (false, 0), (true, NEVER), (true, 0)] {
        let mut rig = Rig::new(BIG);
        let way = rig.endpoint();
        let s = process(&mut rig, &[(way, rights::RECEIVE)]);
        let c = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
        let other = process(&mut rig, &[(way, rights::SEND)]);
        let accept = 1 << abi::ACCEPT_SHIFT;
        assert_eq!(rig.call(c, call::CALL, [accept, 7, NONE, NEVER]), Outcome::Blocked);
        let received = rig.call(s, call::RECEIVE, [1 << 16, 0, NONE, NEVER]);
        assert!(matches!(received, Outcome::Reply([status::OK, ..])), "{received:?}");
        if queued {
            assert_eq!(rig.call(other, call::SEND, [0, 9, NONE, NEVER]), Outcome::Blocked);
        }
        let answer = [1 << 16, info::MOVE, slots(&[0]), deadline];
        assert_eq!(rig.call(s, call::REPLY_RECEIVE, answer), failed(status::GONE));
        rig.check();
        assert!(rig.woken(c).is_some(), "it has the answer, and the endpoint");
        let landed = rig.answer(c)[2] & 0xffff;
        if queued {
            // What was sent is the new holder's.
            assert!(!rig.is_woken(other));
            let taken = rig.call(c, call::RECEIVE, [landed | 1 << 16, 0, NONE, 0]);
            assert!(matches!(taken, Outcome::Reply([status::OK, 9, _])), "{taken:?}");
            assert_eq!(rig.woken(other), Some([status::OK, 0, 0]));
        }
        rig.ok(c, call::DELETE, [landed, 0, 0, 0]);
        rig.check();
    }
}

/// An answer that moves something else, or one of two, receives as ever.
#[test]
fn a_server_that_keeps_a_capability_to_receive_with_goes_on() {
    let mut rig = Rig::new(BIG);
    let way = rig.endpoint();
    let s = process(&mut rig, &[(way, rights::RECEIVE)]);
    let c = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
    let copy = rig.ok(s, call::DERIVE, [0, rights::RECEIVE, 0, 0])[1];
    let accept = 1 << abi::ACCEPT_SHIFT;
    assert_eq!(rig.call(c, call::CALL, [accept, 7, NONE, NEVER]), Outcome::Blocked);
    let received = rig.call(s, call::RECEIVE, [1 << 16, 0, NONE, NEVER]);
    assert!(matches!(received, Outcome::Reply([status::OK, ..])), "{received:?}");
    let answer = [1 << 16, info::MOVE, slots(&[copy]), NEVER];
    assert_eq!(rig.call(s, call::REPLY_RECEIVE, answer), Outcome::Blocked);
    rig.check();
    assert!(rig.woken(c).is_some());
    assert_eq!(rig.call(c, call::SEND, [0, 9, NONE, NEVER]), Outcome::Reply([status::OK, 0, 0]));
    assert!(matches!(rig.woken(s), Some([status::OK, 9, _])));
}

/// A capability that only signals does not let a thread wait on.
#[test]
fn a_thread_does_not_wait_on_with_a_capability_that_only_signals() {
    for moving in [false, true] {
        let mut rig = Rig::new(BIG);
        let way = rig.endpoint();
        let r = process(&mut rig, &[(way, rights::RECEIVE)]);
        let q = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
        let object = rig.ok(q, call::CREATE, [BUDGET_SLOT as u64, abi::kind::NOTIFICATION, 0, 0])[1];
        let signal = rig.ok(q, call::DERIVE, [object, rights::SIGNAL, 0, 0])[1];
        let t = beside(&mut rig, q);
        assert_eq!(rig.call(t, call::WAIT, [object, 0, 0, NEVER]), Outcome::Blocked);
        if moving {
            moved_and_deleted(&mut rig, q, r, object);
        } else {
            rig.ok(q, call::DELETE, [object, 0, 0, 0]);
        }
        assert_eq!(rig.woken(t), Some(GONE));
        rig.ok(q, call::SIGNAL, [signal, 0, 0, 0]);
        rig.check();
    }
}

/// The new holder keeps what was moved: the thread left behind is told all the
/// same, and takes nothing that is sent from then on.
#[test]
fn a_thread_left_behind_by_a_move_takes_no_signal_of_the_new_holders() {
    let mut rig = Rig::new(BIG);
    let way = rig.endpoint();
    let r = process(&mut rig, &[(way, rights::RECEIVE)]);
    let q = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
    let object = rig.ok(q, call::CREATE, [BUDGET_SLOT as u64, abi::kind::NOTIFICATION, 0, 0])[1];
    let t = beside(&mut rig, q);
    assert_eq!(rig.call(t, call::WAIT, [object, 0, 0, NEVER]), Outcome::Blocked);
    assert_eq!(rig.call(r, call::RECEIVE, [1 << 16 | 1 << 32, 0, NONE, NEVER]), Outcome::Blocked);
    rig.ok(q, call::SEND, [0, info::MOVE, slots(&[object]), NEVER]);
    assert_eq!(rig.woken(t), Some(GONE));
    assert!(rig.woken(r).is_some());
    let landed = rig.answer(r)[2] & 0xffff;
    rig.ok(r, call::SIGNAL, [landed, 0, 0, 0]);
    assert_eq!(rig.ok(r, call::WAIT, [landed, 0, 0, 0]), [status::OK, 1, 0]);
    rig.check();
}

/// What is moved is one of two: the domain may wait on.
#[test]
fn a_thread_waits_on_while_its_domain_keeps_another_capability() {
    let mut rig = Rig::new(BIG);
    let way = rig.endpoint();
    let r = process(&mut rig, &[(way, rights::RECEIVE)]);
    let q = process(&mut rig, &[(way, rights::SEND | rights::GRANT)]);
    let object = rig.ok(q, call::CREATE, [BUDGET_SLOT as u64, abi::kind::NOTIFICATION, 0, 0])[1];
    let copy = rig.ok(q, call::DERIVE, [object, rights::ALL, 0, 0])[1];
    let t = beside(&mut rig, q);
    assert_eq!(rig.call(t, call::WAIT, [object, 0, 0, NEVER]), Outcome::Blocked);
    moved_and_deleted(&mut rig, q, r, object);
    assert_eq!(rig.woken(t), None);
    rig.ok(q, call::SIGNAL, [copy, 0, 0, 0]);
    assert_eq!(rig.woken(t), Some([status::OK, 1, 0]));
    rig.check();
}
