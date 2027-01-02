//! `DESTROY` (`docs/teardown.md`): every row of its table of what goes, its
//! rules, and teardown done in steps.

use proptest::prelude::*;

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{self, Kind, ObjectId, rights};
use crate::fake::{DEVICE_BASE, FakeContext};
use crate::object::Object;
use crate::scheduler::{
    BUDGET_SLOT, MAX_DOMAINS, MAX_THREADS, NO_SLOT, NONE, State, call, domain, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const BUDGET: usize = 900;
const SUB: u64 = 300;
const B: u64 = BUDGET_SLOT as u64;
const AT: u64 = USER_BASE as u64 + 0x40_0000;
const CODE: u64 = USER_BASE as u64;
const STACK: u64 = USER_BASE as u64 + (1 << 30);
const RO: u64 = abi::access::READ_ONLY;
const RW: u64 = abi::access::READ_WRITE;
const NOTIFICATION: u64 = abi::kind::NOTIFICATION;
const ENDPOINT: u64 = abi::kind::ENDPOINT;
const REPLY: u64 = abi::kind::REPLY;
/// The slot `parent` has its endpoint in, which the kernel made.
const EP: u64 = 0;
const NOTIFY: u64 = 1;
const CONTROL: u64 = 2;

/// Program `p`, with an endpoint, a notification and device control the
/// kernel made, and a budget split from its own that everything a test is to
/// destroy is made in.
struct World {
    rig: Rig,
    p: usize,
    budget: ObjectId,
    endpoint: ObjectId,
    notification: ObjectId,
    control: ObjectId,
    /// The sub-budget's slot, and its object.
    sub: u64,
    sub_object: ObjectId,
    /// What `p`'s budget had left before the split, and frames in use.
    left: usize,
    used: usize,
    charged: usize,
}

fn world() -> World {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let notification = rig.notification();
    let control = rig.control();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::RECEIVE | rights::GRANT),
            (notification, rights::SIGNAL | rights::WAIT),
            (control, rights::CONTROL),
        ],
        budget,
    );
    let left = rig.left(budget);
    let used = rig.frames_used();
    let charged = rig.scheduler.inspect(rig.domain(p), |m| m.charged).expect("alive");
    let sub = rig.ok(p, call::SPLIT, [B, SUB, 0, 0])[1];
    let sub_object = rig.object_in(p, sub).expect("a budget");
    World {
        rig,
        p,
        budget,
        endpoint,
        notification,
        control,
        sub,
        sub_object,
        left,
        used,
        charged,
    }
}

/// Another program on a budget of the kernel's, with `capabilities`.
fn other(w: &mut World, capabilities: &[(ObjectId, cap::Rights)]) -> usize {
    let budget = w.rig.budget(BUDGET);
    w.rig.spawn(capabilities, budget)
}

/// The capability in `slot` of `from`, now in `to` too.
fn give(rig: &Rig, from: usize, slot: u64, to: usize) -> u64 {
    rig.scheduler
        .give(rig.domain(from), slot, rig.domain(to), rights::ALL)
}

/// No capability anywhere names an object that is not there, and the dead name
/// none.
fn no_capability_reaches_nothing(rig: &Rig) {
    for d in 0..MAX_DOMAINS {
        for slot in 0..cap::SLOTS as u64 {
            let Some(capability) = rig.scheduler.capability_of(d, slot) else {
                continue;
            };
            if capability.kind == Kind::Dead {
                assert_eq!(capability.object, cap::DEAD);
            } else {
                assert!(rig.exists(capability.object), "domain {d} slot {slot}");
            }
        }
    }
}

impl World {
    fn ok(&mut self, number: u64, args: [u64; 4]) -> u64 {
        self.rig.ok(self.p, number, args)[1]
    }

    fn create(&mut self, budget: u64, what: u64) -> u64 {
        self.ok(call::CREATE, [budget, what, 0, 0])
    }

    fn refused(&mut self, number: u64, args: [u64; 4], status: u64) {
        let p = self.p;
        assert_eq!(
            self.rig.call(p, number, args),
            failed(status),
            "call {number} {args:x?}"
        );
    }

    fn gone(&mut self, number: u64, args: [u64; 4]) {
        self.refused(number, args, status::GONE);
    }

    fn destroy(&mut self) {
        let first = self.rig.call(self.p, call::DESTROY, [self.sub, 0, 0, 0]);
        let outcome = match first {
            Outcome::Blocked => self.finish(),
            done => done,
        };
        assert_eq!(outcome, Outcome::Reply(OK));
    }

    /// Everything the sub-budget took is back, and it is gone.
    fn all_back(&mut self) {
        assert!(!self.rig.exists(self.sub_object));
        // Page tables `p` needed for mappings of its own stay.
        let charged = self.rig.scheduler.inspect(self.rig.domain(self.p), |m| m.charged).expect("alive");
        assert_eq!(
            self.rig.left(self.budget) + charged,
            self.left + self.charged
        );
        no_capability_reaches_nothing(&self.rig);
        self.rig.check();
    }

    /// A domain on the budget in `budget`, with one thread, started and on
    /// `core`: its capability, the thread's capability and slot.
    fn child(&mut self, budget: u64, core: usize) -> (u64, u64, usize) {
        let child = self.ok(call::DOMAIN_CREATE, [budget, 0, 0, 0]);
        let (thread, t) = self.thread(budget, child, core);
        (child, thread, t)
    }

