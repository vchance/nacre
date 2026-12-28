//! The same-core fast path of `CALL` and `REPLY_RECEIVE` (`docs/ipc.md` section
//! 4.11): which calls take it and which fall through to the general path, and
//! that taking it changes nothing a program can see.

use proptest::prelude::*;

use super::harness::{OK, Outcome, Rig, place_destination};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::ipc::ReplyState;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, NO_SLOT, NONE, State, WORDS, call, info, status,
};
use crate::timer::NEVER;

const BUDGET: usize = 300;
const BIG: usize = 4096;
/// The server's reply object, and the badged capability the client calls by.
const REPLY: u64 = 1;
const BADGED: u64 = 1;
const BADGE: u64 = 0xbadd;

/// A client `c` that can call (through a capability with a badge, in slot 1),
/// a server `s` that can receive and has a reply object in slot 1, and their
/// endpoint.
fn service() -> (Rig, usize, usize, ObjectId) {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let (budget_c, budget_s) = (rig.budget(BUDGET), rig.budget(BUDGET));
    let c = rig.spawn(&[(endpoint, rights::SEND | rights::GRANT)], budget_c);
    let s = rig.spawn(&[(endpoint, rights::RECEIVE)], budget_s);
    let made = rig.ok(s, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
    assert_eq!(made[1], REPLY);
    let derived = rig.ok(c, call::DERIVE, [0, rights::SEND, BADGE, 0]);
    assert_eq!(derived[1], BADGED);
    (rig, c, s, endpoint)
}

fn receive(deadline: u64) -> [u64; 8] {
    [REPLY << 16, 0, NONE, deadline, 0, 0, 0, 0]
}

fn message(label: u64, deadline: u64) -> [u64; 8] {
    [BADGED, label, NONE, deadline, 1, 2, 3, 4]
}

fn answer(label: u64, deadline: u64) -> [u64; 8] {
    [REPLY << 16, label, NONE, deadline, 5, 6, 7, 8]
}

/// What a server is woken with by a call: label, the called flag, nothing
/// transferred, the badge and the four words.
fn called(label: u64) -> [u64; 8] {
    [status::OK, label | info::CALLED, NONE, BADGE, 1, 2, 3, 4]
}

fn answered(label: u64, reply_lost: bool) -> [u64; 8] {
    let flags = if reply_lost { info::REPLY_LOST } else { 0 };
    [status::OK, label | flags, NONE, 0, 5, 6, 7, 8]
}

/// A call that is only made, not stopped or parked by its core.
fn call_only(rig: &mut Rig, p: usize, number: u64, mut args: [u64; 8]) -> After<FakeContext> {
    place_destination(&rig.scheduler, p, number, &mut args);
    rig.scheduler
        .finish(rig.scheduler.id(p), FakeContext::default(), Event::Syscall { number, args }, rig.core)
}

#[test]
fn a_call_to_a_waiting_server_on_the_same_core_is_handed_over() {
    let (mut rig, c, s, _) = service();
    let slow = rig.scheduler.slow_calls();
    assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
    assert!(rig.switches.is_empty());
    assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
    // The server was handed the CPU, not queued, with everything it takes.
    assert_eq!(rig.switches, [s]);
    assert!(rig.world.take_runs().is_empty());
    assert_eq!(rig.scheduler.fast_calls(), 1);
    assert_eq!(rig.answer(s), called(7));
    assert_eq!(rig.state(s), State::Ready);
    assert!(matches!(rig.state(c), State::Calling(_)));
    assert_eq!(rig.scheduler.reply_state(rig.object_in(s, REPLY).unwrap()), Some(ReplyState::Bound(c)));
    assert!(!rig.has_deadlines());
    assert_eq!(rig.scheduler.slow_calls(), slow, "no global lock");
    rig.check();
}

#[test]
fn a_reply_receive_to_a_waiting_caller_on_the_same_core_is_handed_back() {
    let (mut rig, c, s, _) = service();
    assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
    assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
    assert_eq!(rig.woken(s).map(|r| r[0]), Some(status::OK));
    let slow = rig.scheduler.slow_calls();
    let go = [REPLY << 16, 8, NONE, NEVER, 5, 6, 7, 8];
    assert_eq!(rig.call8(s, call::REPLY_RECEIVE, go), Outcome::Blocked);
    assert_eq!(rig.switches, [s, c]);
    assert_eq!(rig.scheduler.fast_replies(), 1);
    assert_eq!(rig.answer(c), answered(8, false));
    assert_eq!(rig.state(c), State::Ready);
    assert!(matches!(rig.state(s), State::Receiving(_)));
    assert_eq!(rig.scheduler.reply_state(rig.object_in(s, REPLY).unwrap()), Some(ReplyState::Armed(s)));
    assert_eq!(rig.scheduler.slow_calls(), slow);
    rig.check();
    // And round again, as the echo server and its client do.
    for round in 0..3 {
        assert_eq!(rig.call8(c, call::CALL, message(round, NEVER)), Outcome::Blocked);
        assert_eq!(rig.answer(s), called(round));
        assert_eq!(rig.call8(s, call::REPLY_RECEIVE, answer(round, NEVER)), Outcome::Blocked);
        assert_eq!(rig.answer(c), answered(round, false));
        rig.check();
    }
    assert_eq!(rig.scheduler.fast_calls(), 4);
    assert_eq!(rig.scheduler.fast_replies(), 4);
}

/// Runs `scenario` once with the fast path and once without; it says whether
/// each of its steps may take the fast path, and both runs must have seen the
/// same.
fn same_both_ways(scenario: impl Fn(&mut Rig, usize, usize) -> Vec<String>) -> (u64, u64) {
    let mut seen = Vec::new();
    let mut counts = (0, 0);
    for fast in [true, false] {
        let (mut rig, c, s, _) = service();
        rig.scheduler.set_fast_path(fast);
        seen.push(scenario(&mut rig, c, s));
        rig.check();
        if fast {
            counts = (rig.scheduler.fast_calls(), rig.scheduler.fast_replies());
        } else {
            assert_eq!((rig.scheduler.fast_calls(), rig.scheduler.fast_replies()), (0, 0));
            assert!(rig.switches.is_empty());
        }
    }
    assert_eq!(seen[0], seen[1], "the fast path changed what programs saw");
    counts
}

fn note(log: &mut Vec<String>, what: &str, rig: &Rig, p: usize) {
    log.push(std::format!("{what}: {:?} {:?}", rig.answer(p), rig.state(p)));
}

#[test]
fn a_call_that_carries_a_capability_takes_the_general_path() {
    let counts = same_both_ways(|rig, c, s| {
        let mut log = Vec::new();
        assert_eq!(rig.call8(s, call::RECEIVE, [REPLY << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0]), Outcome::Blocked);
        // Through the capability that may grant, sending itself along.
        let mut args = message(7, NEVER);
        args[0] = 0;
        args[2] = 0 | 0xffff << 16 | 0xffff << 32 | 0xffff << 48;
        assert_eq!(rig.call8(c, call::CALL, args), Outcome::Blocked);
        note(&mut log, "server", rig, s);
        log
    });
    assert_eq!(counts, (0, 0));
}

#[test]
fn a_call_with_a_deadline_takes_the_general_path_and_its_deadline_runs() {
    let counts = same_both_ways(|rig, c, s| {
        let mut log = Vec::new();
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        let due = rig.world.now() + 100;
        assert_eq!(rig.call8(c, call::CALL, message(7, due)), Outcome::Blocked);
        assert!(rig.has_deadlines());
        note(&mut log, "server", rig, s);
        rig.woken(s);
        rig.advance(200);
        note(&mut log, "caller", rig, c);
        log.push(std::format!("{:?}", rig.woken(c)));
        log
    });
    assert_eq!(counts, (0, 0));
}

#[test]
fn a_call_with_no_server_waiting_queues_and_a_server_on_another_core_is_woken_the_usual_way() {
    // Nobody receives: the caller waits as a sender.
    let counts = same_both_ways(|rig, c, _| {
        assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
        vec![std::format!("{:?}", rig.state(c))]
    });
    assert_eq!(counts, (0, 0));
    // The server blocked on core 1, the caller is on core 0.
    let counts = same_both_ways(|rig, c, s| {
        rig.core = 1;
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        rig.core = 0;
        assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
        vec![std::format!("{:?} {:?}", rig.answer(s), rig.woken(s))]
    });
    assert_eq!(counts, (0, 0));
    // And the other way round.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        rig.core = 1;
        assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
        vec![std::format!("{:?} {:?}", rig.answer(s), rig.woken(s))]
    });
    assert_eq!(counts, (0, 0));
}

