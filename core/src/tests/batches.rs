//! An ended domain's capabilities removed over several holds of the lock
//! (`docs/revocation.md`): what each hold takes, and what others may do
//! between two.

use proptest::prelude::*;

use super::harness::{Outcome, Rig};
use crate::cap::{self, rights};
use crate::scheduler::{BUDGET_SLOT, DROP_STEP, MAX_DOMAINS, NO_SLOT, NONE, call, status};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const CODE: u64 = USER_BASE as u64;
const STACK_TOP: u64 = USER_BASE as u64 + (1 << 30);
const OK: [u64; 3] = [status::OK, 0, 0];
/// The parent's capabilities: an endpoint and a notification.
const EP: u64 = 0;
const NOTE: u64 = 1;
/// What a hold removes where a test makes it less.
const FEW: usize = 3;

struct World {
    rig: Rig,
    p: usize,
    /// The budget the child and what the parent makes are paid from.
    sub: u64,
    child: u64,
    /// The child's domain slot.
    e: usize,
}

fn world() -> World {
    let mut rig = Rig::new(16384);
    let endpoint = rig.endpoint();
    let note = rig.notification();
    let budget = rig.budget(4000);
    let p = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::RECEIVE | rights::GRANT),
            (note, rights::ALL),
        ],
        budget,
    );
    let sub = rig.ok(p, call::SPLIT, [B, 3000, 0, 0])[1];
    let child = rig.ok(p, call::DOMAIN_CREATE, [sub, 0, 0, 0])[1];
    let e = domain(&rig, p, child);
    World { rig, p, sub, child, e }
}

fn domain(rig: &Rig, p: usize, slot: u64) -> usize {
    let object = rig.object_in(p, slot).expect("a capability");
    match rig.scheduler.global().objects.get(object) {
        Some(&crate::object::Object::Domain { slot, .. }) => slot,
        _ => panic!("not a domain"),
    }
}

fn held(rig: &Rig, d: usize) -> usize {
    cap::SLOTS - rig.scheduler.free_slots(d).count_ones() as usize
}