    fn thread(&mut self, budget: u64, child: u64, core: usize) -> (u64, usize) {
        let cap = self.ok(call::THREAD_CREATE, [budget, child, 0, 0]);
        self.ok(call::THREAD_START, [cap, CODE, STACK, 5]);
        let t = self.thread_of(cap);
        let id = self.rig.scheduler.id(t);
        let run = self.rig.world.take_run(id).expect("queued by the start");
        assert!(self.rig.scheduler.admit(run.id(), core).is_some());
        (cap, t)
    }

    fn thread_of(&self, slot: u64) -> usize {
        let object = self.rig.object_in(self.p, slot).expect("a capability");
        match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        }
    }

    fn domain_of(&self, slot: u64) -> usize {
        let object = self.rig.object_in(self.p, slot).expect("a capability");
        match self.rig.scheduler.global().objects.get(object) {
            Some(&Object::Domain { slot, .. }) => slot,
            _ => panic!("not a domain"),
        }
    }

    fn mapped(&self, d: usize, address: u64) -> bool {
        let mapped = self.rig.scheduler.inspect(d, |m| m.space.entry(address as usize).is_some());
        mapped.unwrap_or(false)
    }

    /// Lets the cores come back and steps the `DESTROY` until it is done.
    fn finish(&mut self) -> Outcome {
        for _ in 0..1000 {
            for t in 0..MAX_THREADS {
                if t != self.p && self.rig.alive(t) {
                    let id = self.rig.scheduler.id(t);
                    self.rig.scheduler.interrupted(id);
                }
            }
            let outcome = self.rig.step(self.p);
            if outcome != Outcome::Blocked {
                return outcome;
            }
        }
        panic!("a DESTROY that does not end");
    }
}

#[test]
fn what_destroy_refuses() {
    let mut w = world();
    w.refused(call::DESTROY, [20, 0, 0, 0], status::NO_CAPABILITY);
    w.refused(call::DESTROY, [u64::MAX, 0, 0, 0], status::NO_CAPABILITY);
    w.refused(call::DESTROY, [EP, 0, 0, 0], status::NO_CAPABILITY);
    // Without the right, which is not the right to spend.
    let spend = w.ok(call::DERIVE, [w.sub, rights::SPEND, 0, 0]);
    w.refused(call::DESTROY, [spend, 0, 0, 0], status::NOT_PERMITTED);
    // The budget a program starts with may only be spent, and the root's is
    // refused with any right.
    w.refused(call::DESTROY, [B, 0, 0, 0], status::NOT_PERMITTED);
    let root = w.rig.budget(10);
    let q = other(&mut w, &[(root, rights::SPEND | rights::DESTROY)]);
    assert_eq!(
        w.rig.call(q, call::DESTROY, [0, 0, 0, 0]),
        failed(status::NOT_PERMITTED)
    );
    // The right alone is enough to destroy, but not to spend.
    let destroy = w.ok(call::DERIVE, [w.sub, rights::DESTROY, 0, 0]);
    w.refused(call::ALLOCATE, [destroy, 1, 0, 0], status::NOT_PERMITTED);
    w.ok(call::DESTROY, [destroy, 0, 0, 0]);
    w.all_back();
}

#[test]
fn every_kind_of_object_goes_and_its_capabilities_answer_gone() {
    let mut w = world();
    let sub = w.sub;
    let memory = w.ok(call::ALLOCATE, [sub, 3, 0, 0]);
    let endpoint = w.create(sub, ENDPOINT);
    let notification = w.create(sub, NOTIFICATION);
    let reply = w.create(sub, REPLY);
    let inner = w.ok(call::SPLIT, [sub, 40, 0, 0]);
    let deep = w.ok(call::ALLOCATE, [inner, 4, 0, 0]);
    let (child, thread, _) = w.child(sub, 0);
    let copy = w.ok(call::DERIVE, [memory, rights::ALL, 0, 0]);
    w.rig.paused = true;
    assert_eq!(
        w.rig.call(w.p, call::DESTROY, [sub, 0, 0, 0]),
        Outcome::Blocked
    );
    assert_eq!(w.finish(), Outcome::Reply(OK));
    w.rig.paused = false;
    w.all_back();
    assert_eq!(w.rig.frames_used(), w.used);
    for slot in [memory, copy, deep] {
        w.gone(call::MAP, [slot, AT, 0, 0]);
    }
    w.gone(call::SIGNAL, [notification, 1, 0, 0]);
    w.gone(call::WAIT, [notification, 0, 0, 0]);
    w.gone(call::DERIVE, [reply, 0, 0, 0]);
    let args = [endpoint, 1, abi::NO_SLOTS, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(w.p, call::SEND, args), failed(status::GONE));
    w.gone(call::SPLIT, [inner, 1, 0, 0]);
    w.gone(call::DOMAIN_INFO, [child, 0, 0, 0]);
    w.gone(call::DOMAIN_END, [child, 0, 0, 0]);
    w.gone(call::THREAD_START, [thread, CODE, STACK, 0]);
    w.gone(call::DESTROY, [sub, 0, 0, 0]);
    w.gone(call::ALLOCATE, [sub, 1, 0, 0]);
    // Deleting frees the slot, and no more.
    for slot in [
        sub,
        memory,
        copy,
        endpoint,
        notification,
        reply,
        inner,
        deep,
        child,
        thread,
    ] {
        w.ok(call::DELETE, [slot, 0, 0, 0]);
        w.refused(call::DELETE, [slot, 0, 0, 0], status::NO_CAPABILITY);
    }
    w.all_back();
}

