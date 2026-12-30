//! Donation (`docs/realtime.md` section 9, step 6a): what a call
//! through a donating endpoint lends, and every way a loan ends.
//!
//! The client, the servers and whoever manages them are threads of one domain,
//! so that one table holds every capability. All contexts are on core 0.

use super::harness::{Outcome, Rig, failed};
use proptest::prelude::*;

use crate::cap::ObjectId;
use crate::fake::FakeContext;
use crate::ipc::ReplyState;
use crate::object::Object;
use crate::scheduler::donation::{ABOVE, Above, lent_level};
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, Run, State, ThreadId, Yielded, call, info, kind, status};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
const OK: Outcome = Outcome::Reply([status::OK, 0, 0]);
/// The level of a reservation, to `set`.
const RESERVATION: u64 = 0;

struct Machine {
    rig: Rig,
    /// The thread that manages.
    p: usize,
}

/// A thread of the manager's domain, started.
#[derive(Clone, Copy)]
struct Worker {
    t: usize,
    /// The manager's capabilities to it and to its context.
    cap: u64,
    context: Option<u64>,
}

impl Machine {
    fn new() -> (Machine, ObjectId) {
        let mut rig = Rig::new(8192);
        rig.scheduler.set_cores(2);
        let budget = rig.budget(1000);
        let p = rig.spawn(&[], budget);
        (Machine { rig, p }, budget)
    }

    fn made(&mut self, what: u64, flags: u64) -> u64 {
        let p = self.p;
        self.rig.ok(p, call::CREATE, [B, what, 0, flags])[1]
    }

    fn donating(&mut self) -> u64 {
        self.made(kind::ENDPOINT, abi::endpoint::DONATING)
    }

    fn worker(&mut self) -> Worker {
        let p = self.p;
        let cap = self.rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
        let object = self.rig.object_in(p, cap).expect("a capability");
        let t = match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        self.rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let id = self.rig.scheduler.id(t);
        assert!(self.rig.world.take_run(id).is_some(), "queued");
        Worker { t, cap, context: None }
    }

    fn set(&mut self, context: u64, level: u64, budget: u64, period: u64) -> Outcome {
        let p = self.p;
        self.rig.call8(p, call::CONTEXT_SET, [context, level, 0, budget, period, 0, 0, 0])
    }

    /// A worker on a context of its own.
    fn bound(&mut self, level: u64, budget: u64, period: u64) -> Worker {
        let mut worker = self.worker();
        let context = self.made(kind::CONTEXT, 0);
        assert_eq!(self.set(context, level, budget, period), OK);
        let p = self.p;
        self.rig.ok(p, call::CONTEXT_BIND, [context, worker.cap, 0, 0]);
        worker.context = Some(context);
        worker
    }

    /// A server: a home of 0.5 ms in 10 at level 2.
    fn server(&mut self) -> Worker {
        self.bound(2, MS / 2, 10 * MS)
    }

    fn receive(&mut self, s: Worker, endpoint: u64, reply: u64) -> Outcome {
        let args = [endpoint | reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
        self.rig.call8(s.t, call::RECEIVE, args)
    }

    fn call(&mut self, c: Worker, endpoint: u64, deadline: u64) -> Outcome {
        let args = [endpoint, 7, NONE, deadline, 1, 0, 0, 0];
        self.rig.call8(c.t, call::CALL, args)
    }

    /// `REPLY` by `s`.
    fn reply(&mut self, s: Worker, reply: u64) -> Outcome {
        self.rig.call8(s.t, call::REPLY, [reply, 9, NONE, 0, 5, 0, 0, 0])
    }

    fn info(&mut self, s: Worker, reply: u64) -> u64 {
        self.rig.ok(s.t, call::REPLY_INFO, [reply, 0, 0, 0])[1]
    }

    /// The thread whose account `w` runs on.
    fn on(&self, w: Worker) -> usize {
        self.rig.scheduler.runs_on(w.t)
    }

    fn level(&self, w: Worker) -> u16 {
        self.rig.scheduler.placement(w.t).priority
    }

    /// The deadline a reservation worker is ranked by, and its account's.
    fn deadline(&self, w: Worker) -> u64 {
        self.rig.scheduler.account_of(w.t).deadline()
    }

    fn id(&self, w: Worker) -> ThreadId {
        self.rig.scheduler.id(w.t)
    }

    /// `w`, running, uses `ns` of the CPU.
    fn run(&mut self, w: Worker, ns: u64) {
        self.rig.world.advance(ns);
        let (id, now) = (self.id(w), self.rig.world.now());
        self.rig.scheduler.charge(id, now, ns);
    }

    /// The answer a woken `c` got.
    fn answered(&mut self, c: Worker) -> u64 {
        self.rig.woken(c.t).expect("woken")[0]
    }

    /// A client and a server in a call on a loan.
    fn lent(&mut self) -> (Worker, Worker, u64, u64) {
        let (endpoint, reply) = (self.donating(), self.made(kind::REPLY, 0));
        let c = self.bound(5, 2 * MS, 100 * MS);
        let s = self.server();
        assert_eq!(self.receive(s, endpoint, reply), Outcome::Blocked);
        assert_eq!(self.call(c, endpoint, NEVER), Outcome::Blocked);
        let got = self.rig.woken(s.t).expect("the server has the call");
        assert_eq!(got[1] & info::LENT, info::LENT);
        assert_eq!(self.on(s), c.t);
        (c, s, endpoint, reply)
    }

    /// `s` is on its own context again, at its own level.
    fn at_home(&self, s: Worker) {
        assert_eq!(self.on(s), s.t);
        assert_eq!(self.level(s), 2);
    }
}

#[test]
fn a_call_lends_the_callers_context_and_the_reply_returns_it() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    assert_eq!(m.level(s), 5);
    assert_eq!(m.info(s, reply), abi::reply::BOUND | abi::reply::LENT);
    // The server's time is the client's.
    let (had, home) = (m.rig.scheduler.account_of(c.t).totals().used, m.rig.scheduler.account_of(s.t).totals().used);
    m.run(s, MS);
    assert_eq!(m.rig.scheduler.account_of(c.t).totals().used, had + MS);
    assert_eq!(m.rig.scheduler.account_of(s.t).totals().used, home);
    assert_eq!(m.reply(s, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    m.at_home(s);
    assert_eq!(m.on(c), c.t);
    assert_eq!(m.info(s, reply), 0);
    m.run(s, MS / 4);
    assert_eq!(m.rig.scheduler.account_of(s.t).totals().used, home + MS / 4);
    m.rig.check();
}

#[test]
fn a_plain_endpoint_lends_nothing_and_a_sent_lent_bit_is_dropped() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.made(kind::ENDPOINT, 0), m.made(kind::REPLY, 0));
    let c = m.bound(5, 2 * MS, 100 * MS);
    // A server with no context may receive here, as before.
    let s = m.worker();
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    let args = [endpoint, 7 | info::LENT, NONE, NEVER, 1, 0, 0, 0];
    assert_eq!(m.rig.call8(c.t, call::CALL, args), Outcome::Blocked);
    let got = m.rig.woken(s.t).unwrap();
    assert_eq!(got[1], 7 | info::CALLED);
    assert_eq!(m.on(s), s.t);
    // The same through the queue, and by a send.
    assert_eq!(m.reply(s, reply), OK);
    m.rig.woken(c.t).unwrap();
    assert_eq!(m.rig.call8(c.t, call::SEND, args), Outcome::Blocked);
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Reply([status::OK, 7, NONE]));
    m.rig.check();
}

#[test]
fn only_an_endpoint_takes_the_donating_flag_and_only_a_bound_thread_receives() {
    let (mut m, _) = Machine::new();
    let p = m.p;
    for (what, flags) in [(kind::REPLY, 1), (kind::ENDPOINT, 2), (kind::ENDPOINT, 3)] {
        let args = [B, what, 100, flags, 0, 0, 0, 0];
        assert_eq!(m.rig.call_exact8(p, call::CREATE, args), failed(status::INVALID));
    }
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let s = m.worker();
    assert_eq!(m.receive(s, endpoint, reply), failed(status::INVALID));
    m.rig.check();
}

/// `docs/realtime.md` 9.2: A has 5 ms in 10, its call stays queued until 9 ms;
/// the server, taking it then, must not run on A's deadline of 10 ms.
#[test]
fn a_queued_call_taken_late_gets_the_wake_rules_deadline() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let a = m.bound(RESERVATION, 5 * MS, 10 * MS);
    let s = m.server();
    let ends = m.deadline(a);
    assert_eq!(m.call(a, endpoint, NEVER), Outcome::Blocked);
    m.rig.world.advance(9 * MS);
    let got = m.receive(s, endpoint, reply);
    assert!(matches!(got, Outcome::Reply([status::OK, ..])));
    let now = m.rig.world.now();
    assert!(ends < now + 10 * MS);
    assert_eq!(m.deadline(a), now + 10 * MS);
    let rank = m.rig.scheduler.rank_of(s.t);
    assert_eq!(rank, crate::queue::Rank::deadline(now + 10 * MS));
    m.rig.check();
}

/// The same numbers, for a server that slept on the loan.
#[test]
fn a_server_that_slept_on_the_loan_wakes_with_the_wake_rules_deadline() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let bell = m.made(kind::NOTIFICATION, 0);
    let a = m.bound(RESERVATION, 5 * MS, 10 * MS);
    let s = m.server();
    let ends = m.deadline(a);
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    assert_eq!(m.call(a, endpoint, NEVER), Outcome::Blocked);
    m.rig.woken(s.t).unwrap();
    // Handed over by a caller that was running: as it was.
    assert_eq!(m.deadline(a), ends);
    assert_eq!(m.rig.call8(s.t, call::WAIT, [bell, 1, NONE, NEVER, 0, 0, 0, 0]), Outcome::Blocked);
    m.rig.world.advance(9 * MS);
    let p = m.p;
    m.rig.ok(p, call::SIGNAL, [bell, 1, 0, 0]);
    m.rig.woken(s.t).expect("woken by the signal");
    assert_eq!(m.deadline(a), m.rig.world.now() + 10 * MS);
    m.rig.check();
}