impl World {
    /// Puts the parent's `here` into the child's `there`.
    fn give(&mut self, here: u64, there: u64) {
        let args = [self.child, here, there, rights::ALL, 0, 0, 0, 0];
        assert_eq!(self.rig.call8(self.p, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
    }

    /// The notification in every slot of the child from `from` to `to`.
    fn fill(&mut self, from: u64, to: u64) {
        for there in from..to {
            self.give(NOTE, there);
        }
    }

    fn few(&mut self) {
        self.rig.scheduler.global().drop_step = (FEW, 128);
    }

    /// A thread of domain `target` (`NO_SLOT`: the parent's own), started and
    /// taken up by `core`.
    fn thread(&mut self, target: u64, core: usize) -> usize {
        let slot = self.rig.ok(self.p, call::THREAD_CREATE, [B, target, 0, 0])[1];
        self.rig.ok(self.p, call::THREAD_START, [slot, CODE, STACK_TOP, 5]);
        let object = self.rig.object_in(self.p, slot).unwrap();
        let t = match self.rig.scheduler.global().objects.get(object) {
            Some(&crate::object::Object::Thread { slot, .. }) => slot,
            _ => panic!("not a thread"),
        };
        let run = self.rig.world.take_run(self.rig.scheduler.id(t)).expect("queued by the start");
        assert!(self.rig.scheduler.admit(run.id(), core).is_some());
        t
    }

    /// `DOMAIN_END` of the child by `t`: true if it takes more than the call.
    fn end(&mut self, t: usize) -> bool {
        self.rig.paused = true;
        match self.rig.call(t, call::DOMAIN_END, [self.child, 0, 0, 0]) {
            Outcome::Blocked => true,
            outcome => {
                assert_eq!(outcome, Outcome::Reply(OK));
                false
            }
        }
    }

    /// The steps of the thread made to free the child, until it is gone.
    fn free(&mut self) {
        let Some(u) = self.rig.undertaker() else {
            return;
        };
        self.rig.finish_work(u);
        assert!(self.rig.scheduler.global().domains[self.e].is_none());
    }
}

/// The first hold marks every capability and removes only so many; each step
/// removes no more, and the call is answered when none is left.
#[test]
fn the_capabilities_go_a_few_a_hold_and_domain_end_waits_for_them() {
    let mut w = world();
    w.fill(0, 20);
    let other = w.thread(NO_SLOT, 1);
    w.few();
    assert!(w.end(w.p));
    assert_eq!((held(&w.rig, w.e), w.rig.scheduler.usable(w.e)), (20 - FEW, 0));
    w.rig.check();
    // Nothing can be put in or done with it meanwhile.
    let gone = w.rig.call(other, call::DOMAIN_END, [w.child, 0, 0, 0]);
    assert_eq!(gone, Outcome::Reply([status::GONE, 0, 0]));
    let args = [w.child, NOTE, 25, rights::ALL, 0, 0, 0, 0];
    let given = w.rig.call8(other, call::DOMAIN_GIVE, args);
    assert_eq!(given, Outcome::Reply([status::GONE, 0, 0]));
    let mut left = held(&w.rig, w.e);
    let outcome = loop {
        let outcome = w.rig.step(w.p);
        let now = held(&w.rig, w.e);
        assert!(left - now <= FEW, "a step removed {}", left - now);
        w.rig.check();
        if outcome != Outcome::Blocked {
            break outcome;
        }
        assert!(now < left, "every step gets on");
        left = now;
    };
    assert_eq!((outcome, held(&w.rig, w.e)), (Outcome::Reply(OK), 0));
    w.free();
    w.rig.check();
}

/// A domain that exits has no caller: the thread made to free it does it all.
#[test]
fn a_domain_that_exits_is_stripped_by_the_thread_that_frees_it() {
    let mut w = world();
    w.fill(0, cap::SLOTS as u64);
    let c = w.thread(w.child, 1);
    w.few();
    w.rig.core = 1;
    assert_eq!(w.rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!((held(&w.rig, w.e), w.rig.scheduler.usable(w.e)), (cap::SLOTS - FEW, 0));
    w.free();
    w.rig.check();
}

/// How a server's domain is ended.
#[derive(Clone, Copy, Debug)]
enum How {
    Ended,
    Exits,
}

/// A thread of the parent that may send to `send`, queued there with no
/// deadline.
fn queued(w: &mut World, send: u64) -> usize {
    let client = w.thread(NO_SLOT, 1);
    w.rig.core = 1;
    let message = [send, 1, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(client, call::SEND, message), Outcome::Blocked);
    w.rig.core = 0;
    client
}

/// A `SEND` to `send` that does not wait.
fn try_send(w: &mut World, by: usize, send: u64) -> Outcome {
    w.rig.core = 1;
    let outcome = w.rig.call8(by, call::SEND, [send, 1, NONE, 0, 0, 0, 0, 0]);
    w.rig.core = 0;
    outcome
}

/// Ends the child with the one call, and takes no step after it.
fn end_at_once(w: &mut World, how: How, server: Option<usize>) {
    match how {
        How::Ended => {
            w.end(w.p);
        }
        How::Exits => {
            let server = server.unwrap_or_else(|| w.thread(w.child, 1));
            w.rig.core = 1;
            assert_eq!(w.rig.call(server, call::EXIT, [0; 4]), Outcome::Ended);
            w.rig.core = 0;
        }
    }
}

/// What is left, by the caller's steps and the domain's own.
fn finish(w: &mut World) {
    if w.rig.scheduler.is_working(w.rig.scheduler.id(w.p)) {
        assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
    }
    w.free();
    assert_eq!(held(&w.rig, w.e), 0);
    w.rig.check();
}

const GONE: [u64; 3] = [status::GONE, 0, 0];

/// Callers queued at a server, and those that come after, are told `GONE` in
/// the hold that ends it, however much else it held.
#[test]
#[cfg_attr(miri, ignore = "many whole machines; runs natively")]
fn a_servers_callers_are_told_at_once_however_much_it_held() {
    for fillers in [2, 16, 17, 24] {
        for how in [How::Ended, How::Exits] {
            for receiving in [false, true] {
                let mut w = world();
                let send = w.rig.ok(w.p, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
                let reply = w.rig.ok(w.p, call::CREATE, [w.sub, 2, 0, 0])[1];
                w.fill(0, fillers);
                w.give(EP, 28);
                // `DOMAIN_GIVE` passes no reply object: as a message would.
                let at = w.rig.scheduler.give(w.rig.domain(w.p), reply, w.e, 0);
                w.rig.ok(w.p, call::DELETE, [EP, 0, 0, 0]);
                w.rig.ok(w.p, call::DELETE, [reply, 0, 0, 0]);
                let server = w.thread(w.child, 2);
                let mut caller = None;
                if receiving {
                    // The server takes a call, and holds it.
                    w.rig.core = 2;
                    let got = w.rig.call(server, call::RECEIVE, [28 | at << 16, 0, NONE, NEVER]);
                    assert_eq!(got, Outcome::Blocked);
                    let client = w.thread(NO_SLOT, 1);
                    w.rig.core = 1;
                    let message = [send, 1, NONE, NEVER, 0, 0, 0, 0];
                    assert_eq!(w.rig.call8(client, call::CALL, message), Outcome::Blocked);
                    w.rig.core = 0;
                    caller = Some(client);
                }
                // Behind it, or with no server to take it.
                let waiting = (!receiving).then(|| queued(&mut w, send));
                let exiting = matches!(how, How::Exits) && !receiving;
                end_at_once(&mut w, how, exiting.then_some(server));
                let told = caller.or(waiting).unwrap();
                assert_eq!(w.rig.woken(told), Some(GONE), "{fillers} {how:?} {receiving}");
                assert_eq!(try_send(&mut w, told, send), Outcome::Reply(GONE), "{fillers} {how:?}");
                w.rig.core = 2;
                if w.rig.alive(server) {
                    w.rig.scheduler.interrupted(w.rig.scheduler.id(server));
                }
                w.rig.core = 0;
                finish(&mut w);
            }
        }
    }
}

/// More endpoints than a hold removes capabilities: every one closes at once.
#[test]
fn every_endpoint_of_a_server_closes_at_once() {
    const ENDPOINTS: usize = 20;
    let mut w = world();
    let sends: std::vec::Vec<u64> = (0..ENDPOINTS as u64)
        .map(|there| {
            let endpoint = w.rig.ok(w.p, call::CREATE, [w.sub, 0, 0, 0])[1];
            let send = w.rig.ok(w.p, call::DERIVE, [endpoint, rights::SEND, 0, 0])[1];
            w.give(endpoint, there);
            w.rig.ok(w.p, call::DELETE, [endpoint, 0, 0, 0]);
            send
        })
        .collect();
    let last = queued(&mut w, sends[ENDPOINTS - 1]);
    w.few();
    assert!(w.end(w.p));
    assert_eq!(held(&w.rig, w.e), ENDPOINTS - FEW);
    assert_eq!(w.rig.woken(last), Some(GONE));
    for send in sends {
        assert_eq!(try_send(&mut w, last, send), Outcome::Reply(GONE));
    }
    finish(&mut w);
}

/// More derived from the endpoint capability than a hold hands up: it closes
/// while the capability stays.
#[test]
#[cfg_attr(miri, ignore = "hundreds of capabilities")]
fn an_endpoint_with_many_derived_from_it_closes_at_once() {
    let mut w = world();
    let send = w.rig.ok(w.p, call::DERIVE, [EP, rights::SEND, 0, 0])[1];
    w.give(EP, 0);
    w.rig.ok(w.p, call::DELETE, [EP, 0, 0, 0]);
    let mut children = 0;
    for _ in 0..8 {
        let slot = w.rig.ok(w.p, call::DOMAIN_CREATE, [w.sub, 0, 0, 0])[1];
        let d = domain(&w.rig, w.p, slot);
        while w.rig.scheduler.free_slots(d) != 0 {
            w.rig.scheduler.give(w.e, 0, d, rights::SEND);
            children += 1;
        }
        w.rig.ok(w.p, call::DELETE, [slot, 0, 0, 0]);
    }
    assert!(children > DROP_STEP.1);
    let client = queued(&mut w, send);
    assert!(w.end(w.p));
    assert_eq!(held(&w.rig, w.e), 1, "the capability stays");
    assert_eq!(w.rig.woken(client), Some(GONE));
    assert_eq!(try_send(&mut w, client, send), Outcome::Reply(GONE));
    finish(&mut w);
}

/// A hold frees so many pages of memory by removing capabilities, and no more.
#[test]
#[cfg_attr(miri, ignore = "thousands of pages; runs natively")]
fn a_hold_frees_a_bounded_number_of_pages_by_removing_capabilities() {
    const PAGES: u64 = 512;
    let mut w = world();
    for there in 0..5 {
        let memory = w.rig.ok(w.p, call::ALLOCATE, [w.sub, PAGES, 0, 0])[1];
        w.give(memory, there);
        w.rig.ok(w.p, call::DELETE, [memory, 0, 0, 0]);
    }
    let mut used = w.rig.frames_used();
    assert!(w.end(w.p));
    let mut left = 5;
    loop {
        // One object, and what it takes to list it.
        assert!(used - w.rig.frames_used() <= PAGES as usize + 8);
        assert!(left - held(&w.rig, w.e) <= 1);
        (used, left) = (w.rig.frames_used(), held(&w.rig, w.e));
        if w.rig.step(w.p) != Outcome::Blocked {
            break;
        }
    }
    finish(&mut w);
}

/// A thread of the domain that a core still holds: the call answers without
/// waiting for what goes only once that thread has left, and all else is gone.
#[test]
fn a_thread_held_by_a_core_does_not_hold_up_the_answer() {
    let mut w = world();
    let memory = w.rig.ok(w.p, call::ALLOCATE, [w.sub, 1, 0, 0])[1];
    w.give(memory, 0);
    w.fill(1, 12);
    let c = w.thread(w.child, 1);
    w.rig.core = 1;
    w.rig.ok(c, call::MAP, [0, CODE + 0x40_0000, 0, 0]);
    w.rig.core = 0;
    w.few();
    assert!(w.end(w.p));
    assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
    assert!(w.rig.alive(c), "still held");
    assert_eq!(held(&w.rig, w.e), 1, "only what something is mapped through");
    assert_eq!(w.rig.scheduler.usable(w.e), 0);
    w.rig.check();
    assert!(!w.rig.scheduler.interrupted(w.rig.scheduler.id(c)));
    finish(&mut w);
}

/// The caller takes the capabilities and nothing else: what is mapped is
/// unmapped, and freed, by the domain's own thread.
#[test]
fn the_caller_does_not_do_the_domains_unmapping() {
    let mut w = world();
    let memory = w.rig.ok(w.p, call::ALLOCATE, [w.sub, 1, 0, 0])[1];
    for k in 0..40 {
        let at = CODE + 0x40_0000 + k * 0x1000;
        w.rig.ok(w.p, call::MAP_INTO, [w.child, memory, at, abi::access::READ_ONLY]);
    }
    w.fill(0, 20);
    w.few();
    assert!(w.end(w.p));
    let mapped = w.rig.scheduler.mappings(w.e).len();
    assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
    assert_eq!(w.rig.scheduler.mappings(w.e).len(), mapped);
    finish(&mut w);
}

/// The thread that asked for the end is itself ended between two steps: the
/// domain's own thread finishes.
#[test]
fn the_end_finishes_if_its_caller_is_ended_part_way() {
    let mut w = world();
    w.fill(0, 20);
    let supervisor = w.rig.ok(w.p, call::DOMAIN_CREATE, [w.sub, 0, 0, 0])[1];
    let args = [supervisor, w.child, 0, rights::ALL, 0, 0, 0, 0];
    assert_eq!(w.rig.call8(w.p, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
    let s = w.thread(supervisor, 1);
    w.few();
    w.rig.core = 1;
    w.rig.paused = true;
    assert_eq!(w.rig.call(s, call::DOMAIN_END, [0, 0, 0, 0]), Outcome::Blocked);
    w.rig.core = 0;
    assert_eq!(w.rig.call(w.p, call::DOMAIN_END, [supervisor, 0, 0, 0]), Outcome::Reply(OK));
    w.rig.core = 1;
    assert_eq!(w.rig.step(s), Outcome::Ended);
    w.rig.core = 0;
    while let Some(u) = w.rig.undertaker() {
        w.rig.finish_work(u);
    }
    assert!(w.rig.scheduler.global().domains[w.e].is_none());
    w.rig.check();
}

/// The child's budget is destroyed while it is being stripped.
#[test]
fn a_destroy_part_way_finishes_the_domain_once() {
    let mut w = world();
    w.fill(0, 20);
    let other = w.thread(NO_SLOT, 1);
    w.few();
    assert!(w.end(w.p));
    w.rig.core = 1;
    if w.rig.call(other, call::DESTROY, [w.sub, 0, 0, 0]) == Outcome::Blocked {
        assert_eq!(w.rig.finish_work(other), Outcome::Reply(OK));
    }
    assert!(w.rig.scheduler.global().domains[w.e].is_none());
    w.rig.core = 0;
    assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
    w.free();
    w.rig.check();
}

/// The domain is freed, and its slot used again, before the caller's next step.
#[test]
fn a_step_that_finds_the_slot_used_again_leaves_the_new_domain_alone() {
    let mut w = world();
    w.fill(0, 20);
    let other = w.thread(NO_SLOT, 1);
    w.few();
    assert!(w.end(w.p));
    w.rig.core = 1;
    w.free();
    let next = w.rig.ok(other, call::DOMAIN_CREATE, [w.sub, 0, 0, 0])[1];
    assert_eq!(domain(&w.rig, w.p, next), w.e, "the same slot");
    for there in 0..20 {
        let args = [next, NOTE, there, rights::ALL, 0, 0, 0, 0];
        assert_eq!(w.rig.call8(other, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
    }
    // And is being ended in steps itself.
    w.rig.paused = true;
    assert_eq!(w.rig.call(other, call::DOMAIN_END, [next, 0, 0, 0]), Outcome::Blocked);
    let left = held(&w.rig, w.e);
    w.rig.core = 0;
    assert_eq!(w.rig.step(w.p), Outcome::Reply(OK));
    assert_eq!(held(&w.rig, w.e), left);
    w.rig.core = 1;
    assert_eq!(w.rig.finish_work(other), Outcome::Reply(OK));
    w.free();
    w.rig.check();
}

/// As many capabilities derived from one of the child's as the tables of every
/// other domain hold.
struct Wide {
    w: World,
    /// A second thread of the parent.
    other: usize,
    /// The id of the child's capability, and of the one it was derived from.
    x: u64,
    note: u64,
    children: usize,
}

fn wide() -> Wide {
    let mut w = world();
    w.give(NOTE, 0);
    let other = w.thread(NO_SLOT, 1);
    let mut children = 0;
    for _ in 0..MAX_DOMAINS - 2 {
        let slot = w.rig.ok(w.p, call::DOMAIN_CREATE, [w.sub, 0, 0, 0])[1];
        let d = domain(&w.rig, w.p, slot);
        while w.rig.scheduler.free_slots(d) != 0 {
            w.rig.scheduler.give(w.e, 0, d, rights::ALL);
            children += 1;
        }
        // The parent's table is not big enough to keep them all.
        w.rig.ok(w.p, call::DELETE, [slot, 0, 0, 0]);
    }
    let x = w.rig.scheduler.capability_of(w.e, 0).unwrap().id;
    let note = w.rig.scheduler.capability_of(w.rig.domain(w.p), NOTE).unwrap().id;
    Wide { w, other, x, note, children }
}

fn under(rig: &Rig, id: u64) -> usize {
    rig.scheduler.derivations().iter().filter(|d| d.2 == Some(id)).count()
}

/// What was derived from a capability goes to its parent a number a hold,
/// while the capability stays.
#[test]
#[cfg_attr(miri, ignore = "hundreds of capabilities; the tree's own test runs")]
fn many_children_are_handed_up_a_number_a_hold() {
    let Wide { mut w, x, note, children, .. } = wide();
    let most = DROP_STEP.1;
    assert!(children > 3 * most, "{children}");
    assert!(w.end(w.p));
    assert_eq!(under(&w.rig, x), children - most);
    assert_eq!((held(&w.rig, w.e), w.rig.scheduler.usable(w.e)), (1, 0));
    w.rig.check();
    let mut left = children - most;
    while w.rig.step(w.p) == Outcome::Blocked {
        let now = under(&w.rig, x);
        assert!(left - now <= most && now < left);
        left = now;
        w.rig.check();
    }
    assert_eq!((under(&w.rig, x), under(&w.rig, note)), (0, children));
    w.free();
    w.rig.check();
}

/// A `REVOKE` from above between two holds reaches what was handed up and what
/// was not yet, and the capability they were derived from.
#[test]
#[cfg_attr(miri, ignore = "hundreds of capabilities; the tree's own test runs")]
fn a_revoke_from_above_part_way_takes_all_of_it() {
    let Wide { mut w, other, note, .. } = wide();
    assert!(w.end(w.p));
    w.rig.core = 1;
    let mut revoked = w.rig.call(other, call::REVOKE, [NOTE, 0, 0, 0]);
    if revoked == Outcome::Blocked {
        revoked = w.rig.finish_work(other);
    }
    assert!(matches!(revoked, Outcome::Reply([status::OK, ..])), "{revoked:?}");
    assert_eq!((under(&w.rig, note), held(&w.rig, w.e)), (0, 0));
    w.rig.check();
    w.rig.core = 0;
    assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
    w.free();
    w.rig.check();
}

#[derive(Debug, Clone, Copy)]
enum Between {
    /// The caller's next step.
    Caller,
    /// The next step of the thread made to free the domain.
    Own,
    /// The parent takes back everything derived from the notification.
    Revoke,
    /// The parent drops the notification, which what the child had of it was
    /// derived from.
    Delete,
}

fn between() -> impl Strategy<Value = Between> {
    prop_oneof![
        4 => Just(Between::Caller),
        4 => Just(Between::Own),
        1 => Just(Between::Revoke),
        1 => Just(Between::Delete),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 96 }))]

    /// Whatever the child held, however few go in a hold, and whatever comes
    /// between two: the tree and the accounts are right after each, nothing of
    /// the child's becomes usable again, and it is all gone at the end.
    #[test]
    fn what_comes_between_two_holds_leaves_nothing_behind(
        slots in proptest::collection::vec(0..3u8, 1..24),
        step in (1..5usize, 1..5usize),
        order in proptest::collection::vec(between(), 0..24),
    ) {
        let mut w = world();
        for (there, what) in (0..).zip(&slots) {
            match what {
                0 => w.give(NOTE, there),
                1 => w.give(EP, there),
                _ => {}
            }
        }
        let other = w.thread(NO_SLOT, 1);
        w.rig.scheduler.global().drop_step = step;
        let mut waiting = w.end(w.p);
        let mut own = None;
        for next in order {
            match next {
                Between::Caller if waiting => waiting = w.rig.step(w.p) == Outcome::Blocked,
                Between::Caller => {}
                Between::Own => {
                    w.rig.core = 1;
                    own = own.or_else(|| w.rig.undertaker());
                    if let Some(u) = own
                        && w.rig.step(u) == Outcome::Ended
                    {
                        own = None;
                    }
                    w.rig.core = 0;
                }
                Between::Revoke | Between::Delete => {
                    let number = if matches!(next, Between::Revoke) { call::REVOKE } else { call::DELETE };
                    w.rig.core = 1;
                    if w.rig.call(other, number, [NOTE, 0, 0, 0]) == Outcome::Blocked {
                        w.rig.finish_work(other);
                    }
                    w.rig.core = 0;
                }
            }
            prop_assert_eq!(w.rig.scheduler.usable(w.e), 0);
            w.rig.check();
        }
        if waiting {
            prop_assert_eq!(w.rig.finish_work(w.p), Outcome::Reply(OK));
        }
        w.rig.core = 1;
        if let Some(u) = own {
            w.rig.finish_work(u);
        }
        w.free();
        prop_assert!(w.rig.scheduler.global().domains[w.e].is_none());
        prop_assert_eq!(held(&w.rig, w.e), 0);
        w.rig.check();
    }
}