#[test]
fn a_dead_capability_can_be_sent_and_revoked_and_arrives_dead() {
    let mut w = world();
    let endpoint = w.endpoint;
    let q = other(&mut w, &[(endpoint, rights::RECEIVE)]);
    let reply = w.rig.ok(q, call::CREATE, [B, REPLY, 0, 0])[1];
    let memory = w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
    let child = w.ok(call::DERIVE, [memory, rights::ALL, 0, 0]);
    w.destroy();
    let slots = child | 0xffff_ffff_ffff_0000;
    let args = [EP, 1, slots, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(w.p, call::SEND, args), Outcome::Blocked);
    let receive = [reply << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0];
    assert!(matches!(
        w.rig.call8(q, call::RECEIVE, receive),
        Outcome::Reply([status::OK, ..])
    ));
    let got = w.rig.answer(q)[2] & 0xffff;
    assert_eq!(
        w.rig.call(q, call::MAP, [got, AT, 0, 0]),
        failed(status::GONE)
    );
    w.ok(call::REVOKE, [memory, 0, 0, 0]);
    w.refused(call::MAP, [child, AT, 0, 0], status::NO_CAPABILITY);
    w.gone(call::MAP, [memory, AT, 0, 0]);
    no_capability_reaches_nothing(&w.rig);
}

#[test]
fn a_capability_in_a_queued_message_arrives_dead() {
    let mut w = world();
    let endpoint = w.endpoint;
    let q = other(&mut w, &[(endpoint, rights::RECEIVE)]);
    let reply = w.rig.ok(q, call::CREATE, [B, REPLY, 0, 0])[1];
    let memory = w.ok(call::ALLOCATE, [w.sub, 2, 0, 0]);
    // The sender queues with the capability on an endpoint that stays.
    let slots = memory | 0xffff_ffff_ffff_0000;
    let args = [EP, 1, slots, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(w.p, call::SEND, args), Outcome::Blocked);
    let (rig, sub) = (&mut w.rig, w.sub_object);
    let second = {
        let budget = rig.budget(BUDGET);
        rig.spawn(&[(sub, rights::DESTROY)], budget)
    };
    assert_eq!(
        rig.call(second, call::DESTROY, [0, 0, 0, 0]),
        Outcome::Reply(OK)
    );
    let receive = [reply << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0];
    assert!(matches!(
        w.rig.call8(q, call::RECEIVE, receive),
        Outcome::Reply([status::OK, ..])
    ));
    let got = w.rig.answer(q)[2] & 0xffff;
    assert_eq!(
        w.rig.call(q, call::MAP, [got, AT, 0, 0]),
        failed(status::GONE)
    );
    assert_eq!(
        w.rig.call(q, call::DELETE, [got, 0, 0, 0]),
        Outcome::Reply(OK)
    );
    assert_eq!(w.rig.woken(w.p), Some(OK));
    no_capability_reaches_nothing(&w.rig);
    w.rig.check();
}

#[test]
fn whoever_waits_at_what_goes_is_woken_with_gone() {
    let mut w = world();
    let endpoint = w.create(w.sub, ENDPOINT);
    let notification = w.create(w.sub, NOTIFICATION);
    let empty = [];
    let receiver = other(&mut w, &empty);
    let sender = other(&mut w, &empty);
    let waiter = other(&mut w, &empty);
    let reply = w.rig.ok(receiver, call::CREATE, [B, REPLY, 0, 0])[1];
    let other_end = w.create(w.sub, ENDPOINT);
    let e = give(&w.rig, w.p, endpoint, receiver);
    let s = give(&w.rig, w.p, other_end, sender);
    let n = give(&w.rig, w.p, notification, waiter);
    let receive = [e | reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(receiver, call::RECEIVE, receive),
        Outcome::Blocked
    );
    let send = [s, 1, abi::NO_SLOTS, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(sender, call::SEND, send), Outcome::Blocked);
    assert_eq!(
        w.rig.call(waiter, call::WAIT, [n, 0, 0, NEVER]),
        Outcome::Blocked
    );
    w.destroy();
    for q in [receiver, sender, waiter] {
        assert_eq!(w.rig.woken(q), Some([status::GONE, 0, 0]), "thread {q}");
    }
    w.all_back();
}

#[test]
fn a_caller_bound_to_a_reply_object_that_goes_is_woken() {
    let mut w = world();
    let endpoint = w.endpoint;
    let server = other(&mut w, &[(endpoint, rights::RECEIVE)]);
    let client = other(&mut w, &[(endpoint, rights::SEND)]);
    let reply = w.create(w.sub, REPLY);
    let r = give(&w.rig, w.p, reply, server);
    let receive = [r << 16, 0, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(server, call::RECEIVE, receive),
        Outcome::Blocked
    );
    let args = [0, 1, abi::NO_SLOTS, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(client, call::CALL, args), Outcome::Blocked);
    assert!(w.rig.woken(server).is_some());
    w.destroy();
    assert_eq!(w.rig.woken(client), Some([status::GONE, 0, 0]));
    assert_eq!(
        w.rig.call(server, call::DELETE, [r, 0, 0, 0]),
        Outcome::Reply(OK)
    );
    w.all_back();
}

#[test]
fn memory_is_unmapped_from_every_domain_before_it_is_freed() {
    let mut w = world();
    let endpoint = w.endpoint;
    let q = other(&mut w, &[(endpoint, rights::RECEIVE)]);
    let memory = w.ok(call::ALLOCATE, [w.sub, 3, 0, 0]);
    let there = give(&w.rig, w.p, memory, q);
    w.ok(call::MAP, [memory, AT, 0, 0]);
    w.ok(call::MAP, [memory, AT + 0x10_0000, 0, 0]);
    w.rig.ok(q, call::MAP, [there, AT, 0, 0]);
    let used_by_others = [w.rig.domain(w.p), w.rig.domain(q)];
    w.destroy();
    for d in used_by_others {
        assert!(!w.mapped(d, AT) && !w.mapped(d, AT + 0x10_0000));
    }
    assert!(!w.rig.can_read(q, AT as usize));
    w.all_back();
}