#[test]
fn a_server_its_core_has_not_parked_yet_is_woken_the_usual_way() {
    let (mut rig, c, s, _) = service();
    assert!(matches!(call_only(&mut rig, s, call::RECEIVE, receive(NEVER)), After::Stop));
    assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
    assert_eq!(rig.scheduler.fast_calls(), 0);
    assert!(rig.switches.is_empty());
    // Its core hands it the process, with the message, when it has parked it.
    let run = rig.scheduler.park(rig.scheduler.id(s)).expect("woken before it was parked");
    assert_eq!(run.context.result, Some(called(7)));
    rig.check();
}

#[test]
fn a_reply_receive_that_cannot_wait_to_receive_takes_the_general_path() {
    // A sender is queued: the server takes it at once instead of waiting.
    let counts = same_both_ways(|rig, c, s| {
        let mut log = Vec::new();
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.woken(s);
        // A second client's call waits as a sender: the server is busy.
        let (budget, endpoint) = (rig.budget(BUDGET), rig.object_in(s, 0).unwrap());
        let c2 = rig.spawn(&[(endpoint, rights::SEND)], budget);
        assert_eq!(rig.call8(c2, call::CALL, [0, 2, NONE, NEVER, 9, 9, 9, 9]), Outcome::Blocked);
        let outcome = rig.call8(s, call::REPLY_RECEIVE, answer(5, NEVER));
        log.push(std::format!("{outcome:?} {:?}", rig.answer(s)));
        note(&mut log, "first caller", rig, c);
        log
    });
    assert_eq!(counts.1, 0);
    // A deadline to receive by.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.woken(s);
        let due = rig.world.now() + 100;
        assert_eq!(rig.call8(s, call::REPLY_RECEIVE, answer(5, due)), Outcome::Blocked);
        assert!(rig.has_deadlines());
        rig.advance(200);
        vec![std::format!("{:?} {:?}", rig.woken(s), rig.woken(c))]
    });
    assert_eq!(counts.1, 0);
    // An answer that carries a capability.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        let mut args = message(1, NEVER);
        args[0] |= 1 << 32;
        assert_eq!(rig.call8(c, call::CALL, args), Outcome::Blocked);
        rig.woken(s);
        let mut args = answer(5, NEVER);
        args[2] = 0 | 0xffff << 16 | 0xffff << 32 | 0xffff << 48;
        let outcome = rig.call8(s, call::REPLY_RECEIVE, args);
        vec![std::format!("{outcome:?} {:?} {:?}", rig.answer(s), rig.answer(c))]
    });
    assert_eq!(counts.1, 0);
}

