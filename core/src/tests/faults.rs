//! Fault handlers (`docs/faults.md`): delivery, each answer, forged messages,
//! and every way a handler, or the means to answer, can be lost.

use abi::fault::reply::{END_DOMAIN, END_THREAD, RESUME};
use abi::fault::{access, kind};

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::object::Object;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, NO_SLOT, NONE, State, call, domain, info, status,
};
use crate::space::{USER_BASE, USER_END};
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const CODE: u64 = USER_BASE as u64;
const STACK_TOP: u64 = USER_BASE as u64 + (1 << 30);
/// The supervisor's slots: the endpoint faults go to and its reply object.
const EP: u64 = 0;
const REPLY: u64 = 1;
const BADGE: u64 = 0xbad;

/// The supervisor `s`, holding an endpoint and a reply object.
struct Sup {
    rig: Rig,
    s: usize,
    budget: ObjectId,
    endpoint: ObjectId,
}

/// A thread in a child of the supervisor.
#[derive(Clone, Copy)]
struct Thread {
    t: usize,
    /// The supervisor's capability to it.
    cap: u64,
}

fn sup() -> Sup {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let budget = rig.budget(900);
    let s = rig.spawn(
        &[(endpoint, rights::SEND | rights::RECEIVE | rights::GRANT)],
        budget,
    );
    assert_eq!(rig.ok(s, call::CREATE, [B, 2, 0, 0])[1], REPLY);
    Sup {
        rig,
        s,
        budget,
        endpoint,
    }
}

fn registers(ip: u64, sp: u64, address: u64) -> FakeContext {
    FakeContext {
        entry: ip as usize,
        stack: sp as usize,
        argument: address as usize,
        result: None,
    }
}

impl Sup {
    fn child(&mut self) -> u64 {
        self.rig.ok(self.s, call::DOMAIN_CREATE, [B, 0, 0, 0])[1]
    }

    fn thread(&mut self, child: u64) -> Thread {
        let cap = self.rig.ok(self.s, call::THREAD_CREATE, [B, child, 0, 0])[1];
        self.rig
            .ok(self.s, call::THREAD_START, [cap, CODE, STACK_TOP, 0]);
        let object = self.rig.object_in(self.s, cap).unwrap();
        let t = match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        let run = self
            .rig
            .world
            .take_run(self.rig.scheduler.id(t))
            .expect("queued by the start");
        assert!(self.rig.scheduler.admit(run.id(), 0).is_some());
        Thread { t, cap }
    }

    fn handle(&mut self, target: u64, endpoint: u64, badge: u64) -> Outcome {
        self.rig
            .call(self.s, call::FAULT_HANDLER, [target, endpoint, badge, 0])
    }

    /// A child with one thread whose faults come to `EP`.
    fn handled(&mut self) -> (u64, Thread) {
        let child = self.child();
        let thread = self.thread(child);
        assert_eq!(self.handle(thread.cap, EP, BADGE), Outcome::Reply(OK));
        (child, thread)
    }

    /// Thread `t` writes to `address`.
    fn write_fault(&mut self, t: usize, address: u64) -> Outcome {
        self.rig
            .fault_as(t, "write", registers(CODE + 8, STACK_TOP - 24, address))
    }

    fn receive(&mut self) -> Outcome {
        self.rig
            .call(self.s, call::RECEIVE, [EP | REPLY << 16, 0, NONE, NEVER])
    }

    /// The fault the supervisor now has: its info, badge and words.
    fn got(&mut self) -> (u64, u64, [u64; 4]) {
        let [status, info, slots, badge, w0, w1, w2, w3] = self.rig.answer(self.s);
        assert_eq!((status, slots), (status::OK, crate::scheduler::NO_SLOTS));
        (info, badge, [w0, w1, w2, w3])
    }

    fn answer(&mut self, label: u32, word: u64) -> Outcome {
        let args = [REPLY, u64::from(label), NONE, 0, word, 0, 0, 0];
        self.rig.call8(self.s, call::REPLY, args)
    }

    /// (state, threads, how) of the domain in slot `child`.
    fn info(&mut self, child: u64) -> (u64, u64, u64) {
        self.rig.ok(self.s, call::DOMAIN_INFO, [child, 0, 0, 0]);
        let [_, state, threads, how, ..] = self.rig.answer(self.s);
        (state, threads, how)
    }

    /// Where thread `t` was queued to run from with its registers as they
    /// were (a fault resumed), if it was.
    fn resumed(&mut self, t: usize) -> Option<u64> {
        let id = self.rig.scheduler.id(t);
        let run = self.rig.world.take_run(id)?;
        assert!(run.context.result.is_none(), "its registers are its own");
        assert!(self.rig.scheduler.admit(run.id(), 0).is_some());
        Some(run.context.entry as u64)
    }

    /// The cores that hold threads come back to the kernel.
    fn interrupt_all(&mut self) {
        for t in 0..crate::scheduler::MAX_THREADS {
            if t != self.s && self.rig.alive(t) {
                self.rig.scheduler.interrupted(self.rig.scheduler.id(t));
            }
        }
    }

    fn ended_by_fault(&mut self, child: u64) {
        self.interrupt_all();
        assert_eq!(self.info(child), (domain::state::ENDED, 0, domain::how::FAULT));
        self.rig.check();
    }

    /// The counters of the domain thread `t` is in.
    fn faults(&self, t: usize) -> [u64; 4] {
        let d = self.rig.domain(t);
        self.rig.scheduler.metrics().domain_faults(d)
    }
}

#[test]
fn a_fault_goes_to_a_waiting_handler_as_a_message_the_kernel_made() {
    let mut s = sup();
    let (child, thread) = s.handled();
    assert_eq!(s.receive(), Outcome::Blocked);
    assert_eq!(s.write_fault(thread.t, 0x1234), Outcome::Blocked);
    assert_eq!(
        s.rig.woken(s.s),
        Some([status::OK, info::FAULT | info::CALLED, crate::scheduler::NO_SLOTS])
    );
    let (info_word, badge, words) = s.got();
    assert_eq!(info_word, info::FAULT | info::CALLED);
    assert_eq!(badge, BADGE);
    let page = (STACK_TOP - 24) & !0xfff;
    assert_eq!(words, [kind::MEMORY, 0x1234, CODE + 8, page | access::WRITE]);
    assert!(matches!(s.rig.state(thread.t), State::Calling(_)));
    assert!(s.rig.world.queued().is_empty(), "it must not run");
    assert_eq!(s.faults(thread.t), [1, 0, 0, 0]);
    assert_eq!(s.info(child), (domain::state::RUNNING, 1, domain::how::NONE));
    s.rig.check();
}

#[test]
fn a_fault_queues_until_the_handler_receives() {
    let mut s = sup();
    let (_, thread) = s.handled();
    for (what, expected, expected_access) in [
        ("illegal", kind::ILLEGAL_INSTRUCTION, access::NONE),
        ("breakpoint", kind::BREAKPOINT, access::NONE),
        ("other", kind::OTHER, access::NONE),
        ("read", kind::MEMORY, access::READ),
        ("execute", kind::MEMORY, access::EXECUTE),
    ] {
        let context = registers(CODE, STACK_TOP, 0x5000);
        assert_eq!(s.rig.fault_as(thread.t, what, context), Outcome::Blocked);
        assert!(matches!(s.rig.state(thread.t), State::Sending(_)));
        let received = s.receive();
        assert_eq!(received, Outcome::Reply([status::OK, info::FAULT | info::CALLED, crate::scheduler::NO_SLOTS]));
        let (_, _, [k, address, ip, last]) = s.got();
        let memory = expected == kind::MEMORY;
        assert_eq!((k, ip, last & access::MASK), (expected, CODE, expected_access));
        assert_eq!(address, if memory { 0x5000 } else { 0 });
        assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
        assert_eq!(s.resumed(thread.t), Some(CODE));
    }
    assert_eq!(s.faults(thread.t), [5, 5, 0, 0]);
    s.rig.check();
}