#[test]
fn a_budget_that_runs_out_sends_the_server_home_and_the_answer_still_arrives() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    m.run(s, 2 * MS);
    m.rig.world.take_enqueued();
    let run = crate::scheduler::Run {
        thread: s.t,
        generation: m.id(s).generation,
        domain: m.rig.domain(s.t),
        root: 0,
        context: crate::fake::FakeContext::default(),
    };
    assert!(m.rig.scheduler.let_go(run));
    let yielded = m.rig.scheduler.yielded(m.id(s), 0);
    assert!(matches!(yielded, Yielded::Queue { core: 0, .. }), "{yielded:?}");
    m.at_home(s);
    assert_eq!(m.info(s, reply), abi::reply::BOUND | abi::reply::WITHDRAWN);
    assert!(m.rig.scheduler.account_of(c.t).spent());
    assert_eq!(m.reply(s, reply), OK);
    // It pays: it has nothing left, and runs again in its next period.
    assert!(!m.rig.is_woken(c.t));
    m.rig.advance(100 * MS);
    let now = m.rig.world.now();
    assert!(m.rig.scheduler.replenish(0, now));
    m.rig.collect();
    assert_eq!(m.answered(c), status::OK);
    m.rig.check();
}

#[test]
fn a_callers_deadline_takes_the_loan_back() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let c = m.bound(5, 2 * MS, 100 * MS);
    let s = m.server();
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    let soon = m.rig.world.now() + MS;
    assert_eq!(m.call(c, endpoint, soon), Outcome::Blocked);
    m.rig.woken(s.t).unwrap();
    m.rig.advance(2 * MS);
    assert_eq!(m.answered(c), status::TIMED_OUT);
    m.at_home(s);
    assert_eq!(m.reply(s, reply), failed(status::GONE));
    m.rig.check();
}

#[test]
fn a_caller_that_ends_takes_the_loan_back() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    let p = m.p;
    assert_eq!(m.rig.call(p, call::THREAD_STOP, [c.cap, 0, 0, 0]), OK);
    m.at_home(s);
    assert_eq!(m.reply(s, reply), failed(status::GONE));
    m.rig.check();
}

#[test]
fn a_context_unbound_deleted_or_moved_takes_the_loan_back_and_the_answer_arrives() {
    for how in 0..4 {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        let (p, context) = (m.p, c.context.unwrap());
        match how {
            0 => drop(m.rig.ok(p, call::CONTEXT_BIND, [context, NONE, 0, 0])),
            1 => drop(m.rig.ok(p, call::DELETE, [context, 0, 0, 0])),
            // Another core.
            2 => assert_eq!(
                m.rig.call8(p, call::CONTEXT_SET, [context, 5, 1, 2 * MS, 100 * MS, 0, 0, 0]),
                OK
            ),
            // Another class.
            _ => assert_eq!(m.set(context, RESERVATION, 2 * MS, 100 * MS), OK),
        }
        m.at_home(s);
        assert_eq!(m.info(s, reply), abi::reply::BOUND | abi::reply::WITHDRAWN, "{how}");
        assert_eq!(m.reply(s, reply), OK, "{how}");
        assert_eq!(m.answered(c), status::OK, "{how}");
        m.rig.check();
    }
}