#[test]
fn a_reply_receive_that_finds_no_caller_or_one_on_another_core_takes_the_general_path() {
    // The caller's deadline passed: the answer finds nobody.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        let due = rig.world.now() + 100;
        assert_eq!(rig.call8(c, call::CALL, message(1, due)), Outcome::Blocked);
        rig.woken(s);
        rig.advance(200);
        let outcome = rig.call8(s, call::REPLY_RECEIVE, answer(5, NEVER));
        vec![std::format!("{outcome:?} {:?} {:?}", rig.answer(s), rig.woken(c))]
    });
    assert_eq!(counts.1, 0);
    // The caller blocked on core 1, the server answers on core 0.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        rig.core = 1;
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.core = 0;
        rig.woken(s);
        let outcome = rig.call8(s, call::REPLY_RECEIVE, answer(5, NEVER));
        vec![std::format!("{outcome:?} {:?} {:?}", rig.answer(s), rig.woken(c))]
    });
    assert_eq!(counts.1, 0);
}

#[test]
fn deadlines_of_the_partners_are_stale_after_a_handoff_exactly_as_after_a_wake_up() {
    // The server's own deadline to receive, and the caller's to be answered.
    let counts = same_both_ways(|rig, c, s| {
        let mut log = Vec::new();
        let due = rig.world.now() + 100;
        assert_eq!(rig.call8(s, call::RECEIVE, receive(due)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        note(&mut log, "server", rig, s);
        rig.woken(s);
        // The server's entry is still queued; its epoch has moved on.
        rig.advance(200);
        log.push(std::format!("{:?} {:?}", rig.woken(s), rig.woken(c)));
        assert_eq!(rig.call8(s, call::REPLY_RECEIVE, answer(5, NEVER)), Outcome::Blocked);
        note(&mut log, "caller", rig, c);
        rig.woken(c);
        // The caller calls again with a deadline (general path) and is answered
        // on the fast one; the deadline is stale after.
        let due = rig.world.now() + 100;
        assert_eq!(rig.call8(c, call::CALL, message(2, due)), Outcome::Blocked);
        rig.woken(s);
        assert_eq!(rig.call8(s, call::REPLY_RECEIVE, answer(6, NEVER)), Outcome::Blocked);
        rig.woken(c);
        rig.advance(200);
        log.push(std::format!("{:?} {:?}", rig.woken(s), rig.woken(c)));
        // Both still work.
        assert_eq!(rig.call8(c, call::CALL, message(3, NEVER)), Outcome::Blocked);
        note(&mut log, "server again", rig, s);
        log
    });
    assert_eq!(counts, (2, 2));
}

#[test]
fn a_deletion_after_a_handoff_ends_the_wait_as_on_the_general_path() {
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.woken(s);
        // The server drops its reply object while the caller is bound to it.
        let outcome = rig.call(s, call::DELETE, [REPLY, 0, 0, 0]);
        vec![std::format!("{outcome:?} {:?} {:?}", rig.woken(c), rig.state(c))]
    });
    assert_eq!(counts.0, 1);
    // And the endpoint is revoked while the caller waits.
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.woken(s);
        // The server's endpoint capability goes: the call is under way, and
        // is answered all the same.
        let outcome = rig.call(s, call::DELETE, [0, 0, 0, 0]);
        let reply = rig.call8(s, call::REPLY, answer(2, NEVER));
        vec![std::format!("{outcome:?} {reply:?} {:?}", rig.woken(c))]
    });
    assert_eq!(counts.0, 1);
}