/// A fault that the handler has taken waits for its reply object, not for the
/// endpoint: the last capability to that goes, and it is answered all the same.
#[test]
fn a_fault_already_taken_is_answered_after_the_endpoint_has_gone() {
    let mut s = sup();
    let (_, thread) = s.handled();
    s.write_fault(thread.t, 0x10);
    s.receive();
    s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
    s.rig.check();
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    s.rig.check();
}

#[test]
fn resume_runs_again_where_the_answer_says_and_only_in_program_memory() {
    let mut s = sup();
    let (_, thread) = s.handled();
    s.write_fault(thread.t, 0x10);
    s.receive();
    assert_eq!(s.answer(RESUME, CODE + 0x100), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 0x100));
    assert_eq!(s.rig.state(thread.t), State::Ready);
    // Answered already: nobody is bound.
    assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
    for bad in [1, USER_END as u64, 0xffff_8000_0000_0000] {
        let (child, thread) = s.handled();
        s.write_fault(thread.t, 0x10);
        s.receive();
        assert_eq!(s.answer(RESUME, bad), Outcome::Reply(OK));
        s.ended_by_fault(child);
        assert!(!s.rig.alive(thread.t));
    }
}

#[test]
fn a_badly_formed_answer_ends_the_domain() {
    let mut s = sup();
    let cases: [[u64; 8]; 6] = [
        [REPLY, 0, NONE, 0, 0, 0, 0, 0],
        [REPLY, 99, NONE, 0, 0, 0, 0, 0],
        [REPLY, RESUME as u64, NONE, 0, 0, 1, 0, 0],
        [REPLY, END_THREAD as u64, NONE, 0, 7, 0, 0, 0],
        [REPLY, END_DOMAIN as u64, NONE, 0, 0, 0, 0, 1],
        // Carrying a capability: the endpoint, in the first position.
        [REPLY, RESUME as u64, EP | 0xffff_ffff_ffff_0000, 0, 0, 0, 0, 0],
    ];
    for args in cases {
        let (child, thread) = s.handled();
        s.write_fault(thread.t, 0x10);
        s.receive();
        assert_eq!(s.rig.call8(s.s, call::REPLY, args), Outcome::Reply(OK), "{args:?}");
        s.ended_by_fault(child);
        assert!(s.rig.object_in(s.s, EP).is_some(), "nothing was moved");
    }
}

#[test]
fn end_thread_leaves_the_rest_and_end_domain_does_not() {
    let mut s = sup();
    let (child, a) = s.handled();
    let b = s.thread(child);
    s.write_fault(a.t, 0x10);
    s.receive();
    assert_eq!(s.answer(END_THREAD, 0), Outcome::Reply(OK));
    assert!(!s.rig.alive(a.t));
    assert_eq!(s.info(child), (domain::state::RUNNING, 1, domain::how::NONE));
    assert_eq!(s.faults(b.t), [1, 0, 1, 0]);
    // The last thread: the domain ends with it.
    assert_eq!(s.handle(b.cap, EP, 0), Outcome::Reply(OK));
    s.write_fault(b.t, 0x10);
    s.receive();
    s.answer(END_THREAD, 0);
    s.ended_by_fault(child);

    let (child, a) = s.handled();
    let b = s.thread(child);
    s.write_fault(a.t, 0x10);
    s.receive();
    s.answer(END_DOMAIN, 0);
    s.ended_by_fault(child);
    // The other thread was held by a core, which ends it at its next entry.
    assert!(!s.rig.alive(b.t) || !s.rig.scheduler.interrupted(s.rig.scheduler.id(b.t)));
}

#[test]
fn reply_receive_answers_a_fault_and_takes_the_next() {
    let mut s = sup();
    let (child, a) = s.handled();
    let b = s.thread(child);
    s.handle(b.cap, EP, 2);
    s.write_fault(a.t, 0x10);
    s.write_fault(b.t, 0x20);
    s.receive();
    let args = [EP | REPLY << 16, RESUME as u64, NONE, NEVER, 0, 0, 0, 0];
    let next = s.rig.call8(s.s, call::REPLY_RECEIVE, args);
    assert!(matches!(next, Outcome::Reply([status::OK, ..])), "{next:?}");
    assert_eq!(s.got().1, 2);
    assert_eq!(s.resumed(a.t), Some(CODE + 8));
    s.rig.check();
}

#[test]
fn an_answer_to_a_fault_does_not_take_the_fast_path() {
    let mut s = sup();
    let (child, a) = s.handled();
    assert_eq!(s.receive(), Outcome::Blocked);
    s.write_fault(a.t, 0x10);
    s.rig.woken(s.s);
    let args = [EP | REPLY << 16, END_DOMAIN as u64, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REPLY_RECEIVE, args), Outcome::Blocked);
    assert!(s.rig.switches.is_empty());
    s.interrupt_all();
    assert!(!s.rig.alive(a.t));
    let _ = child;
    s.rig.check();
}

#[test]
fn a_program_cannot_forge_a_fault() {
    let mut s = sup();
    let child = s.child();
    let thread = s.thread(child);
    s.rig
        .ok(s.s, call::DOMAIN_GIVE, [child, EP, 0, rights::SEND]);
    let t = thread.t;
    let label = info::FAULT | 5;
    // With a server waiting, the fast path's case, and without.
    for waiting in [false, true] {
        if waiting {
            assert_eq!(s.receive(), Outcome::Blocked);
        }
        for number in [call::CALL, call::SEND] {
            assert_eq!(s.rig.call(t, number, [0, label, NONE, NEVER]), failed(status::INVALID));
        }
        if waiting {
            assert!(!s.rig.is_woken(s.s), "nothing was delivered");
        }
    }
    // A real call, so that the server has someone to answer.
    assert_eq!(s.rig.call(t, call::CALL, [0, 5, NONE, NEVER]), Outcome::Blocked);
    assert_eq!(s.rig.woken(s.s).map(|r| r[1] & info::FAULT), Some(0));
    let args = [REPLY, label, NONE, 0, 0, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REPLY, args), failed(status::INVALID));
    let args = [EP | REPLY << 16, label, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REPLY_RECEIVE, args), failed(status::INVALID));
    s.rig.check();
}

#[test]
fn without_a_handler_a_fault_ends_the_domain() {
    let mut s = sup();
    let child = s.child();
    let thread = s.thread(child);
    let d = s.rig.domain(thread.t);
    assert_eq!(s.write_fault(thread.t, 0x10), Outcome::Ended);
    assert!(s.rig.world.log().iter().any(|line| line == "child killed: \"write\""));
    assert_eq!(s.rig.scheduler.metrics().domain_faults(d), [0, 0, 0, 1]);
    s.ended_by_fault(child);
}

#[test]
fn a_reply_object_deleted_unanswered_ends_the_thread() {
    let mut s = sup();
    let (child, a) = s.handled();
    let b = s.thread(child);
    s.write_fault(a.t, 0x10);
    s.receive();
    s.rig.ok(s.s, call::DELETE, [REPLY, 0, 0, 0]);
    assert!(!s.rig.alive(a.t));
    assert!(s.rig.alive(b.t));
    assert_eq!(s.faults(b.t), [1, 0, 1, 0]);
    s.rig.check();
}

#[test]
fn a_handler_that_ends_leaves_no_thread_waiting() {
    // Delivered or queued when the handler's domain ends.
    for delivered in [true, false] {
        let mut s = sup();
        let handler = s.child();
        let h = s.thread(handler);
        s.rig.ok(s.s, call::DOMAIN_GIVE, [handler, EP, 0, rights::RECEIVE]);
        s.rig.ok(s.s, call::DOMAIN_GIVE, [handler, B, B, rights::SPEND]);
        s.rig.ok(h.t, call::CREATE, [B, 2, 0, 0]);
        let (child, a) = s.handled();
        let b = s.thread(child);
        // The supervisor keeps only the right to send, so `h` is the handler.
        let send = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
        s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
        s.handle(a.cap, send, 1);
        if delivered {
            assert_eq!(s.rig.call(h.t, call::RECEIVE, [1 << 16, 0, NONE, NEVER]), Outcome::Blocked);
        }
        s.write_fault(a.t, 0x10);
        s.rig.ok(s.s, call::DOMAIN_END, [handler, 0, 0, 0]);
        s.rig.collect();
        if delivered {
            // The thread ends; its domain's other thread runs on.
            assert!(!s.rig.alive(a.t));
            assert!(s.rig.alive(b.t));
        } else {
            // Its handler closed before it was told: as with none.
            s.ended_by_fault(child);
        }
        s.rig.check();
    }
}