#[test]
fn a_running_thread_is_waited_for() {
    let mut w = world();
    let (child, thread, t) = w.child(w.sub, 1);
    w.rig.paused = true;
    let sub = w.sub;
    assert_eq!(
        w.rig.call(w.p, call::DESTROY, [sub, 0, 0, 0]),
        Outcome::Blocked
    );
    // Its core has been told, and has not come back: nothing of it can go.
    for _ in 0..20 {
        assert_eq!(w.rig.step(w.p), Outcome::Blocked);
    }
    assert!(w.rig.alive(t));
    assert!(w.rig.exists(w.sub_object));
    // Meanwhile nothing more is paid for by it.
    w.gone(call::ALLOCATE, [sub, 1, 0, 0]);
    w.gone(call::SPLIT, [sub, 1, 0, 0]);
    w.gone(call::CREATE, [sub, ENDPOINT, 0, 0]);
    w.gone(call::DOMAIN_CREATE, [sub, 0, 0, 0]);
    w.gone(call::THREAD_CREATE, [sub, NO_SLOT, 0, 0]);
    w.gone(call::THREAD_CREATE, [B, child, 0, 0]);
    let mine = w.ok(call::ALLOCATE, [B, 1, 0, 0]);
    w.gone(call::MAP_INTO, [child, mine, AT, RW]);
    let args = [child, mine, 0, rights::ALL, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(w.p, call::DOMAIN_GIVE, args),
        failed(status::GONE)
    );
    w.gone(call::FAULT_HANDLER, [thread, EP, 1, 0]);
    w.ok(call::DELETE, [mine, 0, 0, 0]);
    // Looking is not adding.
    w.ok(call::DOMAIN_INFO, [child, 0, 0, 0]);
    assert_eq!(w.finish(), Outcome::Reply(OK));
    assert!(!w.rig.alive(t));
    w.all_back();
}

#[test]
fn a_thread_it_pays_for_in_a_domain_that_stays_is_stopped() {
    let mut w = world();
    let (child, _, stays) = w.child(B, 0);
    let (thread, t) = w.thread(w.sub, child, 0);
    w.rig.scheduler.interrupted(w.rig.scheduler.id(t));
    let d = w.domain_of(child);
    w.destroy();
    assert!(!w.rig.alive(t));
    assert!(w.rig.alive(stays));
    assert!(w.rig.scheduler.global().domains[d].is_some());
    w.gone(call::THREAD_STOP, [thread, 0, 0, 0]);
    w.ok(call::DOMAIN_INFO, [child, 0, 0, 0]);
    let [_, state, threads, ..] = w.rig.answer(w.p);
    assert_eq!((state, threads), (domain::state::RUNNING, 1));
    no_capability_reaches_nothing(&w.rig);
    w.rig.check();
}