#[test]
fn a_server_that_ends_after_a_handoff_leaves_nobody_waiting() {
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        rig.woken(s);
        assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
        vec![std::format!("{:?} {:?}", rig.woken(c), rig.state(c))]
    });
    assert_eq!(counts.0, 1);
}

#[test]
fn a_call_to_an_endpoint_whose_server_has_gone_fails_the_same_way_with_the_fast_path() {
    let counts = same_both_ways(|rig, c, s| {
        // A server waits, then goes: the endpoint is closed, not merely idle.
        assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
        rig.scheduler.end(s, format_args!("killed"));
        rig.world.take_runs();
        let mut log = Vec::new();
        for args in [message(1, NEVER), message(2, 0)] {
            let outcome = rig.call8(c, call::CALL, args);
            log.push(std::format!("{outcome:?}"));
        }
        let outcome = rig.call8(c, call::SEND, message(3, 0));
        log.push(std::format!("{outcome:?}"));
        log
    });
    // Nothing was handed over: the call was refused before any fast path.
    assert_eq!(counts, (0, 0));
}

#[test]
fn a_server_that_goes_with_a_caller_queued_wakes_it_the_same_way_with_the_fast_path() {
    let counts = same_both_ways(|rig, c, s| {
        assert_eq!(rig.call8(c, call::CALL, message(1, NEVER)), Outcome::Blocked);
        assert_eq!(rig.call(s, call::EXIT, [0; 4]), Outcome::Ended);
        vec![std::format!("{:?} {:?}", rig.woken(c), rig.state(c))]
    });
    assert_eq!(counts, (0, 0));
}

