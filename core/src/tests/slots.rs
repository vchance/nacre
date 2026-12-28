//! The caller names the slot of every capability a call makes, and a receiver
//! names the window its message's capabilities land in (`abi/CHANGELOG.md`,
//! 2.0). These tests make the calls exactly (`Rig::call_exact`): the harness's
//! other calls fill in the lowest free slot, as the kernel used to.

use abi::{ACCEPT_SHIFT, RECEIVE_BASE_SHIFT};

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, SLOTS, rights};
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, State, call, kind, status};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const B: u64 = BUDGET_SLOT as u64;

fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

#[test]
fn a_call_puts_its_capability_where_the_caller_said_and_nowhere_else() {
    let (mut rig, p, _) = one();
    // Every place but the budget's is free, and the call does not take the lowest.
    let made = rig.call_exact(p, call::CREATE, [B, kind::ENDPOINT, 17, 0]);
    assert_eq!(made, Outcome::Reply(OK));
    assert!(rig.object_in(p, 17).is_some());
    assert!((0..SLOTS as u64).filter(|&s| s != 17 && s != B).all(|s| rig.object_in(p, s).is_none()));
    // A capability derived from it, named in the same way.
    assert_eq!(
        rig.call_exact(p, call::DERIVE, [17, rights::SEND, 5, 3]),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.object_in(p, 3), rig.object_in(p, 17));
    assert_eq!(rig.badge_in(p, 3), Some(5));
    rig.check();
}

#[test]
fn a_batch_needs_no_answer_between_its_calls() {
    // "Create an endpoint, then derive from it": the second call names the
    // first's slot before it has been made, which the old interface could not.
    let (mut rig, p, _) = one();
    let calls = [
        (call::CREATE, [B, kind::ENDPOINT, 10, 0]),
        (call::DERIVE, [10, rights::SEND, 0, 11]),
        (call::DERIVE, [10, rights::RECEIVE, 0, 12]),
        (call::SPLIT, [B, 20, 13, 0]),
        (call::ALLOCATE, [13, 2, 14, 0]),
        (call::DOMAIN_CREATE, [13, 0, 0, 15]),
        (call::THREAD_CREATE, [13, 15, 16, 0]),
        (call::CREATE, [13, kind::NOTIFICATION, 18, 0]),
    ];
    for (number, args) in calls {
        assert_eq!(rig.call_exact(p, number, args), Outcome::Reply(OK), "{number}");
    }
    for slot in [10, 11, 12, 13, 14, 15, 16, 18] {
        assert!(rig.object_in(p, slot).is_some(), "{slot}");
    }
    rig.check();
}

#[test]
fn an_occupied_or_missing_destination_is_refused_before_anything_is_charged() {
    let (mut rig, p, budget) = one();
    assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::ENDPOINT, 4, 0]), Outcome::Reply(OK));
    let (left, frames) = (rig.left(budget), rig.frames_used());
    let refused = [
        (call::CREATE, [B, kind::NOTIFICATION, 0, 0]),
        (call::ALLOCATE, [B, 3, 0, 0]),
        (call::SPLIT, [B, 3, 0, 0]),
        (call::DOMAIN_CREATE, [B, 0, 0, 0]),
        (call::THREAD_CREATE, [B, NO_SLOT, 0, 0]),
        (call::DERIVE, [4, rights::ALL, 0, 0]),
    ];
    for (number, mut args) in refused {
        let word = abi::destination_word(number).unwrap();
        // The slots of the budget and of the endpoint are taken; the table's
        // size and the largest word are not slots.
        for (destination, expected) in [
            (4, status::OCCUPIED),
            (B, status::OCCUPIED),
            (SLOTS as u64, status::INVALID),
            (u64::MAX, status::INVALID),
        ] {
            args[word] = destination;
            assert_eq!(rig.call_exact(p, number, args), failed(expected), "{number} {destination}");
        }
    }
    assert_eq!(rig.left(budget), left, "nothing was charged");
    assert_eq!(rig.frames_used(), frames);
    assert!(rig.alive(p));
    rig.check();
}