#[test]
fn a_blocked_thread_of_a_destroyed_domain_leaves_its_queue() {
    let mut w = world();
    let (child, thread, t) = w.child(w.sub, 0);
    let _ = thread;
    let d = w.domain_of(child);
    let args = [child, EP, 0, rights::ALL, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(w.p, call::DOMAIN_GIVE, args),
        Outcome::Reply(OK)
    );
    let args = [0, 1, abi::NO_SLOTS, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(t, call::SEND, args), Outcome::Blocked);
    w.destroy();
    assert!(!w.rig.alive(t));
    assert!(w.rig.scheduler.global().domains[d].is_none());
    // Nothing is queued: a receive waits.
    let reply = w.create(B, REPLY);
    let receive = [reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(
        w.rig.call8(w.p, call::RECEIVE, receive),
        Outcome::Blocked
    );
    w.rig.check();
}

#[test]
fn a_handler_that_goes_counts_as_none_and_a_queued_fault_finds_another() {
    for queued in [false, true] {
        let mut w = world();
        let endpoint = w.create(w.sub, ENDPOINT);
        let (child, thread, t) = w.child(B, 0);
        w.ok(call::FAULT_HANDLER, [thread, endpoint, 7, 0]);
        // The default, on an endpoint that stays.
        w.ok(call::FAULT_HANDLER, [child, EP, 8, 0]);
        let context = FakeContext {
            entry: CODE as usize,
            stack: STACK as usize,
            argument: 0x5000,
            result: None,
        };
        if queued {
            assert_eq!(w.rig.fault_as(t, "write", context), Outcome::Blocked);
            w.destroy();
        } else {
            w.destroy();
            assert_eq!(w.rig.fault_as(t, "write", context), Outcome::Blocked);
        }
        // It waits at the default now.
        let reply = w.create(B, REPLY);
        let receive = [reply << 16, 0, NONE, NEVER, 0, 0, 0, 0];
        assert!(
            matches!(
                w.rig.call8(w.p, call::RECEIVE, receive),
                Outcome::Reply([status::OK, ..])
            ),
            "queued {queued}"
        );
        assert_eq!(w.rig.answer(w.p)[3], 8);
        assert!(w.rig.alive(t));
        no_capability_reaches_nothing(&w.rig);
        w.rig.check();
    }
}

#[test]
fn devices_interrupts_and_ports_are_taken_back() {
    let mut w = world();
    let (control, notification) = (w.control, w.notification);
    let sub = w.sub_object;
    // A driver on the sub-budget, which makes a line, ports and registers.
    let q = w.rig.spawn(
        &[
            (control, rights::CONTROL),
            (notification, rights::SIGNAL | rights::WAIT),
        ],
        sub,
    );
    let line = w.rig.ok(q, call::INTERRUPT_CREATE, [0, 33, 0, 0])[1];
    w.rig.ok(q, call::INTERRUPT_BIND, [line, 1, 1, 0]);
    let ports = w.rig.ok(q, call::PORTS_CREATE, [0, 0x3f8, 8, 0])[1];
    let registers = w
        .rig
        .ok(q, call::DEVICE_MEMORY, [0, DEVICE_BASE as u64, 2, 0])[1];
    let theirs = give(&w.rig, q, line, w.p);
    let mapped = give(&w.rig, q, registers, w.p);
    let their_ports = give(&w.rig, q, ports, w.p);
    w.ok(call::MAP, [mapped, AT, 0, 0]);
    assert!(w.rig.world.unmasked(33));
    w.destroy();
    assert!(!w.rig.world.unmasked(33), "the line is masked");
    assert!(!w.mapped(w.rig.domain(w.p), AT));
    w.gone(call::INTERRUPT_ACK, [theirs, 0, 0, 0]);
    w.gone(call::MAP, [mapped, AT, 0, 0]);
    w.gone(call::MAP, [their_ports, AT, 0, 0]);
    w.all_back();
    // All can be made again.
    w.ok(call::INTERRUPT_CREATE, [CONTROL, 33, 0, 0]);
    w.ok(call::PORTS_CREATE, [CONTROL, 0x3f8, 8, 0]);
    w.ok(call::DEVICE_MEMORY, [CONTROL, DEVICE_BASE as u64, 2, 0]);
}

#[test]
fn a_notification_a_line_is_bound_to_is_unbound_and_the_line_masked() {
    let mut w = world();
    let notification = w.create(w.sub, NOTIFICATION);
    let line = w.ok(call::INTERRUPT_CREATE, [CONTROL, 33, 0, 0]);
    w.ok(call::INTERRUPT_BIND, [line, notification, 1, 0]);
    w.destroy();
    assert!(!w.rig.world.unmasked(33));
    // The line was this program's, and it may bind it again.
    w.ok(call::INTERRUPT_BIND, [line, NOTIFY, 1, 0]);
    assert!(w.rig.world.unmasked(33));
    w.all_back();
}

#[test]
fn a_stale_capability_never_names_what_takes_its_number() {
    let mut w = world();
    let old = w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
    let number = w.rig.object_in(w.p, old).unwrap();
    w.destroy();
    // Another budget's first chunk takes the number of the one that went: a
    // chunk's number is its frame's, and the lowest free frame goes first, so
    // budgets that each make a first object take the frames in turn.
    let mut reused = None;
    for _ in 0..8 {
        let other = w.ok(call::SPLIT, [B, 4, 0, 0]);
        let new = w.create(other, ENDPOINT);
        if w.rig.object_in(w.p, new).map(ObjectId::index) == Some(number.index()) {
            reused = Some(new);
            break;
        }
    }
    let new = reused.expect("the number is used again");
    w.gone(call::MAP, [old, AT, 0, 0]);
    w.gone(call::DERIVE, [old, rights::ALL, 0, 0]);
    // Deleting the stale one takes nothing from the new one.
    w.ok(call::DELETE, [old, 0, 0, 0]);
    let copy = w.ok(call::DERIVE, [new, rights::ALL, 0, 0]);
    assert!(!w.rig.exists(number), "the old id finds nothing in the new one's place");
    assert!(w.rig.exists(w.rig.object_in(w.p, new).unwrap()));
    w.ok(call::DELETE, [copy, 0, 0, 0]);
    w.rig.check();
}

#[test]
fn any_holder_carries_on_where_another_stopped() {
    let mut w = world();
    let sub = w.sub;
    for _ in 0..6 {
        w.ok(call::ALLOCATE, [sub, 2, 0, 0]);
    }
    // A second thread of `p` begins, and is stopped after a step.
    let cap = w.ok(call::THREAD_CREATE, [B, NO_SLOT, 0, 0]);
    w.ok(call::THREAD_START, [cap, CODE, STACK, 0]);
    let t = w.thread_of(cap);
    let id = w.rig.scheduler.id(t);
    let run = w.rig.world.take_run(id).expect("queued");
    assert!(w.rig.scheduler.admit(run.id(), 1).is_some());
    w.rig.paused = true;
    w.rig.core = 1;
    assert_eq!(
        w.rig.call(t, call::DESTROY, [sub, 0, 0, 0]),
        Outcome::Blocked
    );
    w.rig.core = 0;
    assert!(w.rig.exists(w.sub_object));
    let p = w.p;
    assert_eq!(
        w.rig.call(p, call::THREAD_STOP, [cap, 0, 0, 0]),
        Outcome::Blocked
    );
    w.rig.scheduler.interrupted(id);
    w.rig.collect();
    assert_eq!(w.rig.woken(p), Some(OK));
    w.gone(call::ALLOCATE, [sub, 1, 0, 0]);
    w.rig.paused = false;
    w.destroy();
    w.ok(call::DELETE, [cap, 0, 0, 0]);
    w.all_back();
}

#[test]
fn two_at_once_are_both_answered() {
    let mut w = world();
    let sub = w.sub_object;
    for _ in 0..4 {
        w.ok(call::ALLOCATE, [w.sub, 2, 0, 0]);
    }
    let q = other(&mut w, &[(sub, rights::DESTROY)]);
    w.rig.paused = true;
    assert_eq!(
        w.rig.call(w.p, call::DESTROY, [w.sub, 0, 0, 0]),
        Outcome::Blocked
    );
    assert_eq!(
        w.rig.call(q, call::DESTROY, [0, 0, 0, 0]),
        Outcome::Blocked
    );
    assert_eq!(w.rig.finish_work(q), Outcome::Reply(OK));
    assert_eq!(w.rig.step(w.p), Outcome::Reply(OK));
    w.rig.paused = false;
    w.all_back();
}

#[test]
fn destroying_the_budget_that_pays_for_the_caller_ends_it_and_finishes() {
    // Its domain and thread; only its domain; only its thread. And a budget
    // below the one destroyed.
    for (domain_dies, thread_dies, deep) in [
        (true, true, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let mut w = world();
        let pays = if deep {
            w.ok(call::SPLIT, [w.sub, 100, 0, 0])
        } else {
            w.sub
        };
        let child_budget = if domain_dies { pays } else { B };
        let child = w.ok(call::DOMAIN_CREATE, [child_budget, 0, 0, 0]);
        let thread_budget = if thread_dies { pays } else { B };
        let (_, t) = w.thread(thread_budget, child, 0);
        // A thread beside it, on the same budgets, on another core.
        let (_, beside) = w.thread(thread_budget, child, 1);
        let args = [child, w.sub, 0, rights::ALL, 0, 0, 0, 0];
        assert_eq!(
            w.rig.call8(w.p, call::DOMAIN_GIVE, args),
            Outcome::Reply(OK)
        );
        let kept = w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
        let d = w.domain_of(child);
        w.rig.paused = true;
        assert_eq!(
            w.rig.call(t, call::DESTROY, [0, 0, 0, 0]),
            Outcome::Blocked
        );
        let mut outcome = Outcome::Blocked;
        for _ in 0..100 {
            if thread_dies || domain_dies {
                w.rig.scheduler.interrupted(w.rig.scheduler.id(beside));
            }
            outcome = w.rig.step(t);
            if outcome != Outcome::Blocked {
                break;
            }
        }
        let case = (domain_dies, thread_dies, deep);
        if domain_dies || thread_dies {
            assert_eq!(outcome, Outcome::Ended, "{case:?}");
        }
        assert!(!w.rig.alive(t), "{case:?}");
        w.rig.paused = false;
        assert!(!w.rig.exists(w.sub_object), "{case:?}");
        assert_eq!(
            w.rig.scheduler.global().domains[d].is_some(),
            !domain_dies && w.rig.alive(beside),
            "{case:?}"
        );
        w.gone(call::MAP, [kept, AT, 0, 0]);
        if !domain_dies {
            // The domain stays, ended with its last thread.
            w.ok(call::DOMAIN_INFO, [child, 0, 0, 0]);
        }
        no_capability_reaches_nothing(&w.rig);
        w.rig.check();
    }
}

#[test]
fn budgets_go_only_so_deep() {
    let mut w = world();
    let mut deepest = w.sub;
    let mut made = 1;
    while let Outcome::Reply([status::OK, slot, _]) =
        w.rig.call(w.p, call::SPLIT, [deepest, 100 - made, 0, 0])
    {
        deepest = slot;
        made += 1;
    }
    assert_eq!(made, abi::budget::MAX_DEPTH);
    w.refused(call::SPLIT, [deepest, 1, 0, 0], status::FULL);
    w.ok(call::ALLOCATE, [deepest, 1, 0, 0]);
    w.destroy();
    w.all_back();
}

#[test]
fn a_budget_destroyed_from_below_leaves_its_parent() {
    let mut w = world();
    let inner = w.ok(call::SPLIT, [w.sub, 50, 0, 0]);
    let mine = w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
    let theirs = w.ok(call::ALLOCATE, [inner, 1, 0, 0]);
    let left = w.rig.left(w.sub_object);
    w.ok(call::DESTROY, [inner, 0, 0, 0]);
    assert!(w.rig.left(w.sub_object) >= left + 50);
    w.gone(call::MAP, [theirs, AT, 0, 0]);
    w.ok(call::MAP, [mine, AT, 0, 0]);
    w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
    w.destroy();
    w.all_back();
}

#[test]
fn what_was_reclaimed_is_counted() {
    use crate::metrics::Reclaimed;
    let mut w = world();
    w.rig.whole_pass();
    w.create(w.sub, ENDPOINT);
    w.ok(call::ALLOCATE, [w.sub, 1, 0, 0]);
    w.destroy();
    let metrics = w.rig.scheduler.metrics();
    assert_eq!(metrics.budgets_destroyed(), 1);
    assert_eq!(metrics.reclaimed(Reclaimed::Endpoint), 1);
    assert_eq!(metrics.reclaimed(Reclaimed::Memory), 1);
    assert_eq!(metrics.teardown_steps(), 3);
}

/// One thing made in the budgets of a random teardown.
#[derive(Clone, Copy, Debug)]
enum Make {
    Split(u64),
    Memory(u64),
    Object(u64),
    Domain,
    Thread,
    Map,
    Give,
    Copy,
    Handler,
    Wait,
}

fn make() -> impl Strategy<Value = (Make, usize, usize)> {
    let what = prop_oneof![
        (1u64..40).prop_map(Make::Split),
        (1u64..4).prop_map(Make::Memory),
        (0u64..3).prop_map(Make::Object),
        Just(Make::Domain),
        Just(Make::Thread),
        Just(Make::Map),
        Just(Make::Give),
        Just(Make::Copy),
        Just(Make::Handler),
        Just(Make::Wait),
    ];
    (what, any::<usize>(), any::<usize>())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 96 }))]

    #[test]
    fn after_destroy_everything_is_back_and_nothing_reaches_it(
        makes in proptest::collection::vec(make(), 0..40),
    ) {
        let mut w = world();
        let p = w.p;
        // Budgets in the subtree, objects by slot, and domains.
        let mut budgets = vec![w.sub];
        let mut objects: Vec<u64> = vec![EP, NOTIFY];
        let mut domains: Vec<u64> = Vec::new();
        for (what, a, b) in makes {
            let budget = budgets[a % budgets.len()];
            let object = objects[a % objects.len()];
            let other = objects[b % objects.len()];
            let domain = (!domains.is_empty()).then(|| domains[b % domains.len()]);
            let result = match what {
                Make::Split(pages) => Some((call::SPLIT, [budget, pages, 0, 0])),
                Make::Memory(pages) => Some((call::ALLOCATE, [budget, pages, 0, 0])),
                Make::Object(kind) => Some((call::CREATE, [budget, kind, 0, 0])),
                Make::Domain => Some((call::DOMAIN_CREATE, [budget, 0, 0, 0])),
                Make::Thread => domain.map(|d| (call::THREAD_CREATE, [budget, d, 0, 0])),
                Make::Map => Some((call::MAP, [object, AT + (b % 8) as u64 * 0x1_0000, 0, 0])),
                Make::Give => {
                    if let Some(d) = domain {
                        let args = [d, object, (b % 8) as u64, rights::ALL, 0, 0, 0, 0];
                        w.rig.call8(p, call::DOMAIN_GIVE, args);
                        w.rig.call(p, call::MAP_INTO, [d, object, AT, RO]);
                    }
                    None
                }
                Make::Copy => Some((call::DERIVE, [object, rights::ALL, 0, 0])),
                Make::Handler => domain.map(|d| (call::FAULT_HANDLER, [d, other, 1, 0])),
                Make::Wait => {
                    // A thread of a domain sends to what it was given.
                    if let Some(d) = domain {
                        let e = w.domain_of(d);
                        let t = (0..MAX_THREADS).find(|&t| {
                            w.rig.alive(t)
                                && w.rig.domain(t) == e
                                && matches!(w.rig.state(t), State::Ready)
                        });
                        if let Some(t) = t {
                            let args = [(b % 8) as u64, 1, abi::NO_SLOTS, NEVER, 0, 0, 0, 0];
                            w.rig.call8(t, call::SEND, args);
                        }
                    }
                    None
                }
            };
            let Some((number, args)) = result else {
                continue;
            };
            let Outcome::Reply([status::OK, slot, _]) = w.rig.call(p, number, args) else {
                continue;
            };
            match what {
                Make::Split(_) => budgets.push(slot),
                Make::Memory(_) | Make::Object(_) | Make::Copy => objects.push(slot),
                Make::Domain => domains.push(slot),
                Make::Thread => {
                    w.rig.ok(p, call::THREAD_START, [slot, CODE, STACK, 0]);
                    let t = w.thread_of(slot);
                    let id = w.rig.scheduler.id(t);
                    let run = w.rig.world.take_run(id).expect("queued");
                    prop_assert!(w.rig.scheduler.admit(run.id(), a % 2).is_some());
                }
                _ => {}
            }
        }
        w.rig.paused = true;
        let first = w.rig.call(p, call::DESTROY, [w.sub, 0, 0, 0]);
        let outcome = if first == Outcome::Blocked { w.finish() } else { first };
        prop_assert_eq!(outcome, Outcome::Reply(OK));
        prop_assert!(!w.rig.exists(w.sub_object));
        no_capability_reaches_nothing(&w.rig);
        // What `p` made for itself, mappings' page tables and chunks of its
        // own aside, nothing is missing: the whole sub-budget is back.
        prop_assert!(w.rig.left(w.budget) + 8 >= w.left);
        w.rig.check();
        for slot in budgets {
            prop_assert_eq!(
                w.rig.call(p, call::ALLOCATE, [slot, 1, 0, 0]),
                failed(status::GONE)
            );
        }
    }
}