#[test]
fn the_fast_path_can_be_turned_off() {
    let (mut rig, c, s, _) = service();
    rig.scheduler.set_fast_path(false);
    assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
    assert_eq!(rig.call8(c, call::CALL, message(7, NEVER)), Outcome::Blocked);
    assert_eq!(rig.scheduler.fast_calls(), 0);
    assert_eq!(rig.woken(s).map(|r| r[1]), Some(7 | info::CALLED));
}

/// Three processes, each able to send to, receive from and call one endpoint,
/// each with a reply object: so any of them can be client or server. Returns
/// their thread slots, in the order they were made.
fn trio() -> (Rig, [usize; 3]) {
    let mut rig = Rig::new(BIG);
    let endpoint = rig.endpoint();
    let mut threads = [0; 3];
    for thread in &mut threads {
        let budget = rig.budget(BUDGET);
        let p = rig.spawn(&[(endpoint, rights::ALL)], budget);
        let made = rig.ok(p, call::CREATE, [BUDGET_SLOT as u64, 2, 0, 0]);
        assert_eq!(made[1], 1);
        *thread = p;
    }
    (rig, threads)
}

/// Runs random calls by three processes on one or two cores, and everything
/// that came of them.
fn transcript(ops: &[(u8, u8, u8)], fast: bool) -> (Vec<String>, u64) {
    let (mut rig, threads) = trio();
    rig.scheduler.set_fast_path(fast);
    let mut log = Vec::new();
    for &(who, op, core) in ops {
        // The log names them by the order they were made, not by slot.
        let n = usize::from(who % 3);
        let p = threads[n];
        rig.core = usize::from(core % 2);
        let now = rig.world.now();
        let outcome = if op % 10 == 9 {
            rig.advance(40);
            None
        } else if !rig.alive(p) || rig.state(p) != State::Ready {
            continue;
        } else {
            let label = u64::from(op);
            let soon = now + 25;
            let (number, args): (u64, [u64; WORDS]) = match op % 11 {
                0 => (call::CALL, [0, label, NONE, NEVER, 1, 2, 3, 4]),
                1 => (call::CALL, [0, label, NONE, soon, 1, 2, 3, 4]),
                2 => (call::SEND, [0, label, NONE, NEVER, 1, 2, 3, 4]),
                3 => (call::RECEIVE, [1 << 16, 0, NONE, NEVER, 0, 0, 0, 0]),
                4 => (call::RECEIVE, [1 << 16, 0, NONE, soon, 0, 0, 0, 0]),
                5 => (call::REPLY, [1 << 16 | 1, label, NONE, 0, 5, 6, 7, 8]),
                6 => (call::REPLY_RECEIVE, [1 << 16, label, NONE, NEVER, 5, 6, 7, 8]),
                7 => (call::REPLY_RECEIVE, [1 << 16, label, NONE, soon, 5, 6, 7, 8]),
                8 => (call::SEND, [0, label, NONE, 0, 1, 2, 3, 4]),
                // Dropping the capability to receive: with the last, the
                // endpoint closes and what waits for it wakes `GONE`.
                9 => (call::DELETE, [0, 0, 0, 0, 0, 0, 0, 0]),
                _ => (call::SEND, [0, label, NONE, NEVER, 1, 2, 3, 4]),
            };
            // `REPLY` names the reply object in its first word.
            let args = if number == call::REPLY {
                let mut a = args;
                a[0] = 1;
                a
            } else {
                args
            };
            Some(rig.call8(p, number, args))
        };
        log.push(std::format!("{n} {op} {} {outcome:?}", rig.core));
        for (m, &q) in threads.iter().enumerate() {
            if rig.is_woken(q) {
                log.push(std::format!("  woke {m}: {:?}", rig.answer(q)));
                rig.woken(q);
            }
        }
        rig.check();
    }
    for (m, &q) in threads.iter().enumerate() {
        log.push(std::format!("end {m}: {:?}", rig.state(q)));
    }
    (log, rig.scheduler.fast_calls() + rig.scheduler.fast_replies())
}

