//! Mapping records and the stepped `DELETE` (`docs/limits.md` 4.2, 4.4 step
//! 2): a domain maps as much as its budget pays for; deleting a capability,
//! ending a domain, revoking and destroying walk rings and never search;
//! every hold of the lock unmaps a bounded amount (`docs/realtime.md`
//! section 7), which the tests here count.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::harness::{OK, Outcome, Part, Rig, batches, failed, in_parts};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::records::MOST;
use crate::scheduler::{
    BUDGET_SLOT, Mapping, NO_SLOT, NONE, State, Tie, UNMAP_BATCH, UNMAP_PAGES, call, info, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const PAGE: u64 = crate::mm::PAGE as u64;
const AT: u64 = USER_BASE as u64 + 0x40_0000;
const RO: u64 = abi::access::READ_ONLY;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;

/// A program on a budget of `pages` of its own.
fn one(pages: usize) -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(8192);
    let budget = rig.budget(pages);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

/// The mappings of domain `d` a test made: not what a program was loaded into.
fn made(rig: &Rig, d: usize) -> Vec<Mapping> {
    let all = rig.scheduler.mappings(d);
    // The stack is just under the first gigabyte.
    let end = USER_BASE as u64 + (1 << 30) - (1 << 20);
    all.into_iter().filter(|m| (AT..end).contains(&(m.address as u64))).collect()
}

fn record_pages(rig: &Rig, d: usize) -> usize {
    let global = rig.scheduler.global();
    global.domains[d].as_ref().map_or(0, |domain| domain.records.pages())
}

/// A second thread of `p`'s domain, which core 1 holds: its slot.
fn second_thread(rig: &mut Rig, p: usize) -> usize {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    rig.ok(p, call::THREAD_START, [slot, ENTRY, STACK, 0]);
    let object = rig.object_in(p, slot).unwrap();
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let run = rig.world.take_run(rig.scheduler.id(t)).expect("queued by the start");
    assert!(rig.scheduler.admit(run.id(), rig.core).is_some());
    t
}

#[test]
fn a_domain_maps_as_much_as_its_budget_pays_for_and_no_more() {
    let (mut rig, p, budget) = one(600);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let loaded = rig.scheduler.mappings(d).len();
    assert_eq!(record_pages(&rig, d), 1, "what the program was loaded into is recorded");
    // Far more than the sixteen a domain could have, until the last page of
    // records is exactly full.
    let n = 4 * MOST - loaded;
    for k in 0..n as u64 {
        rig.ok(p, call::MAP, [memory, AT + k * PAGE, 0, 0]);
    }
    assert_eq!(made(&rig, d).len(), n);
    assert_eq!(record_pages(&rig, d), 4);
    rig.check();
    // The budget at its edge: every page it has left is split away. The
    // next mapping needs a page for its record, and is refused whole.
    let left = rig.left(budget) as u64;
    let rest = rig.ok(p, call::SPLIT, [B, left, 0, 0])[1];
    assert_eq!(rig.left(budget), 0);
    let used = rig.frames_used();
    let next = AT + n as u64 * PAGE;
    assert_eq!(rig.call(p, call::MAP, [memory, next, 0, 0]), failed(status::NO_MEMORY));
    assert_eq!((rig.frames_used(), made(&rig, d).len()), (used, n));
    assert!(!rig.can_read(p, next as usize));
    rig.check();
    // With one page back it is paid for: a record's page is a page of the
    // budget like any other.
    rig.ok(p, call::DELETE, [rest, 0, 0, 0]);
    let left = rig.left(budget);
    rig.ok(p, call::MAP, [memory, next, 0, 0]);
    assert_eq!(rig.left(budget), left - 1);
    assert_eq!(record_pages(&rig, d), 5);
    // Deleting the capability takes them all, and the pages of records go
    // back as they empty.
    rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert!(made(&rig, d).is_empty());
    assert_eq!(record_pages(&rig, d), 1);
    rig.check();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.left(budget), 600);
}