#[test]
fn new_numbers_on_the_same_core_apply_to_what_the_server_runs_on() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    assert_eq!(m.set(c.context.unwrap(), 7, MS, 50 * MS), OK);
    assert_eq!(m.on(s), c.t);
    assert_eq!(m.level(s), 7);
    assert_eq!(m.reply(s, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    m.at_home(s);
    m.rig.check();
}

#[test]
fn another_thread_that_answers_takes_the_loan_from_the_server() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    let other = m.worker();
    assert_eq!(m.reply(other, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    m.at_home(s);
    assert_eq!(m.reply(s, reply), failed(status::GONE));
    m.rig.check();
}

#[test]
fn a_deleted_reply_object_takes_the_loan_back() {
    let (mut m, _) = Machine::new();
    let (c, s, _, reply) = m.lent();
    let p = m.p;
    m.rig.ok(p, call::DELETE, [reply, 0, 0, 0]);
    assert_eq!(m.answered(c), status::GONE);
    m.at_home(s);
    assert_eq!(m.reply(s, reply), failed(status::NO_CAPABILITY));
    m.rig.check();
}

#[test]
fn a_server_that_ends_gives_the_context_back() {
    let (mut m, _) = Machine::new();
    let (c, s, _, _) = m.lent();
    let p = m.p;
    assert_eq!(m.rig.call(p, call::THREAD_STOP, [s.cap, 0, 0, 0]), OK);
    // The reply object lives on in the domain, and nobody serves the call.
    assert_eq!(m.answered(c), status::GONE);
    assert_eq!(m.rig.scheduler.runs_on(c.t), c.t);
    assert_eq!(m.rig.scheduler.placement(c.t).priority, 5);
    // Another may be lent it again. The old server's context goes first: what
    // it holds of the core is what a second would not fit beside.
    m.rig.ok(p, call::DELETE, [s.context.unwrap(), 0, 0, 0]);
    m.rig.advance(100 * MS);
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let next = m.server();
    let d = m.bound(5, MS / 2, 100 * MS);
    assert_eq!(m.receive(next, endpoint, reply), Outcome::Blocked);
    assert_eq!(m.call(d, endpoint, NEVER), Outcome::Blocked);
    assert_eq!(m.on(next), d.t);
    m.rig.check();
}

#[test]
fn a_server_that_receives_again_without_answering_goes_home() {
    let (mut m, _) = Machine::new();
    let (c, s, endpoint, reply) = m.lent();
    let second = m.made(kind::REPLY, 0);
    assert_eq!(m.receive(s, endpoint, second), Outcome::Blocked);
    m.at_home(s);
    let other = m.worker();
    assert_eq!(m.reply(other, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    m.rig.check();
}

#[test]
fn a_waiting_server_whose_home_goes_is_woken_invalid() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let s = m.server();
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    let p = m.p;
    m.rig.ok(p, call::CONTEXT_BIND, [s.context.unwrap(), NONE, 0, 0]);
    assert_eq!(m.answered(s), status::INVALID);
    m.rig.check();
}

#[test]
fn reply_receive_after_the_home_went_answers_nobody() {
    let (mut m, _) = Machine::new();
    let (c, s, endpoint, reply) = m.lent();
    let p = m.p;
    m.rig.ok(p, call::CONTEXT_BIND, [s.context.unwrap(), NONE, 0, 0]);
    assert_eq!(m.on(s), c.t, "nothing while on a loan");
    let args = [endpoint | reply << 16, 9, NONE, NEVER, 5, 0, 0, 0];
    assert_eq!(m.rig.call8(s.t, call::REPLY_RECEIVE, args), failed(status::INVALID));
    assert!(!m.rig.is_woken(c.t));
    assert_eq!(m.info(s, reply), abi::reply::BOUND | abi::reply::LENT);
    assert_eq!(m.reply(s, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    assert_eq!(m.on(s), s.t);
    m.rig.check();
}

/// A thread of a new domain with the ceiling `ceiling`, which is given
/// `capability` in `slot` with `rights`, and the domain's capability.
fn child(m: &mut Machine, ceiling: u64, capability: u64, slot: u64, rights: u64) -> (Worker, u64) {
    let p = m.p;
    let domain = m.rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    m.rig.ok(p, call::DOMAIN_CEILING, [domain, ceiling, 100_000, 0]);
    m.rig.ok(p, call::DOMAIN_GIVE, [domain, capability, slot, rights]);
    let cap = m.rig.ok(p, call::THREAD_CREATE, [B, domain, 0, 0])[1];
    let object = m.rig.object_in(p, cap).expect("a capability");
    let t = match m.rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    m.rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = m.rig.scheduler.id(t);
    assert!(m.rig.world.take_run(id).is_some(), "queued");
    (Worker { t, cap, context: None }, domain)
}

#[test]
fn a_lowered_ceiling_of_the_caller_lowers_what_is_lent() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let (c, domain) = child(&mut m, 8, endpoint, 1, crate::cap::rights::SEND);
    let context = m.made(kind::CONTEXT, 0);
    assert_eq!(m.set(context, 5, 2 * MS, 100 * MS), OK);
    let p = m.p;
    m.rig.ok(p, call::CONTEXT_BIND, [context, c.cap, 0, 0]);
    let s = m.server();
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    assert_eq!(m.call(c, 1, NEVER), Outcome::Blocked);
    m.rig.woken(s.t).unwrap();
    assert_eq!(m.level(s), 5);
    m.rig.ok(p, call::DOMAIN_CEILING, [domain, 3, 100_000, 0]);
    assert_eq!(m.on(s), c.t);
    assert_eq!(m.level(s), 3);
    assert_eq!(m.reply(s, reply), OK);
    assert_eq!(m.answered(c), status::OK);
    m.at_home(s);
    m.rig.check();
}

/// Question 1, as approved: a server in a domain with ceiling 0 runs at its
/// caller's level while it serves.
#[test]
fn a_server_is_lent_a_level_above_its_domains_ceiling() {
    let (mut m, _) = Machine::new();
    let endpoint = m.donating();
    let c = m.bound(5, 2 * MS, 100 * MS);
    let (s, domain) = child(&mut m, 0, endpoint, 1, crate::cap::rights::RECEIVE);
    let p = m.p;
    // A reply object of its own, from a budget it is given.
    m.rig.ok(p, call::DOMAIN_GIVE, [domain, B, 0, crate::cap::rights::SPEND]);
    m.rig.ok(s.t, call::CREATE, [0, kind::REPLY, 2, 0]);
    let home = m.made(kind::CONTEXT, 0);
    assert_eq!(m.set(home, RESERVATION, MS / 2, 10 * MS), OK);
    m.rig.ok(p, call::CONTEXT_BIND, [home, s.cap, 0, 0]);
    assert_eq!(m.receive(s, 1, 2), Outcome::Blocked);
    assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
    m.rig.woken(s.t).unwrap();
    assert_eq!(m.level(s), 5);
    assert_eq!(m.reply(s, 2), OK);
    assert_eq!(m.level(s), 0);
    m.rig.check();
}

/// Question 1's other answer, through the calls: the server's own domain's
/// ceiling caps the level it is lent, and follows that ceiling while the loan
/// lasts, on the caller's context all the same.
#[test]
fn a_capped_server_runs_on_the_loan_at_no_more_than_its_ceiling() {
    let (mut m, _) = Machine::new();
    m.rig.scheduler.cap_what_is_lent();
    let endpoint = m.donating();
    let c = m.bound(5, 2 * MS, 100 * MS);
    let (s, domain) = child(&mut m, 3, endpoint, 1, crate::cap::rights::RECEIVE);
    let p = m.p;
    m.rig.ok(p, call::DOMAIN_GIVE, [domain, B, 0, crate::cap::rights::SPEND]);
    m.rig.ok(s.t, call::CREATE, [0, kind::REPLY, 2, 0]);
    let home = m.made(kind::CONTEXT, 0);
    assert_eq!(m.set(home, 2, MS / 2, 100 * MS), OK);
    m.rig.ok(p, call::CONTEXT_BIND, [home, s.cap, 0, 0]);
    assert_eq!(m.receive(s, 1, 2), Outcome::Blocked);
    assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
    m.rig.woken(s.t).unwrap();
    assert_eq!((m.on(s), m.level(s)), (c.t, 3));
    // Its ceiling raised past the caller's level: the caller's.
    m.rig.ok(p, call::DOMAIN_CEILING, [domain, 8, 100_000, 0]);
    assert_eq!(m.level(s), 5);
    // And lowered below its home's level, which lowers its own context too.
    m.rig.ok(p, call::DOMAIN_CEILING, [domain, 0, 100_000, 0]);
    assert_eq!((m.on(s), m.level(s)), (c.t, 0));
    let had = m.rig.scheduler.account_of(c.t).totals().used;
    m.run(s, MS);
    assert_eq!(m.rig.scheduler.account_of(c.t).totals().used, had + MS);
    assert_eq!(m.reply(s, 2), OK);
    assert_eq!(m.answered(c), status::OK);
    assert_eq!((m.on(s), m.level(s)), (s.t, 0));
    m.rig.check();
}

/// Question 1 of `docs/realtime.md` 9.13, both answers.
#[test]
fn the_level_a_server_runs_at_under_either_answer() {
    assert_eq!(lent_level(Above::Lent, 8, 0), 8);
    assert_eq!(lent_level(Above::Lent, 3, 8), 3);
    assert_eq!(lent_level(Above::Capped, 8, 0), 0);
    assert_eq!(lent_level(Above::Capped, 3, 8), 3);
    assert_eq!(ABOVE, Above::Lent, "the approved answer");
}

/// A calls B, B calls C: C runs on A's context.
fn chain(m: &mut Machine, b_deadline: u64, a_deadline: u64) -> [Worker; 3] {
    let (to_b, to_c) = (m.donating(), m.donating());
    let (rb, rc) = (m.made(kind::REPLY, 0), m.made(kind::REPLY, 0));
    let a = m.bound(5, 2 * MS, 100 * MS);
    let b = m.server();
    let c = m.server();
    assert_eq!(m.receive(b, to_b, rb), Outcome::Blocked);
    assert_eq!(m.receive(c, to_c, rc), Outcome::Blocked);
    let now = m.rig.world.now();
    let at = |after: u64| if after == NEVER { NEVER } else { now + after };
    assert_eq!(m.call(a, to_b, at(a_deadline)), Outcome::Blocked);
    m.rig.woken(b.t).unwrap();
    assert_eq!(m.call(b, to_c, at(b_deadline)), Outcome::Blocked);
    m.rig.woken(c.t).unwrap();
    assert_eq!((m.on(b), m.on(c)), (a.t, a.t));
    assert_eq!(m.level(c), 5);
    [a, b, c]
}

/// The reply objects of `chain`, made after its two endpoints.
fn replies(m: &Machine, b: Worker, c: Worker) -> [u64; 2] {
    let found = |w: Worker| {
        (0..64)
            .find(|&slot| {
                m.rig.object_in(m.p, slot).is_some_and(|id| {
                    matches!(
                        m.rig.scheduler.reply_state(id),
                        Some(ReplyState::Bound(x) | ReplyState::Armed(x)) if x == w.t
                    )
                })
            })
            .expect("a reply object")
    };
    [found(b), found(c)]
}

#[test]
fn a_chain_returns_the_context_one_step_at_each_reply() {
    let (mut m, _) = Machine::new();
    let [a, b, c] = chain(&mut m, NEVER, NEVER);
    let [to_a, to_b] = replies(&m, a, b);
    assert_eq!(m.reply(c, to_b), OK);
    m.at_home(c);
    assert_eq!(m.on(b), a.t);
    m.rig.woken(b.t).unwrap();
    assert_eq!(m.reply(b, to_a), OK);
    m.at_home(b);
    assert_eq!(m.answered(a), status::OK);
    m.rig.check();
}

#[test]
fn a_chain_whose_first_caller_times_out_goes_home_and_the_last_answer_arrives() {
    let (mut m, _) = Machine::new();
    let [a, b, c] = chain(&mut m, NEVER, MS);
    let [to_a, to_b] = replies(&m, a, b);
    m.rig.advance(2 * MS);
    assert_eq!(m.answered(a), status::TIMED_OUT);
    m.at_home(c);
    m.at_home(b);
    assert_eq!(m.reply(c, to_b), OK);
    assert_eq!(m.answered(b), status::OK);
    assert_eq!(m.reply(b, to_a), failed(status::GONE));
    m.rig.check();
}

#[test]
fn a_chain_whose_middle_call_times_out_sends_only_the_last_server_home() {
    let (mut m, _) = Machine::new();
    let [a, b, c] = chain(&mut m, MS, NEVER);
    m.rig.advance(2 * MS);
    assert_eq!(m.answered(b), status::TIMED_OUT);
    m.at_home(c);
    assert_eq!(m.on(b), a.t);
    m.rig.check();
}

#[test]
fn a_chain_whose_middle_server_ends_gives_the_context_back() {
    let (mut m, _) = Machine::new();
    let [a, b, c] = chain(&mut m, NEVER, NEVER);
    let p = m.p;
    assert_eq!(m.rig.call(p, call::THREAD_STOP, [b.cap, 0, 0, 0]), OK);
    assert_eq!(m.answered(a), status::GONE);
    m.at_home(c);
    assert_eq!(m.rig.scheduler.runs_on(a.t), a.t);
    m.rig.check();
}

#[test]
fn a_chain_out_of_budget_sends_every_server_home() {
    let (mut m, _) = Machine::new();
    let [a, b, c] = chain(&mut m, NEVER, NEVER);
    m.run(c, 2 * MS);
    let run = crate::scheduler::Run {
        thread: c.t,
        generation: m.id(c).generation,
        domain: m.rig.domain(c.t),
        root: 0,
        context: crate::fake::FakeContext::default(),
    };
    assert!(m.rig.scheduler.let_go(run));
    assert!(matches!(m.rig.scheduler.yielded(m.id(c), 0), Yielded::Queue { .. }));
    m.at_home(c);
    m.at_home(b);
    assert_eq!(m.rig.scheduler.runs_on(a.t), a.t);
    m.rig.check();
}

#[test]
fn a_server_of_a_caller_with_no_context_is_best_effort_until_one_with_a_budget_queues() {
    let (mut m, _) = Machine::new();
    let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
    let plain = m.worker();
    let s = m.server();
    assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
    assert_eq!(m.call(plain, endpoint, NEVER), Outcome::Blocked);
    let got = m.rig.woken(s.t).unwrap();
    assert_eq!(got[1] & info::LENT, 0);
    assert_eq!(m.level(s), 0, "best effort, as its caller");
    assert_eq!(m.info(s, reply), abi::reply::BOUND);
    let c = m.bound(5, 2 * MS, 100 * MS);
    assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
    m.at_home(s);
    assert_eq!(m.reply(s, reply), OK);
    assert_eq!(m.answered(plain), status::OK);
    m.rig.check();
}

/// `docs/realtime.md` 9.4: the promise stops at the server that waits.
#[test]
fn a_best_effort_server_that_waits_for_another_goes_home_and_leaves_the_other() {
    let (mut m, _) = Machine::new();
    let (to_b, to_c) = (m.donating(), m.donating());
    let (rb, rc) = (m.made(kind::REPLY, 0), m.made(kind::REPLY, 0));
    let a = m.worker();
    let (b, c) = (m.server(), m.server());
    assert_eq!(m.receive(b, to_b, rb), Outcome::Blocked);
    assert_eq!(m.receive(c, to_c, rc), Outcome::Blocked);
    assert_eq!(m.call(a, to_b, NEVER), Outcome::Blocked);
    m.rig.woken(b.t).unwrap();
    assert_eq!(m.call(b, to_c, NEVER), Outcome::Blocked);
    m.rig.woken(c.t).unwrap();
    assert_eq!((m.level(b), m.level(c)), (0, 0));
    let h = m.bound(5, 2 * MS, 100 * MS);
    assert_eq!(m.call(h, to_b, NEVER), Outcome::Blocked);
    assert_eq!(m.level(b), 2);
    assert_eq!(m.level(c), 0);
    assert_eq!(m.reply(c, rc), OK);
    m.rig.woken(b.t).unwrap();
    assert_eq!(m.reply(b, rb), OK);
    m.rig.check();
}

/// The random test of 9.10: clients, two tiers of servers, and someone who
/// takes things away.
mod random {
    use super::*;
    use crate::scheduler::{After, Event, ThreadId};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    const CLIENTS: usize = 3;
    /// Servers of the first endpoint, then of the second, which the first
    /// call.
    const FIRST: usize = 2;
    const SERVERS: usize = 4;
    const WORKERS: usize = CLIENTS + SERVERS;

    /// What the runs came across, for `DONATION_SEEN=1` to print.
    static SEEN: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    const SWITCHED: usize = 0;
    const WOKEN_BEFORE_PARKED: usize = 1;
    const RAN_OUT: usize = 2;
    const SPLIT: usize = 3;
    const LENT_ACROSS: usize = 4;
    const EXPIRED: usize = 5;

    fn saw(what: usize) {
        SEEN[what].fetch_add(1, Relaxed);
    }

    #[derive(Clone, Copy, Debug)]
    pub enum Op {
        Call { who: usize, endpoint: usize, deadline: u64 },
        /// A server of the first endpoint calls the second: a chain.
        Nest { who: usize },
        Receive { who: usize, plain: bool },
        Reply { who: usize, object: usize },
        ReplyReceive { who: usize, object: usize, plain: bool },
        /// Time passes, on a core that then looks at its timers.
        Advance { tenths: u64, core: usize },
        /// Time passes and no core traps.
        Tick { tenths: u64 },
        /// A core takes an interrupt, at last.
        Interrupt { core: usize, preempt: bool },
        /// A core that handled a call that blocked parks its thread.
        Park { core: usize },
        /// An idle core takes a thread.
        Dispatch { core: usize, pick: usize },
        DeleteReply { object: usize },
        Stop { who: usize },
        Unbind { who: usize },
        Numbers { who: usize, level: u64, budget: u64, core: u64 },
        DeleteContext { who: usize },
        Bind { who: usize },
    }

    pub fn op() -> impl Strategy<Value = Op> {
        let who = 0..WORKERS;
        let server = 0..SERVERS;
        let core = 0..2usize;
        prop_oneof![
            8 => (who.clone(), prop_oneof![4 => Just(0usize), 2 => Just(1), 2 => Just(2)], prop_oneof![3 => Just(0u64), 1 => 1..40u64])
                .prop_map(|(who, endpoint, deadline)| Op::Call { who, endpoint, deadline }),
            5 => (0..FIRST).prop_map(|who| Op::Nest { who }),
            10 => (server.clone(), prop::bool::weighted(0.25)).prop_map(|(who, plain)| Op::Receive { who, plain }),
            4 => (who.clone(), 0..SERVERS).prop_map(|(who, object)| Op::Reply { who, object }),
            4 => (server, 0..SERVERS, prop::bool::weighted(0.4))
                .prop_map(|(who, object, plain)| Op::ReplyReceive { who, object, plain }),
            6 => (1..40u64, core.clone()).prop_map(|(tenths, core)| Op::Advance { tenths, core }),
            8 => (1..15u64).prop_map(|tenths| Op::Tick { tenths }),
            5 => (core.clone(), any::<bool>()).prop_map(|(core, preempt)| Op::Interrupt { core, preempt }),
            8 => core.clone().prop_map(|core| Op::Park { core }),
            4 => (core, who.clone()).prop_map(|(core, pick)| Op::Dispatch { core, pick }),
            1 => (0..SERVERS).prop_map(|object| Op::DeleteReply { object }),
            1 => who.clone().prop_map(|who| Op::Stop { who }),
            1 => who.clone().prop_map(|who| Op::Unbind { who }),
            1 => (who.clone(), 0..3u64, 1..9u64, 0..2u64)
                .prop_map(|(who, level, budget, core)| Op::Numbers { who, level, budget, core }),
            1 => who.clone().prop_map(|who| Op::DeleteContext { who }),
            2 => who.prop_map(|who| Op::Bind { who }),
        ]
    }

    #[derive(Clone, Copy, Default)]
    struct Core {
        /// The thread it runs.
        current: Option<ThreadId>,
        /// The thread it has yet to park, and whether it switched from it.
        leaving: Option<(ThreadId, bool)>,
        /// Up to when what it ran has been charged.
        since: u64,
    }

    struct World {
        m: Machine,
        cores: [Core; 2],
        workers: [Worker; WORKERS],
        /// Two donating, and a plain one.
        endpoints: [u64; 3],
        replies: [u64; SERVERS],
    }

    impl World {
        fn new() -> World {
            let (mut m, _) = Machine::new();
            let endpoints = [m.donating(), m.donating(), m.made(kind::ENDPOINT, 0)];
            let replies = std::array::from_fn(|_| m.made(kind::REPLY, 0));
            // Half of them on the second core.
            let workers = std::array::from_fn(|k| match k {
                // A best-effort client.
                0 => m.worker(),
                1 => m.bound(5, 2 * MS, 100 * MS),
                2 => m.bound_on(1, RESERVATION, 2 * MS, 20 * MS),
                _ => m.bound_on(k as u64 % 2, 2, MS / 2, 100 * MS),
            });
            World { m, cores: [Core::default(); 2], workers, endpoints, replies }
        }

        /// Whether a core holds thread `t`.
        fn held(&self, t: usize) -> Option<usize> {
            (0..2).find(|&c| {
                let core = &self.cores[c];
                core.current.is_some_and(|id| id.slot == t) || core.leaving.is_some_and(|(id, _)| id.slot == t)
            })
        }

        fn run_of(&self, id: ThreadId) -> Run<FakeContext> {
            Run {
                thread: id.slot,
                generation: id.generation,
                domain: self.m.rig.scheduler.domain_of(id.slot),
                root: 0,
                context: FakeContext::default(),
            }
        }

        /// Takes what was woken, which the harness holds until it is read.
        fn collect(&mut self) {
            self.m.rig.collect();
            for t in 0..crate::scheduler::MAX_THREADS {
                self.m.rig.woken(t);
            }
        }

        fn used(&self) -> Vec<u64> {
            (0..crate::scheduler::MAX_THREADS)
                .map(|t| self.m.rig.scheduler.account_of(t).totals().used)
                .collect()
        }

        /// Core `c` charges thread `id`, which it holds, what it has run
        /// since it last did: what ran before another core moved it goes to
        /// the account it ran on then, or to nobody, the rest to the one it
        /// runs on, and all of it to no more than one of each. Answers
        /// whether its budget is used up.
        fn charge(&mut self, c: usize, id: ThreadId) -> bool {
            let now = self.m.rig.world.now();
            let ns = now - self.cores[c].since;
            self.cores[c].since = now;
            let t = id.slot;
            let account = self.m.rig.scheduler.runs_on(t);
            let budgeted = {
                let s = &self.m.rig.scheduler;
                (s.runner(account) == t || s.has_lent(t))
                    && s.account_of(account).has_budget()
                    && !s.is_unhomed(t)
            };
            let owed = self.m.rig.scheduler.owed_of(t, now);
            let before = self.used();
            self.m.rig.world.set_core(c);
            let next = self.m.rig.scheduler.charge(id, now, ns);
            self.m.rig.world.set_core(0);
            let after = self.used();
            let mut expected = vec![0; before.len()];
            let mut own = ns;
            if let Some((age, earlier)) = owed
                && ns != 0
            {
                own = ns.min(age);
                if let Some(earlier) = earlier
                    && own < ns
                    && self.m.rig.scheduler.account_of(earlier).has_budget()
                {
                    saw(SPLIT);
                    expected[earlier] += ns - own;
                }
            }
            if budgeted {
                expected[account] += own;
            }
            for k in 0..before.len() {
                assert_eq!(after[k] - before[k], expected[k], "account {k}, run by {t} on {account}");
            }
            next <= now
        }

        /// The thread core `c` runs, if any, is charged.
        fn trap(&mut self, c: usize) -> bool {
            match self.cores[c].current {
                Some(id) => self.charge(c, id),
                None => false,
            }
        }

        /// Core `c` gives up the thread it runs, to its queue.
        fn preempt(&mut self, c: usize) {
            self.trap(c);
            let Some(id) = self.cores[c].current.take() else {
                return;
            };
            let run = self.run_of(id);
            self.m.rig.world.set_core(c);
            if self.m.rig.scheduler.let_go(run) {
                let loans = self.loans();
                if let Yielded::Throttled = self.m.rig.scheduler.yielded(id, c) {
                    saw(EXPIRED);
                }
                if self.loans() < loans {
                    saw(RAN_OUT);
                }
            }
            self.m.rig.world.set_core(0);
            self.collect();
        }

        fn loans(&self) -> usize {
            (0..crate::scheduler::MAX_THREADS)
                .filter(|&t| self.m.rig.scheduler.runs_on(t) != t)
                .count()
        }

        fn park(&mut self, c: usize) {
            let Some((id, switched)) = self.cores[c].leaving else {
                return;
            };
            // What it ran in the kernel since its trap.
            if !switched {
                self.charge(c, id);
            }
            self.cores[c].leaving = None;
            self.m.rig.world.set_core(c);
            if switched {
                self.m.rig.scheduler.let_go_switched(id, c, None);
            } else if let Some(run) = self.m.rig.scheduler.park(id) {
                saw(WOKEN_BEFORE_PARKED);
                assert!(self.cores[c].current.is_none());
                self.cores[c].current = Some(run.id());
                // The core ranks what it goes on with, as `check_placement`
                // does, and it is off no queue that would have told it.
                let s = &self.m.rig.scheduler;
                let account = s.account_of(s.runs_on(run.thread));
                if account.has_budget() && !s.is_unhomed(run.thread) {
                    assert_eq!(s.published_deadline(run.thread), account.deadline(), "thread {}", run.thread);
                    assert!(!account.is_blocked(), "thread {}", run.thread);
                }
            }
            self.m.rig.world.set_core(0);
            self.collect();
        }

        /// Core `c`, if it can, takes worker `who` to run.
        fn dispatch(&mut self, c: usize, who: usize) -> bool {
            self.park(c);
            let w = self.workers[who];
            let s = &self.m.rig.scheduler;
            if self.cores[c].current.is_some()
                || self.held(w.t).is_some()
                || s.placement(w.t).core.is_some_and(|home| home != c)
                || !s.alive(w.t)
                || s.state(w.t) != State::Ready
                || s.account_of(s.runs_on(w.t)).is_throttled()
            {
                return false;
            }
            let id = self.m.id(w);
            self.m.rig.world.take_run(id);
            self.m.rig.world.set_core(c);
            let admitted = self.m.rig.scheduler.admit(id, c).is_some();
            self.m.rig.world.set_core(0);
            if admitted {
                self.cores[c].current = Some(id);
                self.cores[c].since = self.m.rig.world.now();
            }
            self.collect();
            admitted
        }

        /// The core that runs worker `who`, which is made to if one can.
        fn running(&mut self, who: usize) -> Option<usize> {
            let w = self.workers[who];
            let is = |core: &Core| core.current.is_some_and(|id| id.slot == w.t);
            if let Some(c) = (0..2).find(|&c| is(&self.cores[c])) {
                self.park(c);
                return Some(c);
            }
            let c = self.m.rig.scheduler.placement(w.t).core.unwrap_or(who % 2);
            self.park(c);
            if self.cores[c].current.is_some() && !is(&self.cores[c]) {
                self.preempt(c);
            }
            if self.cores[c].current.is_none() {
                self.dispatch(c, who);
            }
            is(&self.cores[c]).then_some(c)
        }

        /// Worker `who` makes a system call, if it can be made to run.
        fn syscall(&mut self, who: usize, number: u64, args: [u64; 8]) {
            let Some(c) = self.running(who) else {
                return;
            };
            self.trap(c);
            let id = self.cores[c].current.expect("running");
            let lent = self.loans();
            self.m.rig.world.set_core(c);
            let after = self.m.rig.scheduler.finish(id, FakeContext::default(), Event::Syscall { number, args }, c);
            self.m.rig.world.set_core(0);
            match after {
                After::Continue(_) => {
                    if self.m.rig.scheduler.retimed(id.slot) {
                        self.charge(c, id);
                    }
                }
                After::Stop => {
                    self.cores[c].current = None;
                    self.cores[c].leaving = Some((id, false));
                }
                After::Switch(next) => {
                    saw(SWITCHED);
                    self.cores[c].current = Some(next.id());
                    self.cores[c].leaving = Some((id, true));
                }
                After::Work(..) => panic!("work for {number}"),
            }
            if self.loans() > lent && (0..2).any(|other| other != c && self.cores[other].current.is_some()) {
                saw(LENT_ACROSS);
            }
            self.collect();
        }

        fn advance(&mut self, ns: u64, c: usize) {
            self.park(c);
            self.m.rig.world.advance(ns);
            // The core whose timer it is traps, and then looks at what is due.
            self.trap(c);
            self.m.rig.world.set_core(c);
            self.m.rig.advance(0);
            let now = self.m.rig.world.now();
            self.m.rig.scheduler.replenish(c, now);
            self.m.rig.scheduler.replenish(1 - c, now);
            self.m.rig.world.set_core(0);
            self.collect();
        }

        fn interrupt(&mut self, c: usize, preempt: bool) {
            self.park(c);
            let Some(id) = self.cores[c].current else {
                return;
            };
            let expired = self.trap(c);
            self.m.rig.scheduler.retimed(id.slot);
            let moved = self.m.rig.scheduler.placement(id.slot).core.is_some_and(|home| home != c);
            if expired || moved || preempt {
                self.preempt(c);
            } else {
                self.m.rig.world.set_core(c);
                if !self.m.rig.scheduler.interrupted(id) {
                    self.cores[c].current = None;
                }
                self.m.rig.world.set_core(0);
                self.collect();
            }
        }

        /// A call by the manager, from core 0.
        fn manage(&mut self, number: u64, args: [u64; 8]) -> Outcome {
            self.park(0);
            self.trap(0);
            let p = self.m.p;
            let outcome = self.m.rig.call8(p, number, args);
            self.collect();
            outcome
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::Call { who, endpoint, deadline } => {
                    let deadline = if deadline == 0 { NEVER } else { self.m.rig.world.now() + deadline * MS };
                    let e = self.endpoints[endpoint];
                    self.syscall(who, call::CALL, [e, 7, NONE, deadline, 1, 0, 0, 0]);
                }
                Op::Nest { who } => {
                    let e = self.endpoints[1];
                    self.syscall(CLIENTS + who, call::CALL, [e, 7, NONE, NEVER, 1, 0, 0, 0]);
                }
                Op::Receive { who, plain } => {
                    let e = self.endpoints[if plain { 2 } else { usize::from(who >= FIRST) }];
                    let r = self.replies[who];
                    self.syscall(CLIENTS + who, call::RECEIVE, [e | r << 16, 0, NONE, NEVER, 0, 0, 0, 0]);
                }
                Op::Reply { who, object } => {
                    let r = self.replies[object];
                    self.syscall(who, call::REPLY, [r, 9, NONE, 0, 5, 0, 0, 0]);
                }
                Op::ReplyReceive { who, object, plain } => {
                    let e = self.endpoints[if plain { 2 } else { usize::from(who >= FIRST) }];
                    let r = self.replies[object];
                    self.syscall(CLIENTS + who, call::REPLY_RECEIVE, [e | r << 16, 9, NONE, NEVER, 0, 0, 0, 0]);
                }
                Op::Advance { tenths, core } => self.advance(tenths * MS / 10, core),
                Op::Tick { tenths } => self.m.rig.world.advance(tenths * MS / 10),
                Op::Interrupt { core, preempt } => self.interrupt(core, preempt),
                Op::Park { core } => self.park(core),
                Op::Dispatch { core, pick } => {
                    for k in 0..WORKERS {
                        if self.dispatch(core, (pick + k) % WORKERS) {
                            break;
                        }
                    }
                }
                Op::DeleteReply { object } => {
                    let r = self.replies[object];
                    assert_eq!(self.manage(call::DELETE, [r, 0, 0, 0, 0, 0, 0, 0]), OK);
                    self.replies[object] = self.m.made(kind::REPLY, 0);
                }
                Op::Stop { who } => {
                    let w = self.workers[who];
                    let id = self.m.id(w);
                    // A core yet to park it does.
                    if let Some(c) = self.held(w.t)
                        && self.cores[c].leaving.is_some_and(|(left, _)| left == id)
                    {
                        self.park(c);
                    }
                    self.park(0);
                    let held = self.held(w.t);
                    self.trap(0);
                    let p = self.m.p;
                    let outcome = self.m.rig.call8(p, call::THREAD_STOP, [w.cap, 0, 0, 0, 0, 0, 0, 0]);
                    // A core that holds it is told, lets it go, and it ends.
                    if outcome == Outcome::Blocked {
                        let c = held.expect("held by a core");
                        self.trap(c);
                        self.cores[c].current = None;
                        let run = self.run_of(id);
                        self.m.rig.world.set_core(c);
                        assert!(!self.m.rig.scheduler.let_go(run));
                        self.m.rig.world.set_core(0);
                        self.m.rig.collect();
                        assert!(self.m.rig.woken(p).is_some(), "the stopper");
                    } else {
                        assert_eq!(outcome, OK);
                        if let Some(c) = held {
                            self.cores[c].current = None;
                        }
                    }
                    self.collect();
                    if let Some(context) = w.context {
                        self.manage(call::DELETE, [context, 0, 0, 0, 0, 0, 0, 0]);
                    }
                    self.manage(call::DELETE, [w.cap, 0, 0, 0, 0, 0, 0, 0]);
                    let new = self.m.worker();
                    self.collect();
                    self.workers[who] = new;
                }
                Op::Unbind { who } => {
                    if let Some(context) = self.workers[who].context {
                        self.manage(call::CONTEXT_BIND, [context, NONE, 0, 0, 0, 0, 0, 0]);
                    }
                }
                Op::Numbers { who, level, budget, core } => {
                    if let Some(context) = self.workers[who].context {
                        // 0 is a reservation; refused when the core is full.
                        let level = [RESERVATION, 2, 6][level as usize];
                        self.manage(call::CONTEXT_SET, [context, level, core, budget * MS / 4, 100 * MS, 0, 0, 0]);
                    }
                }
                Op::DeleteContext { who } => {
                    if let Some(context) = self.workers[who].context.take() {
                        assert_eq!(self.manage(call::DELETE, [context, 0, 0, 0, 0, 0, 0, 0]), OK);
                    }
                }
                Op::Bind { who } => {
                    let w = self.workers[who];
                    let context = match w.context {
                        Some(context) => context,
                        None => {
                            let context = self.m.made(kind::CONTEXT, 0);
                            if self.m.set(context, 2, MS / 2, 100 * MS) != OK {
                                self.manage(call::DELETE, [context, 0, 0, 0, 0, 0, 0, 0]);
                                return;
                            }
                            self.workers[who].context = Some(context);
                            context
                        }
                    };
                    self.manage(call::CONTEXT_BIND, [context, w.cap, 0, 0, 0, 0, 0, 0]);
                }
            }
        }

        fn check(&self) {
            self.m.rig.scheduler.check_loans();
            self.m.rig.check();
        }

        /// Takes every server's answer away: whoever waits is answered or
        /// waits on an endpoint, and no loan is left.
        fn end(mut self) {
            for k in 0..SERVERS {
                self.apply(Op::DeleteReply { object: k });
                self.check();
            }
            for k in 0..WORKERS {
                self.apply(Op::Stop { who: k });
                self.check();
            }
            for w in self.workers {
                assert_eq!(self.m.on(w), w.t);
                assert_eq!(self.m.rig.scheduler.lent_to(w.t), None);
            }
        }
    }

    pub fn play(ops: &[Op]) {
        let mut world = World::new();
        for &op in ops {
            world.apply(op);
            world.check();
        }
        world.end();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 1 } else { 128 }))]

        /// Two cores that hold their threads while the other acts, take
        /// interrupts late and park late. Whatever calls, answers and takes
        /// things away, in whatever order: each nanosecond charged goes to one
        /// account, the loans stay whole and the waits stay sound.
        #[test]
        fn random_calls_answers_and_ends_keep_the_loans_whole(
            // Fewer under Miri, where one case of the full length ran for more
            // than 14 minutes without ending.
            ops in prop::collection::vec(op(), 1..if cfg!(miri) { 40 } else { 300 }),
        ) {
            play(&ops);
            if std::env::var_os("DONATION_SEEN").is_some() {
                std::println!("seen {:?}", SEEN.each_ref().map(|n| n.load(Relaxed)));
            }
        }
    }
}