fn fast_calls() -> impl Strategy<Value = Vec<(u8, u8, u8)>> {
    proptest::collection::vec((0..3u8, 0..10u8, 0..8u8), 1..60)
}

fn seen_the_same(ops: Vec<(u8, u8, u8)>) -> Result<(), TestCaseError> {
    let (with, _) = transcript(&ops, true);
    let (without, none) = transcript(&ops, false);
    prop_assert_eq!(none, 0);
    prop_assert_eq!(with, without);
    Ok(())
}

#[cfg(not(miri))]
proptest! {
    #[test]
    fn random_calls_see_the_same_with_or_without_the_fast_path(ops in fast_calls()) {
        seen_the_same(ops)?;
    }
}

// Under Miri, two tests of half of what `PROPTEST_CASES` says each.
#[cfg(miri)]
fn half_of_the_fast_calls(replay: bool) {
    let name = concat!(module_path!(), "::random_calls_see_the_same_with_or_without_the_fast_path");
    let cases = ProptestConfig::default().cases.div_ceil(2);
    super::harness::half_under_miri(file!(), name, cases, replay, fast_calls(), seen_the_same);
}

#[cfg(miri)]
#[test]
fn random_calls_see_the_same_with_or_without_the_fast_path() {
    half_of_the_fast_calls(true);
}

#[cfg(miri)]
#[test]
fn random_calls_see_the_same_with_or_without_the_fast_path_the_other_half() {
    half_of_the_fast_calls(false);
}

#[test]
fn random_calls_do_use_the_fast_path() {
    // A fixed script of a ping-pong between two processes, with noise, uses it.
    let ops: Vec<(u8, u8, u8)> = [(0, 3, 0), (1, 0, 0), (0, 6, 0), (1, 0, 0), (0, 6, 0), (1, 0, 0)].into();
    let (with, hits) = transcript(&ops, true);
    assert!(hits >= 4, "{hits} {with:?}");
    let (without, _) = transcript(&ops, false);
    assert_eq!(with, without);
    // Only used here to keep the harness's OK in scope.
    let _ = OK;
}

/// How long the threads of a test may take to get past each other before it
/// calls it a deadlock. A real one never ends; under Miri, which runs a thread
/// at a time and a step in milliseconds, ten seconds is not enough for threads
/// that are not stuck.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(if cfg!(miri) { 1800 } else { 10 });