/// The bound of one hold of a `DELETE` (`docs/realtime.md` section 7), and
/// that it holds: at most `UNMAP_BATCH` mappings, a shootdown each; and what
/// the capability is while it is being deleted.
#[test]
fn deleting_a_capability_with_many_mappings_takes_bounded_steps() {
    let (mut rig, p, _) = one(600);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    let n = 5 * UNMAP_BATCH + 3;
    for k in 0..n as u64 {
        rig.ok(p, call::MAP, [through, AT + k * PAGE, 0, 0]);
    }
    // One mapping through the capability it was derived from, which stays.
    rig.ok(p, call::MAP, [memory, AT + 1000 * PAGE, 0, 0]);
    let q = second_thread(&mut rig, p);
    rig.paused = true;
    let shot = rig.world.unmapped().len();
    assert_eq!(rig.call(p, call::DELETE, [through, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(made(&rig, d).len(), n + 1 - UNMAP_BATCH, "one hold's worth is gone");
    assert_eq!(rig.world.unmapped().len(), shot + 1, "one shootdown a hold");
    rig.check();
    // It is being deleted: still in its slot, of no use to anyone.
    assert!(rig.object_in(p, through).is_some());
    for (number, args) in [
        (call::MAP, [through, AT + 2000 * PAGE, 0, 0]),
        (call::DERIVE, [through, rights::ALL, 0, 0]),
        (call::REVOKE, [through, 0, 0, 0]),
    ] {
        assert_eq!(rig.call(q, number, args), failed(status::GONE), "call {number}");
    }
    // Its slot is not free.
    assert_eq!(
        rig.call_exact(q, call::DERIVE, [memory, rights::ALL, 0, through]),
        failed(status::OCCUPIED)
    );
    rig.check();
    // A second `DELETE` of it carries on with the same work, and the two
    // take turns. Each hold keeps to the bound.
    assert_eq!(rig.call(q, call::DELETE, [through, 0, 0, 0]), Outcome::Blocked);
    let mut answered = [None; 2];
    let mut holds = 2;
    while answered.iter().any(Option::is_none) {
        for (k, t) in [p, q].into_iter().enumerate() {
            if answered[k].is_some() {
                continue;
            }
            let (shot, mapped) = (rig.world.unmapped().len(), made(&rig, d).len());
            let outcome = rig.step(t);
            holds += 1;
            let gone = mapped - made(&rig, d).len();
            assert!(gone <= UNMAP_BATCH, "a hold removed {gone} mappings");
            assert_eq!(rig.world.unmapped().len() - shot, usize::from(gone != 0), "one shootdown a hold");
            if outcome != Outcome::Blocked {
                answered[k] = Some(outcome);
            }
            rig.check_step(holds);
        }
    }
    assert_eq!(answered, [Some(Outcome::Reply(OK)); 2], "both are told it is gone");
    assert!(holds >= n / UNMAP_BATCH, "{holds} holds for {n} mappings");
    assert_eq!(rig.object_in(p, through), None);
    assert_eq!(made(&rig, d).len(), 1, "what was mapped through its parent stays");
    assert!(rig.scheduler.metrics().deletion_preemptions() >= 5);
    // The slot is free again, and the parent as good as ever.
    rig.paused = false;
    assert_eq!(
        rig.call_exact(p, call::DERIVE, [memory, rights::ALL, 0, through]),
        Outcome::Reply(OK)
    );
    rig.ok(p, call::MAP, [through, AT, 0, 0]);
    rig.check();
}

/// A thread stopped in the middle of its `DELETE` leaves a capability that is
/// being deleted; the next `DELETE` of the slot finishes it.
#[test]
fn a_delete_left_half_done_is_finished_by_the_next_one_or_the_domains_end() {
    for by_exit in [false, true] {
        let (mut rig, p, budget) = one(600);
        let d = rig.domain(p);
        let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
        let object = rig.object_in(p, memory).unwrap();
        let n = 3 * UNMAP_BATCH;
        for k in 0..n as u64 {
            rig.ok(p, call::MAP, [memory, AT + k * PAGE, 0, 0]);
        }
        let q = second_thread(&mut rig, p);
        let q_cap = (0..crate::cap::SLOTS as u64).find(|&s| {
            let object = rig.object_in(p, s);
            let global = rig.scheduler.global();
            object.is_some_and(|o| matches!(global.objects.get(o), Some(Object::Thread { .. })))
        });
        rig.paused = true;
        assert_eq!(rig.call(q, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
        // `p` stops `q`, whose core lets it go at its next step.
        assert_eq!(rig.call(p, call::THREAD_STOP, [q_cap.unwrap(), 0, 0, 0]), Outcome::Blocked);
        assert_eq!(rig.step(q), Outcome::Ended);
        assert_eq!(rig.woken(p), Some(OK));
        assert_eq!(made(&rig, d).len(), n - UNMAP_BATCH, "a stopped thread takes no step");
        assert!(rig.exists(object));
        assert_eq!(rig.call(p, call::MAP, [memory, AT + 500 * PAGE, 0, 0]), failed(status::GONE));
        rig.check();
        rig.paused = false;
        if by_exit {
            assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
            if let Some(u) = rig.undertaker() {
                assert_eq!(rig.finish_work(u), Outcome::Ended);
            }
            assert_eq!(rig.left(budget), 600);
        } else {
            assert_eq!(rig.call(p, call::DELETE, [memory, 0, 0, 0]), Outcome::Reply(OK));
            assert!(made(&rig, d).is_empty());
            assert_eq!(rig.object_in(p, memory), None);
        }
        assert!(!rig.exists(object), "the memory went with its last capability");
        rig.check();
    }
}

/// A parent with a child domain it may map into: the rig, the parent, the
/// child's capability and the child's domain.
fn family(pages: usize) -> (Rig, usize, u64, usize) {
    let (mut rig, p, _) = one(pages);
    let sub = rig.ok(p, call::SPLIT, [B, pages as u64 / 2, 0, 0])[1];
    let child = rig.ok(p, call::DOMAIN_CREATE, [sub, 0, 0, 0])[1];
    let object = rig.object_in(p, child).unwrap();
    let e = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Domain { slot, .. }) => slot,
        _ => panic!("not a domain"),
    };
    (rig, p, child, e)
}

/// Deleting the capability a `MAP_INTO` was made from hands every such
/// mapping to its parent in one hold, however many there are: nothing is
/// rewritten but two records.
#[test]
fn what_was_mapped_into_another_domain_is_handed_up_in_one_hold() {
    let (mut rig, p, child, e) = family(900);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let id = |rig: &Rig, slot| rig.scheduler.capability_of(rig.domain(p), slot).unwrap().id;
    let middle = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    let lower = rig.ok(p, call::DERIVE, [middle, rights::ALL, 0, 0])[1];
    let n = batches(4) * UNMAP_BATCH + 1;
    for k in 0..n as u64 {
        rig.ok(p, call::MAP_INTO, [child, lower, AT + k * PAGE, RO]);
    }
    // Some from the one above, which the handed-up ones join.
    for k in 0..3 {
        rig.ok(p, call::MAP_INTO, [child, middle, AT + (1000 + k) * PAGE, RO]);
    }
    let tied_to = |rig: &Rig, id| {
        made(rig, e).iter().filter(|m| m.tie == Tie::Derived(Some(id))).count()
    };
    assert_eq!((tied_to(&rig, id(&rig, lower)), tied_to(&rig, id(&rig, middle))), (n, 3));
    rig.paused = true;
    let shot = rig.world.unmapped().len();
    assert_eq!(rig.call(p, call::DELETE, [lower, 0, 0, 0]), Outcome::Reply(OK), "one hold");
    assert_eq!(rig.world.unmapped().len(), shot, "nothing is unmapped");
    assert_eq!(tied_to(&rig, id(&rig, middle)), n + 3);
    rig.check();
    // And again, to a capability with nothing of its own.
    assert_eq!(rig.call(p, call::DELETE, [middle, 0, 0, 0]), Outcome::Reply(OK));
    assert_eq!(tied_to(&rig, id(&rig, memory)), n + 3);
    rig.check();
    // Revoking the top removes them, a bounded number a hold.
    assert_eq!(rig.call(p, call::REVOKE, [memory, 0, 0, 0]), Outcome::Blocked);
    let mut holds = 1;
    loop {
        let mapped = made(&rig, e).len();
        let outcome = rig.step(p);
        holds += 1;
        assert!(mapped - made(&rig, e).len() <= 16, "a hold of a REVOKE");
        rig.check_step(holds);
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply(OK));
            break;
        }
    }
    assert!(holds > n / 16);
    assert!(made(&rig, e).is_empty());
    // Deleting the last capability of a parentless one leaves what was
    // mapped from it mapped, with nothing to go with: it goes with the domain.
    rig.paused = false;
    rig.ok(p, call::MAP_INTO, [child, memory, AT, RO]);
    rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
    assert_eq!(made(&rig, e).iter().map(|m| m.tie).collect::<Vec<_>>(), [Tie::Derived(None)]);
    rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert!(rig.scheduler.global().domains[e].is_none());
    rig.check();
}

/// The bound of a step of a domain's end (`docs/realtime.md` section 7), and
/// that it holds, whoever made the mappings: at most `UNMAP_BATCH` of them.
#[test]
fn a_domain_with_many_mappings_ends_in_bounded_steps() {
    let (mut rig, p, child, e) = family(1200);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let n = batches(3) * UNMAP_BATCH + 5;
    for k in 0..n as u64 {
        rig.ok(p, call::MAP_INTO, [child, memory, AT + k * PAGE, RO]);
    }
    // The child holds a capability of its own, with as many mapped through
    // it: by the parent, as its own thread would.
    let given = [child, memory, 3, rights::ALL, 0, 0, 0, 0];
    assert_eq!(rig.call8(p, call::DOMAIN_GIVE, given), Outcome::Reply(OK));
    let thread = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::THREAD_START, [thread, ENTRY, STACK, 0]);
    let object = rig.object_in(p, thread).unwrap();
    let c = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let run = rig.world.take_run(rig.scheduler.id(c)).expect("queued by the start");
    assert!(rig.scheduler.admit(run.id(), rig.core).is_some());
    for k in 0..n as u64 {
        rig.ok(c, call::MAP, [3, AT + (1000 + k) * PAGE, 0, 0]);
    }
    assert_eq!(made(&rig, e).len(), 2 * n);
    let object = rig.object_in(p, memory).unwrap();
    let references = rig.scheduler.global().objects.references(object);
    // The child exits. Its hold removes one batch; its capability, with
    // what is mapped through it, is being deleted until the steps get to it.
    let shot = rig.world.unmapped().len();
    assert_eq!(rig.call(c, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.world.unmapped().len() - shot, 1);
    assert_eq!(made(&rig, e).len(), 2 * n - UNMAP_BATCH);
    assert!(rig.scheduler.capability_of(e, 3).is_some());
    rig.check();
    let u = rig.undertaker().expect("a thread to free it");
    let mut steps = 0;
    loop {
        let (shot, mapped) = (rig.world.unmapped().len(), made(&rig, e).len());
        let outcome = rig.step(u);
        steps += 1;
        let gone = mapped - made(&rig, e).len();
        assert!(gone <= UNMAP_BATCH && rig.world.unmapped().len() - shot == usize::from(gone != 0));
        if outcome == Outcome::Ended {
            break;
        }
        rig.check_step(steps);
        assert!(steps < 10_000);
    }
    assert!(steps >= 2 * n / UNMAP_BATCH - 1, "{steps} steps");
    assert!(rig.scheduler.global().domains[e].is_none());
    // Each mapping's reference and the child's capability's are back.
    assert_eq!(rig.scheduler.global().objects.references(object), references - 2 * n - 1);
    rig.check();
}

/// A capability that moves takes what its sender mapped through it along, as
/// what `MAP_INTO` derives from one: the mappings stay, and go when the new
/// holder revokes it. (Before records, the move unmapped them, which one
/// hold cannot do for any number of them.)
#[test]
fn what_was_mapped_through_a_moved_capability_goes_with_it() {
    let mut rig = Rig::new(8192);
    let (endpoint, memory, reply) = (rig.endpoint(), rig.memory(1), rig.reply());
    let (budget_c, budget_s) = (rig.budget(600), rig.budget(600));
    let c = rig.spawn(
        &[
            (endpoint, rights::SEND | rights::GRANT),
            (memory, rights::READ | rights::WRITE),
        ],
        budget_c,
    );
    let s = rig.spawn(&[(endpoint, rights::RECEIVE), (reply, 0)], budget_s);
    let n = 2 * UNMAP_BATCH + 1;
    for k in 0..n as u64 {
        rig.ok(c, call::MAP, [1, AT + k * PAGE, 0, 0]);
    }
    let receive = [0 | 1 << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(s, call::RECEIVE, receive), Outcome::Blocked);
    let shot = rig.world.unmapped().len();
    let slots = 1 | NO_SLOT << 16 | NO_SLOT << 32 | NO_SLOT << 48;
    let send = [0, info::MOVE, slots, NEVER, 0, 0, 0, 0];
    assert_eq!(rig.call8(c, call::SEND, send), Outcome::Reply(OK));
    let there = rig.woken(s).unwrap()[2] & 0xffff;
    assert_eq!(rig.world.unmapped().len(), shot, "delivery unmaps nothing");
    assert_eq!(rig.object_in(c, 1), None);
    let id = rig.scheduler.capability_of(rig.domain(s), there).unwrap().id;
    let d = rig.domain(c);
    assert!(made(&rig, d).iter().all(|m| m.tie == Tie::Derived(Some(id))));
    assert_eq!(made(&rig, d).len(), n);
    assert!(rig.can_read(c, AT as usize), "the sender's mappings stay");
    rig.check();
    // The receiver maps it too, and takes the sender's away by revoking.
    rig.ok(s, call::MAP, [there, AT, 0, 0]);
    rig.ok(s, call::REVOKE, [there, 0, 0, 0]);
    assert!(made(&rig, d).is_empty());
    assert!(!rig.can_read(c, AT as usize));
    assert!(rig.can_read(s, AT as usize), "its own stays");
    rig.check();
}

fn destroying_a_budget_walk(part: Part) {
    let (mut rig, p, child, e) = family(1200);
    let d = rig.domain(p);
    let sub = rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
    let memory = rig.ok(p, call::ALLOCATE, [sub, 2, 0, 0])[1];
    let object = rig.object_in(p, memory).unwrap();
    let n = 40;
    for k in 0..n as u64 {
        rig.ok(p, call::MAP, [memory, AT + 2 * k * PAGE, 0, 0]);
        rig.ok(p, call::MAP_INTO, [child, memory, AT + 2 * k * PAGE, RO]);
    }
    rig.paused = true;
    assert_eq!(rig.call(p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Blocked);
    let mut steps = 1;
    // Counted once a step, for the next one too: under Miri a count costs
    // seconds, and the checks between change nothing.
    let mut mapped = made(&rig, d).len() + made(&rig, e).len();
    loop {
        let outcome = rig.step(p);
        steps += 1;
        let left = made(&rig, d).len() + made(&rig, e).len();
        assert!(mapped - left <= 1, "a mapping a step");
        mapped = left;
        rig.check_part(steps, part);
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply(OK));
            break;
        }
    }
    assert!(steps >= 2 * n);
    // Else one of the four parts would check nothing on the way.
    assert!(steps >= 16);
    assert!(!rig.exists(object));
    assert!(made(&rig, d).is_empty() && made(&rig, e).is_empty());
    // Its capability is dead, and deleting it is one hold.
    assert_eq!(rig.call(p, call::MAP, [memory, AT, 0, 0]), failed(status::GONE));
    assert_eq!(rig.call(p, call::DELETE, [memory, 0, 0, 0]), Outcome::Reply(OK));
    rig.check();
}