/// With a server really running, on either core.
pub(super) mod two_cores {
    use super::*;
    use crate::fake::Fake;
    use crate::scheduler::{Scheduler, ThreadId};

    const US: u64 = 1_000;

    impl Machine {
        /// As `set`, on `core`.
        pub(super) fn set_on(&mut self, context: u64, core: u64, level: u64, budget: u64, period: u64) -> Outcome {
            let p = self.p;
            self.rig.call8(p, call::CONTEXT_SET, [context, level, core, budget, period, 0, 0, 0])
        }

        /// A worker on a context of its own on `core`.
        pub(super) fn bound_on(&mut self, core: u64, level: u64, budget: u64, period: u64) -> Worker {
            let mut worker = self.worker();
            let context = self.made(kind::CONTEXT, 0);
            assert_eq!(self.set_on(context, core, level, budget, period), OK);
            let p = self.p;
            self.rig.ok(p, call::CONTEXT_BIND, [context, worker.cap, 0, 0]);
            worker.context = Some(context);
            worker
        }

        /// A core takes `w`, ready, and runs it.
        fn takes(&mut self, w: Worker, core: usize) {
            let id = self.id(w);
            self.rig.world.take_run(id);
            assert!(self.rig.scheduler.admit(id, core).is_some());
        }

        /// `core` charges `w`, which it runs, the `ns` that end now.
        fn charges(&mut self, w: Worker, core: usize, ns: u64) {
            let (id, now) = (self.id(w), self.rig.world.now());
            self.rig.world.set_core(core);
            self.rig.scheduler.charge(id, now, ns);
            self.rig.world.set_core(0);
        }