#[test]
fn a_domain_that_a_fault_ends_is_ended_for_that_fault() {
    // `b` waits at an endpoint that only its own domain receives on, so `a`'s
    // fault, which has no handler, leaves both with none. The one being taken
    // is delivered first, and the domain's line is its line, whichever of the
    // two has the lower number.
    for a_first in [true, false] {
        let mut s = sup();
        let child = s.child();
        let first = s.thread(child);
        let second = s.thread(child);
        let (a, b) = if a_first { (first, second) } else { (second, first) };
        s.rig.ok(s.s, call::DOMAIN_GIVE, [child, EP, 0, rights::RECEIVE]);
        let send = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
        s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
        assert_eq!(s.handle(b.cap, send, 1), Outcome::Reply(OK));
        assert_eq!(s.write_fault(b.t, 0x10), Outcome::Blocked);
        let d = s.rig.domain(a.t);
        assert_eq!(s.write_fault(a.t, 0x20), Outcome::Ended);
        assert!(s.rig.world.log().iter().any(|line| line == "child killed: \"write\""), "{a_first}");
        assert_eq!(s.rig.scheduler.metrics().domain_faults(d), [1, 0, 0, 1]);
        s.ended_by_fault(child);
    }
}

#[test]
fn a_revoked_or_removed_or_closed_handler_counts_as_none() {
    let mut s = sup();
    // Removed.
    let (child, a) = s.handled();
    assert_eq!(s.handle(a.cap, NO_SLOT, 0), Outcome::Reply(OK));
    assert_eq!(s.write_fault(a.t, 0x10), Outcome::Ended);
    s.ended_by_fault(child);
    // Revoked, through the source or an ancestor of it.
    for ancestor in [false, true] {
        let child = s.child();
        let a = s.thread(child);
        let first = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
        let second = s.rig.ok(s.s, call::DERIVE, [first, rights::SEND, 0, 0])[1];
        s.handle(a.cap, second, 3);
        s.rig
            .ok(s.s, call::REVOKE, [if ancestor { first } else { second }, 0, 0, 0]);
        // The kernel's capability is derived from the one given, so revoking
        // that, or what it was derived from, removes it.
        assert_eq!(s.write_fault(a.t, 0x10), Outcome::Ended);
        s.ended_by_fault(child);
        s.rig.ok(s.s, call::DELETE, [first, 0, 0, 0]);
    }
    // Deleting the source leaves the handler; revoking its parent takes it.
    let child = s.child();
    let a = s.thread(child);
    let first = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
    let second = s.rig.ok(s.s, call::DERIVE, [first, rights::SEND, 0, 0])[1];
    s.handle(child, second, 3);
    s.handle(a.cap, second, 3);
    s.rig.ok(s.s, call::DELETE, [second, 0, 0, 0]);
    assert_eq!(s.write_fault(a.t, 0x10), Outcome::Blocked);
    s.rig.ok(s.s, call::REVOKE, [first, 0, 0, 0]);
    s.rig.collect();
    s.ended_by_fault(child);
}

#[test]
fn a_lost_thread_handler_falls_back_to_the_domain_default() {
    let mut s = sup();
    let child = s.child();
    let a = s.thread(child);
    let own = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
    assert_eq!(s.handle(child, EP, 1), Outcome::Reply(OK));
    assert_eq!(s.handle(a.cap, own, 2), Outcome::Reply(OK));
    assert_eq!(s.write_fault(a.t, 0x10), Outcome::Blocked);
    // Queued through the thread's own, which is revoked: it moves over.
    s.rig.ok(s.s, call::REVOKE, [own, 0, 0, 0]);
    s.receive();
    assert_eq!(s.got().1, 1);
    s.answer(RESUME, 0);
    assert_eq!(s.faults(a.t), [1, 1, 0, 0]);
    // A replaced handler gets what was queued.
    s.write_fault(a.t, 0x10);
    assert_eq!(s.handle(child, EP, 9), Outcome::Reply(OK));
    s.receive();
    assert_eq!(s.got().1, 9);
    s.answer(RESUME, 0);
    s.rig.check();
}

#[test]
fn a_domain_default_handles_every_thread_without_its_own() {
    let mut s = sup();
    let child = s.child();
    assert_eq!(s.handle(child, EP, 4), Outcome::Reply(OK));
    let a = s.thread(child);
    let b = s.thread(child);
    s.handle(b.cap, EP, 5);
    // A thread the child makes itself uses the default too.
    s.rig.ok(s.s, call::DOMAIN_GIVE, [child, B, B, rights::SPEND]);
    let made = s.rig.ok(a.t, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    s.rig
        .ok(a.t, call::THREAD_START, [made, CODE, STACK_TOP, 0]);
    let c = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| {
            s.rig.alive(t) && s.rig.domain(t) == s.rig.domain(a.t) && t != a.t && t != b.t
        })
        .unwrap();
    let run = s.rig.world.take_run(s.rig.scheduler.id(c)).unwrap();
    s.rig.scheduler.admit(run.id(), 0);
    for (t, badge) in [(a.t, 4), (b.t, 5), (c, 4)] {
        assert_eq!(s.write_fault(t, 0x10), Outcome::Blocked);
        s.receive();
        assert_eq!(s.got().1, badge);
        s.answer(RESUME, 0);
    }
    s.rig.check();
}

#[test]
fn a_faulted_thread_is_ended_like_any_other() {
    for delivered in [true, false] {
        // THREAD_STOP, by a thread of its domain.
        let mut s = sup();
        let (child, a) = s.handled();
        let b = s.thread(child);
        s.rig.ok(s.s, call::DOMAIN_GIVE, [child, a.cap, 2, rights::CONTROL]);
        s.write_fault(a.t, 0x10);
        if delivered {
            s.receive();
        }
        s.rig.ok(b.t, call::THREAD_STOP, [2, 0, 0, 0]);
        assert!(!s.rig.alive(a.t));
        if delivered {
            assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
        } else {
            assert_eq!(s.receive(), Outcome::Blocked);
        }
        assert_eq!(s.resumed(a.t), None);
        s.rig.check();
        drop(s);

        // DOMAIN_END and EXIT.
        for exits in [false, true] {
            let mut s = sup();
            let (child, a) = s.handled();
            let b = s.thread(child);
            s.write_fault(a.t, 0x10);
            if delivered {
                s.receive();
            }
            if exits {
                assert_eq!(s.rig.call(b.t, call::EXIT, [0; 4]), Outcome::Ended);
            } else {
                s.rig.ok(s.s, call::DOMAIN_END, [child, 0, 0, 0]);
                s.rig.scheduler.interrupted(s.rig.scheduler.id(b.t));
            }
            assert!(!s.rig.alive(a.t) && !s.rig.alive(b.t));
            if delivered {
                assert_eq!(s.answer(END_DOMAIN, 0), failed(status::GONE));
            }
            assert_eq!(s.info(child).0, domain::state::ENDED);
            s.rig.check();
        }
    }
}

#[test]
fn an_answer_before_the_core_let_go_hands_the_thread_back() {
    let mut s = sup();
    let (_, a) = s.handled();
    let id = s.rig.scheduler.id(a.t);
    let context = registers(CODE, STACK_TOP, 0x10);
    assert!(matches!(
        s.rig.scheduler.finish(id, context, Event::Fault("write"), 0),
        After::Stop
    ));
    s.receive();
    s.answer(RESUME, CODE + 4);
    assert_eq!(s.resumed(a.t), None, "not queued while its core holds it");
    let run = s.rig.scheduler.park(id).expect("handed back");
    assert_eq!(run.context.entry, CODE as usize + 4);
    assert!(run.context.result.is_none(), "its registers are its own");
}