#[test]
fn a_reply_object_goes_where_it_is_told_too() {
    let (mut rig, p, _) = one();
    assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::REPLY, 29, 0]), Outcome::Reply(OK));
    // A reply object cannot be derived, whatever the destination.
    assert_eq!(
        rig.call_exact(p, call::DERIVE, [29, rights::ALL, 28, 0]),
        failed(status::NOT_PERMITTED)
    );
    rig.check();
}

#[test]
fn a_slot_freed_is_not_preferred() {
    let (mut rig, p, _) = one();
    for slot in [0, 1, 2] {
        assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::NOTIFICATION, slot, 0]), Outcome::Reply(OK));
    }
    assert_eq!(rig.call_exact(p, call::DELETE, [0, 0, 0, 0]), Outcome::Reply(OK));
    // Slot 0 is free again, and slot 20 is where the next one goes.
    assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::NOTIFICATION, 20, 0]), Outcome::Reply(OK));
    assert!(rig.object_in(p, 0).is_none());
    assert!(rig.object_in(p, 20).is_some());
    rig.check();
}

/// A sender `c` and a receiver `s` with a reply object in slot 1.
fn pair() -> (Rig, usize, usize) {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(&[(endpoint, rights::SEND | rights::GRANT)], budget_c);
    let s = rig.spawn(&[(endpoint, rights::RECEIVE)], budget_s);
    rig.call_exact(s, call::CREATE, [B, kind::REPLY, 1, 0]);
    // Two things for the sender to give, in slots 5 and 6.
    for slot in [5, 6] {
        rig.call_exact(c, call::CREATE, [B, kind::NOTIFICATION, slot, 0]);
    }
    (rig, c, s)
}

fn receive(accept: u64, base: u64, deadline: u64) -> [u64; 8] {
    [accept << ACCEPT_SHIFT | 1 << 16 | base << RECEIVE_BASE_SHIFT, 0, NONE, deadline, 0, 0, 0, 0]
}

fn slots_word(fields: [u64; 4]) -> u64 {
    fields.iter().enumerate().fold(0, |w, (k, &s)| w | s << (16 * k))
}

fn send(slots: [u64; 4]) -> [u64; 8] {
    [0, 1, slots_word(slots), NEVER, 0, 0, 0, 0]
}

#[test]
fn a_message_lands_in_the_window_the_receiver_named_each_at_its_position() {
    let (mut rig, c, s) = pair();
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(3, 20, NEVER)), Outcome::Blocked);
    // Positions 0 and 2; position 1 is empty.
    let message = send([5, NO_SLOT, 6, NO_SLOT]);
    assert_eq!(rig.call_exact8(c, call::SEND, message), Outcome::Reply(OK));
    let landed = rig.woken(s).unwrap()[2];
    assert_eq!(landed, slots_word([20, NO_SLOT, 22, NO_SLOT]));
    assert_eq!(rig.object_in(s, 20), rig.object_in(c, 5));
    assert_eq!(rig.object_in(s, 22), rig.object_in(c, 6));
    assert!(rig.object_in(s, 21).is_none());
    // Nothing else of the receiver's table was touched.
    assert!((0..SLOTS as u64).filter(|&k| ![0, 1, 20, 22, B].contains(&k)).all(|k| rig.object_in(s, k).is_none()));
    rig.check();
}