        /// Whatever `w` does next, on `core`.
        fn on_core<R>(&mut self, core: usize, f: impl FnOnce(&mut Machine) -> R) -> R {
            self.rig.core = core;
            let result = f(self);
            self.rig.core = 0;
            self.rig.world.set_core(0);
            result
        }

        fn used(&self, w: Worker) -> u64 {
            self.rig.scheduler.account_of(w.t).totals().used
        }

        fn left(&self, w: Worker) -> u64 {
            self.rig.scheduler.account_of(w.t).left()
        }

        fn misses(&self, w: Worker) -> u64 {
            self.rig.scheduler.account_of(w.t).totals().misses
        }

        fn stop(&mut self, w: Worker) {
            let p = self.p;
            assert_eq!(self.rig.call(p, call::THREAD_STOP, [w.cap, 0, 0, 0]), OK);
        }
    }

    /// A server with a home on core 1, running there, that serves as best
    /// effort a caller with no context.
    fn unhomed(deadline_in: u64) -> (Machine, Worker, Worker, u64) {
        let (mut m, _) = Machine::new();
        let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
        let s = m.bound_on(1, 2, MS / 2, 10 * MS);
        assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
        let c = m.worker();
        let deadline = if deadline_in == NEVER { NEVER } else { m.rig.world.now() + deadline_in };
        assert_eq!(m.call(c, endpoint, deadline), Outcome::Blocked);
        m.rig.woken(s.t).expect("the server has the call");
        assert!(m.rig.scheduler.is_unhomed(s.t));
        m.takes(s, 1);
        (m, c, s, reply)
    }

