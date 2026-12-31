//! The system-call layer, driven directly: each call from a fake process,
//! with the status it must give, and what it did to the others.

use proptest::prelude::*;

use super::harness::{OK, Outcome, PAGE_SIZE, Rig, failed};
use crate::cap::{ObjectId, Rights, rights};
use crate::object::Object;
use crate::cap;
use crate::scheduler::{BUDGET_SLOT, MAX_DOMAINS, MAX_THREADS, NO_SLOT, NONE, State, call, info, status};
use crate::space::{USER_BASE, USER_END};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const BIG: usize = 4096;

/// A rig with one process holding `capabilities`, and its budget.
fn one(capabilities: &[(ObjectId, Rights)]) -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(capabilities, budget);
    (rig, p, budget)
}

/// Two processes: `a` can send on and `b` receive from the same endpoint.
fn pair() -> (Rig, usize, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let (budget_a, budget_b) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let a = rig.spawn(&[(endpoint, rights::SEND | rights::GRANT)], budget_a);
    let reply = rig.reply();
    let b = rig.spawn(&[(endpoint, rights::RECEIVE), (reply, 0)], budget_b);
    (rig, a, b, endpoint)
}

/// The slot of the reply object of every receiver in these tests.
const REPLY: u64 = 1;

/// The arguments of a `RECEIVE` on endpoint slot 0 with the reply object in
/// `REPLY`, taking `accept` capabilities, with no deadline.
fn take(accept: u64) -> [u64; 4] {
    take_at(0, REPLY, accept)
}

fn take_at(endpoint: u64, reply: u64, accept: u64) -> [u64; 4] {
    [endpoint | reply << 16 | accept << 32, 0, 0, NEVER]
}

/// The slots word of a message that carries the capabilities in `slots`.
fn slots(slots: &[u64]) -> u64 {
    (0..4).fold(0, |word, k| {
        word | slots.get(k).copied().unwrap_or(NO_SLOT) << (16 * k)
    })
}

/// The slot that the `k`th capability of a received slots word landed in.
fn landed(word: u64, k: usize) -> u64 {
    word >> (16 * k) & 0xffff
}

/// The arguments of a `SEND` or `CALL` on `endpoint` of `label` and the
/// capabilities in `given`, with no deadline.
fn send_caps(endpoint: u64, label: u64, given: &[u64]) -> [u64; 4] {
    [endpoint, label, slots(given), NEVER]
}

fn args(a: u64, b: u64) -> [u64; 4] {
    [a, b, 0, 0]
}

/// The arguments of a `WAIT` for every bit, with no deadline.
fn wait(slot: u64) -> [u64; 4] {
    [slot, 0, 0, NEVER]
}

#[test]
fn a_spawned_process_has_its_capabilities_and_a_budget() {
    let mut rig = Rig::new(BIG);
    let (endpoint, budget) = (rig.endpoint(), rig.budget(BUDGET));
    let p = rig.spawn(&[(endpoint, rights::SEND)], budget);
    assert_eq!(rig.object_in(p, 0), Some(endpoint));
    assert_eq!(rig.rights_in(p, 0), Some(rights::SEND));
    assert_eq!(rig.object_in(p, BUDGET_SLOT as u64), Some(budget));
    assert_eq!(rig.rights_in(p, BUDGET_SLOT as u64), Some(rights::SPEND));
    assert_eq!(rig.object_in(p, 1), None);
    // Its page tables are paid for, and the memory objects its code page and
    // its four stack pages are in, each with its list, in one chunk.
    let charged = rig.scheduler.inspect(rig.domain(p), |m| m.charged).unwrap();
    let memory = Object::<crate::fake::Fake>::memory_cost(1)
        + Object::<crate::fake::Fake>::memory_cost(STACK_AND_CODE - 1)
        + 1;
    assert_eq!(rig.left(budget), BUDGET - charged - memory);
    assert!(charged >= 4, "a root and the tables under it");
    rig.check();
}

/// The least a program's address space costs: four stack pages and a code page.
const STACK_AND_CODE: usize = 5;

#[test]
fn spawn_refuses_what_it_cannot_start() {
    let mut rig = Rig::new(BIG);
    let (endpoint, budget) = (rig.endpoint(), rig.budget(BUDGET));
    // A budget is needed, and not any other object.
    assert_eq!(rig.try_spawn(&[], endpoint), Err("not a budget"));
    // A program is given places below the budget's only.
    let many = vec![(endpoint, rights::SEND); BUDGET_SLOT];
    assert_eq!(rig.try_spawn(&many, budget), Err("too many capabilities"));
    // A bad image costs nothing.
    let used = rig.frames_used();
    assert!(rig.try_spawn_image(b"not an elf", &[], budget).is_err());
    assert_eq!(rig.frames_used(), used);
    // Too small a budget.
    let poor = rig.budget(3);
    assert_eq!(
        rig.try_spawn(&[], poor),
        Err("out of memory or over its budget")
    );
    assert_eq!(rig.frames_used(), used);
    assert_eq!(rig.left(poor), 3);
    // Only so many processes.
    for _ in 0..MAX_DOMAINS {
        rig.spawn(&[], budget);
    }
    assert_eq!(rig.try_spawn(&[], budget), Err("too many processes"));
    rig.check();
}

#[test]
fn an_unknown_or_retired_system_call_returns_invalid() {
    let (mut rig, p, _) = one(&[]);
    for number in [99, call::RETIRED[0], call::RETIRED[1], u64::MAX] {
        assert_eq!(
            rig.call(p, number, [0; 4]),
            Outcome::Reply([status::INVALID, 0, 0]),
            "{number}"
        );
    }
    assert!(rig.alive(p));
    assert!(rig.world.log().is_empty());
    rig.check();
}

#[test]
fn a_fault_kills_the_caller_and_says_why() {
    let (mut rig, p, budget) = one(&[]);
    assert_eq!(rig.fault(p), Outcome::Ended);
    assert_eq!(rig.world.log(), ["fake killed: \"boom\""]);
    assert_eq!(rig.left(budget), BUDGET);
}

#[test]
fn exit_ends_the_process_and_gives_back_all_it_used() {
    let (mut rig, p, budget) = one(&[]);
    let used = rig.frames_used();
    assert!(used > 0);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.left(budget), BUDGET);
    assert_eq!(rig.world.log(), ["fake exited, preempted 0 times, used 0.000 ms CPU, ran on cores none"]);
    // Only the budget's own chunk remains.
    assert!(rig.frames_used() <= 2);
    assert!(rig.world.kernel_free_count() < rig.kernel_before);
    rig.check();
    // The slot can be used again, and the shootdown state starts afresh.
    let q = rig.spawn(&[], budget);
    assert_eq!(q, p);
    // `started` is told the domain's slot, not the thread's.
    let d = rig.domain(p);
    assert_eq!(rig.world.started(), [d, d]);
}

#[test]
fn write_prints_what_the_program_holds() {
    let (mut rig, p, _) = one(&[]);
    let at = USER_BASE as u64;
    assert_eq!(rig.call(p, call::WRITE, args(at, 5)), Outcome::Reply(OK));
    assert_eq!(rig.world.output(), b"nacre");
    // Nothing at all is fine too.
    assert_eq!(rig.call(p, call::WRITE, args(at, 0)), Outcome::Reply(OK));
    assert_eq!(rig.world.output(), b"nacre");
    rig.check();
}

#[test]
fn write_checks_its_arguments() {
    let (mut rig, p, _) = one(&[]);
    let at = USER_BASE as u64;
    let bad = failed(status::BAD_ADDRESS);
    // Not mapped, in the kernel's half, past the end of the address space.
    assert_eq!(
        rig.call(p, call::WRITE, args(at + 64 * PAGE_SIZE as u64, 1)),
        bad
    );
    assert_eq!(rig.call(p, call::WRITE, args(0, 1)), bad);
    assert_eq!(rig.call(p, call::WRITE, args(u64::MAX, 1)), bad);
    assert_eq!(rig.call(p, call::WRITE, args(u64::MAX - 3, 8)), bad);
    // Too long, or only partly mapped.
    assert_eq!(rig.call(p, call::WRITE, args(at, 257)), bad);
    assert_eq!(rig.call(p, call::WRITE, args(at, u64::MAX)), bad);
    assert_eq!(
        rig.call(p, call::WRITE, args(at + PAGE_SIZE as u64 - 4, 8)),
        bad
    );
    assert_eq!(rig.world.output(), b"");
    assert!(rig.alive(p));
}

#[test]
fn the_longest_write_is_256_bytes() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let bytes = vec![b'x'; 300];
    let image = crate::tests::elf::image(
        USER_BASE as u64,
        183,
        &[crate::tests::elf::load_segment(
            crate::tests::elf::EXECUTE,
            USER_BASE,
            300,
            300,
        )],
        &bytes,
    );
    let p = rig.try_spawn_image(&image, &[], budget).unwrap();
    assert_eq!(
        rig.call(p, call::WRITE, args(USER_BASE as u64, 256)),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.world.output().len(), 256);
}