in_parts!(
    /// `DESTROY` finds the mappings of a memory object by the object's own ring,
    /// wherever they are, one a step.
    destroying_a_budget_removes_every_mapping_of_its_memory_wherever_it_is,
    destroying_a_budget_walk
);

/// A budget is destroyed while a capability to its memory is being deleted:
/// the capability is made dead where it is, still being deleted, and the
/// `DELETE` that was in progress ends with its slot free.
#[test]
fn a_destroy_overtakes_a_delete_in_progress() {
    let (mut rig, p, _) = one(900);
    let d = rig.domain(p);
    let sub = rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
    let memory = rig.ok(p, call::ALLOCATE, [sub, 1, 0, 0])[1];
    for k in 0..3 * UNMAP_BATCH as u64 {
        rig.ok(p, call::MAP, [memory, AT + k * PAGE, 0, 0]);
    }
    let q = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(q, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    rig.paused = false;
    assert_eq!(rig.call(p, call::DESTROY, [sub, 0, 0, 0]), Outcome::Reply(OK));
    assert!(made(&rig, d).is_empty());
    assert!(rig.object_in(p, memory).is_some(), "dead, and still being deleted");
    rig.check();
    assert_eq!(rig.step(q), Outcome::Reply(OK));
    assert_eq!(rig.object_in(p, memory), None);
    assert_eq!(rig.state(q), State::Ready);
    rig.check();
}

/// Mappings of more pages than a hold may unmap: a hold ends with the
/// mapping that reaches `UNMAP_PAGES`.
#[test]
fn a_hold_ends_once_it_has_unmapped_its_pages() {
    let (mut rig, p, _) = one(3000);
    let d = rig.domain(p);
    let pages = UNMAP_PAGES as u64 / 2;
    let memory = rig.ok(p, call::ALLOCATE, [B, pages, 0, 0])[1];
    for k in 0..5 {
        rig.ok(p, call::MAP, [memory, AT + k * pages * PAGE, 0, 0]);
    }
    rig.paused = true;
    assert_eq!(rig.call(p, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(made(&rig, d).len(), 3, "two mappings are the pages of one hold");
    assert_eq!(rig.step(p), Outcome::Blocked);
    assert_eq!(made(&rig, d).len(), 1);
    assert_eq!(rig.step(p), Outcome::Reply(OK));
    rig.check();
}

// A model of what is mapped where and what each mapping goes with, under
// random calls: `MAP`, `MAP_INTO`, `DERIVE`, `DELETE`, `REVOKE`, a `MOVE` to
// another program and the end of the domain mapped into. The derivation tree
// is taken from the kernel (`tests/revoke.rs` checks it against a search);
// what follows from it for the mappings is worked out here.

#[derive(Clone, Debug)]
enum Op {
    /// `who` derives from its `n`th memory capability.
    Derive(usize, usize),
    /// `who` maps its `n`th memory capability in its own domain.
    Map(usize, usize),
    /// The first program maps its `n`th into the child.
    MapInto(usize),
    Delete(usize, usize),
    Revoke(usize, usize),
    /// The first program moves its `n`th to the second.
    Move(usize),
    /// The child ends, and a new one is made.
    EndChild,
}

fn model_ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        3 => (0..2usize, 0..8usize).prop_map(|(w, n)| Op::Derive(w, n)),
        6 => (0..2usize, 0..8usize).prop_map(|(w, n)| Op::Map(w, n)),
        6 => (0..8usize).prop_map(Op::MapInto),
        3 => (0..2usize, 0..8usize).prop_map(|(w, n)| Op::Delete(w, n)),
        2 => (0..2usize, 0..8usize).prop_map(|(w, n)| Op::Revoke(w, n)),
        2 => (0..8usize).prop_map(Op::Move),
        1 => Just(Op::EndChild),
    ];
    prop::collection::vec(op, 0..if cfg!(miri) { 12 } else { 70 })
}

/// (domain, address) of each mapping the model made, to what it goes with.
type Ties = BTreeMap<(usize, usize), Tie>;

fn check_model(rig: &Rig, domains: &[usize], model: &Ties) {
    let mut found = Ties::new();
    for &d in domains {
        for m in made(rig, d) {
            found.insert((d, m.address), m.tie);
        }
    }
    assert_eq!(&found, model);
}

fn run_model(ops: &[Op], per_page: usize) {
    let mut rig = Rig::new(8192);
    rig.scheduler.global().records.per_page = per_page;
    let (endpoint, reply) = (rig.endpoint(), rig.reply());
    let budgets = [rig.budget(1500), rig.budget(1500)];
    let a = rig.spawn(&[(endpoint, rights::SEND | rights::GRANT)], budgets[0]);
    let b = rig.spawn(&[(endpoint, rights::RECEIVE), (reply, 0)], budgets[1]);
    let who = [a, b];
    let domains = [rig.domain(a), rig.domain(b)];
    let sub = rig.ok(a, call::SPLIT, [B, 500, 0, 0])[1];
    let mut child = rig.ok(a, call::DOMAIN_CREATE, [sub, 0, 0, 0])[1];
    let domain_of = |rig: &Rig, slot| {
        let object = rig.object_in(a, slot).unwrap();
        match rig.scheduler.global().objects.get(object) {
            Some(&Object::Domain { slot, .. }) => slot,
            _ => panic!("not a domain"),
        }
    };
    let mut e = domain_of(&rig, child);
    // Each program's slots that hold memory capabilities.
    let mut held: [Vec<u64>; 2] = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        held[0].push(rig.ok(a, call::ALLOCATE, [B, 1, 0, 0])[1]);
    }
    let mut model = Ties::new();
    let mut next = AT;
    for op in ops {
        let id_of = |rig: &Rig, w: usize, slot: u64| {
            rig.scheduler.capability_of(domains[w], slot).unwrap().id
        };
        // Every capability's parent, before the call.
        let parents: BTreeMap<u64, Option<u64>> =
            rig.scheduler.derivations().into_iter().map(|(_, id, parent)| (id, parent)).collect();
        let below = |root: u64| -> BTreeSet<u64> {
            let under = |&id: &u64| {
                let mut at = parents[&id];
                while let Some(up) = at {
                    if up == root {
                        return true;
                    }
                    at = parents[&up];
                }
                false
            };
            parents.keys().copied().filter(under).collect()
        };
        match *op {
            Op::Derive(w, n) => {
                if held[w].is_empty() || held[w].len() >= 10 {
                    continue;
                }
                let from = held[w][n % held[w].len()];
                held[w].push(rig.ok(who[w], call::DERIVE, [from, rights::ALL, 0, 0])[1]);
            }
            Op::Map(w, n) => {
                if held[w].is_empty() {
                    continue;
                }
                let slot = held[w][n % held[w].len()];
                rig.ok(who[w], call::MAP, [slot, next, 0, 0]);
                model.insert((domains[w], next as usize), Tie::Capability(id_of(&rig, w, slot)));
                next += PAGE;
            }
            Op::MapInto(n) => {
                if held[0].is_empty() {
                    continue;
                }
                let slot = held[0][n % held[0].len()];
                rig.ok(a, call::MAP_INTO, [child, slot, next, RO]);
                model.insert((e, next as usize), Tie::Derived(Some(id_of(&rig, 0, slot))));
                next += PAGE;
            }
            Op::Delete(w, n) => {
                if held[w].is_empty() {
                    continue;
                }
                let slot = held[w].remove(n % held[w].len());
                let id = id_of(&rig, w, slot);
                rig.ok(who[w], call::DELETE, [slot, 0, 0, 0]);
                model.retain(|_, tie| *tie != Tie::Capability(id));
                for tie in model.values_mut() {
                    if *tie == Tie::Derived(Some(id)) {
                        *tie = Tie::Derived(parents[&id]);
                    }
                }
            }
            Op::Revoke(w, n) => {
                if held[w].is_empty() {
                    continue;
                }
                let slot = held[w][n % held[w].len()];
                let id = id_of(&rig, w, slot);
                let below = below(id);
                rig.ok(who[w], call::REVOKE, [slot, 0, 0, 0]);
                model.retain(|_, tie| match *tie {
                    Tie::Capability(x) => !below.contains(&x),
                    Tie::Derived(Some(x)) => x != id && !below.contains(&x),
                    Tie::Derived(None) => true,
                });
                for w in 0..2 {
                    held[w].retain(|&s| {
                        rig.scheduler.capability_of(domains[w], s).is_some_and(|c| !below.contains(&c.id))
                    });
                }
            }
            Op::Move(n) => {
                if held[0].is_empty() || held[1].len() >= 10 {
                    continue;
                }
                let slot = held[0].remove(n % held[0].len());
                let id = id_of(&rig, 0, slot);
                let receive = [0 | 1 << 16 | 1 << 32, 0, NONE, NEVER, 0, 0, 0, 0];
                assert_eq!(rig.call8(b, call::RECEIVE, receive), Outcome::Blocked);
                let slots = slot | NO_SLOT << 16 | NO_SLOT << 32 | NO_SLOT << 48;
                let send = [0, info::MOVE, slots, NEVER, 0, 0, 0, 0];
                assert_eq!(rig.call8(a, call::SEND, send), Outcome::Reply(OK));
                held[1].push(rig.woken(b).unwrap()[2] & 0xffff);
                for tie in model.values_mut() {
                    if *tie == Tie::Capability(id) {
                        *tie = Tie::Derived(Some(id));
                    }
                }
            }
            Op::EndChild => {
                rig.ok(a, call::DOMAIN_END, [child, 0, 0, 0]);
                while let Some(u) = rig.undertaker() {
                    assert_eq!(rig.finish_work(u), Outcome::Ended);
                }
                assert!(rig.scheduler.global().domains[e].is_none(), "freed in the call's hold or steps");
                model.retain(|&(d, _), _| d != e);
                rig.ok(a, call::DELETE, [child, 0, 0, 0]);
                child = rig.ok(a, call::DOMAIN_CREATE, [sub, 0, 0, 0])[1];
                e = domain_of(&rig, child);
            }
        }
        rig.check();
        check_model(&rig, &[domains[0], domains[1], e], &model);
    }
    // Everything goes, and every page comes back.
    for (w, &p) in who.iter().enumerate() {
        assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
        while let Some(u) = rig.undertaker() {
            assert_eq!(rig.finish_work(u), Outcome::Ended);
        }
        if w == 1 {
            assert_eq!(rig.left(budgets[1]), 1500);
        }
    }
    rig.check();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 96 }))]

    #[test]
    fn mappings_follow_their_capabilities_under_random_calls(
        ops in model_ops(),
        per_page in prop_oneof![Just(1usize), Just(3), Just(MOST)],
    ) {
        run_model(&ops, per_page);
    }
}