    /// M1: what a server ran as best effort on another core is not its home's
    /// when its caller's deadline, seen here, sends it home.
    #[test]
    fn a_deadline_seen_on_another_core_charges_the_home_nothing_for_before() {
        let (mut m, c, s, _) = unhomed(1000 * MS);
        let had = m.used(s);
        m.rig.advance(1000 * MS);
        assert_eq!(m.answered(c), status::TIMED_OUT);
        m.charges(s, 1, 1000 * MS);
        assert_eq!(m.used(s), had);
        assert_eq!(m.rig.scheduler.account_of(s.t).owed(), 0);
        m.rig.check();
    }

    #[test]
    fn an_answer_from_another_core_charges_the_home_nothing_for_before() {
        let (mut m, c, s, reply) = unhomed(NEVER);
        let other = m.worker();
        let had = m.used(s);
        m.rig.world.advance(100 * MS);
        assert_eq!(m.reply(other, reply), OK);
        assert_eq!(m.answered(c), status::OK);
        m.charges(s, 1, 100 * MS);
        assert_eq!(m.used(s), had);
        assert_eq!(m.rig.scheduler.account_of(s.t).owed(), 0);
        m.rig.check();
    }

    /// S1: what the caller's core charges after it has lent is the caller's.
    #[test]
    fn the_callers_time_inside_call_is_charged_to_it() {
        let (mut m, _) = Machine::new();
        let (c, s, _, _) = m.lent();
        let (had, home) = (m.used(c), m.used(s));
        m.rig.world.advance(7 * US);
        m.charges(c, 0, 7 * US);
        assert_eq!((m.used(c), m.used(s)), (had + 7 * US, home));
    }

    /// S1, the other way: a call that reaches a server before its core has
    /// parked it is not charged the end of the server's own `RECEIVE`.
    #[test]
    fn a_receive_still_ending_on_another_core_is_not_charged_to_the_caller() {
        let (mut m, _) = Machine::new();
        let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
        let c = m.bound(5, 2 * MS, 100 * MS);
        let s = m.bound_on(1, 2, MS / 2, 10 * MS);
        m.takes(s, 1);
        let id = m.id(s);
        let number = call::RECEIVE;
        let args = [endpoint | reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
        m.rig.world.set_core(1);
        let context = FakeContext::default();
        let after = m.rig.scheduler.finish(id, context, crate::scheduler::Event::Syscall { number, args }, 1);
        assert!(matches!(after, crate::scheduler::After::Stop));
        m.rig.world.set_core(0);
        let had = m.used(c);
        assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
        // 100 us on, the server's core charges its last 150.
        m.rig.world.advance(100 * US);
        m.charges(s, 1, 150 * US);
        assert_eq!(m.used(c), had + 100 * US);
    }

    /// S2: a server that ends answers `GONE`, whatever became of the loan.
    #[test]
    fn a_server_that_ends_after_its_loan_was_withdrawn_answers_gone() {
        let (mut m, _) = Machine::new();
        let (c, s, _, _) = m.lent();
        assert_eq!(m.set(c.context.unwrap(), RESERVATION, 2 * MS, 100 * MS), OK);
        m.at_home(s);
        m.stop(s);
        assert_eq!(m.rig.woken(c.t).map(|a| a[0]), Some(status::GONE));
        m.rig.check();
    }

    #[test]
    fn a_server_that_ends_serving_a_caller_with_no_context_answers_gone() {
        let (mut m, c, s, _) = unhomed(NEVER);
        let id = m.id(s);
        m.rig.world.set_core(1);
        m.rig.scheduler.yielded(id, 1);
        m.rig.world.set_core(0);
        let p = m.p;
        if m.rig.call(p, call::THREAD_STOP, [s.cap, 0, 0, 0]) == Outcome::Blocked {
            let run = Run { thread: s.t, generation: id.generation, domain: m.rig.scheduler.domain_of(s.t), root: 0, context: FakeContext::default() };
            m.rig.world.set_core(1);
            assert!(!m.rig.scheduler.let_go(run));
            m.rig.world.set_core(0);
            m.rig.collect();
        }
        assert_eq!(m.rig.woken(c.t).map(|a| a[0]), Some(status::GONE));
        m.rig.check();
    }

    #[test]
    fn a_server_that_ends_after_it_received_again_leaves_the_caller_waiting() {
        let (mut m, _) = Machine::new();
        let (c, s, endpoint, reply) = m.lent();
        let spare = m.made(kind::REPLY, 0);
        let _ = reply;
        assert_eq!(m.receive(s, endpoint, spare), Outcome::Blocked);
        m.stop(s);
        assert!(!m.rig.is_woken(c.t));
        m.rig.check();
    }

    /// The same reply object, bound to the same caller by a later call to
    /// another server, is not the first server's to answer for.
    #[test]
    fn a_server_that_ends_does_not_answer_a_later_call_of_the_same_caller() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        assert_eq!(m.set(c.context.unwrap(), RESERVATION, 2 * MS, 100 * MS), OK);
        let other = m.worker();
        assert_eq!(m.reply(other, reply), OK);
        m.rig.woken(c.t).unwrap();
        let plain = m.made(kind::ENDPOINT, 0);
        let t = m.worker();
        assert_eq!(m.receive(t, plain, reply), Outcome::Blocked);
        assert_eq!(m.call(c, plain, NEVER), Outcome::Blocked);
        m.rig.woken(t.t).unwrap();
        m.stop(s);
        assert!(!m.rig.is_woken(c.t));
        m.rig.check();
    }

    /// S3: a domain made where one with a higher ceiling was starts with 0.
    #[test]
    fn a_domain_made_in_a_used_slot_is_capped_by_its_own_ceiling() {
        let (mut m, _) = Machine::new();
        m.rig.scheduler.cap_what_is_lent();
        let endpoint = m.donating();
        let c = m.bound(5, 2 * MS, 100 * MS);
        let p = m.p;
        let first = m.rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        m.rig.ok(p, call::DOMAIN_CEILING, [first, 8, 100_000, 0]);
        let slot = |m: &Machine, capability| m.rig.scheduler.capability_of(m.rig.domain(m.p), capability);
        let _ = slot;
        m.rig.ok(p, call::DOMAIN_END, [first, 0, 0, 0]);
        m.rig.ok(p, call::DELETE, [first, 0, 0, 0]);
        let domain = m.rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        m.rig.ok(p, call::DOMAIN_GIVE, [domain, endpoint, 1, crate::cap::rights::RECEIVE]);
        m.rig.ok(p, call::DOMAIN_GIVE, [domain, B, 0, crate::cap::rights::SPEND]);
        let cap = m.rig.ok(p, call::THREAD_CREATE, [B, domain, 0, 0])[1];
        let object = m.rig.object_in(p, cap).unwrap();
        let t = match m.rig.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        let home = m.made(kind::CONTEXT, 0);
        assert_eq!(m.set(home, RESERVATION, MS / 2, 100 * MS), OK);
        m.rig.ok(p, call::CONTEXT_BIND, [home, cap, 0, 0]);
        m.rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let id = m.rig.scheduler.id(t);
        assert!(m.rig.world.take_run(id).is_some());
        let s = Worker { t, cap, context: Some(home) };
        m.rig.ok(s.t, call::CREATE, [0, kind::REPLY, 2, 0]);
        assert_eq!(m.receive(s, 1, 2), Outcome::Blocked);
        assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
        m.rig.woken(s.t).unwrap();
        assert_eq!((m.on(s), m.level(s)), (c.t, 0));
    }

    /// A caller and its server running on the caller's context on core 1.
    fn serving_on_core_1() -> (Machine, Worker, Worker, u64) {
        let (mut m, _) = Machine::new();
        let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
        let c = m.bound_on(1, RESERVATION, 2 * MS, 100 * MS);
        let s = m.bound_on(0, RESERVATION, MS / 2, 100 * MS);
        assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
        m.takes(c, 1);
        assert_eq!(m.on_core(1, |m| m.call(c, endpoint, NEVER)), Outcome::Blocked);
        m.rig.woken(s.t).unwrap();
        m.takes(s, 1);
        assert_eq!(m.on(s), c.t);
        (m, c, s, reply)
    }