/// Core 0 hands its client over to a server of domain P by a direct switch
/// and enters P (`Shootdown::enter`) to run it; the client's domain is ended
/// meanwhile, so the client is to be ended by core 0 when it lets it go. Core
/// 1, in a call that holds the world lock, unmaps from P and shoots it down,
/// waiting for core 0. Core 0 then lets its client go: ending it takes the
/// world lock, which it must not wait for while the shootdown waits for it.
/// Both finish.
#[test]
fn a_core_that_ends_its_switched_caller_does_not_wait_for_a_shootdown_that_waits_for_it() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::time::{Duration, Instant};

    use crate::shootdown::Shootdown;

    const AT: u64 = crate::space::USER_BASE as u64 + 0x40_0000;
    const ENTRY: u64 = crate::space::USER_BASE as u64 + 0x40;
    const STACK: u64 = crate::space::USER_BASE as u64 + 0x10_0000;
    let b = BUDGET_SLOT as u64;
    let (mut rig, c, s, _) = service();
    let p = rig.domain(s);
    // The server maps a page through a derived capability, which revoking
    // the original takes away; and a second thread of its domain, on core 1,
    // will do that.
    let memory = rig.ok(s, call::ALLOCATE, [b, 1, 0, 0])[1];
    let derived = rig.ok(s, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(s, call::MAP, [derived, AT, 0, 0]);
    let made = rig.ok(s, call::THREAD_CREATE, [b, NO_SLOT, 0, 0])[1];
    rig.ok(s, call::THREAD_START, [made, ENTRY, STACK, 0]);
    let u = rig
        .world
        .take_runs()
        .into_iter()
        .map(|run| run.thread)
        .find(|&t| t != s && t != c)
        .expect("the new thread is queued");
    assert!(rig.scheduler.admit(rig.scheduler.id(u), 1).is_some());
    // The direct switch, on core 0.
    assert_eq!(rig.call8(s, call::RECEIVE, receive(NEVER)), Outcome::Blocked);
    let from = rig.scheduler.id(c);
    let After::Switch(next) = call_only(&mut rig, c, call::CALL, message(7, NEVER)) else {
        panic!("not handed over");
    };
    assert_eq!(next.thread, s);
    let shootdown: &'static Shootdown<'static> = Box::leak(Box::new(Shootdown::leaked(2, 64)));
    assert!(!shootdown.enter(0, p));
    // The client's domain ends while core 0 still holds the client.
    rig.scheduler.end(c, format_args!("test"));
    assert!(rig.scheduler.alive(c), "held by core 0, so ended when let go");

    let machine = rig.world.machine();
    let rig: &'static mut Rig = Box::leak(Box::new(rig));
    let scheduler: &'static crate::scheduler::Scheduler<crate::fake::Fake> = &rig.scheduler;
    static SHOOTING: AtomicBool = AtomicBool::new(false);
    let shooter = std::thread::spawn(move || {
        let _on = machine.attach(1);
        crate::fake::on_unmapped(move |domain| {
            SHOOTING.store(true, SeqCst);
            shootdown.shootdown(domain, 1, |_| {});
        });
        let mut args = [memory, 0, 0, 0, 0, 0, 0, 0];
        place_destination(scheduler, u, call::REVOKE, &mut args);
        let id = scheduler.id(u);
        let mut after =
            scheduler.finish(id, FakeContext::default(), Event::Syscall { number: call::REVOKE, args }, 1);
        while let After::Work(context, _) = after {
            after = scheduler.finish(id, context, Event::Work, 1);
        }
        assert!(matches!(after, After::Continue(_)));
    });
    let switcher = std::thread::spawn(move || {
        let _on = machine.attach(0);
        let start = Instant::now();
        while !SHOOTING.load(SeqCst) {
            assert!(start.elapsed() < PATIENCE, "no shootdown");
            std::thread::yield_now();
        }
        let switched = scheduler.let_go_switched(from, 0, Some((shootdown, p)));
        shootdown.leave(0);
        switched
    });
    let start = Instant::now();
    while !(shooter.is_finished() && switcher.is_finished()) {
        assert!(
            start.elapsed() < PATIENCE,
            "deadlock: core 0 waits for the world lock, core 1 for core 0 to leave the program \
             (shooting {}, core 1 done {}, core 0 done {})",
            SHOOTING.load(SeqCst),
            shooter.is_finished(),
            switcher.is_finished(),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    shooter.join().unwrap();
    let switched = switcher.join().unwrap();
    assert_eq!(switched.queue, None);
    assert!(switched.stale, "entered again after the shootdown, so it flushes");
    assert!(!rig.scheduler.alive(c) || rig.scheduler.id(c) != from);
}