#[test]
fn a_taken_slot_in_the_window_refuses_the_message_and_the_receiver_waits_on() {
    let (mut rig, c, s) = pair();
    // The receiver's slot 21 holds something, which the window covers.
    rig.call_exact(s, call::CREATE, [B, kind::NOTIFICATION, 21, 0]);
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(2, 20, NEVER)), Outcome::Blocked);
    let message = send([5, 6, NO_SLOT, NO_SLOT]);
    for number in [call::SEND, call::CALL] {
        assert_eq!(rig.call_exact8(c, number, message), failed(status::REFUSED));
    }
    assert!(!rig.is_woken(s));
    assert_eq!(rig.state(s), State::Receiving(rig.scheduler.capability_of(rig.domain(s), 0).unwrap().object));
    // A message that does not reach into the taken slot is taken.
    let one = send([5, NO_SLOT, NO_SLOT, NO_SLOT]);
    assert_eq!(rig.call_exact8(c, call::SEND, one), Outcome::Reply(OK));
    assert_eq!(rig.woken(s).unwrap()[2], slots_word([20, NO_SLOT, NO_SLOT, NO_SLOT]));
    rig.check();
}

#[test]
fn a_capability_in_a_position_past_the_window_is_refused() {
    let (mut rig, c, s) = pair();
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(1, 20, NEVER)), Outcome::Blocked);
    let past = send([NO_SLOT, 5, NO_SLOT, NO_SLOT]);
    assert_eq!(rig.call_exact8(c, call::SEND, past), failed(status::REFUSED));
    rig.check();
}

#[test]
fn a_window_that_is_not_slots_is_invalid_and_changes_nothing() {
    let (mut rig, c, s) = pair();
    for (accept, base) in [(2, SLOTS as u64 - 1), (1, SLOTS as u64), (4, 0xffff), (5, 0)] {
        assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(accept, base, NEVER)), failed(status::INVALID));
    }
    assert_eq!(rig.state(s), State::Ready);
    // Nor can a call be made with one.
    let mut call_args = send([NO_SLOT; 4]);
    call_args[0] = 1 << ACCEPT_SHIFT | (SLOTS as u64) << RECEIVE_BASE_SHIFT;
    assert_eq!(rig.call_exact8(c, call::CALL, call_args), failed(status::INVALID));
    // The last slots of the table are a window.
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(2, SLOTS as u64 - 2, NEVER)), Outcome::Blocked);
    rig.check();
}

#[test]
fn a_reply_lands_in_the_window_of_the_call_that_waits() {
    let (mut rig, c, s) = pair();
    rig.call_exact(s, call::CREATE, [B, kind::NOTIFICATION, 8, 0]);
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(0, 0, NEVER)), Outcome::Blocked);
    let mut call_args = send([NO_SLOT; 4]);
    call_args[0] = 2 << ACCEPT_SHIFT | 24 << RECEIVE_BASE_SHIFT;
    assert_eq!(rig.call_exact8(c, call::CALL, call_args), Outcome::Blocked);
    rig.woken(s).unwrap();
    // The reply gives the caller what the server holds in slot 8, at position 1.
    let reply = [1, 2, slots_word([NO_SLOT, 8, NO_SLOT, NO_SLOT]), 0, 0, 0, 0, 0];
    assert_eq!(rig.call_exact8(s, call::REPLY, reply), Outcome::Reply(OK));
    assert_eq!(rig.object_in(c, 25), rig.object_in(s, 8));
    rig.check();
}

/// The places above the budget's are ordinary ones: made into, derived among,
/// received into and deleted from.
#[test]
fn the_places_above_the_budgets_are_ordinary() {
    let (mut rig, c, s) = pair();
    let top = SLOTS as u64 - 1;
    assert!(top > B + 1);
    assert_eq!(rig.call_exact(c, call::CREATE, [B, kind::NOTIFICATION, B + 1, 0]), Outcome::Reply(OK));
    assert_eq!(rig.call_exact(c, call::DERIVE, [B + 1, rights::ALL, 0, top]), Outcome::Reply(OK));
    assert_eq!(rig.object_in(c, top), rig.object_in(c, B + 1));
    // Given in a message, into a window that ends where the table does.
    assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(4, SLOTS as u64 - 4, NEVER)), Outcome::Blocked);
    assert_eq!(rig.call_exact8(c, call::SEND, send([top, NO_SLOT, NO_SLOT, B + 1])), Outcome::Reply(OK));
    assert_eq!(rig.object_in(s, SLOTS as u64 - 4), rig.object_in(c, top));
    assert_eq!(rig.object_in(s, top), rig.object_in(c, B + 1));
    rig.check();
    assert!(matches!(rig.call(c, call::REVOKE, [B + 1, 0, 0, 0]), Outcome::Reply([status::OK, ..])));
    for slot in [SLOTS as u64 - 4, top] {
        assert!(rig.object_in(s, slot).is_none(), "{slot}");
    }
    assert_eq!(rig.call(c, call::DELETE, [B + 1, 0, 0, 0]), Outcome::Reply(OK));
    rig.check();
}