/// Whoever else holds the registers of a device that is being destroyed maps
/// them again between any two steps: refused, or the `DESTROY` would take that
/// mapping away in every step and never come to the registers themselves.
#[test]
fn a_holder_of_a_devices_registers_cannot_keep_their_destroy_going() {
    let mut w = world();
    let (control, sub) = (w.control, w.sub_object);
    let q = w.rig.spawn(&[(control, rights::CONTROL)], sub);
    let registers = w.rig.ok(q, call::DEVICE_MEMORY, [0, DEVICE_BASE as u64, 2, 0])[1];
    let object = w.rig.object_in(q, registers).expect("made");
    let x = other(&mut w, &[]);
    let held = give(&w.rig, q, registers, x);
    w.rig.ok(x, call::MAP, [held, AT, 0, 0]);
    w.rig.paused = true;
    let (p, slot) = (w.p, w.sub);
    let mut outcome = w.rig.call(p, call::DESTROY, [slot, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(steps < 60, "the DESTROY does not end: {} holds the registers", w.rig.exists(object));
        if w.rig.alive(q) {
            let id = w.rig.scheduler.id(q);
            w.rig.scheduler.interrupted(id);
        }
        let again = w.rig.call(x, call::MAP, [held, AT + steps * 0x1_0000, 0, 0]);
        // Before the first step that ends the driver it is as good as any.
        assert!(matches!(again, Outcome::Reply([status::OK | status::GONE, ..])), "{again:?}");
        outcome = w.rig.step(p);
        steps += 1;
    }
    assert_eq!(outcome, Outcome::Reply(OK));
    assert!(!w.rig.exists(object));
    assert_eq!(w.rig.call(x, call::MAP, [held, AT, 0, 0]), failed(status::GONE));
    w.rig.check();
}

/// A `MAP` of such registers that has more holds to come when the `DESTROY`
/// begins answers `GONE` at its next one, with nothing left mapped.
#[test]
fn a_map_of_a_devices_registers_stops_when_their_destroy_begins() {
    let mut w = world();
    let (control, sub) = (w.control, w.sub_object);
    let q = w.rig.spawn(&[(control, rights::CONTROL)], sub);
    let registers = w.rig.ok(q, call::DEVICE_MEMORY, [0, DEVICE_BASE as u64, 8, 0])[1];
    let object = w.rig.object_in(q, registers).expect("made");
    let x = other(&mut w, &[]);
    let held = give(&w.rig, q, registers, x);
    w.rig.scheduler.global().map_step = 1;
    w.rig.paused = true;
    assert_eq!(w.rig.call(x, call::MAP, [held, AT, 0, 0]), Outcome::Blocked);
    let d = w.rig.domain(x);
    let mapped = |w: &World| {
        let all = w.rig.scheduler.progress(d);
        all.into_iter().find(|m| m.0 as u64 == AT).map(|m| m.1)
    };
    assert_eq!(mapped(&w), Some(1));
    let (p, slot) = (w.p, w.sub);
    assert_eq!(w.rig.call(p, call::DESTROY, [slot, 0, 0, 0]), Outcome::Blocked);
    assert!(w.rig.exists(object), "the steps have not come to it");
    assert_eq!(w.rig.step(x), failed(status::GONE));
    assert_eq!(mapped(&w), None);
    w.rig.check();
}

/// An object with more holders than one hold makes dead: between two steps the
/// holders left copy it, use it, move and delete it, and the `DESTROY` ends
/// all the same, with every capability to it dead.
#[test]
fn holders_act_between_the_steps_that_make_their_capabilities_dead() {
    for kind in [NOTIFICATION, ENDPOINT, abi::kind::CONTEXT] {
        let mut w = world();
        w.rig.whole_pass();
        let made = w.create(w.sub, kind);
        let object = w.rig.object_in(w.p, made).expect("made");
        let (q, r) = (other(&mut w, &[]), other(&mut w, &[]));
        for to in [q, r] {
            while w.rig.scheduler.free_slots(w.rig.domain(to)) != 0 {
                give(&w.rig, w.p, made, to);
            }
        }
        let held = |w: &World| {
            let domains = [q, r].map(|p| w.rig.domain(p));
            let slots = domains.iter().flat_map(|&d| (0..cap::SLOTS as u64).map(move |slot| (d, slot)));
            let live = slots.filter(|&(d, slot)| w.rig.scheduler.capability_of(d, slot).is_some_and(|c| c.object == object));
            live.collect::<Vec<_>>()
        };
        let before = held(&w).len();
        assert!(before > crate::scheduler::DEAD_BATCH, "{before} holders");
        w.rig.paused = true;
        let (p, sub) = (w.p, w.sub);
        assert_eq!(w.rig.call(p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Blocked);
        let left = held(&w);
        assert!(!left.is_empty() && left.len() <= before - crate::scheduler::DEAD_BATCH);
        w.rig.check();
        // Whoever still has one deletes it, and copies another in its place.
        let (d, slot) = left[0];
        let who = if d == w.rig.domain(q) { q } else { r };
        let source = left.iter().find(|&&(e, s)| e == d && s != slot).expect("two").1;
        w.rig.ok(who, call::DELETE, [slot, 0, 0, 0]);
        w.rig.ok(who, call::DERIVE, [source, rights::ALL, 0, 0]);
        w.rig.check();
        let mut outcome = Outcome::Blocked;
        for _ in 0..8 {
            outcome = w.rig.step(p);
            w.rig.check();
            if outcome != Outcome::Blocked {
                break;
            }
        }
        assert_eq!(outcome, Outcome::Reply(OK));
        assert!(!w.rig.exists(object) && held(&w).is_empty());
        no_capability_reaches_nothing(&w.rig);
    }
}

/// A budget that many name: they are made dead a batch a hold, and the call
/// that destroys it is answered only when none is left.
#[test]
fn a_budget_with_many_holders_goes_in_steps() {
    let mut w = world();
    w.rig.whole_pass();
    let q = other(&mut w, &[]);
    while w.rig.scheduler.free_slots(w.rig.domain(q)) != 0 {
        give(&w.rig, w.p, w.sub, q);
    }
    while w.rig.scheduler.free_slots(w.rig.domain(w.p)) != 0 {
        w.ok(call::DERIVE, [w.sub, rights::ALL, 0, 0]);
    }
    w.rig.paused = true;
    let (p, sub, object) = (w.p, w.sub, w.sub_object);
    let mut outcome = w.rig.call(p, call::DESTROY, [sub, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(w.rig.exists(object), "answered when it is gone");
        w.rig.check();
        outcome = w.rig.step(p);
        steps += 1;
        assert!(steps < 10);
    }
    assert!(steps > 0, "more than one hold");
    assert_eq!(outcome, Outcome::Reply(OK));
    assert!(!w.rig.exists(object));
    no_capability_reaches_nothing(&w.rig);
    w.rig.check();
}