    /// S5: another thread's answer, from another core, costs the caller what
    /// its server ran and no more.
    #[test]
    fn an_answer_from_another_core_costs_the_caller_what_was_run() {
        let (mut m, c, s, reply) = serving_on_core_1();
        let other = m.worker();
        let (had, left, home) = (m.used(c), m.left(c), m.used(s));
        m.rig.world.advance(100 * US);
        m.charges(s, 1, 100 * US);
        m.rig.world.advance(10 * US);
        m.rig.world.take_reschedules();
        assert_eq!(m.reply(other, reply), OK);
        assert_eq!(m.answered(c), status::OK);
        assert!(m.rig.world.take_reschedules().contains(&1), "the server's core is told");
        // It runs 5 us more before it hears: its own.
        m.rig.world.advance(5 * US);
        m.charges(s, 1, 15 * US);
        assert_eq!((m.used(c), m.left(c)), (had + 110 * US, left - 110 * US));
        assert_eq!(m.used(s), home + 5 * US);
        m.rig.check();
    }

    const PERIODS: u64 = 350 * MS;

    #[test]
    fn a_home_nobody_is_on_misses_no_period() {
        let (mut m, _) = Machine::new();
        let (_, s, _, reply) = m.lent();
        let had = m.misses(s);
        m.rig.advance(PERIODS);
        assert_eq!(m.reply(s, reply), OK);
        assert_eq!(m.misses(s), had);
    }