#[test]
fn pager_reservations_exclude_maps_and_share_one_charge() {
    use crate::mm::Kind;
    use crate::pager::Refusal;
    let (mut rig, p, budget) = one(100);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 2, 0, 0])[1];
    let first = (AT + PAGE) as usize;
    let second = (AT + 2 * PAGE) as usize;
    rig.scheduler.global().map_step = 1;
    rig.paused = true;
    assert_eq!(rig.call(p, call::MAP, [memory, AT, 0, 0]), Outcome::Blocked);
    assert!(rig.can_read(p, AT as usize));
    let left = rig.left(budget);
    let a = rig.scheduler.create_region(d, first, 1, Kind::Data, 500).unwrap();
    let b = rig.scheduler.create_region(d, second, 1, Kind::Data, 500).unwrap();
    assert_eq!(rig.left(budget), left - 1);
    rig.paused = false;
    assert_eq!(rig.step(p), failed(status::BAD_ADDRESS));
    assert!(!rig.can_read(p, AT as usize));
    assert_eq!(made(&rig, d).len(), 2);
    rig.check();
    assert!(rig.scheduler.remove_region(a.object));
    let before = rig.left(budget);
    assert!(rig.scheduler.remove_region(b.object));
    assert_eq!(rig.left(budget), before + 1);
    rig.ok(p, call::MAP, [memory, AT, 0, 0]);
    let before = rig.left(budget);
    assert_eq!(rig.scheduler.create_region(d, first, 1, Kind::Data, 500), Err(Refusal::Occupied));
    assert_eq!(rig.left(budget), before);
    rig.scheduler.create_region(d, second, 1, Kind::Data, 500).unwrap();
    assert!(!rig.scheduler.remove_region(b.object));
    rig.check();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(rig.left(budget), 100);
}

#[test]
fn pager_record_shortfall_refunds_the_new_index() {
    use crate::mm::Kind;
    use crate::pager::Refusal;
    let (mut rig, p, budget) = one(100);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let n = MOST - rig.scheduler.mappings(d).len();
    for k in 0..n as u64 {
        rig.ok(p, call::MAP, [memory, AT + k * PAGE, 0, 0]);
    }
    let start = (AT + n as u64 * PAGE) as usize;
    let spare = rig.left(budget) as u64 - 1;
    let rest = rig.ok(p, call::SPLIT, [B, spare, 0, 0])[1];
    let used = rig.frames_used();
    assert_eq!(rig.scheduler.create_region(d, start, 1, Kind::Data, NEVER), Err(Refusal::NoMemory));
    assert_eq!((rig.left(budget), rig.frames_used()), (1, used));
    rig.check();
    rig.ok(p, call::DELETE, [rest, 0, 0, 0]);
    let before = rig.left(budget);
    let region = rig.scheduler.create_region(d, start, 1, Kind::Data, NEVER).unwrap();
    assert_eq!(rig.left(budget), before - 2);
    assert!(rig.scheduler.remove_region(region.object));
    assert_eq!(rig.left(budget), before);
    rig.check();
}