/// Every call that takes a capability fails the same way for these.
#[test]
fn calls_with_a_bad_slot_or_wrong_kind_or_missing_right_say_which() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let endpoint = rig.endpoint();
    let notification = rig.notification();
    let memory = rig.memory(1);
    // Slot 0: an endpoint that can only send; 1: only receive; 2: a
    // notification that can only signal; 3: only wait; 4: memory that can only
    // be written; 5: a budget that cannot be spent.
    let p = rig.spawn(
        &[
            (endpoint, rights::SEND),
            (endpoint, rights::RECEIVE),
            (notification, rights::SIGNAL),
            (notification, rights::WAIT),
            (memory, rights::WRITE),
            (budget, rights::READ),
        ],
        budget,
    );
    let none = failed(status::NO_CAPABILITY);
    let denied = failed(status::NOT_PERMITTED);
    let at = USER_BASE as u64 + 64 * PAGE_SIZE as u64;
    // (call, argument 0) -> status
    let cases: &[(u64, u64, u64, u64)] = &[
        // Nothing in the slot, out of range, or the budget's own slot.
        (call::SEND, 20, 0, 0),
        (call::RECEIVE, 20, 0, 0),
        (call::SIGNAL, 20, 0, 0),
        (call::WAIT, 20, 0, 0),
        (call::MAP, 20, at, 0),
        (call::ALLOCATE, 20, 1, 0),
        (call::SPLIT, 20, 1, 0),
        (call::CREATE, 20, 0, 0),
        (call::SEND, 32, 0, 0),
        (call::RECEIVE, u64::MAX, 0, 0),
        (call::SIGNAL, 1 << 40, 0, 0),
        (call::SEND, BUDGET_SLOT as u64, 0, 0),
        (call::SIGNAL, BUDGET_SLOT as u64, 0, 0),
        // The wrong kind of object.
        (call::SEND, 2, 0, 0),
        (call::RECEIVE, 4, 0, 0),
        (call::SIGNAL, 0, 0, 0),
        (call::WAIT, 1, 0, 0),
        (call::MAP, 0, at, 0),
        (call::ALLOCATE, 0, 1, 0),
        (call::SPLIT, 4, 1, 0),
        (call::CREATE, 2, 0, 0),
    ];
    for &(number, a, b, c) in cases {
        assert_eq!(
            rig.call(p, number, [a, b, c, 0]),
            none,
            "call {number} slot {a}"
        );
    }
    let refused: &[(u64, u64, u64)] = &[
        (call::SEND, 1, 0),
        (call::RECEIVE, 0, 0),
        (call::SIGNAL, 3, 0),
        (call::WAIT, 2, 0),
        (call::MAP, 4, at),
        (call::ALLOCATE, 5, 1),
        (call::SPLIT, 5, 1),
        (call::CREATE, 5, 0),
    ];
    for &(number, a, b) in refused {
        assert_eq!(
            rig.call(p, number, args(a, b)),
            denied,
            "call {number} slot {a}"
        );
    }
    // Deleting and revoking an empty slot.
    assert_eq!(rig.call(p, call::DELETE, args(20, 0)), none);
    assert_eq!(rig.call(p, call::REVOKE, args(20, 0)), none);
    assert_eq!(rig.call(p, call::DELETE, args(u64::MAX, 0)), none);
    assert_eq!(rig.call(p, call::REVOKE, args(32, 0)), none);
    assert!(rig.alive(p));
    assert_eq!(rig.state(p), State::Ready);
    rig.check();
}