    #[test]
    fn a_caller_whose_budget_ran_out_on_a_server_misses_no_period_waiting() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        m.run(s, 2 * MS);
        let id = m.id(s);
        let run = Run { thread: s.t, generation: id.generation, domain: m.rig.domain(s.t), root: 0, context: FakeContext::default() };
        assert!(m.rig.scheduler.let_go(run));
        assert!(matches!(m.rig.scheduler.yielded(id, 0), Yielded::Queue { .. }));
        m.at_home(s);
        let had = m.misses(c);
        m.rig.advance(PERIODS);
        m.rig.check();
        assert_eq!(m.reply(s, reply), OK);
        assert_eq!(m.answered(c), status::OK);
        assert_eq!(m.misses(c), had);
    }

    #[test]
    fn a_caller_whose_server_received_again_misses_no_period_waiting() {
        let (mut m, _) = Machine::new();
        let (c, s, endpoint, reply) = m.lent();
        let spare = m.made(kind::REPLY, 0);
        assert_eq!(m.receive(s, endpoint, spare), Outcome::Blocked);
        let had = m.misses(c);
        m.rig.advance(PERIODS);
        m.rig.scheduler.check_loans();
        let other = m.worker();
        assert_eq!(m.reply(other, reply), OK);
        assert_eq!(m.answered(c), status::OK);
        assert_eq!(m.misses(c), had);
    }

    /// What the server's core ran of a loan and had not charged is charged to
    /// the caller's account even if its context is unbound before it does:
    /// all that was left of it.
    #[test]
    fn a_context_taken_from_a_caller_counts_what_another_core_has_not_charged() {
        for answered_first in [false, true] {
            let (mut m, c, _, reply) = serving_on_core_1();
            let (context, p) = (c.context.unwrap(), m.p);
            if answered_first {
                let other = m.worker();
                assert_eq!(m.reply(other, reply), OK);
                m.answered(c);
            }
            m.rig.ok(p, call::CONTEXT_BIND, [context, NONE, 0, 0]);
            m.rig.ok(p, call::CONTEXT_BIND, [context, c.cap, 0, 0]);
            assert_eq!(m.left(c), 0, "answered first: {answered_first}");
        }
    }

    /// New numbers for a context whose thread waits while its server runs on
    /// another core: what that core has not charged is not known, as for a
    /// thread that runs there itself.
    #[test]
    fn new_numbers_for_a_context_served_elsewhere_wait_out_the_period() {
        let (mut m, c, _, _) = serving_on_core_1();
        // The caller itself is off its core.
        let id = m.id(c);
        m.rig.world.set_core(1);
        let _ = m.rig.scheduler.park(id);
        m.rig.world.set_core(0);
        m.rig.world.advance(MS);
        assert_eq!(m.set_on(c.context.unwrap(), 1, RESERVATION, MS, 100 * MS), OK);
        assert_eq!(m.left(c), 0);
    }

    #[test]
    fn a_call_queued_on_one_core_sends_no_server_of_another_home() {
        let (mut m, _) = Machine::new();
        let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
        let s = m.bound_on(0, 2, MS / 2, 10 * MS);
        assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
        let c = m.worker();
        assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
        m.rig.woken(s.t).unwrap();
        m.takes(s, 1);
        let d = m.bound(5, 2 * MS, 100 * MS);
        assert_eq!(m.call(d, endpoint, NEVER), Outcome::Blocked);
        assert!(m.rig.scheduler.is_unhomed(s.t));
    }

    #[test]
    fn a_server_whose_budget_changes_hands_is_looked_at_again() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = {
            let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
            let c = m.bound(5, 2 * MS, 100 * MS);
            let s = m.bound(2, MS / 2, 100 * MS);
            assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
            assert!(!m.rig.scheduler.retimed(s.t));
            assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
            (c, s, endpoint, reply)
        };
        assert!(m.rig.scheduler.retimed(s.t), "lent");
        let other = m.worker();
        m.rig.woken(s.t).unwrap();
        assert_eq!(m.reply(other, reply), OK);
        assert_eq!(m.answered(c), status::OK);
        assert!(m.rig.scheduler.retimed(s.t), "taken back");
    }

    /// A lent server's `REPLY_RECEIVE` on a plain endpoint, its caller parked
    /// on the same core: the loan is ended as by any other answer.
    #[test]
    fn the_fast_reply_of_a_lent_server_gives_the_loan_back() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        let plain = m.made(kind::ENDPOINT, 0);
        assert_eq!(
            m.rig.call8(s.t, call::REPLY_RECEIVE, [plain | reply << 16, 9, NONE, NEVER, 0, 0, 0, 0]),
            Outcome::Blocked
        );
        m.rig.collect();
        assert_eq!(m.answered(c), status::OK);
        m.rig.scheduler.check_loans();
        assert_eq!(m.on(s), s.t);
    }


    /// A core reads the time and then charges: what another core moved in
    /// between is still the account's it ran on, all of it.
    #[test]
    fn a_time_read_before_the_loan_went_back_is_the_callers() {
        let (mut m, c, s, reply) = serving_on_core_1();
        let other = m.worker();
        let (had, home) = (m.used(c), m.used(s));
        m.rig.world.advance(100 * US);
        let read = m.rig.world.now();
        m.rig.world.advance(US);
        assert_eq!(m.reply(other, reply), OK);
        let id = m.id(s);
        m.rig.world.set_core(1);
        m.rig.scheduler.charge(id, read, 100 * US);
        m.rig.world.set_core(0);
        assert_eq!((m.used(c), m.used(s)), (had + 100 * US, home));
    }


    impl Machine {
        /// `u` answers on `reply` and receives on `plain`, in one call.
        fn reply_receive(&mut self, u: Worker, plain: u64, reply: u64) -> Outcome {
            let args = [plain | reply << 16, 9, NONE, NEVER, 0, 0, 0, 0];
            self.rig.call8(u.t, call::REPLY_RECEIVE, args)
        }
    }

    /// The same, answered by another thread of the domain, which holds no
    /// loan and has taken no call.
    #[test]
    fn the_fast_reply_of_another_thread_gives_the_loan_back() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        let plain = m.made(kind::ENDPOINT, 0);
        let u = m.server();
        assert_eq!(m.reply_receive(u, plain, reply), Outcome::Blocked);
        m.rig.collect();
        assert_eq!(m.answered(c), status::OK);
        m.rig.scheduler.check_loans();
        assert_eq!(m.on(s), s.t);
    }

    /// Such an answer, after the loan was withdrawn, ends the call: the server
    /// that took it has nothing to answer for when it ends, though the caller
    /// waits for another answer by then.
    #[test]
    fn the_fast_reply_of_another_thread_ends_the_call() {
        let (mut m, _) = Machine::new();
        let (c, s, _, reply) = m.lent();
        assert_eq!(m.set(c.context.unwrap(), RESERVATION, 2 * MS, 100 * MS), OK);
        let plain = m.made(kind::ENDPOINT, 0);
        let u = m.server();
        let fast = m.rig.scheduler.fast_replies();
        assert_eq!(m.reply_receive(u, plain, reply), Outcome::Blocked);
        m.rig.collect();
        assert_eq!(m.answered(c), status::OK);
        assert_eq!(m.rig.scheduler.fast_replies(), fast + 1, "the case this is about");
        let other = m.made(kind::ENDPOINT, 0);
        let (t, spare) = (m.server(), m.made(kind::REPLY, 0));
        assert_eq!(m.receive(t, other, spare), Outcome::Blocked);
        assert_eq!(m.call(c, other, NEVER), Outcome::Blocked);
        m.stop(s);
        assert!(!m.rig.is_woken(c.t));
        m.rig.check();
    }

    /// A server that answers an older reply object and receives again, in one
    /// call, has received again: the donated call it took meanwhile is no
    /// longer its own to answer for.
    #[test]
    fn a_server_that_received_again_by_the_combined_call_answers_for_nothing_older() {
        let (mut m, _) = Machine::new();
        let (plain, older) = (m.made(kind::ENDPOINT, 0), m.made(kind::REPLY, 0));
        let (endpoint, reply) = (m.donating(), m.made(kind::REPLY, 0));
        let s = m.server();
        let d = m.bound(5, MS / 2, 100 * MS);
        assert_eq!(m.receive(s, plain, older), Outcome::Blocked);
        assert_eq!(m.call(d, plain, NEVER), Outcome::Blocked);
        m.rig.woken(s.t).unwrap();
        let c = m.bound(5, MS / 2, 100 * MS);
        assert_eq!(m.receive(s, endpoint, reply), Outcome::Blocked);
        assert_eq!(m.call(c, endpoint, NEVER), Outcome::Blocked);
        m.rig.woken(s.t).unwrap();
        assert_eq!(m.set(c.context.unwrap(), RESERVATION, MS / 2, 100 * MS), OK);
        assert_eq!(m.reply_receive(s, plain, older), Outcome::Blocked);
        m.rig.collect();
        assert_eq!(m.answered(d), status::OK);
        m.stop(s);
        assert!(!m.rig.is_woken(c.t));
        m.rig.check();
    }


    /// A system call made as `core` would, while another is in the middle of
    /// a step: straight to the scheduler, which only the harness wraps.
    fn elsewhere(s: &Scheduler<Fake>, id: ThreadId, core: usize, number: u64, args: [u64; 8]) {
        let event = crate::scheduler::Event::Syscall { number, args };
        match s.finish(id, FakeContext::default(), event, core) {
            crate::scheduler::After::Stop => assert!(s.park(id).is_none()),
            crate::scheduler::After::Continue(context) => {
                assert_eq!(context.result.expect("answered")[0], status::OK, "call {number}");
            }
            _ => panic!("call {number}"),
        }
    }

    /// A budget running out sends a chain home: a middle server that another
    /// core has answered meanwhile, and that has taken a new call on a loan,
    /// keeps that loan.
    #[test]
    fn a_chain_going_home_leaves_alone_a_middle_server_that_went_on() {
        let (mut m, _) = Machine::new();
        let [first, second, third] = [m.donating(), m.donating(), m.donating()];
        let [r1, r2, r3] = [(); 3].map(|()| m.made(kind::REPLY, 0));
        let a = m.bound(5, 2 * MS, 100 * MS);
        let (b, c) = (m.server(), m.server());
        let d = m.bound(6, MS / 2, 100 * MS);
        let u = m.worker();
        assert_eq!(m.receive(b, first, r1), Outcome::Blocked);
        assert_eq!(m.receive(c, second, r2), Outcome::Blocked);
        assert_eq!(m.call(a, first, NEVER), Outcome::Blocked);
        m.rig.woken(b.t).unwrap();
        assert_eq!(m.call(b, second, NEVER), Outcome::Blocked);
        m.rig.woken(c.t).unwrap();
        assert_eq!(m.call(d, third, NEVER), Outcome::Blocked);
        assert_eq!((m.on(b), m.on(c)), (a.t, a.t));
        let scheduler = m.rig.scheduler.clone();
        let (u_id, b_id) = (m.id(u), m.id(b));
        crate::scheduler::donation::meanwhile::set(move || {
            elsewhere(&scheduler, u_id, 1, call::REPLY, [r2, 9, NONE, 0, 5, 0, 0, 0]);
            let receive = [third | r3 << 16, 0, NONE, NEVER, 0, 0, 0, 0];
            elsewhere(&scheduler, b_id, 1, call::RECEIVE, receive);
        });
        m.run(c, 2 * MS);
        let id = m.id(c);
        let run = Run { thread: c.t, generation: id.generation, domain: m.rig.domain(c.t), root: 0, context: FakeContext::default() };
        assert!(m.rig.scheduler.let_go(run));
        assert!(matches!(m.rig.scheduler.yielded(id, 0), Yielded::Queue { .. }));
        m.rig.collect();
        assert_eq!((m.on(b), m.level(b)), (d.t, 6));
        m.rig.scheduler.check_loans();
    }

    /// New numbers, or another core, for a context whose server still has
    /// time to charge it: nothing of the new budget comes before the next
    /// period, as if the server were still there.
    #[test]
    fn new_numbers_while_time_is_owed_wait_out_the_period() {
        for core in [0, 1] {
            let (mut m, c, s, reply) = serving_on_core_1();
            let other = m.worker();
            m.rig.world.advance(1900 * US);
            assert_eq!(m.reply(other, reply), OK);
            assert_eq!(m.answered(c), status::OK);
            let context = c.context.unwrap();
            // Another core, or on the same one other numbers.
            let budget = if core == 0 { 2 * MS } else { MS };
            assert_eq!(m.set_on(context, core, RESERVATION, budget, 100 * MS), OK);
            assert_eq!(m.left(c), 0, "core {core}");
            m.charges(s, 1, 1900 * US);
            assert_eq!(m.left(c), 0, "core {core}, charged");
        }
    }

    /// What a server ran before new numbers is weighed against them the same
    /// whether it was answered from another core before it charged or not.
    #[test]
    fn a_late_charge_after_new_numbers_counts_as_one_in_time_does() {
        let after = |answered: bool| {
            let (mut m, c, s, reply) = serving_on_core_1();
            let other = m.worker();
            m.rig.world.advance(MS);
            assert_eq!(m.set_on(c.context.unwrap(), 1, RESERVATION, MS, 100 * MS), OK);
            m.rig.world.advance(10 * US);
            if answered {
                assert_eq!(m.reply(other, reply), OK);
            }
            m.charges(s, 1, 1010 * US);
            let mut account = m.rig.scheduler.account_of(c.t);
            let owed = account.owed();
            account.roll(account.deadline());
            (owed, account.left())
        };
        assert_eq!(after(true), after(false));
    }

    /// A time that ran across a period's end, charged late, is split there as
    /// one charged in time is.
    #[test]
    fn a_late_charge_across_a_periods_end_is_split_there() {
        let (mut m, c, s, reply) = serving_on_core_1();
        let other = m.worker();
        let end = m.rig.scheduler.account_of(c.t).deadline();
        let now = m.rig.world.now();
        m.rig.world.advance(end - now + 2 * US);
        assert_eq!(m.reply(other, reply), OK);
        m.charges(s, 1, 1500 * US);
        let account = m.rig.scheduler.account_of(c.t);
        assert_eq!((account.left(), account.owed()), (2 * MS - 2 * US, 0));
    }


    /// The end of its `CALL`, charged by the caller's core after the server,
    /// on another, has blocked, does not end the account's wait: a
    /// reservation would miss its wake rule.
    #[test]
    fn the_callers_last_charge_leaves_a_waiting_servers_account_waiting() {
        let (mut m, c, s, _) = serving_on_core_1();
        let plain = m.made(kind::ENDPOINT, 0);
        assert_eq!(m.on_core(1, |m| m.call(s, plain, NEVER)), Outcome::Blocked);
        let account = |m: &Machine| m.rig.scheduler.account_of(c.t);
        assert!(account(&m).is_blocked());
        let had = m.used(c);
        m.rig.world.advance(7 * US);
        m.charges(c, 0, 7 * US);
        assert_eq!(m.used(c), had + 7 * US);
        assert!(account(&m).is_blocked());
    }


    /// A middle caller sent home by a budget running out, and answered before
    /// its core has parked it: the core goes on with it, ranked by its own
    /// account's deadline, which its wake rule has set.
    #[test]
    fn one_sent_home_and_answered_before_it_is_parked_is_ranked_as_its_own() {
        let (mut m, _) = Machine::new();
        let [first, second] = [m.donating(), m.donating()];
        let [r1, r2] = [(); 2].map(|()| m.made(kind::REPLY, 0));
        let a = m.bound(5, 2 * MS, 100 * MS);
        let b = m.bound(RESERVATION, MS / 2, 50 * MS);
        let c = m.server();
        assert_eq!(m.receive(b, first, r1), Outcome::Blocked);
        assert_eq!(m.receive(c, second, r2), Outcome::Blocked);
        assert_eq!(m.call(a, first, NEVER), Outcome::Blocked);
        m.rig.woken(b.t).unwrap();
        // `b` calls on core 0, which has yet to park it.
        let id = m.id(b);
        let number = call::CALL;
        let args = [second, 7, NONE, NEVER, 1, 0, 0, 0];
        let event = crate::scheduler::Event::Syscall { number, args };
        let after = m.rig.scheduler.finish(id, FakeContext::default(), event, 0);
        assert!(matches!(after, crate::scheduler::After::Stop));
        m.rig.collect();
        m.rig.woken(c.t).unwrap();
        // `c` runs the loan out on core 1, goes home and answers.
        m.takes(c, 1);
        m.rig.world.advance(2 * MS);
        let c_id = m.id(c);
        let now = m.rig.world.now();
        m.rig.world.set_core(1);
        m.rig.scheduler.charge(c_id, now, 2 * MS);
        let run = Run { thread: c.t, generation: c_id.generation, domain: m.rig.domain(c.t), root: 0, context: FakeContext::default() };
        assert!(m.rig.scheduler.let_go(run));
        assert!(matches!(m.rig.scheduler.yielded(c_id, 1), Yielded::Queue { .. }));
        m.takes(c, 1);
        m.rig.world.set_core(0);
        m.rig.world.advance(60 * MS);
        assert_eq!(m.on_core(1, |m| m.reply(c, r2)), OK);
        let run = m.rig.scheduler.park(id).expect("woken before it was parked");
        assert_eq!(run.thread, b.t);
        let account = m.rig.scheduler.account_of(b.t);
        assert_eq!(m.rig.scheduler.published_deadline(b.t), account.deadline());
        assert!(!account.is_blocked());
    }


    /// A band thread signalled before its core has parked it goes on at once,
    /// with what it had left of its period, or a whole budget in a later one.
    #[test]
    fn a_band_thread_woken_before_it_is_parked_goes_on_with_its_budget() {
        for (later, left) in [(0, MS), (1100 * MS, 30 * MS)] {
            let (mut m, _) = Machine::new();
            let t = m.bound_on(1, 5, 30 * MS, 1000 * MS);
            let note = m.made(kind::NOTIFICATION, 0);
            m.takes(t, 1);
            m.rig.world.advance(29 * MS);
            m.charges(t, 1, 29 * MS);
            let id = m.id(t);
            let number = call::WAIT;
            let event = crate::scheduler::Event::Syscall { number, args: [note, 0, 0, NEVER, 0, 0, 0, 0] };
            let after = m.rig.scheduler.finish(id, FakeContext::default(), event, 1);
            assert!(matches!(after, crate::scheduler::After::Stop));
            m.rig.world.advance(later);
            let p = m.p;
            m.rig.ok(p, call::SIGNAL, [note, 1, 0, 0]);
            m.rig.world.set_core(1);
            assert_eq!(m.rig.scheduler.park(id).expect("woken").thread, t.t);
            let account = m.rig.scheduler.account_of(t.t);
            assert!(!account.is_blocked());
            m.rig.world.advance(MS / 2);
            let now = m.rig.world.now();
            assert!(m.rig.scheduler.charge(id, now, MS / 2) > now, "set aside with budget left");
            assert_eq!(m.rig.scheduler.account_of(t.t).left(), left - MS / 2);
        }
    }

}