/// A table with every place taken: nothing more goes in, and a number past
/// the table is no place, whatever its low bits are.
#[test]
fn a_full_table_takes_no_more_and_gives_all_back_at_the_end() {
    let (mut rig, p, budget) = one();
    let whole = BUDGET;
    let held = (0..SLOTS as u64).filter(|&s| rig.object_in(p, s).is_some()).count();
    assert_eq!((held, SLOTS - held), (1, 63), "the budget alone");
    for slot in (0..SLOTS as u64).filter(|&s| s != B) {
        assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::NOTIFICATION, slot, 0]), Outcome::Reply(OK), "{slot}");
    }
    assert!((0..SLOTS as u64).all(|s| rig.object_in(p, s).is_some()));
    let left = rig.left(budget);
    for slot in 0..SLOTS as u64 {
        assert_eq!(rig.call_exact(p, call::CREATE, [B, kind::NOTIFICATION, slot, 0]), failed(status::OCCUPIED), "{slot}");
    }
    for destination in [64, 65, 95, 127, 1 << 16, 1 << 32, u64::MAX] {
        assert_eq!(
            rig.call_exact(p, call::CREATE, [B, kind::NOTIFICATION, destination, 0]),
            failed(status::INVALID),
            "{destination}"
        );
    }
    assert_eq!(rig.left(budget), left, "nothing was charged");
    rig.check();
    let top = SLOTS as u64 - 1;
    assert_eq!(rig.call_exact(p, call::DELETE, [top, 0, 0, 0]), Outcome::Reply(OK));
    assert!((0..SLOTS as u64).all(|s| rig.object_in(p, s).is_some() == (s != top)));
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    // More than a hold removes: a thread the kernel makes finishes.
    if let Some(undertaker) = rig.undertaker() {
        rig.finish_work(undertaker);
    }
    assert_eq!(rig.left(budget), whole);
    rig.check();
}

/// A window may end where the table does, and may lie over the budget's
/// place; a capability that would land there is refused and the budget stays.
#[test]
fn receive_windows_at_the_end_of_the_table_and_over_the_budgets_place() {
    for (accept, base) in [(4, 60), (1, 63), (4, 32), (4, 28), (2, 30), (1, 31)] {
        let (mut rig, _, s) = pair();
        assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(accept, base, NEVER)), Outcome::Blocked, "{base}+{accept}");
        rig.check();
    }
    for (accept, base) in [(4, 61), (2, 63), (1, 64)] {
        let (mut rig, _, s) = pair();
        assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(accept, base, NEVER)), failed(status::INVALID), "{base}+{accept}");
        assert_eq!(rig.state(s), State::Ready);
    }
    for (accept, base) in [(4, 28), (2, 30), (1, 31)] {
        let (mut rig, c, s) = pair();
        let budget = rig.object_in(s, B);
        assert!(budget.is_some());
        assert_eq!(rig.call_exact8(s, call::RECEIVE, receive(accept, base, NEVER)), Outcome::Blocked);
        // Only the position that falls on place 31 is filled.
        let mut given = [NO_SLOT; 4];
        given[(B - base) as usize] = 5;
        assert_eq!(rig.call_exact8(c, call::SEND, send(given)), failed(status::REFUSED), "{base}+{accept}");
        assert!(!rig.is_woken(s));
        assert_eq!(rig.object_in(s, B), budget);
        rig.check();
    }
}