#[test]
fn a_call_ignores_the_words_it_does_not_take_and_returns_zero_in_the_others() {
    let (mut rig, a, b, _) = pair();
    let noise = [0xdead_beef, u64::MAX, 1 << 63, 12345];
    // A receive takes no words beyond its deadline: the rest are ignored.
    let [target, _, _, deadline] = take(0);
    assert_eq!(
        rig.call8(
            b,
            call::RECEIVE,
            [
                target, noise[0], noise[1], deadline, noise[0], noise[1], noise[2], noise[3]
            ]
        ),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call8(
            a,
            call::SEND,
            [0, 42, NONE, 0, noise[3], noise[2], noise[1], noise[0]]
        ),
        Outcome::Reply(OK)
    );
    // The sender is answered with the status alone, and the receiver with the
    // message, whose four words are the last four words sent.
    assert_eq!(rig.answer(a), [status::OK, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        rig.answer(b),
        [
            status::OK,
            42,
            NONE,
            0,
            noise[3],
            noise[2],
            noise[1],
            noise[0]
        ]
    );
    // The same on a failure: the results nobody gives are zero, not left over
    // from the arguments.
    let failure = rig.call8(a, call::SEND, [9, 1, NONE, 0, 1, 2, 3, 4]);
    assert_eq!(failure, failed(status::NO_CAPABILITY));
    assert_eq!(rig.answer(a), [status::NO_CAPABILITY, 0, 0, 0, 0, 0, 0, 0]);
    let signal = rig.call8(
        a,
        call::SIGNAL,
        [9, noise[0], noise[1], noise[2], 5, 6, 7, 8],
    );
    assert_eq!(signal, failed(status::NO_CAPABILITY));
    assert_eq!(rig.answer(a), [status::NO_CAPABILITY, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn send_and_receive_meet_in_either_order() {
    // The receiver waits first.
    let (mut rig, a, b, _) = pair();
    assert_eq!(rig.call(b, call::RECEIVE, take(0)), Outcome::Blocked);
    assert_eq!(
        rig.call(a, call::SEND, [0, 42, NONE, NEVER]),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(b), Some([status::OK, 42, NONE]));
    assert_eq!(rig.state(b), State::Ready);

    // The sender waits first.
    assert_eq!(
        rig.call(a, call::SEND, [0, 43, NONE, NEVER]),
        Outcome::Blocked
    );
    assert!(!rig.is_woken(a));
    assert_eq!(
        rig.call(b, call::RECEIVE, take(0)),
        Outcome::Reply([status::OK, 43, NONE])
    );
    assert_eq!(rig.woken(a), Some(OK));
    rig.check();
}

#[test]
fn senders_are_served_longest_waiting_first() {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let budget = rig.budget(BUDGET * 2);
    let senders: Vec<usize> = (0..3)
        .map(|_| rig.spawn(&[(endpoint, rights::SEND)], budget))
        .collect();
    let reply = rig.reply();
    let receiver = rig.spawn(&[(endpoint, rights::RECEIVE), (reply, 0)], budget);
    // They wait in the order 2, 0, 1.
    for (&s, message) in [2, 0, 1].iter().map(|&i| (&senders[i], 10 + i as u64)) {
        assert_eq!(
            rig.call(s, call::SEND, [0, message, NONE, NEVER]),
            Outcome::Blocked
        );
    }
    for expected in [12, 10, 11] {
        let got = rig.call(receiver, call::RECEIVE, take(0));
        assert_eq!(got, Outcome::Reply([status::OK, expected, NONE]));
    }
}

#[test]
fn a_capability_travels_with_fewer_rights_and_is_the_senders_to_revoke() {
    let mut rig = Rig::new(BIG);
    let channel = rig.endpoint();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    let a = rig.spawn(
        &[
            (channel, rights::SEND | rights::GRANT),
            (notification, rights::ALL),
        ],
        budget,
    );
    let reply = rig.reply();
    let b = rig.spawn(&[(channel, rights::RECEIVE), (reply, 0)], budget);
    // To give fewer rights, derive first; a right it never had is not given.
    let derived = rig.ok(a, call::DERIVE, [1, rights::SIGNAL | 1 << 20, 0, 0])[1];
    assert_eq!(rig.rights_in(a, derived), Some(rights::SIGNAL));
    assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
    assert_eq!(
        rig.call(a, call::SEND, send_caps(0, 5, &[derived])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(b), Some([status::OK, 5, slots(&[2])]));
    assert_eq!(rig.object_in(b, 2), Some(notification));
    assert_eq!(rig.rights_in(b, 2), Some(rights::SIGNAL));
    // The giver keeps its own, and b cannot wait with what it was given.
    assert_eq!(rig.rights_in(a, 1), Some(rights::ALL));
    assert_eq!(rig.rights_in(a, derived), Some(rights::SIGNAL));
    assert_eq!(
        rig.call(b, call::WAIT, wait(2)),
        failed(status::NOT_PERMITTED)
    );
    assert_eq!(rig.call(b, call::SIGNAL, args(2, 0)), Outcome::Reply(OK));
    // a can wait and gets the bit.
    assert_eq!(
        rig.call(a, call::WAIT, wait(1)),
        Outcome::Reply([status::OK, 1, 0])
    );
    // Revoking what it sent takes it back from b; a counts one.
    assert_eq!(
        rig.call(a, call::REVOKE, args(derived, 0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.object_in(b, 2), None);
    assert_eq!(
        rig.call(b, call::SIGNAL, args(2, 0)),
        failed(status::NO_CAPABILITY)
    );
    assert!(rig.exists(notification));
    rig.check();
}

#[test]
fn sending_a_capability_that_is_not_there_fails_and_does_not_wait() {
    let (mut rig, a, b, _) = pair();
    assert_eq!(rig.call(b, call::RECEIVE, take(0)), Outcome::Blocked);
    let bad = failed(status::NO_CAPABILITY);
    assert_eq!(rig.call(a, call::SEND, [0, 1, 9, 0]), bad);
    assert_eq!(rig.call(a, call::SEND, [0, 1, 32, 0]), bad);
    assert_eq!(rig.state(a), State::Ready);
    // The receiver is still waiting for a real one.
    assert_eq!(rig.state(b), State::Receiving(rig.object_in(b, 0).unwrap()));
    assert!(!rig.is_woken(b));
}

#[test]
fn a_full_table_refuses_a_capability_and_leaves_the_receiver_waiting() {
    let mut rig = Rig::new(BIG);
    let channel = rig.endpoint();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    let a = rig.spawn(
        &[
            (channel, rights::SEND | rights::GRANT),
            (notification, rights::ALL),
        ],
        budget,
    );
    // It is given what it can be, and fills the rest of its table itself.
    let reply = rig.reply();
    let mut held = vec![(channel, rights::RECEIVE), (reply, 0)];
    held.resize(BUDGET_SLOT - 1, (notification, rights::ALL));
    let b = rig.spawn(&held, budget);
    fill(&mut rig, b);
    assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
    // Sending with a capability is refused to the sender, and b still waits.
    assert_eq!(
        rig.call(a, call::SEND, send_caps(0, 1, &[1])),
        failed(status::REFUSED)
    );
    assert!(!rig.is_woken(b));
    assert!(matches!(rig.state(b), State::Receiving(_)));
    // Without one it goes through.
    assert_eq!(
        rig.call(a, call::SEND, [0, 1, NONE, NEVER]),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(b), Some([status::OK, 1, NONE]));
}

/// Endpoints in every free place of `p`'s table.
fn fill(rig: &mut Rig, p: usize) {
    // Any other answer, such as no endpoint left, would come for ever.
    loop {
        match rig.call(p, call::CREATE, args(BUDGET_SLOT as u64, 0)) {
            Outcome::Reply([status::OK, ..]) => {}
            other => break assert_eq!(other, failed(status::OCCUPIED)),
        }
    }
}

#[test]
fn a_blocked_sender_whose_capability_cannot_be_taken_is_told_and_the_next_is_served() {
    let mut rig = Rig::new(BIG);
    let channel = rig.endpoint();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    let caps = [
        (channel, rights::SEND | rights::GRANT),
        (notification, rights::ALL),
    ];
    let (a, c) = (rig.spawn(&caps, budget), rig.spawn(&caps, budget));
    let reply = rig.reply();
    let mut held = vec![(channel, rights::RECEIVE), (reply, 0)];
    held.resize(BUDGET_SLOT - 1, (notification, rights::ALL));
    let b = rig.spawn(&held, budget);
    fill(&mut rig, b);
    assert_eq!(
        rig.call(a, call::SEND, send_caps(0, 1, &[1])),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call(c, call::SEND, [0, 2, NONE, NEVER]),
        Outcome::Blocked
    );
    // b's table is full, so a's message cannot be taken, and c's is.
    let got = rig.call(b, call::RECEIVE, take(1));
    assert_eq!(got, Outcome::Reply([status::OK, 2, NONE]));
    assert_eq!(rig.woken(a), Some([status::REFUSED, 0, 0]));
    assert_eq!(rig.woken(c), Some(OK));
    rig.check();
}

#[test]
fn a_blocked_sender_whose_slot_was_revoked_gets_no_capability() {
    let mut rig = Rig::new(BIG);
    let channel = rig.endpoint();
    let boot = rig.endpoint();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    // b hands a a derived capability, then takes it back while a waits to send it.
    let b = rig.spawn(
        &[
            (boot, rights::SEND | rights::GRANT),
            (notification, rights::ALL),
        ],
        budget,
    );
    let (reply_a, reply_c) = (rig.reply(), rig.reply());
    let a = rig.spawn(
        &[
            (boot, rights::RECEIVE),
            (reply_a, 0),
            (channel, rights::SEND | rights::GRANT),
        ],
        budget,
    );
    let c = rig.spawn(&[(channel, rights::RECEIVE), (reply_c, 0)], budget);
    assert_eq!(rig.call(a, call::RECEIVE, take(1)), Outcome::Blocked);
    assert_eq!(
        rig.call(b, call::SEND, send_caps(0, 0, &[1])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(a), Some([status::OK, 0, slots(&[3])]));
    assert_eq!(
        rig.call(a, call::SEND, send_caps(2, 0, &[3])),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call(b, call::REVOKE, args(1, 0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.call(c, call::RECEIVE, take(1)), Outcome::Blocked);
    // a was waiting to send what is gone: it is told, and c keeps waiting.
    assert_eq!(rig.woken(a), Some([status::NO_CAPABILITY, 0, 0]));
    assert!(matches!(rig.state(c), State::Receiving(_)));
    rig.check();
}
#[test]

fn revoking_what_a_blocked_process_waits_on_wakes_it_with_gone() {
    for waiting in ["receive", "send", "wait"] {
        let mut rig = Rig::new(BIG);
        let boot = rig.endpoint();
        let budget = rig.budget(BUDGET * 2);
        let owner = rig.spawn(&[(boot, rights::SEND | rights::GRANT)], budget);
        let reply = rig.reply();
        let user = rig.spawn(&[(boot, rights::RECEIVE), (reply, 0)], budget);
        let kind = u64::from(waiting == "wait");
        // owner makes the object and hands the user a derived capability.
        let made = rig.ok(owner, call::CREATE, args(BUDGET_SLOT as u64, kind));
        let slot = made[1];
        assert_eq!(rig.call(user, call::RECEIVE, take(1)), Outcome::Blocked);
        assert_eq!(
            rig.call(owner, call::SEND, send_caps(0, 0, &[slot])),
            Outcome::Reply(OK)
        );
        assert_eq!(rig.woken(user), Some([status::OK, 0, slots(&[2])]));
        let outcome = match waiting {
            "receive" => rig.call(user, call::RECEIVE, take_at(2, REPLY, 0)),
            "send" => rig.call(user, call::SEND, [2, 9, NONE, NEVER]),
            _ => rig.call(user, call::WAIT, wait(2)),
        };
        assert_eq!(outcome, Outcome::Blocked, "{waiting}");
        assert_eq!(
            rig.call(owner, call::REVOKE, args(slot, 0)),
            Outcome::Reply([status::OK, 1, 0])
        );
        assert_eq!(rig.woken(user), Some([status::GONE, 0, 0]), "{waiting}");
        assert_eq!(rig.state(user), State::Ready);
        rig.check();
    }
}
#[test]

fn revoking_the_capability_a_queued_send_went_through_cancels_it_even_if_another_is_held() {
    let mut rig = Rig::new(BIG);
    let boot = rig.endpoint();
    let budget = rig.budget(BUDGET * 2);
    let owner = rig.spawn(&[(boot, rights::SEND | rights::GRANT)], budget);
    let reply = rig.reply();
    let user = rig.spawn(&[(boot, rights::RECEIVE), (reply, 0)], budget);
    let plain = rig.ok(owner, call::CREATE, args(BUDGET_SLOT as u64, 0))[1];
    let badged = rig.ok(owner, call::DERIVE, [plain, rights::ALL, 7, 0])[1];
    // The user gets both: plain in slot 2, badged in slot 3.
    for given in [plain, badged] {
        assert_eq!(rig.call(user, call::RECEIVE, take(1)), Outcome::Blocked);
        assert_eq!(
            rig.call(owner, call::SEND, send_caps(0, 0, &[given])),
            Outcome::Reply(OK)
        );
        rig.woken(user).unwrap();
    }
    assert_eq!(rig.badge_in(user, 2), Some(0));
    assert_eq!(rig.badge_in(user, 3), Some(7));
    // No receiver: the send through the badged capability queues.
    assert_eq!(
        rig.call(user, call::SEND, [3, 9, NONE, NEVER]),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call(owner, call::REVOKE, args(badged, 0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    // The user still holds the plain one, but the message would carry the
    // revoked badge: it is cancelled.
    assert_eq!(rig.woken(user), Some([status::GONE, 0, 0]));
    assert_eq!(rig.state(user), State::Ready);
    rig.check();
}
#[test]

fn deleting_the_capability_a_process_waits_on_from_another_wakes_it_only_if_it_holds_no_other() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET * 2);
    let boot = rig.endpoint();
    let a = rig.spawn(&[(boot, rights::SEND | rights::GRANT)], budget);
    let reply = rig.reply();
    let b = rig.spawn(&[(boot, rights::RECEIVE), (reply, 0)], budget);
    let made = rig.ok(a, call::CREATE, args(BUDGET_SLOT as u64, 1));
    let slot = made[1];
    // b gets two capabilities for the notification, both derived from a's.
    for _ in 0..2 {
        assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
        assert_eq!(
            rig.call(a, call::SEND, send_caps(0, 0, &[slot])),
            Outcome::Reply(OK)
        );
        rig.woken(b).unwrap();
    }
    assert_eq!(rig.call(b, call::WAIT, wait(2)), Outcome::Blocked);
    // Revoking a's capability takes both, so b is told.
    assert_eq!(
        rig.call(a, call::REVOKE, args(slot, 0)),
        Outcome::Reply([status::OK, 2, 0])
    );
    assert_eq!(rig.woken(b), Some([status::GONE, 0, 0]));
}

#[test]
fn signals_collect_while_nobody_waits_and_wake_a_waiter() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let n = rig.notification();
    let p = rig.spawn(&[(n, rights::ALL)], budget);
    let q = rig.spawn(&[(n, rights::SIGNAL | rights::WAIT)], budget);
    assert_eq!(rig.call(p, call::SIGNAL, args(0, 0)), Outcome::Reply(OK));
    assert_eq!(rig.call(p, call::SIGNAL, args(0, 0)), Outcome::Reply(OK));
    // Collected, once; then it is empty and the caller waits.
    assert_eq!(
        rig.call(q, call::WAIT, wait(0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.call(q, call::WAIT, wait(0)), Outcome::Blocked);
    assert_eq!(rig.call(p, call::SIGNAL, args(0, 0)), Outcome::Reply(OK));
    assert_eq!(rig.woken(q), Some([status::OK, 1, 0]));
    // The bit went to the waiter, not to the notification.
    assert_eq!(rig.call(p, call::WAIT, wait(0)), Outcome::Blocked);
}

/// `a` holds an endpoint and a notification with every right, and `b` can
/// receive and wait; for the badge tests.
fn badged() -> (Rig, usize, usize, ObjectId, ObjectId) {
    let mut rig = Rig::new(BIG);
    let (endpoint, notification) = (rig.endpoint(), rig.notification());
    let budget = rig.budget(BUDGET * 2);
    let a = rig.spawn(
        &[(endpoint, rights::ALL), (notification, rights::ALL)],
        budget,
    );
    let reply = rig.reply();
    let b = rig.spawn(
        &[
            (endpoint, rights::RECEIVE),
            (reply, 0),
            (notification, rights::SIGNAL | rights::WAIT),
        ],
        budget,
    );
    (rig, a, b, endpoint, notification)
}

#[test]
fn derive_makes_a_child_with_fewer_rights() {
    let (mut rig, a, _, endpoint, _) = badged();
    // Rights it does not have are not given; those it keeps are the overlap.
    let reply = rig.call(a, call::DERIVE, [0, rights::SEND | 1 << 20, 0, 0]);
    assert_eq!(reply, Outcome::Reply([status::OK, 2, 0]));
    assert_eq!(rig.object_in(a, 2), Some(endpoint));
    assert_eq!(rig.rights_in(a, 2), Some(rights::SEND));
    assert_eq!(rig.badge_in(a, 2), Some(0));
    // A child of a child has no more.
    let reply = rig.call(a, call::DERIVE, [2, rights::ALL, 0, 0]);
    assert_eq!(reply, Outcome::Reply([status::OK, 3, 0]));
    assert_eq!(rig.rights_in(a, 3), Some(rights::SEND));
    // The parent revokes them both.
    assert_eq!(
        rig.call(a, call::REVOKE, args(0, 0)),
        Outcome::Reply([status::OK, 2, 0])
    );
    assert_eq!(rig.object_in(a, 2), None);
    rig.check();
}

#[test]
fn derive_checks_its_slot_and_a_full_table_and_costs_no_budget() {
    let (mut rig, a, _, _, _) = badged();
    for slot in [5, 30, cap::SLOTS as u64, u64::MAX] {
        let reply = rig.call(a, call::DERIVE, [slot, rights::ALL, 0, 0]);
        assert_eq!(reply, failed(status::NO_CAPABILITY));
    }
    // Fill the table, then one more.
    while rig.call(a, call::DERIVE, [0, rights::ALL, 0, 0]) != failed(status::OCCUPIED) {}
    assert!(rig.alive(a));
    rig.check();
}

#[test]
fn a_badge_is_set_once() {
    let (mut rig, a, _, endpoint, _) = badged();
    let reply = rig.call(a, call::DERIVE, [0, rights::SEND, 0b110, 0]);
    assert_eq!(reply, Outcome::Reply([status::OK, 2, 0]));
    assert_eq!(rig.badge_in(a, 2), Some(0b110));
    // The source has none, and still has none.
    assert_eq!(rig.badge_in(a, 0), Some(0));
    // Another badge, or the same, on a badged capability is refused.
    for badge in [0b110, 1, u64::MAX] {
        let reply = rig.call(a, call::DERIVE, [2, rights::SEND, badge, 0]);
        assert_eq!(reply, failed(status::NOT_PERMITTED));
    }
    // Badge zero keeps it, and so do the descendants.
    let reply = rig.call(a, call::DERIVE, [2, rights::SEND, 0, 0]);
    assert_eq!(reply, Outcome::Reply([status::OK, 3, 0]));
    assert_eq!(rig.badge_in(a, 3), Some(0b110));
    assert_eq!(rig.object_in(a, 3), Some(endpoint));
    // The unbadged original can still be given a different badge.
    let reply = rig.call(a, call::DERIVE, [0, rights::SEND, 9, 0]);
    assert_eq!(reply, Outcome::Reply([status::OK, 4, 0]));
    assert_eq!(rig.badge_in(a, 4), Some(9));
}

#[test]
fn receive_returns_the_badge_of_the_capability_the_sender_used() {
    let (mut rig, a, b, _, _) = badged();
    // Slots 2 and 3: badged, and unbadged.
    rig.ok(a, call::DERIVE, [0, rights::SEND, 5, 0]);
    rig.ok(a, call::DERIVE, [0, rights::SEND, 0, 0]);

    // The receiver waits first.
    assert_eq!(rig.call(b, call::RECEIVE, take(0)), Outcome::Blocked);
    rig.ok(a, call::SEND, [2, 10, NONE, NEVER]);
    assert_eq!(rig.woken(b), Some([status::OK, 10, NONE]));
    assert_eq!(rig.answer(b)[3], 5);

    // The sender waits first, and the badge waits with it.
    assert_eq!(
        rig.call(a, call::SEND, [2, 11, NONE, NEVER]),
        Outcome::Blocked
    );
    rig.call(b, call::RECEIVE, take(0));
    assert_eq!(rig.answer(b), [status::OK, 11, NONE, 5, 0, 0, 0, 0]);
    rig.woken(a);

    // Unbadged is zero.
    assert_eq!(rig.call(b, call::RECEIVE, take(0)), Outcome::Blocked);
    rig.ok(a, call::SEND, [3, 12, NONE, NEVER]);
    assert_eq!(rig.woken(b), Some([status::OK, 12, NONE]));
    assert_eq!(rig.answer(b)[3], 0);
}
#[test]

fn badges_of_senders_waiting_together_each_arrive_with_their_own_message() {
    let (mut rig, a, b, endpoint, _) = badged();
    let budget = rig.budget(BUDGET);
    let c = rig.spawn(&[(endpoint, rights::SEND)], budget);
    rig.ok(a, call::DERIVE, [0, rights::SEND, 7, 0]);
    assert_eq!(
        rig.call(a, call::SEND, [2, 1, NONE, NEVER]),
        Outcome::Blocked
    );
    assert_eq!(
        rig.call(c, call::SEND, [0, 2, NONE, NEVER]),
        Outcome::Blocked
    );
    for (message, badge) in [(1, 7), (2, 0)] {
        rig.call(b, call::RECEIVE, take(0));
        assert_eq!(rig.answer(b)[1..4], [message, NONE, badge]);
    }
}
#[test]

fn a_capability_that_travels_keeps_its_badge() {
    let (mut rig, a, b, _, _) = badged();
    // Slot 2: a badged signal capability, which `a` sends to `b`.
    rig.ok(a, call::DERIVE, [1, rights::SIGNAL, 0b100, 0]);
    assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
    rig.ok(a, call::SEND, send_caps(0, 1, &[2]));
    assert_eq!(rig.woken(b), Some([status::OK, 1, slots(&[3])]));
    assert_eq!(rig.badge_in(b, 3), Some(0b100));
    assert_eq!(rig.rights_in(b, 3), Some(rights::SIGNAL));
    // `b` cannot add to it.
    let reply = rig.call(b, call::DERIVE, [3, rights::SIGNAL, 1, 0]);
    assert_eq!(reply, failed(status::NOT_PERMITTED));
}

#[test]
fn signal_sets_the_badge_and_wakes_a_waiter_with_it() {
    let (mut rig, a, b, _, _) = badged();
    // Slot 2 sets bit 4, slot 3 bits 0 and 1.
    rig.ok(a, call::DERIVE, [1, rights::SIGNAL, 1 << 4, 0]);
    rig.ok(a, call::DERIVE, [1, rights::SIGNAL, 0b11, 0]);
    // Collected while nobody waits: the bits add up.
    rig.ok(a, call::SIGNAL, args(2, 0));
    rig.ok(a, call::SIGNAL, args(3, 0));
    rig.ok(a, call::SIGNAL, args(2, 0));
    assert_eq!(
        rig.call(b, call::WAIT, wait(2)),
        Outcome::Reply([status::OK, 1 << 4 | 0b11, 0])
    );
    // Delivered to a waiter, which gets exactly what was signalled.
    assert_eq!(rig.call(b, call::WAIT, wait(2)), Outcome::Blocked);
    rig.ok(a, call::SIGNAL, args(3, 0));
    assert_eq!(rig.woken(b), Some([status::OK, 0b11, 0]));
    // An unbadged capability sets bit 0.
    assert_eq!(rig.call(b, call::WAIT, wait(2)), Outcome::Blocked);
    rig.ok(a, call::SIGNAL, args(1, 0));
    assert_eq!(rig.woken(b), Some([status::OK, 1, 0]));
}

/// One notification, which `p` can wait on and `q` can signal, and the two
/// processes.
fn timed() -> (Rig, usize, usize) {
    let mut rig = Rig::new(BIG);
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    let p = rig.spawn(&[(notification, rights::WAIT)], budget);
    let q = rig.spawn(&[(notification, rights::SIGNAL)], budget);
    (rig, p, q)
}

#[test]
fn clock_tells_the_time_and_it_only_moves_when_it_does() {
    let (mut rig, p, _) = timed();
    let first = rig.ok(p, call::CLOCK, [0; 4])[1];
    assert_eq!(first, rig.world.now());
    assert_eq!(rig.ok(p, call::CLOCK, [0; 4])[1], first);
    rig.world.advance(1234);
    assert_eq!(rig.ok(p, call::CLOCK, [0; 4])[1], first + 1234);
    // It takes no arguments and gives one word.
    rig.call8(p, call::CLOCK, [u64::MAX; 8]);
    assert_eq!(rig.answer(p), [status::OK, first + 1234, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn version_tells_the_abi_version_and_features() {
    let (mut rig, p, _) = one(&[]);
    assert_eq!(
        rig.call(p, call::VERSION, [u64::MAX; 4]),
        Outcome::Reply([status::OK, abi::VERSION_MAJOR, abi::VERSION_MINOR])
    );
    assert_eq!(
        rig.answer(p),
        [status::OK, 5, 2, abi::feature::ALL, 0, 0, 0, 0]
    );
    // The next number after the last does not exist.
    assert_eq!(
        rig.call(p, call::CONTEXT_INFO + 1, [0; 4]),
        Outcome::Reply([status::INVALID, 0, 0])
    );
}

#[test]
fn a_range_names_its_origin_and_cannot_leave_its_parent() {
    let (mut rig, p, _) = one(&[]);
    let budget = BUDGET_SLOT as u64;
    assert_eq!(
        rig.call8(p, call::RANGE_CREATE, [budget, 0, 0, 1, 0, 0, 0, 0]),
        failed(status::INVALID)
    );
    assert_eq!(
        rig.call8(p, call::RANGE_CREATE, [budget, 10, 4, 2, 0, 0, 0, 0]),
        failed(status::INVALID)
    );
    let Outcome::Reply([status::OK, root, 0]) =
        rig.call8(p, call::RANGE_CREATE, [budget, 100, 50, 1, 0, 0, 0, 0])
    else {
        panic!("range was not created");
    };
    assert_eq!(
        rig.call(p, call::RANGE_INFO, [root, 0, 0, 0]),
        Outcome::Reply([status::OK, 100, 50])
    );
    let info = rig.answer(p);
    assert_eq!(info[3], 1);
    let id = rig.object_in(p, root).expect("the range");
    let packed = (u64::from(id.generation()) << 32) | id.index() as u64;
    assert_eq!(info[4], packed);
    assert_ne!(packed, 0);

    let Outcome::Reply([status::OK, child, 0]) =
        rig.call8(p, call::RANGE_DERIVE, [root, 110, 20, 0, 0, 0, 0, 0])
    else {
        panic!("range was not derived");
    };
    assert_eq!(
        rig.call(p, call::RANGE_INFO, [child, 0, 0, 0]),
        Outcome::Reply([status::OK, 110, 20])
    );
    assert_eq!(rig.answer(p)[3], 0);
    assert_eq!(rig.answer(p)[4], packed);
    assert_eq!(
        rig.call8(p, call::RANGE_DERIVE, [root, 140, 20, 1, 0, 0, 0, 0]),
        failed(status::INVALID)
    );
    assert_eq!(
        rig.call8(p, call::RANGE_DERIVE, [child, 110, 10, 1, 0, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    assert_eq!(
        rig.call8(p, call::RANGE_DERIVE, [root, 100, 0, 1, 0, 0, 0, 0]),
        failed(status::INVALID)
    );
    assert_eq!(
        rig.call(p, call::RANGE_INFO, [budget, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    rig.check();
}

#[test]
fn a_range_takes_no_writes_only_by_being_derived_so_not_by_a_copy_with_fewer_rights() {
    let (mut rig, p, _) = one(&[]);
    let budget = BUDGET_SLOT as u64;
    let Outcome::Reply([status::OK, root, 0]) =
        rig.call8(p, call::RANGE_CREATE, [budget, 100, 50, 1, 0, 0, 0, 0])
    else {
        panic!("range was not created");
    };
    // Whether a range takes writes is a field of the object, which a driver
    // goes by: a capability with `READ` alone names the same object.
    let Outcome::Reply([status::OK, copy, _]) = rig.call(p, call::DERIVE, [root, rights::READ, 0, 0]) else {
        panic!("capability was not derived");
    };
    assert_eq!(rig.call(p, call::RANGE_INFO, [copy, 0, 0, 0]), Outcome::Reply([status::OK, 100, 50]));
    assert_eq!(rig.answer(p)[3], 1);
    let Outcome::Reply([status::OK, reading, _]) =
        rig.call8(p, call::RANGE_DERIVE, [copy, 100, 50, 0, 0, 0, 0, 0])
    else {
        panic!("range was not derived");
    };
    assert_eq!(rig.call(p, call::RANGE_INFO, [reading, 0, 0, 0]), Outcome::Reply([status::OK, 100, 50]));
    assert_eq!(rig.answer(p)[3], 0);
    // And none that takes them comes from it.
    assert_eq!(
        rig.call8(p, call::RANGE_DERIVE, [reading, 100, 50, 1, 0, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    rig.check();
}

#[test]
fn a_wait_with_a_deadline_that_has_come_does_not_block_but_still_collects() {
    let (mut rig, p, q) = timed();
    let now = rig.world.now();
    for deadline in [0, 1, now - 1, now] {
        assert_eq!(
            rig.call(p, call::WAIT, [0, 0, 0, deadline]),
            failed(status::TIMED_OUT),
            "deadline {deadline}"
        );
        assert_eq!(rig.state(p), State::Ready);
    }
    assert!(rig.world.deadlines().is_empty());
    // What is there is taken, whatever the deadline.
    rig.ok(q, call::SIGNAL, args(0, 0));
    assert_eq!(
        rig.call(p, call::WAIT, [0, 0, 0, 0]),
        Outcome::Reply([status::OK, 1, 0])
    );
    rig.check();
}

#[test]
fn a_wait_ends_at_its_deadline_and_leaves_the_bits_alone() {
    let (mut rig, p, q) = timed();
    let deadline = rig.world.now() + 10_000;
    assert_eq!(
        rig.call(p, call::WAIT, [0, 0, 0, deadline]),
        Outcome::Blocked
    );
    assert!(rig.has_deadlines());
    // Asked of the host once, with the epoch of the wait, for the core it ran on.
    let asked = rig.world.deadlines();
    assert_eq!(asked.len(), 1);
    assert_eq!((asked[0].0, asked[0].1.slot, asked[0].3), (0, p, deadline));
    rig.advance(9_999);
    assert!(!rig.is_woken(p));
    assert_eq!(rig.state(p), State::Waiting(rig.object_in(p, 0).unwrap()));
    rig.advance(1);
    assert_eq!(rig.woken(p), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(rig.state(p), State::Ready);
    assert!(!rig.has_deadlines());
    // It left the queue: a signal now collects, and wakes nobody.
    rig.ok(q, call::SIGNAL, args(0, 0));
    assert!(!rig.is_woken(p));
    assert_eq!(
        rig.call(p, call::WAIT, wait(0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    rig.check();
}

#[test]
fn a_signal_before_the_deadline_wins_and_the_deadline_then_does_nothing() {
    let (mut rig, p, q) = timed();
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call(p, call::WAIT, [0, 0, 0, deadline]),
        Outcome::Blocked
    );
    rig.ok(q, call::SIGNAL, args(0, 0));
    assert_eq!(rig.woken(p), Some([status::OK, 1, 0]));
    assert!(!rig.has_deadlines());
    // The entry is still there. It must not wake what comes after: p waits
    // again, with no deadline, and the old one passes.
    assert_eq!(rig.call(p, call::WAIT, wait(0)), Outcome::Blocked);
    rig.advance(1_000);
    assert!(!rig.is_woken(p));
    assert!(matches!(rig.state(p), State::Waiting(_)));
    // Nor one that waits with a later deadline.
    rig.ok(q, call::SIGNAL, args(0, 0));
    rig.woken(p).unwrap();
    let later = rig.world.now() + 5_000;
    assert_eq!(rig.call(p, call::WAIT, [0, 0, 0, later]), Outcome::Blocked);
    rig.world.advance(4_000);
    // The first wait's entry, long past, is taken now: no effect.
    rig.advance(0);
    assert!(!rig.is_woken(p));
    rig.advance(1_000);
    assert_eq!(rig.woken(p), Some([status::TIMED_OUT, 0, 0]));
}

#[test]
fn a_deadline_does_not_reach_a_process_that_took_the_index_of_an_ended_one() {
    let (mut rig, p, _) = timed();
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call(p, call::WAIT, [0, 0, 0, deadline]),
        Outcome::Blocked
    );
    rig.scheduler.end_all(format_args!("ended"));
    rig.world.take_runs();
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    let again = rig.spawn(&[(notification, rights::WAIT)], budget);
    assert_eq!(again, p, "the index is reused");
    assert_eq!(rig.call(again, call::WAIT, wait(0)), Outcome::Blocked);
    rig.advance(1_000);
    assert!(!rig.is_woken(again));
    rig.check();
}

#[test]
fn losing_the_notification_wakes_a_timed_wait_with_gone_and_the_deadline_is_moot() {
    let mut rig = Rig::new(BIG);
    let (endpoint, notification) = (rig.endpoint(), rig.notification());
    let budget = rig.budget(BUDGET * 2);
    let q = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::GRANT),
            (notification, rights::ALL),
        ],
        budget,
    );
    let reply = rig.reply();
    let p = rig.spawn(&[(endpoint, rights::RECEIVE), (reply, 0)], budget);
    // `p` is given a capability derived from `q`'s, which `q` can revoke.
    assert_eq!(rig.call(p, call::RECEIVE, take(1)), Outcome::Blocked);
    let waiter = rig.ok(q, call::DERIVE, [1, rights::WAIT, 0, 0])[1];
    rig.ok(q, call::SEND, send_caps(0, 0, &[waiter]));
    rig.woken(p).unwrap();
    let deadline = rig.world.now() + 100;
    assert_eq!(
        rig.call(p, call::WAIT, [2, 0, 0, deadline]),
        Outcome::Blocked
    );
    assert!(rig.has_deadlines());
    rig.ok(q, call::REVOKE, args(waiter, 0));
    assert_eq!(rig.woken(p), Some([status::GONE, 0, 0]));
    assert!(!rig.has_deadlines());
    // Its deadline comes, and finds nothing waiting.
    rig.advance(1_000);
    assert!(!rig.is_woken(p));
    rig.check();
}

#[test]
fn a_mask_chooses_the_bits_a_wait_wants() {
    let mut rig = Rig::new(BIG);
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 2);
    let p = rig.spawn(&[(notification, rights::ALL)], budget);
    let q = rig.spawn(&[(notification, rights::ALL)], budget);
    // Slots 1 and 2 of q set bit 0 and bit 3.
    rig.ok(q, call::DERIVE, [0, rights::SIGNAL, 1, 0]);
    rig.ok(q, call::DERIVE, [0, rights::SIGNAL, 8, 0]);
    let wait_for = |mask| [0, mask, 0, NEVER];
    assert_eq!(rig.call(p, call::WAIT, wait_for(8)), Outcome::Blocked);
    // A bit outside the mask does not wake it, and stays.
    rig.ok(q, call::SIGNAL, args(1, 0));
    assert!(!rig.is_woken(p));
    rig.ok(q, call::SIGNAL, args(2, 0));
    assert_eq!(rig.woken(p), Some([status::OK, 8, 0]));
    // Bit 0 was left pending; a wait for it, or for all, takes it.
    assert_eq!(
        rig.call(p, call::WAIT, wait_for(1 | 16)),
        Outcome::Reply([status::OK, 1, 0])
    );
    // A masked wait that times out leaves what is outside its mask.
    rig.ok(q, call::SIGNAL, args(1, 0));
    let deadline = rig.world.now() + 10;
    assert_eq!(
        rig.call(p, call::WAIT, [0, 8, 0, deadline]),
        Outcome::Blocked
    );
    rig.advance(10);
    assert_eq!(rig.woken(p), Some([status::TIMED_OUT, 0, 0]));
    assert_eq!(
        rig.call(p, call::WAIT, wait_for(0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    rig.check();
}

#[test]
fn deadlines_come_in_order_and_each_wakes_only_its_own() {
    let mut rig = Rig::new(BIG);
    let notification = rig.notification();
    let budget = rig.budget(BUDGET * 3);
    let waiters: Vec<usize> = (0..3)
        .map(|_| rig.spawn(&[(notification, rights::WAIT)], budget))
        .collect();
    let start = rig.world.now();
    for (w, after) in waiters.iter().zip([300, 100, 200]) {
        let call = rig.call(*w, call::WAIT, [0, 0, 0, start + after]);
        assert_eq!(call, Outcome::Blocked);
    }
    rig.advance(150);
    assert_eq!(rig.woken(waiters[1]), Some([status::TIMED_OUT, 0, 0]));
    assert!(!rig.is_woken(waiters[0]) && !rig.is_woken(waiters[2]));
    rig.advance(1_000);
    assert!(rig.woken(waiters[0]).is_some() && rig.woken(waiters[2]).is_some());
    rig.check();
}

/// A rig for the memory tests: `a` holds a memory object of two pages and an
/// endpoint to give it to `b`.
fn sharing() -> (Rig, usize, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let (channel, memory) = (rig.endpoint(), rig.memory(2));
    let (budget_a, budget_b) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let a = rig.spawn(
        &[
            (channel, rights::SEND | rights::GRANT),
            (memory, rights::ALL),
        ],
        budget_a,
    );
    let reply = rig.reply();
    let b = rig.spawn(&[(channel, rights::RECEIVE), (reply, 0)], budget_b);
    (rig, a, b, memory)
}

/// Gives `b` a capability to a's slot 1, keeping `keep`; returns b's slot.
fn give(rig: &mut Rig, a: usize, b: usize, keep: Rights) -> u64 {
    assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
    // Derived with the rights to keep, and moved: b holds that very capability.
    let derived = rig.ok(a, call::DERIVE, [1, keep, 0, 0])[1];
    let message = [0, info::MOVE, slots(&[derived]), NEVER];
    assert_eq!(rig.call(a, call::SEND, message), Outcome::Reply(OK));
    landed(rig.woken(b).expect("received")[2], 0)
}

const AT: u64 = USER_BASE as u64 + 64 * PAGE_SIZE as u64;

#[test]
fn mapping_shares_memory_and_revoking_unmaps_it_from_the_other_process() {
    let (mut rig, a, b, memory) = sharing();
    let slot = give(&mut rig, a, b, rights::READ | rights::WRITE);
    assert_eq!(rig.call(a, call::MAP, args(1, AT)), Outcome::Reply(OK));
    assert_eq!(rig.call(b, call::MAP, args(slot, AT)), Outcome::Reply(OK));
    for p in [a, b] {
        assert!(rig.can_read(p, AT as usize));
        assert!(rig.can_read(p, AT as usize + 2 * PAGE_SIZE - 1));
        assert!(!rig.can_read(p, AT as usize + 2 * PAGE_SIZE));
    }
    rig.check();

    assert!(rig.world.unmapped().is_empty());
    assert_eq!(
        rig.call(a, call::REVOKE, args(1, 0)),
        Outcome::Reply([status::OK, 1, 0])
    );
    // Gone from b, and b's cores were asked to stop reaching it, from a's.
    assert!(!rig.can_read(b, AT as usize));
    assert!(rig.can_read(a, AT as usize));
    let (da, db) = (rig.domain(a), rig.domain(b));
    assert_eq!(rig.world.unmapped(), [(db, Some(da))]);
    assert_eq!(
        rig.call(b, call::MAP, args(slot, AT)),
        failed(status::NO_CAPABILITY)
    );
    rig.check();

    // Deleting a's own capability unmaps its pages, and the object goes.
    assert_eq!(rig.call(a, call::DELETE, args(1, 0)), Outcome::Reply(OK));
    assert!(!rig.can_read(a, AT as usize));
    assert_eq!(rig.world.unmapped(), [(db, Some(da)), (da, Some(da))]);
    // The kernel still holds the object.
    assert!(rig.exists(memory));
    rig.check();
}

#[test]
fn a_mapping_is_read_only_without_the_write_right() {
    let (mut rig, a, b, _) = sharing();
    let slot = give(&mut rig, a, b, rights::READ);
    assert_eq!(rig.call(b, call::MAP, args(slot, AT)), Outcome::Reply(OK));
    let entry = {
        let read = rig.scheduler.inspect(rig.domain(b), |m| m.space.read(AT as usize, &mut [0u8; 1]));
        read.unwrap()
    };
    assert!(entry);
    // Without read there is nothing to map.
    let none = give(&mut rig, a, b, rights::WRITE);
    assert_eq!(
        rig.call(b, call::MAP, args(none, AT + 8 * PAGE_SIZE as u64)),
        failed(status::NOT_PERMITTED)
    );
}

#[test]
fn map_checks_the_address() {
    let (mut rig, a, _, _) = sharing();
    let bad = failed(status::BAD_ADDRESS);
    let (base, end) = (USER_BASE as u64, USER_END as u64);
    let page = PAGE_SIZE as u64;
    for address in [
        AT + 1,
        AT + page - 1,
        0,
        base - page,
        end,
        end - page,
        u64::MAX,
        u64::MAX - page + 1,
    ] {
        assert_eq!(
            rig.call(a, call::MAP, args(1, address)),
            bad,
            "{address:#x}"
        );
    }
    // The last two pages fit.
    assert_eq!(
        rig.call(a, call::MAP, args(1, end - 2 * page)),
        Outcome::Reply(OK)
    );
    // Over what is there already: the program's code, or its other mapping.
    assert_eq!(rig.call(a, call::MAP, args(1, base)), bad);
    assert_eq!(rig.call(a, call::MAP, args(1, end - 3 * page)), bad);
    rig.check();
}

#[test]
fn many_mappings_and_a_failed_map_leaves_nothing() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET * 4);
    let memory: Vec<_> = (0..17).map(|_| rig.memory(1)).collect();
    let caps: Vec<_> = memory.iter().take(17).map(|&m| (m, rights::READ)).collect();
    let p = rig.spawn(&caps, budget);
    // More than the sixteen a domain could once hold.
    for k in 0..60 {
        let address = AT + (k + 20) * PAGE_SIZE as u64;
        assert_eq!(
            rig.call(p, call::MAP, args(k % 15, address)),
            Outcome::Reply(OK),
            "{k}"
        );
    }
    let charged = |rig: &Rig| rig.scheduler.inspect(rig.domain(p), |m| m.charged).unwrap();
    let before = (charged(&rig), rig.scheduler.mappings(rig.domain(p)).len());
    // One that fails for where it is leaves nothing: no record, no charge.
    assert_eq!(
        rig.call(p, call::MAP, args(16, AT + 20 * PAGE_SIZE as u64)),
        failed(status::BAD_ADDRESS)
    );
    assert_eq!((charged(&rig), rig.scheduler.mappings(rig.domain(p)).len()), before);
    // Deleting a capability frees the places it was mapped at.
    assert_eq!(rig.call(p, call::DELETE, args(0, 0)), Outcome::Reply(OK));
    assert_eq!(
        rig.call(p, call::MAP, args(16, AT + 20 * PAGE_SIZE as u64)),
        Outcome::Reply(OK)
    );
    rig.check();
}

/// A process whose budget has nothing left over.
fn poor(extra: usize) -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let big = rig.budget(BUDGET);
    // What a program costs: its tables, and the memory its image and stack
    // are loaded into.
    let needed = {
        let p = rig.spawn(&[], big);
        let cost = BUDGET - rig.left(big);
        rig.call(p, call::EXIT, [0; 4]);
        cost
    };
    let memory = rig.memory(2);
    let budget = rig.budget(needed + extra);
    let p = rig.spawn(&[(memory, rights::READ)], budget);
    assert_eq!(rig.left(budget), extra);
    (rig, p, budget)
}

#[test]
fn mapping_page_tables_are_paid_for_from_the_budget() {
    // Far from anything mapped, so tables are needed: out of memory.
    let (mut rig, p, budget) = poor(0);
    let far = USER_BASE as u64 + (300 << 21);
    assert_eq!(
        rig.call(p, call::MAP, args(0, far)),
        failed(status::NO_MEMORY)
    );
    assert_eq!(rig.left(budget), 0);
    rig.check();
    // With room for the tables, it works, and costs what they did.
    drop(rig);
    let (mut rig, p, budget) = poor(10);
    assert_eq!(rig.call(p, call::MAP, args(0, far)), Outcome::Reply(OK));
    assert!(rig.left(budget) < 10);
    rig.check();
}

#[test]
fn a_map_that_overlaps_is_a_bad_address_even_with_no_budget_left() {
    let (mut rig, p, _) = poor(0);
    assert_eq!(
        rig.call(p, call::MAP, args(0, USER_BASE as u64)),
        failed(status::BAD_ADDRESS)
    );
    rig.check();
}

#[test]
fn allocate_pays_for_the_object_and_delete_pays_it_back() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let start = rig.left(budget);
    let made = rig.ok(p, call::ALLOCATE, args(slot, 3));
    let object = rig.object_in(p, made[1]).unwrap();
    assert_eq!(made[1], 0);
    let all = rights::READ | rights::WRITE | rights::EXECUTE;
    assert_eq!(rig.rights_in(p, 0), Some(all));
    // Its pages and their list; the chunk that holds it was paid for when
    // the program's own memory was made.
    assert_eq!(
        start - rig.left(budget),
        Object::<crate::fake::Fake>::memory_cost(3)
    );
    rig.check();
    // It can be mapped, and written through.
    assert_eq!(rig.call(p, call::MAP, args(0, AT)), Outcome::Reply(OK));
    assert!(rig.can_read(p, AT as usize));
    // Deleting the capability unmaps it, and the object goes with it.
    assert_eq!(rig.call(p, call::DELETE, args(0, 0)), Outcome::Reply(OK));
    assert!(!rig.exists(object));
    assert!(!rig.can_read(p, AT as usize));
    assert_eq!(rig.left(budget), start);
    rig.check();
}

#[test]
fn allocate_checks_its_arguments_and_the_budget() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let invalid = failed(status::INVALID);
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, 0)), invalid);
    // More than a tree of three levels lists; anything up to that is a
    // question of what the budget has (below).
    let most = crate::frames::PageTree::<crate::fake::Fake>::most(9) as u64;
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, most + 1)), invalid);
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, most)), failed(status::NO_MEMORY));
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, 513)), failed(status::NO_MEMORY));
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, u64::MAX)), invalid);
    let before = rig.left(budget);
    let frames = rig.frames_used();
    // Within the limit of one object but more than the budget has.
    assert_eq!(
        rig.call(p, call::ALLOCATE, args(slot, 512)),
        failed(status::NO_MEMORY)
    );
    assert_eq!(rig.left(budget), before);
    assert_eq!(rig.frames_used(), frames);
    // The table fills up.
    // Every place but the budget's.
    for _ in 0..cap::SLOTS - 1 {
        rig.ok(p, call::ALLOCATE, args(slot, 1));
    }
    assert_eq!(
        rig.call(p, call::ALLOCATE, args(slot, 1)),
        failed(status::OCCUPIED)
    );
    rig.check();
}

#[test]
fn split_moves_pages_to_a_new_budget_and_deleting_it_returns_them() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let start = rig.left(budget);
    let made = rig.ok(p, call::SPLIT, args(slot, 50));
    let child = rig.object_in(p, made[1]).unwrap();
    assert_eq!(rig.left(child), 50);
    assert!(start - rig.left(budget) >= 50);
    assert_eq!(
        rig.rights_in(p, made[1]),
        Some(rights::SPEND | rights::DESTROY)
    );
    rig.check();
    // Spend from the child: the parent is not touched.
    let parent_left = rig.left(budget);
    let mem = rig.ok(p, call::ALLOCATE, args(made[1], 4));
    assert_eq!(rig.left(budget), parent_left);
    assert!(rig.left(child) < 50);
    rig.check();
    // Too much for the child, and more than the parent has.
    assert_eq!(
        rig.call(p, call::ALLOCATE, args(made[1], 100)),
        failed(status::NO_MEMORY)
    );
    assert_eq!(
        rig.call(p, call::SPLIT, args(slot, u64::MAX)),
        failed(status::NO_MEMORY)
    );
    assert_eq!(
        rig.call(p, call::SPLIT, args(slot, BUDGET as u64 + 1)),
        failed(status::NO_MEMORY)
    );
    // Deleting the child's capability leaves it while its object is charged.
    assert_eq!(
        rig.call(p, call::DELETE, args(made[1], 0)),
        Outcome::Reply(OK)
    );
    assert!(rig.exists(child));
    assert_eq!(
        rig.call(p, call::DELETE, args(mem[1], 0)),
        Outcome::Reply(OK)
    );
    assert!(!rig.exists(child));
    assert_eq!(rig.left(budget), start);
    rig.check();
}

#[test]
fn create_makes_endpoints_and_notifications_at_the_price_of_a_chunk() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let start = rig.left(budget);
    // The chunk they go in was paid for with the program's own memory.
    assert_eq!(rig.scheduler.global().objects.chunks_paid_by(budget), 1);
    let e = rig.ok(p, call::CREATE, args(slot, 0));
    assert_eq!(
        rig.rights_in(p, e[1]),
        Some(rights::SEND | rights::RECEIVE | rights::GRANT)
    );
    assert_eq!(start - rig.left(budget), 0);
    let n = rig.ok(p, call::CREATE, args(slot, 1));
    assert_eq!(rig.rights_in(p, n[1]), Some(rights::SIGNAL | rights::WAIT));
    // Same chunk, no more cost.
    assert_eq!(start - rig.left(budget), 0);
    // A reply object has no rights of its own, and costs no more.
    let r = rig.ok(p, call::CREATE, args(slot, 2));
    assert_eq!(rig.rights_in(p, r[1]), Some(0));
    assert_eq!(start - rig.left(budget), 0);
    assert_eq!(
        rig.call(p, call::CREATE, args(slot, 4)),
        failed(status::INVALID)
    );
    assert_eq!(
        rig.call(p, call::CREATE, args(slot, u64::MAX)),
        failed(status::INVALID)
    );
    // They work, with no one else.
    assert_eq!(rig.call(p, call::SIGNAL, args(n[1], 0)), Outcome::Reply(OK));
    assert_eq!(
        rig.call(p, call::WAIT, wait(n[1])),
        Outcome::Reply([status::OK, 1, 0])
    );
    assert_eq!(rig.call(p, call::DELETE, args(e[1], 0)), Outcome::Reply(OK));
    assert_eq!(rig.call(p, call::DELETE, args(n[1], 0)), Outcome::Reply(OK));
    assert_eq!(rig.call(p, call::DELETE, args(r[1], 0)), Outcome::Reply(OK));
    assert_eq!(rig.left(budget), start);
    rig.check();
}

#[test]
fn create_with_a_full_table_or_an_empty_budget_fails_cleanly() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    // Every place but the budget's.
    for _ in 0..cap::SLOTS - 1 {
        rig.ok(p, call::CREATE, args(slot, 0));
    }
    let left = rig.left(budget);
    assert_eq!(
        rig.call(p, call::CREATE, args(slot, 0)),
        failed(status::OCCUPIED)
    );
    assert_eq!(rig.left(budget), left);
    // Nothing left to pay a page with.
    drop(rig);
    let (mut rig, p, _) = poor(0);
    assert_eq!(
        rig.call(p, call::ALLOCATE, args(slot, 1)),
        failed(status::NO_MEMORY)
    );
    rig.check();
}
#[test]

fn delete_drops_a_capability_and_its_children_stay() {
    let (mut rig, a, b, _) = pair();
    // b gets a derived capability to the endpoint, and a deletes its own.
    assert_eq!(rig.call(b, call::RECEIVE, take(1)), Outcome::Blocked);
    assert_eq!(
        rig.call(a, call::SEND, send_caps(0, 0, &[0])),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.woken(b), Some([status::OK, 0, slots(&[2])]));
    assert_eq!(rig.call(a, call::DELETE, args(0, 0)), Outcome::Reply(OK));
    assert_eq!(rig.object_in(a, 0), None);
    assert!(rig.object_in(b, 2).is_some());
    // Deleting twice is an error.
    assert_eq!(
        rig.call(a, call::DELETE, args(0, 0)),
        failed(status::NO_CAPABILITY)
    );
    // The child lives on as a root: it cannot be revoked by anyone.
    assert_eq!(
        rig.call(b, call::SEND, [2, 1, NONE, NEVER]),
        Outcome::Blocked
    );
}
#[test]

fn ending_a_process_wakes_those_waiting_on_what_only_it_could_give() {
    let mut rig = Rig::new(BIG);
    let boot = rig.endpoint();
    let budget = rig.budget(BUDGET * 2);
    let owner = rig.spawn(&[(boot, rights::SEND | rights::GRANT)], budget);
    let reply = rig.reply();
    let user = rig.spawn(&[(boot, rights::RECEIVE), (reply, 0)], budget);
    let made = rig.ok(owner, call::CREATE, args(BUDGET_SLOT as u64, 0));
    assert_eq!(rig.call(user, call::RECEIVE, take(1)), Outcome::Blocked);
    assert_eq!(
        rig.call(owner, call::SEND, send_caps(0, 0, &[made[1]])),
        Outcome::Reply(OK)
    );
    rig.woken(user).unwrap();
    assert_eq!(
        rig.call(user, call::RECEIVE, take_at(2, REPLY, 0)),
        Outcome::Blocked
    );
    // The owner exits: its capability goes, and the user's with it? No: the
    // user's was derived from it and is reparented, so it stays and waits.
    assert_eq!(rig.call(owner, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(!rig.is_woken(user));
    assert!(matches!(rig.state(user), State::Receiving(_)));
}

#[test]
fn ending_every_process_wakes_nobody_and_returns_every_frame() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET * 3);
    let channel = rig.endpoint();
    let memory = rig.memory(2);
    let a = rig.spawn(
        &[
            (channel, rights::SEND | rights::GRANT),
            (memory, rights::ALL),
        ],
        budget,
    );
    let (reply_b, reply_c) = (rig.reply(), rig.reply());
    let b = rig.spawn(&[(channel, rights::RECEIVE), (reply_b, 0)], budget);
    let c = rig.spawn(&[(channel, rights::RECEIVE), (reply_c, 0)], budget);
    let slot = give(&mut rig, a, b, rights::READ);
    rig.ok(b, call::MAP, args(slot, AT));
    rig.ok(a, call::MAP, args(1, AT));
    rig.ok(a, call::ALLOCATE, args(BUDGET_SLOT as u64, 7));
    assert_eq!(rig.call(c, call::RECEIVE, take(0)), Outcome::Blocked);
    assert_eq!(rig.call(b, call::RECEIVE, take(0)), Outcome::Blocked);
    rig.scheduler.end_all(format_args!(
        "stopped: waiting for something that cannot come"
    ));
    assert!(rig.world.take_runs().is_empty());
    assert!((0..MAX_THREADS).all(|p| !rig.alive(p)));
    assert_eq!(rig.left(budget), BUDGET * 3);
    rig.check();
    rig.scheduler.clear();
    assert_eq!(rig.world.free_count(), rig.before);
}

#[test]
fn a_process_that_ends_gives_back_what_it_made_and_frees_the_objects() {
    let (mut rig, p, budget) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let baseline = rig.frames_used();
    let made = [
        rig.ok(p, call::ALLOCATE, args(slot, 4)),
        rig.ok(p, call::CREATE, args(slot, 0)),
        rig.ok(p, call::CREATE, args(slot, 1)),
        rig.ok(p, call::SPLIT, args(slot, 40)),
    ];
    let objects: Vec<_> = made
        .iter()
        .map(|m| rig.object_in(p, m[1]).unwrap())
        .collect();
    rig.ok(p, call::MAP, args(made[0][1], AT));
    rig.ok(p, call::ALLOCATE, args(made[3][1], 3));
    rig.check();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    for object in objects {
        assert!(!rig.exists(object));
    }
    assert_eq!(rig.left(budget), BUDGET);
    assert!(rig.frames_used() <= baseline);
    rig.check();
    rig.scheduler.clear();
    assert_eq!(rig.world.free_count(), rig.before);
}

#[test]
fn spawn_and_end_leave_no_frames_behind() {
    let mut rig = Rig::new(BIG);
    let budget = rig.budget(BUDGET);
    let base = rig.frames_used();
    for _ in 0..3 {
        let p = rig.spawn(&[], budget);
        rig.ok(p, call::ALLOCATE, args(BUDGET_SLOT as u64, 5));
        assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
        // Only the chunk the budget's own object lives in.
        assert_eq!(rig.frames_used(), base);
        assert_eq!(rig.left(budget), BUDGET);
    }
}

proptest! {

    /// Whatever the processes ask, in whatever order: nothing panics, the
    /// books balance after every call, and once they have all ended every
    /// frame is back and every budget is whole.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
    fn random_calls_keep_the_books_and_leak_nothing(
        seed in any::<u64>(),
        steps in proptest::collection::vec(any::<(u8, u8, u8, u8, u8)>(), 1..if cfg!(miri) { 40 } else { 300 }),
    ) {
        let _ = seed;
        fuzz(&steps);
    }
}

/// A deadline: none, one that has come, or soon.
fn deadline(rig: &Rig, x: u8) -> u64 {
    let now = rig.world.now();
    match x % 4 {
        0 => 0,
        1 => now + 5_000,
        2 => NEVER,
        _ => now + 10,
    }
}

/// A slots word, with up to four slots, none, or garbage.
fn slots_word(x: u8, y: u8) -> u64 {
    let slot = |n: u8| u64::from(n % 12);
    match x % 5 {
        0 => NONE,
        1 => slot(y) | 0xffff << 16 | 0xffff << 32 | 0xffff << 48,
        2 => slot(y) | slot(y / 12) << 16 | 0xffff << 32 | 0xffff << 48,
        3 => slot(y) | slot(y.wrapping_add(x)) << 16 | slot(x) << 32 | slot(y / 3) << 48,
        _ => u64::from(x) << 40 | u64::from(y),
    }
}

fn fuzz(steps: &[(u8, u8, u8, u8, u8)]) {
    let mut rig = Rig::new(BIG);
    let root = rig.budget(BUDGET * 4);
    let channel = rig.endpoint();
    let other = rig.endpoint();
    let signals = rig.notification();
    let memory = rig.memory(3);
    let (reply_a, reply_b) = (rig.reply(), rig.reply());
    let caps = [
        (channel, rights::SEND | rights::RECEIVE | rights::GRANT),
        (other, rights::ALL),
        (signals, rights::ALL),
        (memory, rights::READ | rights::WRITE),
        (memory, rights::READ),
        (channel, rights::SEND),
        (reply_a, 0),
        (reply_b, 0),
    ];
    let processes: Vec<usize> = (0..4).map(|_| rig.spawn(&caps, root)).collect();
    for &(who, number, a, b, c) in steps {
        let ready: Vec<usize> = processes
            .iter()
            .copied()
            .filter(|&p| rig.alive(p) && rig.state(p) == State::Ready)
            .collect();
        if ready.is_empty() {
            break;
        }
        let p = ready[who as usize % ready.len()];
        // Mostly real calls; sometimes one that does not exist.
        let number = match number % 24 {
            // The retired one-word SEND and RECEIVE.
            2 | 3 => call::SIGNAL,
            n @ 0..=19 => n as u64,
            n => n as u64 + 100,
        };
        let slot = |x: u8| match x % 12 {
            n @ 0..=9 => n as u64,
            10 => BUDGET_SLOT as u64,
            _ => u64::MAX,
        };
        let address = match b % 6 {
            0 => USER_BASE as u64,
            1 => AT,
            2 => AT + PAGE_SIZE as u64,
            3 => AT + 1,
            4 => u64::from(b) * PAGE_SIZE as u64 + USER_BASE as u64,
            _ => u64::MAX,
        };
        let arguments = match number {
            call::WRITE => [
                USER_BASE as u64 + u64::from(a % 12),
                u64::from(b % 12),
                0,
                0,
            ],
            call::CALL | call::SEND => [
                slot(a) & 0xffff | u64::from(c % 6) << 32,
                u64::from(b) | u64::from(c & 1) << 32,
                slots_word(a, c),
                deadline(&rig, b),
            ],
            call::RECEIVE => [
                slot(a) & 0xffff | (slot(c) & 0xffff) << 16 | u64::from(b % 6) << 32,
                0,
                0,
                deadline(&rig, c),
            ],
            call::REPLY => [
                slot(a),
                u64::from(b) | u64::from(c & 1) << 32,
                slots_word(b, c),
                0,
            ],
            call::REPLY_RECEIVE => [
                slot(a) & 0xffff | (slot(c) & 0xffff) << 16 | u64::from(b % 6) << 32,
                u64::from(b),
                slots_word(a, c),
                deadline(&rig, c),
            ],
            call::MAP => [slot(a), address, 0, 0],
            call::ALLOCATE | call::SPLIT => [slot(a), u64::from(b % 40), 0, 0],
            call::CREATE => [slot(a), u64::from(b % 4), 0, 0],
            call::DERIVE => [slot(a), u64::from(b), u64::from(c % 4) << (b % 64), 0],
            call::WAIT => {
                let now = rig.world.now();
                let deadline = match c % 4 {
                    0 => 0,
                    1 => now + 5_000,
                    2 => NEVER,
                    _ => now + 10,
                };
                [slot(a), u64::from(b % 8), 0, deadline]
            }
            _ => [slot(a), 0, 0, 0],
        };
        // A process that exits early would end the test sooner, not worse.
        if number == call::EXIT && c % 4 != 0 {
            continue;
        }
        // Words beyond the fourth are not taken by any call yet; whatever they
        // hold must change nothing.
        let [w0, w1, w2, w3] = arguments;
        let extra = u64::from(c) << 56 | u64::from(a);
        rig.call8(p, number, [w0, w1, w2, w3, extra, !extra, extra << 8, 7]);
        rig.check();
        // Time passes now and then, and a deadline may come.
        if c % 5 == 0 {
            rig.advance(u64::from(b) * 50);
            rig.check();
        }
        // Whoever was woken may call again; the rig keeps no more of it.
        for &q in &processes {
            rig.woken(q);
        }
    }
    rig.scheduler.end_all(format_args!(
        "stopped: waiting for something that cannot come"
    ));
    rig.world.take_runs();
    assert!((0..MAX_THREADS).all(|p| !rig.alive(p)));
    rig.check();
    // Everything the processes made is gone; what is left is the kernel's.
    assert_eq!(rig.left(root), BUDGET * 4);
    assert_eq!(rig.scheduler.global().objects.chunks_paid_by(root), 0);
    for &b in &rig.budgets {
        assert_eq!(rig.scheduler.global().objects.chunks_paid_by(b), 0);
    }
    rig.scheduler.clear();
    assert_eq!(rig.world.free_count(), rig.before);
}

#[test]
fn write_reads_shared_memory_across_a_page_boundary_through_the_window() {
    let (mut rig, p, _) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let made = rig.ok(p, call::ALLOCATE, args(slot, 2));
    assert_eq!(rig.call(p, call::MAP, args(made[1], AT)), Outcome::Reply(OK));
    // What another program would have written: the last bytes of page 0 and
    // the first of page 1, put there by the test, not by the kernel.
    let object = rig.object_in(p, made[1]).unwrap();
    let frames: Vec<usize> = match rig.scheduler.global().objects.get(object) {
        Some(Object::Memory { pages, .. }) => (0..pages.len()).map(|i| pages.address(i)).collect(),
        _ => panic!("not a memory object"),
    };
    // SAFETY: two frames of the object, in the world's memory.
    unsafe {
        std::ptr::copy_nonoverlapping(b"abcd".as_ptr(), (crate::fake::host(frames[0]) + PAGE_SIZE - 4) as *mut u8, 4);
        std::ptr::copy_nonoverlapping(b"efgh".as_ptr(), crate::fake::host(frames[1]) as *mut u8, 4);
    }
    let before = rig.world.window_maps();
    assert_eq!(
        rig.call(p, call::WRITE, args(AT + PAGE_SIZE as u64 - 4, 8)),
        Outcome::Reply(OK)
    );
    assert_eq!(rig.world.output(), b"abcdefgh");
    assert_eq!(rig.world.window_maps() - before, 2, "one window use per page");
    rig.check();
}

#[test]
fn an_empty_kernel_pool_takes_sandbox_frames_for_kernel_objects() {
    use crate::arch::Arch;
    let (mut rig, p, _) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let sandbox = rig.world.free_count();
    // Empty the pool: it may not take sandbox frames while this holds them.
    rig.world.fix_the_pool();
    let mut held = Vec::new();
    while let Some(frame) = crate::fake::Fake::kernel_frames().allocate::<crate::fake::Fake>() {
        held.push(frame);
    }
    // A fixed pool, as it was: a memory object needs its list, a kernel
    // frame; it is not made, and no sandbox page is taken.
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, 1)), failed(status::NO_MEMORY));
    assert_eq!(rig.world.free_count(), sandbox, "no sandbox page was taken or lost");
    // As it is: the kernel takes the frames from sandbox memory.
    rig.world.forbid_growth(false);
    let grown = rig.world.grown();
    rig.ok(p, call::ALLOCATE, args(slot, 1));
    rig.ok(p, call::SPLIT, args(slot, 1));
    assert!(rig.world.grown() > grown, "the list came from sandbox memory");
    for frame in held {
        crate::frames::release::<crate::fake::Fake>(frame);
    }
    rig.check();
}

#[test]
fn an_empty_sandbox_pool_fails_pages_and_leaves_kernel_objects() {
    use crate::arch::Arch;
    let (mut rig, p, _) = one(&[]);
    let slot = BUDGET_SLOT as u64;
    let mut held = Vec::new();
    while let Some(frame) = crate::fake::Fake::frames().allocate::<crate::fake::Fake>() {
        held.push(frame);
    }
    assert_eq!(rig.call(p, call::ALLOCATE, args(slot, 1)), failed(status::NO_MEMORY));
    // Kernel objects need no sandbox frame.
    rig.ok(p, call::SPLIT, args(slot, 1));
    for frame in held {
        crate::fake::Fake::frames().free(frame);
    }
    rig.check();
}