#[test]
fn a_thread_cannot_be_its_own_handler() {
    let mut s = sup();
    let child = s.child();
    let a = s.thread(child);
    s.rig.ok(s.s, call::DOMAIN_GIVE, [child, EP, 0, rights::RECEIVE]);
    let send = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
    s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
    s.handle(a.cap, send, 0);
    assert_eq!(s.write_fault(a.t, 0x10), Outcome::Ended);
    s.ended_by_fault(child);
    drop(s);

    // With another thread in the domain to receive, it may be handled, and
    // when that one goes, it may not.
    let mut s = sup();
    let child = s.child();
    let a = s.thread(child);
    let b = s.thread(child);
    s.rig.ok(s.s, call::DOMAIN_GIVE, [child, EP, 0, rights::RECEIVE]);
    let send = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
    s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
    s.handle(a.cap, send, 0);
    assert_eq!(s.write_fault(a.t, 0x10), Outcome::Blocked);
    assert_eq!(s.rig.call(b.t, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    s.ended_by_fault(child);
}

/// Two programs that handle each other's faults: the second to fault has no
/// handler, and the chain ends.
#[test]
fn a_ring_of_faulted_handlers_ends() {
    for delivered in [true, false] {
        let mut s = sup();
        let x = s.child();
        let y = s.child();
        let a = s.thread(x);
        let b = s.thread(y);
        let e1 = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
        let e2 = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
        s.rig.ok(s.s, call::DOMAIN_GIVE, [y, e1, 0, rights::RECEIVE]);
        s.rig.ok(s.s, call::DOMAIN_GIVE, [x, e2, 0, rights::RECEIVE]);
        s.rig.ok(s.s, call::DOMAIN_GIVE, [y, B, B, rights::SPEND]);
        for (thread, endpoint) in [(a, e1), (b, e2)] {
            let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
            s.handle(thread.cap, send, 0);
        }
        for e in [e1, e2] {
            s.rig.ok(s.s, call::DELETE, [e, 0, 0, 0]);
        }
        if delivered {
            s.rig.ok(b.t, call::CREATE, [B, 2, 0, 0]);
            assert_eq!(s.rig.call(b.t, call::RECEIVE, [1 << 16, 0, NONE, NEVER]), Outcome::Blocked);
        }
        assert_eq!(s.write_fault(a.t, 0x10), Outcome::Blocked);
        if delivered {
            assert_eq!(s.rig.woken(b.t).map(|r| r[1] & info::FAULT), Some(info::FAULT));
        }
        assert_eq!(s.write_fault(b.t, 0x10), Outcome::Ended);
        s.rig.collect();
        assert!(!s.rig.alive(a.t) && !s.rig.alive(b.t));
        s.ended_by_fault(x);
        s.ended_by_fault(y);
    }
}

#[test]
fn a_fault_in_a_handler_goes_to_the_handlers_handler() {
    let mut s = sup();
    let handler = s.child();
    let h = s.thread(handler);
    let e2 = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
    s.rig.ok(s.s, call::DOMAIN_GIVE, [handler, e2, 0, rights::RECEIVE]);
    s.rig.ok(s.s, call::DOMAIN_GIVE, [handler, B, B, rights::SPEND]);
    s.rig.ok(h.t, call::CREATE, [B, 2, 0, 0]);
    // h's faults go to the supervisor; the child's to h.
    s.handle(h.cap, EP, 1);
    let child = s.child();
    let a = s.thread(child);
    s.handle(a.cap, e2, 2);
    assert_eq!(s.rig.call(h.t, call::RECEIVE, [1 << 16, 0, NONE, NEVER]), Outcome::Blocked);
    s.write_fault(a.t, 0x10);
    assert!(s.rig.woken(h.t).is_some());
    assert_eq!(s.write_fault(h.t, 0x20), Outcome::Blocked);
    s.receive();
    assert_eq!(s.got().1, 1);
    s.answer(RESUME, 0);
    // h answers its own child's fault afterwards.
    let args = [1, u64::from(RESUME), NONE, 0, 0, 0, 0, 0];
    assert_eq!(s.rig.call8(h.t, call::REPLY, args), Outcome::Reply(OK));
    assert_eq!(s.rig.state(a.t), State::Ready);
    s.rig.check();
}

#[test]
fn what_fault_handler_refuses() {
    let mut s = sup();
    let (child, a) = s.handled();
    for (target, endpoint, expected) in [
        (31, EP, status::NO_CAPABILITY),
        (20, EP, status::NO_CAPABILITY),
        (child, 20, status::NO_CAPABILITY),
        (child, REPLY, status::NO_CAPABILITY),
        (a.cap, B, status::NO_CAPABILITY),
    ] {
        assert_eq!(s.handle(target, endpoint, 0), failed(expected), "{target} {endpoint}");
    }
    let receive = s.rig.ok(s.s, call::DERIVE, [EP, rights::RECEIVE, 0, 0])[1];
    assert_eq!(s.handle(child, receive, 0), failed(status::NOT_PERMITTED));
    let badged = s.rig.ok(s.s, call::DERIVE, [EP, rights::SEND, 7, 0])[1];
    assert_eq!(s.handle(child, badged, 8), failed(status::NOT_PERMITTED));
    assert_eq!(s.handle(child, badged, 0), Outcome::Reply(OK));
    let weak = s.rig.ok(s.s, call::DERIVE, [child, rights::READ, 0, 0])[1];
    assert_eq!(s.handle(weak, EP, 0), failed(status::NOT_PERMITTED));
    s.rig.ok(s.s, call::DOMAIN_END, [child, 0, 0, 0]);
    s.rig.scheduler.interrupted(s.rig.scheduler.id(a.t));
    assert_eq!(s.handle(child, EP, 0), failed(status::GONE));
    assert_eq!(s.handle(a.cap, EP, 0), failed(status::GONE));
    let _ = (s.budget, s.endpoint);
    s.rig.check();
}

#[test]
fn a_handler_is_not_in_the_programs_table_and_is_let_go_with_it() {
    let mut s = sup();
    let before = s.rig.scheduler.global().objects.references(s.endpoint);
    let (child, a) = s.handled();
    s.handle(child, EP, 0);
    assert_eq!(s.rig.scheduler.global().objects.references(s.endpoint), before + 2);
    for slot in 0..crate::cap::SLOTS as u64 {
        assert!(s.rig.scheduler.capability_of(s.rig.domain(a.t), slot).is_none());
    }
    s.rig.ok(s.s, call::DOMAIN_END, [child, 0, 0, 0]);
    s.rig.scheduler.interrupted(s.rig.scheduler.id(a.t));
    assert_eq!(s.rig.scheduler.global().objects.references(s.endpoint), before);
    s.rig.check();
}

#[test]
fn pager_unattached_region_delivers_gone_to_supervisor() {
    let mut s = sup();
    let (_, thread) = s.handled();
    let start = CODE + (1 << 24);
    let d = s.rig.domain(thread.t);
    s.rig.scheduler.create_region(d, start as usize, 2, crate::mm::Kind::Data, NEVER).unwrap();
    assert_eq!(s.write_fault(thread.t, start + 23), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let (flags, badge, words) = s.got();
    assert_eq!(flags, info::FAULT | info::CALLED | crate::pager::GONE);
    assert_eq!(badge, BADGE);
    assert_eq!(words[..3], [kind::MEMORY, start + 23, CODE + 8]);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    s.rig.check();
}

const REGION_BASE: u64 = CODE + (1 << 24);
const CLIENT_ADDRESS: u64 = REGION_BASE + crate::mm::PAGE as u64 + 11;

fn pager_client(deadline: u64) -> (Sup, Thread) {
    let (s, thread, ..) = pager_parts(deadline);
    (s, thread)
}

/// `pager_client` with the region's and the source's slots.
fn pager_parts(deadline: u64) -> (Sup, Thread, u64, u64, u64) {
    let mut s = sup();
    let (child, thread) = s.handled();
    let source = s.rig.ok(s.s, call::ALLOCATE, [B, 2, 0, 0])[1];
    let made = s.rig.call8(s.s, call::REGION_CREATE,
        [child, REGION_BASE, 2, abi::access::READ_WRITE, deadline, 0, 0, 0]);
    let Outcome::Reply([status::OK, region, _]) = made else { panic!("region create: {made:?}") };
    assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, [region, source, NO_SLOT, EP, 123, 0, 0, 0]), Outcome::Reply(OK));
    (s, thread, region, source, child)
}

#[test]
fn pager_only_sees_page_and_access_and_cannot_end_client() {
    let (mut s, thread) = pager_client(100);
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let (flags, _, words) = s.got();
    assert_eq!(flags, info::FAULT | info::CALLED | kind::REGION);
    assert_eq!(words, [123, 1, access::WRITE, 0]);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    s.rig.advance(100);
    assert_eq!(s.receive(), Outcome::Blocked);
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    assert!(s.rig.woken(s.s).is_some());
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    assert_eq!(s.answer(END_DOMAIN, 0), Outcome::Reply(OK));
    // The deadline belongs to the pager wait, not the new supervisor wait.
    s.rig.advance(100);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let (flags, badge, words) = s.got();
    assert_eq!(flags, info::FAULT | info::CALLED | crate::pager::GONE);
    assert_eq!(badge, BADGE);
    assert_eq!(words[..3], [kind::MEMORY, CLIENT_ADDRESS, CODE + 8]);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    s.rig.check();
}

#[test]
fn pager_timeout_covers_queue_and_bound_reply_without_extension() {
    for received in [false, true] {
        let (mut s, thread) = pager_client(100);
        assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
        s.rig.advance(95);
        if received {
            assert!(matches!(s.receive(), Outcome::Reply(_)));
            assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
        }
        s.rig.advance(5);
        assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
        assert!(matches!(s.receive(), Outcome::Reply(_)));
        let (flags, badge, _) = s.got();
        assert_eq!(flags, info::FAULT | info::CALLED | crate::pager::TIMEOUT);
        assert_eq!(badge, BADGE);
        assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
        assert_eq!(s.resumed(thread.t), Some(CODE + 8));
        s.rig.check();
    }
}

#[test]
fn pager_precedes_recovery_and_fetch_failure_goes_to_supervisor() {
    let (mut s, thread, region, source, child) = pager_parts(NEVER);
    s.rig.ok(thread.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    assert_eq!(s.answer(crate::pager::FAIL, 17), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 128));
    // Only a region whose ceiling is executable sends a fetch to its pager:
    // the same range again, as code.
    s.rig.ok(s.s, call::DELETE, [region, 0, 0, 0]);
    let ceiling = abi::access::READ_EXECUTE;
    let args = [child, REGION_BASE, 2, ceiling, NEVER, 0, 0, 0];
    let made = s.rig.call8(s.s, call::REGION_CREATE, args);
    let Outcome::Reply([status::OK, code, _]) = made else { panic!("region create: {made:?}") };
    let args = [code, source, NO_SLOT, EP, 123, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
    let context = registers(CODE + 8, STACK_TOP - 24, CLIENT_ADDRESS);
    assert_eq!(s.rig.fault_as(thread.t, "execute", context), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    assert_eq!(s.got().2, [123, 1, access::EXECUTE, 0]);
    assert_eq!(s.answer(crate::pager::FAIL, 17), Outcome::Reply(OK));
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let (flags, badge, words) = s.got();
    assert_eq!(flags, info::FAULT | info::CALLED | 17);
    assert_eq!(badge, BADGE);
    assert_eq!(words[..3], [kind::MEMORY, CLIENT_ADDRESS, CODE + 8]);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    s.rig.check();
}

#[test]
fn pager_losing_receive_after_accepting_cannot_hold_client_forever() {
    let (mut s, thread) = pager_client(NEVER);
    s.rig.ok(thread.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    s.rig.ok(s.s, call::DELETE, [EP, 0, 0, 0]);
    assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
    assert_eq!(s.resumed(thread.t), Some(CODE + 128));
    s.rig.check();
}

#[test]
fn pager_is_not_asked_for_what_the_tables_already_allow() {
    let (mut s, thread, region, ..) = pager_parts(NEVER);
    let map = |s: &mut Sup, access| {
        let args = [region, 1, 0, 0, 1, access, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::REGION_MAP, args), Outcome::Reply(OK));
    };
    map(&mut s, abi::access::READ_ONLY);
    // A read the entry allows runs on; a write it does not goes to the pager.
    // The harness reads an answer off a thread that runs on. One that stops
    // must have none, or it looks answered when it runs again.
    let at = |s: &mut Sup, what, runs: bool| {
        let mut context = registers(CODE + 8, STACK_TOP - 24, CLIENT_ADDRESS);
        context.result = runs.then_some([0; crate::scheduler::WORDS]);
        s.rig.fault_as(thread.t, what, context)
    };
    let ran = Outcome::Reply(OK);
    assert_eq!(at(&mut s, "read", true), ran);
    assert_eq!(at(&mut s, "write", false), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    let unmap = [region, 1, 1, 0];
    assert_eq!(s.rig.ok(s.s, call::REGION_UNMAP, unmap)[1], 1);
    map(&mut s, abi::access::READ_WRITE);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    assert_eq!(at(&mut s, "write", true), ran);
    assert_eq!(at(&mut s, "read", true), ran);
    assert_eq!(s.receive(), Outcome::Blocked);
    // A fault the entry's permissions do not explain is still delivered.
    assert_eq!(at(&mut s, "align", false), Outcome::Blocked);
    assert!(s.rig.woken(s.s).is_some());
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    s.rig.check();
}

#[test]
fn pager_is_not_asked_for_what_is_above_the_ceiling() {
    let (mut s, thread) = pager_client(NEVER);
    let context = registers(CODE + 8, STACK_TOP - 24, CLIENT_ADDRESS);
    assert_eq!(s.rig.fault_as(thread.t, "execute", context), Outcome::Blocked);
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let (flags, badge, words) = s.got();
    assert_eq!(flags, info::FAULT | info::CALLED);
    assert_eq!(badge, BADGE);
    assert_eq!(words[..2], [kind::MEMORY, CLIENT_ADDRESS]);
    s.rig.check();
}

#[test]
fn pager_reattach_delivers_waiting_faults_again_with_their_deadline() {
    for received in [false, true] {
        for new_endpoint in [false, true] {
            let (mut s, thread, region, source, _) = pager_parts(100);
            assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
            if received {
                assert!(matches!(s.receive(), Outcome::Reply(_)));
            }
            s.rig.advance(60);
            let endpoint = if new_endpoint {
                s.rig.ok(s.s, call::CREATE, [B, abi::kind::ENDPOINT, 0, 0])[1]
            } else {
                EP
            };
            let args = [region, source, NO_SLOT, endpoint, 456, 0, 0, 0];
            assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
            if received {
                assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
            }
            let receive = [endpoint | REPLY << 16, 0, NONE, NEVER];
            assert!(matches!(s.rig.call(s.s, call::RECEIVE, receive), Outcome::Reply(_)));
            assert_eq!(s.got().2, [456, 1, access::WRITE, 0]);
            // Forty are left of the first hundred.
            s.rig.advance(40);
            assert_eq!(s.answer(RESUME, 0), failed(status::GONE));
            assert!(matches!(s.receive(), Outcome::Reply(_)));
            let (flags, ..) = s.got();
            assert_eq!(flags, info::FAULT | info::CALLED | crate::pager::TIMEOUT);
            s.rig.check();
        }
    }
}

/// A fault waits on core 1; its pager is attached again by a call on core 0,
/// which delivers the fault again with what is left of its deadline. The
/// deadline goes on core 0's queue: only a core itself adds to its queue
/// (`Timers::insert`), as it reads its earliest deadline only on its way back
/// to a program or to sleep, and would miss one another core added.
#[test]
fn pager_reattach_arms_the_deadline_on_the_core_that_redelivers() {
    let (mut s, thread, region, source, _) = pager_parts(100);
    s.rig.core = 1;
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    s.rig.core = 0;
    let asked = s.rig.world.deadlines().len();
    let endpoint = s.rig.ok(s.s, call::CREATE, [B, abi::kind::ENDPOINT, 0, 0])[1];
    let args = [region, source, NO_SLOT, endpoint, 456, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
    let deadlines = s.rig.world.deadlines();
    let armed: Vec<_> = deadlines[asked..]
        .iter()
        .filter(|entry| entry.1.slot == thread.t)
        .map(|entry| entry.0)
        .collect();
    assert_eq!(armed, [0], "armed once, on the core that made the call");
    s.rig.check();
}

#[test]
fn pager_every_fault_in_flight_moves_with_the_pager_and_fails_with_it() {
    let (mut s, first, region, source, child) = pager_parts(NEVER);
    let mut threads = vec![first];
    threads.extend((0..2).map(|_| s.thread(child)));
    for thread in &threads {
        assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    }
    s.rig.check();
    // One is bound to the reply object, two queue at the endpoint.
    assert!(matches!(s.receive(), Outcome::Reply(_)));
    let endpoint = s.rig.ok(s.s, call::CREATE, [B, abi::kind::ENDPOINT, 0, 0])[1];
    let args = [region, source, NO_SLOT, endpoint, 456, 0, 0, 0];
    assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
    s.rig.check();
    let receive = [endpoint | REPLY << 16, 0, NONE, NEVER];
    for _ in &threads {
        assert!(matches!(s.rig.call(s.s, call::RECEIVE, receive), Outcome::Reply(_)));
        assert_eq!(s.got().2, [456, 1, access::WRITE, 0]);
        assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    }
    for thread in &threads {
        assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    }
    for thread in &threads {
        s.rig.ok(thread.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
        assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    }
    s.rig.ok(s.s, call::DELETE, [region, 0, 0, 0]);
    for thread in &threads {
        assert_eq!(s.resumed(thread.t), Some(CODE + 128));
    }
    s.rig.check();
}

#[derive(Clone, Copy, Debug)]
enum Paging {
    /// The client writes, reads or executes a page of the region or past it.
    Fault(u64, usize),
    Receive,
    Answer(u32, u64),
    Map(u64, u64),
    Unmap(u64),
    Advance(u64),
}

/// What `steps` did to a client of a pager, with a region fault's shared form
/// or without it.
fn paged(steps: &[Paging], shared: bool) -> Vec<String> {
    let (mut s, thread, region, ..) = pager_parts(100);
    s.rig.scheduler.set_shared_calls(shared);
    let t = thread.t;
    let mut waiting = false;
    let mut running = true;
    let mut seen = Vec::new();
    for &step in steps {
        match step {
            Paging::Fault(page, kind) if running => {
                let address = REGION_BASE + page * crate::mm::PAGE as u64 + 3;
                let context = registers(CODE + 8, STACK_TOP - 24, address);
                let done = s.rig.fault_as(t, ["read", "write", "execute"][kind], context);
                running = s.rig.alive(t) && s.rig.state(t) == State::Ready;
                seen.push(format!("fault {done:?}"));
            }
            Paging::Receive if !waiting => {
                let done = s.receive();
                waiting = done == Outcome::Blocked;
                if matches!(done, Outcome::Reply([status::OK, ..])) {
                    seen.push(format!("received {:?}", s.got()));
                } else {
                    seen.push(format!("receive {done:?}"));
                }
            }
            Paging::Answer(label, word) if !waiting => {
                seen.push(format!("answered {:?}", s.answer(label, word)));
            }
            Paging::Map(page, mode) if !waiting => {
                let args = [region, page, 0, page, 1, mode, 0, 0];
                seen.push(format!("map {:?}", s.rig.call8(s.s, call::REGION_MAP, args)));
            }
            Paging::Unmap(page) if !waiting => {
                let args = [region, page, 1, 0];
                seen.push(format!("unmap {:?}", s.rig.call(s.s, call::REGION_UNMAP, args)));
            }
            Paging::Advance(by) => s.rig.advance(by),
            _ => continue,
        }
        if waiting && s.rig.is_woken(s.s) {
            waiting = false;
            let words = s.rig.answer(s.s);
            seen.push(format!("woken with {words:?}"));
        }
        if !s.rig.alive(t) {
            seen.push("the client ended".into());
            break;
        }
        if !running && s.rig.state(t) == State::Ready {
            seen.push(format!("resumed at {:?}", s.resumed(t)));
            running = true;
        }
        seen.push(format!("{:?} {}", s.rig.state(t), s.rig.scheduler.has_deadlines()));
        s.rig.check();
    }
    seen
}

fn paging() -> impl proptest::strategy::Strategy<Value = Vec<Paging>> {
    use proptest::prelude::*;
    let step = prop_oneof![
        5 => (0..3u64, 0..3usize).prop_map(|(p, k)| Paging::Fault(p, k)),
        5 => Just(Paging::Receive),
        4 => Just(Paging::Answer(RESUME, 0)),
        1 => Just(Paging::Answer(crate::pager::FAIL, 17)),
        3 => (0..2u64, prop_oneof![Just(abi::access::READ_ONLY), Just(abi::access::READ_WRITE)])
            .prop_map(|(p, m)| Paging::Map(p, m)),
        1 => (0..2u64).prop_map(Paging::Unmap),
        1 => (1..80u64).prop_map(Paging::Advance),
    ];
    prop::collection::vec(step, 1..24)
}

#[cfg(not(miri))]
proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    #[test]
    fn pager_shared_faults_do_what_exclusive_ones_do(steps in paging()) {
        proptest::prop_assert_eq!(paged(&steps, true), paged(&steps, false));
    }
}

// Under Miri the two cases are two tests: one took an hour.
#[cfg(miri)]
fn a_case_of_paging(replay: bool) {
    let name = concat!(module_path!(), "::pager_shared_faults_do_what_exclusive_ones_do");
    super::harness::half_under_miri(file!(), name, 1, replay, paging(), |steps| {
        proptest::prop_assert_eq!(paged(&steps, true), paged(&steps, false));
        Ok(())
    });
}

#[cfg(miri)]
#[test]
fn pager_shared_faults_do_what_exclusive_ones_do() {
    a_case_of_paging(true);
}

#[cfg(miri)]
#[test]
fn pager_shared_faults_do_what_exclusive_ones_do_a_second_case() {
    a_case_of_paging(false);
}

#[test]
fn pager_a_fault_with_a_waiting_pager_takes_no_exclusive_hold() {
    let (mut s, thread) = pager_client(100);
    assert_eq!(s.receive(), Outcome::Blocked);
    let kind = crate::metrics::LOCK_FAULT;
    let before = s.rig.scheduler.metrics().global_lock_totals(kind).acquisitions;
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    let after = s.rig.scheduler.metrics().global_lock_totals(kind).acquisitions;
    assert_eq!(after, before);
    assert_eq!(s.got().2, [123, 1, access::WRITE, 0]);
    assert_eq!(s.answer(RESUME, 0), Outcome::Reply(OK));
    assert_eq!(s.resumed(thread.t), Some(CODE + 8));
    // Nobody waits now.
    let why = crate::metrics::RegionFallback::NoReceiver;
    assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS), Outcome::Blocked);
    assert_eq!(s.rig.scheduler.metrics().region_fallbacks(why), 1);
    s.rig.check();
}

/// The supervisor is the pager of a client whose only thread has a recovery
/// address, and holds `fillers` more capabilities than it needs for that.
/// A pager that exits tells its client in the hold that ends it, whether the
/// fault waits for an answer or for the pager to receive it, and whatever else
/// the pager held; and nobody who was waiting on that client is given up.
#[test]
fn a_pager_that_exits_is_lost_to_its_client_at_once_whatever_it_held() {
    // One case under Miri, where each is a minute.
    // 54 leaves the table all but full.
    let cases: &[usize] = if cfg!(miri) { &[24] } else { &[2, 16, 17, 24, 54] };
    for &fillers in cases {
        for received in [false, true] {
            let (mut s, a, _, _, child) = pager_parts(NEVER);
            s.rig.ok(a.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
            // Another domain's thread, its fault queued at an endpoint that
            // only the client receives from.
            let endpoint = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
            let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
            let args = [child, endpoint, 0, rights::RECEIVE, 0, 0, 0, 0];
            assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
            s.rig.ok(s.s, call::DELETE, [endpoint, 0, 0, 0]);
            let other = s.child();
            let b = s.thread(other);
            assert_eq!(s.handle(b.cap, send, BADGE), Outcome::Reply(OK));
            assert_eq!(s.write_fault(b.t, 0x1234), Outcome::Blocked);
            // Room in the table: none of these is needed again.
            for slot in [send, child, a.cap, other, b.cap] {
                s.rig.ok(s.s, call::DELETE, [slot, 0, 0, 0]);
            }
            for _ in 0..fillers {
                s.rig.ok(s.s, call::ALLOCATE, [B, 1, 0, 0]);
            }
            assert_eq!(s.write_fault(a.t, CLIENT_ADDRESS), Outcome::Blocked);
            if received {
                assert!(matches!(s.receive(), Outcome::Reply(_)));
            }
            assert_eq!(s.rig.call(s.s, call::EXIT, [0; 4]), Outcome::Ended);
            assert_eq!(s.resumed(a.t), Some(CODE + 128), "{fillers} {received}");
            assert!(s.rig.alive(b.t), "{fillers} {received}");
            assert!(matches!(s.rig.state(b.t), State::Sending(_)), "{fillers} {received}");
            s.rig.check();
        }
    }
}

/// Where the pager maps pages of its own.
const OWN_PAGES: u64 = USER_BASE as u64 + 0x40_0000;

impl Sup {
    /// Thread `t` writes to `address` and is made to run again within the
    /// call: where from.
    fn faults_and_runs_at(&mut self, t: usize, address: u64) -> u64 {
        let id = self.rig.scheduler.id(t);
        let context = registers(CODE + 8, STACK_TOP - 24, address);
        match self.rig.scheduler.finish(id, context, Event::Fault("write"), 0) {
            After::Continue(context) => context.entry as u64,
            After::Stop => self.rig.scheduler.park(id).expect("run again").context.entry as u64,
            _ => panic!("it did not run again"),
        }
    }

    /// Maps `n` pages of its own, which the steps that end its domain unmap
    /// before anything else.
    fn map_own(&mut self, n: u64) {
        let memory = self.rig.ok(self.s, call::ALLOCATE, [B, 1, 0, 0])[1];
        for k in 0..n {
            self.rig.ok(self.s, call::MAP, [memory, OWN_PAGES + k * 0x1000, 0, 0]);
        }
    }
}

/// A pager with mappings of its own, which use up what a step may unmap before
/// it gets to its pagers: its endpoint closes in the hold that ends it all the
/// same. The client, whose fault waits to be received, recovers, and so the
/// thread whose fault only the client can answer is not given up.
#[test]
fn a_pager_with_many_mappings_that_exits_is_lost_to_its_client_at_once() {
    let cases: &[u64] = if cfg!(miri) { &[20] } else { &[0, 10, 16, 17, 20, 40] };
    for &mappings in cases {
        let (mut s, a, _, _, child) = pager_parts(NEVER);
        s.rig.ok(a.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
        let endpoint = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
        let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
        let args = [child, endpoint, 0, rights::RECEIVE, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
        s.rig.ok(s.s, call::DELETE, [endpoint, 0, 0, 0]);
        // A plain caller of the pager's endpoint, from another domain.
        let third = s.child();
        let args = [third, EP, 0, rights::SEND, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
        let caller = s.thread(third);
        let other = s.child();
        let b = s.thread(other);
        assert_eq!(s.handle(b.cap, send, BADGE), Outcome::Reply(OK));
        // The client's fault first, so that `b` asks about it.
        assert_eq!(s.write_fault(a.t, CLIENT_ADDRESS), Outcome::Blocked);
        assert_eq!(s.write_fault(b.t, 0x1234), Outcome::Blocked);
        let message = [0, 1, NONE, NEVER, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(caller.t, call::SEND, message), Outcome::Blocked);
        for slot in [send, child, a.cap, third, caller.cap, other, b.cap] {
            s.rig.ok(s.s, call::DELETE, [slot, 0, 0, 0]);
        }
        s.map_own(mappings);
        assert_eq!(s.rig.call(s.s, call::EXIT, [0; 4]), Outcome::Ended);
        assert_eq!(s.resumed(a.t), Some(CODE + 128), "{mappings}");
        assert!(s.rig.alive(b.t), "{mappings}");
        assert!(matches!(s.rig.state(b.t), State::Sending(_)), "{mappings}");
        assert_eq!(s.rig.woken(caller.t), Some([status::GONE, 0, 0]), "{mappings}");
        s.rig.check();
        if let Some(u) = s.rig.undertaker() {
            s.rig.finish_work(u);
        }
        s.rig.check();
    }
}

/// More pagers name the endpoint than a hold closes: it closes at once, every
/// client that waits recovers, and one that faults at a pager not yet closed
/// is told there is none.
#[test]
fn a_pager_of_many_regions_that_exits_closes_its_endpoint_at_once() {
    const REGIONS: u64 = 20;
    const APART: u64 = 0x1_0000;
    for received in [false, true] {
        let (mut s, first, _, source, child) = pager_parts(NEVER);
        for k in 1..REGIONS {
            let args = [child, REGION_BASE + k * APART, 2, abi::access::READ_WRITE, NEVER, 0, 0, 0];
            let made = s.rig.call8(s.s, call::REGION_CREATE, args);
            let Outcome::Reply([status::OK, region, _]) = made else { panic!("region create: {made:?}") };
            let args = [region, source, NO_SLOT, EP, 123, 0, 0, 0];
            assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
        }
        // A plain caller of the pager's endpoint, from another domain.
        let third = s.child();
        let args = [third, EP, 0, rights::SEND, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
        let caller = s.thread(third);
        // The oldest and the newest region's, and one kept for later.
        let waiting = [first, s.thread(child)];
        let later = s.thread(child);
        for (thread, k) in [(waiting[0], 0), (waiting[1], REGIONS - 1), (later, 0)] {
            s.rig.ok(thread.t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
            if k != 0 || thread.t != later.t {
                assert_eq!(s.write_fault(thread.t, CLIENT_ADDRESS + k * APART), Outcome::Blocked);
            }
        }
        if received {
            assert!(matches!(s.receive(), Outcome::Reply(_)));
        }
        let message = [0, 1, NONE, NEVER, 0, 0, 0, 0];
        let sent = s.rig.call8(caller.t, call::SEND, message);
        // Taken at once by nobody: the pager has a fault, or none waits.
        assert_eq!(sent, Outcome::Blocked);
        assert_eq!(s.rig.call(s.s, call::EXIT, [0; 4]), Outcome::Ended);
        assert_eq!(s.rig.woken(caller.t), Some([status::GONE, 0, 0]), "{received}");
        for thread in waiting {
            assert_eq!(s.resumed(thread.t), Some(CODE + 128), "{received}");
        }
        let u = s.rig.undertaker().expect("pagers are left to close");
        // Its pager may still be there, and its endpoint is closed.
        assert_eq!(s.faults_and_runs_at(later.t, CLIENT_ADDRESS), CODE + 128, "{received}");
        s.rig.check();
        s.rig.finish_work(u);
        s.rig.check();
    }
}

/// What `settle_order` leaves to be settled together.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Order {
    /// `x` has a recovery range and waits for the pager; `y`'s own fault is
    /// queued at the pager's endpoint.
    ClientAndOwn,
    /// Both faults are their own, queued at the pager's endpoint.
    TwoOwn,
    /// `y` waits for the pager and has no recovery range; `x`'s own fault is
    /// queued at the pager's endpoint.
    Reverse,
}

/// Two faults lose their handler when a pager exits, and `y`'s can go only to
/// what `x`'s domain receives on: both threads are kept, whichever of the two
/// has the lower number.
#[test]
fn faults_left_together_are_kept_in_either_thread_order() {
    let cases: &[u64] = if cfg!(miri) { &[20] } else { &[0, 2, 17, 40] };
    for &mappings in cases {
        for order in [Order::ClientAndOwn, Order::TwoOwn, Order::Reverse] {
            for x_first in [false, true] {
                settle_order(mappings, order, x_first);
            }
        }
    }
}

fn settle_order(mappings: u64, order: Order, x_first: bool) {
    let case = (mappings, order, x_first);
    let mut s = sup();
    let (dx, dy, dz) = (s.child(), s.child(), s.child());
    let (x, y) = if x_first {
        let x = s.thread(dx);
        (x, s.thread(dy))
    } else {
        let y = s.thread(dy);
        (s.thread(dx), y)
    };
    // The one made first has the higher number.
    assert_eq!(x.t > y.t, x_first, "{case:?}");
    let _z = s.thread(dz);
    // `only` is received by `x`'s domain, `kept` by one that nothing touches.
    let [only, kept] = [dx, dz].map(|domain| {
        let endpoint = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
        let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
        let args = [domain, endpoint, 0, rights::RECEIVE, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
        s.rig.ok(s.s, call::DELETE, [endpoint, 0, 0, 0]);
        send
    });
    assert_eq!(s.handle(dy, only, BADGE), Outcome::Reply(OK), "{case:?}");
    let client = match order {
        Order::ClientAndOwn => Some((dx, x.t)),
        Order::Reverse => Some((dy, y.t)),
        Order::TwoOwn => None,
    };
    if order != Order::ClientAndOwn {
        assert_eq!(s.handle(x.cap, EP, BADGE), Outcome::Reply(OK));
        assert_eq!(s.handle(dx, kept, BADGE), Outcome::Reply(OK));
    }
    if order != Order::Reverse {
        assert_eq!(s.handle(y.cap, EP, BADGE), Outcome::Reply(OK));
    }
    if let Some((domain, t)) = client {
        let source = s.rig.ok(s.s, call::ALLOCATE, [B, 2, 0, 0])[1];
        let args = [domain, REGION_BASE, 2, abi::access::READ_WRITE, NEVER, 0, 0, 0];
        let made = s.rig.call8(s.s, call::REGION_CREATE, args);
        let Outcome::Reply([status::OK, region, _]) = made else { panic!("region create: {made:?}") };
        let args = [region, source, NO_SLOT, EP, 123, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
        if order == Order::ClientAndOwn {
            s.rig.ok(t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
        }
        assert_eq!(s.write_fault(t, CLIENT_ADDRESS), Outcome::Blocked);
        assert!(matches!(s.receive(), Outcome::Reply(_)));
    }
    for (t, own) in [(x.t, order != Order::ClientAndOwn), (y.t, order != Order::Reverse)] {
        if own {
            assert_eq!(s.write_fault(t, 0x1234), Outcome::Blocked);
        }
    }
    s.map_own(mappings);
    assert_eq!(s.rig.call(s.s, call::EXIT, [0; 4]), Outcome::Ended);
    if let Some(u) = s.rig.undertaker() {
        s.rig.finish_work(u);
    }
    assert!(s.rig.alive(y.t), "{case:?}");
    assert!(matches!(s.rig.state(y.t), State::Sending(_)), "{case:?}");
    assert!(s.rig.alive(x.t), "{case:?}");
    match order {
        Order::ClientAndOwn => assert_eq!(s.resumed(x.t), Some(CODE + 128), "{case:?}"),
        _ => assert!(matches!(s.rig.state(x.t), State::Sending(_)), "{case:?}"),
    }
    s.rig.check();
}

/// A queued fault whose other handler is good counts for one that is being
/// taken: `t1`'s waits at its own handler, which only `t0`'s domain receives,
/// and `t0`'s own handler is received only by `t1`'s. With `paged`, `t0`'s is
/// a region fault and that endpoint its pager's.
#[test]
fn a_fault_being_taken_counts_a_queued_one_at_its_other_handler() {
    for paged in [false, true] {
        for t0_first in [false, true] {
            fresh_and_queued(paged, t0_first);
        }
    }
}

fn fresh_and_queued(paged: bool, t0_first: bool) {
    let case = (paged, t0_first);
    let mut s = sup();
    let (d0, d1, healthy) = (s.child(), s.child(), s.child());
    let (t0, t1) = if t0_first {
        let t0 = s.thread(d0);
        (t0, s.thread(d1))
    } else {
        let t1 = s.thread(d1);
        (s.thread(d0), t1)
    };
    let _h = s.thread(healthy);
    let [e1, h0, good] = [d0, d1, healthy].map(|domain| {
        let endpoint = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
        let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
        let args = [domain, endpoint, 0, rights::RECEIVE, 0, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
        s.rig.ok(s.s, call::DELETE, [endpoint, 0, 0, 0]);
        send
    });
    assert_eq!(s.handle(t1.cap, e1, BADGE), Outcome::Reply(OK));
    assert_eq!(s.handle(d1, good, BADGE), Outcome::Reply(OK));
    if paged {
        let source = s.rig.ok(s.s, call::ALLOCATE, [B, 2, 0, 0])[1];
        let args = [d0, REGION_BASE, 2, abi::access::READ_WRITE, NEVER, 0, 0, 0];
        let made = s.rig.call8(s.s, call::REGION_CREATE, args);
        let Outcome::Reply([status::OK, region, _]) = made else { panic!("region create: {made:?}") };
        let args = [region, source, NO_SLOT, h0, 123, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
    } else {
        assert_eq!(s.handle(t0.cap, h0, BADGE), Outcome::Reply(OK));
    }
    assert_eq!(s.write_fault(t1.t, 0x1234), Outcome::Blocked, "{case:?}");
    let address = if paged { CLIENT_ADDRESS } else { 0x1234 };
    assert_eq!(s.write_fault(t0.t, address), Outcome::Blocked, "{case:?}");
    for t in [t0.t, t1.t] {
        assert!(s.rig.alive(t), "{case:?}");
        assert!(matches!(s.rig.state(t), State::Sending(_)), "{case:?}");
    }
    // Counted and told as any first fault.
    let log = s.rig.world.log();
    assert!(!log.iter().any(|line| line.contains("killed")), "{case:?}: {log:?}");
    s.rig.check();
}

/// A queued region fault is not failed while the pager has only to move to
/// its other handler: `u`, in the pager's domain, waits at an endpoint that
/// `dx` and the client's domain receive from, and `dx` lets it go.
#[test]
fn a_queued_region_fault_outlasts_its_pagers_move_to_another_handler() {
    for c_first in [false, true] {
        let mut s = sup();
        let (dc, dp, dx, healthy) = (s.child(), s.child(), s.child(), s.child());
        let (c, u) = if c_first {
            let c = s.thread(dc);
            (c, s.thread(dp))
        } else {
            let u = s.thread(dp);
            (s.thread(dc), u)
        };
        let x = s.thread(dx);
        let _h = s.thread(healthy);
        let receivers = [&[dp][..], &[dx, dc], &[healthy]];
        let [pg, e1, good] = receivers.map(|domains| {
            let endpoint = s.rig.ok(s.s, call::CREATE, [B, 0, 0, 0])[1];
            let send = s.rig.ok(s.s, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
            for &domain in domains {
                // The one `dx` has is in its slot 0.
                let args = [domain, endpoint, 0, rights::RECEIVE, 0, 0, 0, 0];
                assert_eq!(s.rig.call8(s.s, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
            }
            s.rig.ok(s.s, call::DELETE, [endpoint, 0, 0, 0]);
            send
        });
        assert_eq!(s.handle(u.cap, e1, BADGE), Outcome::Reply(OK));
        assert_eq!(s.handle(dp, good, BADGE), Outcome::Reply(OK));
        let source = s.rig.ok(s.s, call::ALLOCATE, [B, 2, 0, 0])[1];
        let args = [dc, REGION_BASE, 2, abi::access::READ_WRITE, NEVER, 0, 0, 0];
        let made = s.rig.call8(s.s, call::REGION_CREATE, args);
        let Outcome::Reply([status::OK, region, _]) = made else { panic!("region create: {made:?}") };
        let args = [region, source, NO_SLOT, pg, 123, 0, 0, 0];
        assert_eq!(s.rig.call8(s.s, call::REGION_ATTACH, args), Outcome::Reply(OK));
        assert_eq!(s.write_fault(u.t, 0x1234), Outcome::Blocked, "{c_first}");
        assert_eq!(s.write_fault(c.t, CLIENT_ADDRESS), Outcome::Blocked, "{c_first}");
        s.rig.ok(x.t, call::DELETE, [0; 4]);
        for t in [c.t, u.t] {
            assert!(s.rig.alive(t), "{c_first}");
            assert!(matches!(s.rig.state(t), State::Sending(_)), "{c_first}");
        }
        s.rig.check();
    }
}
