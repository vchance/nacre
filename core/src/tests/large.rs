//! Memory objects of any size (`docs/limits.md` 4.1, 4.4 step 3): a tree of
//! list frames; `MAP`, unmapping and freeing in bounded steps; memory that is
//! "being freed" and who frees it; a mapping that is half made or half
//! removed. Every hold's bound (`docs/realtime.md` section 7) is counted
//! here, with frames of 8 entries so that a few dozen pages make the three
//! levels a few hundred gigabytes would.

use proptest::prelude::*;

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::fake::Fake;
use crate::frames::PageTree;
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, State, call, status};
use crate::space::USER_BASE;

const B: u64 = BUDGET_SLOT as u64;
const PAGE: u64 = crate::mm::PAGE as u64;
const AT: u64 = USER_BASE as u64 + 0x4000_0000;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
/// Frames of 8 entries: one level to 8 pages, two to 40, three to 320.
const FAN: u32 = 3;
/// Pages a hold maps, and unmaps or frees, in these tests.
const STEP: usize = 16;

fn cost(pages: usize) -> usize {
    PageTree::<Fake>::cost(pages, FAN).unwrap()
}

/// A program on a budget of `pages` of its own, on a kernel with small trees
/// and small steps.
fn one(pages: usize) -> (Rig, usize, ObjectId) {
    let mut rig = Rig::large(8192);
    let budget = rig.budget(pages);
    let p = rig.spawn(&[], budget);
    {
        let mut global = rig.scheduler.global();
        global.tree_fan = FAN;
        global.map_step = STEP;
        global.unmap_step = (4, STEP);
    }
    (rig, p, budget)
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

/// How far the mapping at `address` of domain `d` has got, if it is there.
fn mapped(rig: &Rig, d: usize, address: u64) -> Option<usize> {
    let all = rig.scheduler.progress(d);
    all.into_iter().find(|m| m.0 as u64 == address).map(|m| m.1)
}

/// Steps `p`'s work to its end, checking the kernel after each step and that
/// no step took more sandbox frames back than `most`. How many steps.
fn steps(rig: &mut Rig, p: usize, most: usize) -> (usize, Outcome) {
    for n in 1.. {
        let before = rig.world.free_count();
        let outcome = rig.step(p);
        rig.check();
        assert!(rig.world.free_count().saturating_sub(before) <= most, "a step freed more than its bound");
        if outcome != Outcome::Blocked {
            return (n, outcome);
        }
    }
    unreachable!()
}

#[test]
fn a_large_object_costs_its_pages_and_their_tree_and_all_comes_back() {
    let (mut rig, p, budget) = one(2000);
    let start = rig.left(budget);
    for pages in [8, 9, 40, 41, 300, 320] {
        let before = rig.left(budget);
        let memory = rig.ok(p, call::ALLOCATE, [B, pages, 0, 0])[1];
        assert_eq!(before - rig.left(budget), cost(pages as usize), "{pages} pages");
        rig.check();
        rig.ok(p, call::MAP, [memory, AT, 0, 0]);
        for k in [0, pages / 2, pages - 1] {
            assert!(rig.can_read(p, (AT + k * PAGE) as usize), "page {k} of {pages}");
        }
        assert!(!rig.can_read(p, (AT + pages * PAGE) as usize));
        rig.check();
        // When `DELETE` returns, every page is back in the budget.
        rig.ok(p, call::DELETE, [memory, 0, 0, 0]);
        assert!(!rig.can_read(p, AT as usize));
        // Page tables made for the mapping stay with the domain.
        let tables = start - rig.left(budget);
        assert!(tables <= 4, "{tables} pages still charged after {pages} were freed");
        assert_eq!(rig.scheduler.freeing_frames(Some(budget)), 0);
        rig.check();
    }
    // More than three levels list is not a size.
    let most = PageTree::<Fake>::most(FAN) as u64;
    assert_eq!(rig.call(p, call::ALLOCATE, [B, most + 1, 0, 0]), failed(status::INVALID));
}

/// The bound of a hold that frees (`docs/realtime.md` section 7): at most
/// `unmap_step` pages. The object is gone at once; its pages go in steps, and
/// the call returns when they have.
#[test]
fn deleting_the_last_capability_to_a_large_object_frees_it_in_bounded_steps() {
    let (mut rig, p, budget) = one(2000);
    let start = rig.left(budget);
    let memory = rig.ok(p, call::ALLOCATE, [B, 300, 0, 0])[1];
    let object = rig.object_in(p, memory).unwrap();
    let q = second_thread(&mut rig, p);
    let paid = start - rig.left(budget);
    rig.paused = true;
    let free = rig.world.free_count();
    assert_eq!(rig.call(p, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    // Nothing names it any more; one hold's worth of its pages is free, the
    // rest is still the budget's, being freed.
    assert!(!rig.exists(object));
    assert!(rig.object_in(p, memory).is_none());
    assert_eq!(rig.world.free_count() - free, STEP);
    let held = rig.scheduler.freeing_frames(Some(budget));
    assert_eq!(held, cost(300) - STEP - 2, "what is left of the tree, still charged");
    assert_eq!(start - rig.left(budget), paid - cost(300) + held);
    rig.check();
    // Other threads run between the steps, and may use the budget.
    let other = rig.ok(q, call::ALLOCATE, [B, 4, 0, 0])[1];
    rig.ok(q, call::DELETE, [other, 0, 0, 0]);
    let (n, outcome) = steps(&mut rig, p, STEP);
    assert_eq!(outcome, Outcome::Reply(OK));
    assert_eq!(n, 300usize.div_ceil(STEP) - 1);
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), 0);
    assert_eq!(start - rig.left(budget), paid - cost(300));
    rig.check();
}

/// The bound of a hold of `MAP`: `map_step` pages. A mapping is recorded
/// before its first page, with how far it got.
#[test]
fn a_large_object_is_mapped_in_bounded_steps() {
    let (mut rig, p, _) = one(2000);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 100, 0, 0])[1];
    rig.paused = true;
    assert_eq!(rig.call(p, call::MAP, [memory, AT, 0, 0]), Outcome::Blocked);
    let mut expected = STEP;
    loop {
        assert_eq!(mapped(&rig, d, AT), Some(expected));
        assert!(rig.can_read(p, (AT + (expected as u64 - 1) * PAGE) as usize));
        assert!(!rig.can_read(p, (AT + expected as u64 * PAGE) as usize));
        rig.check();
        let outcome = rig.step(p);
        expected = (expected + STEP).min(100);
        if outcome != Outcome::Blocked {
            assert_eq!(outcome, Outcome::Reply(OK));
            break;
        }
    }
    assert_eq!(mapped(&rig, d, AT), Some(100));
    assert!(rig.can_read(p, (AT + 99 * PAGE) as usize));
    rig.check();
    // Unmapping is in steps too: a hold unmaps `unmap_step` pages, with one
    // shootdown, and the mapping is found again by the next.
    let shot = rig.world.unmapped().len();
    assert_eq!(rig.call(p, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(mapped(&rig, d, AT), Some(100 - STEP));
    assert!(!rig.can_read(p, (AT + (100 - STEP as u64) * PAGE) as usize));
    assert_eq!(rig.world.unmapped().len(), shot + 1);
    rig.check();
    let (_, outcome) = steps(&mut rig, p, STEP);
    assert_eq!(outcome, Outcome::Reply(OK));
    assert_eq!(mapped(&rig, d, AT), None);
}

/// Code is synchronised as it is mapped, a hold's pages a hold.
#[test]
fn executable_memory_is_synchronised_as_it_is_mapped_in_steps() {
    let (mut rig, p, budget) = one(2000);
    let memory = rig.ok(p, call::ALLOCATE, [B, 40, 0, 0])[1];
    let child_budget = rig.ok(p, call::SPLIT, [B, 200, 0, 0])[1];
    let child = rig.ok(p, call::DOMAIN_CREATE, [child_budget, 0, 0, 0])[1];
    let _ = budget;
    rig.paused = true;
    let before = rig.world.synced().len();
    let asked = rights::READ | rights::EXECUTE;
    assert_eq!(rig.call8(p, call::MAP_INTO, [child, memory, AT, asked, 0, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.world.synced().len() - before, STEP);
    assert_eq!(rig.step(p), Outcome::Blocked);
    assert_eq!(rig.world.synced().len() - before, 2 * STEP);
    assert_eq!(rig.step(p), Outcome::Reply(OK));
    assert_eq!(rig.world.synced().len() - before, 40);
    rig.check();
}

/// `MAP` answers `GONE` when its capability is deleted between its steps,
/// and nothing of the mapping is left.
#[test]
fn a_map_whose_capability_is_deleted_half_way_answers_gone() {
    let (mut rig, p, _) = one(2000);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 100, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    let q = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(p, call::MAP, [through, AT, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.step(p), Outcome::Blocked);
    assert_eq!(mapped(&rig, d, AT), Some(2 * STEP));
    // The other thread deletes the capability: one hold unmaps a hold's
    // worth, and from then on the mapping is the deleter's to remove.
    assert_eq!(rig.call(q, call::DELETE, [through, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(mapped(&rig, d, AT), Some(STEP));
    rig.check();
    assert_eq!(rig.step(p), failed(status::GONE));
    assert_eq!(mapped(&rig, d, AT), Some(STEP), "the mapper no longer touches it");
    assert_eq!(rig.step(q), Outcome::Reply(OK));
    assert_eq!(mapped(&rig, d, AT), None);
    assert!(!rig.can_read(p, AT as usize));
    rig.check();
}

/// `MAP_INTO` answers `GONE` when the capability it maps through is revoked,
/// moved or deleted, when the domain mapped into ends, and when the memory's
/// budget is destroyed; whichever it is, nothing is left mapped.
#[test]
fn a_map_into_answers_gone_whatever_goes_half_way() {
    for what in 0..4 {
        let (mut rig, p, _) = one(3000);
        let pool = rig.ok(p, call::SPLIT, [B, 400, 0, 0])[1];
        let memory = rig.ok(p, call::ALLOCATE, [pool, 100, 0, 0])[1];
        let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
        let child_budget = rig.ok(p, call::SPLIT, [B, 300, 0, 0])[1];
        let child = rig.ok(p, call::DOMAIN_CREATE, [child_budget, 0, 0, 0])[1];
        let q = second_thread(&mut rig, p);
        let e = {
            let object = rig.object_in(p, child).unwrap();
            match rig.scheduler.global().objects.get(object) {
                Some(&Object::Domain { slot, .. }) => slot,
                _ => panic!("not a domain"),
            }
        };
        rig.paused = true;
        let asked = rights::READ | rights::WRITE;
        assert_eq!(
            rig.call8(p, call::MAP_INTO, [child, through, AT, asked, 0, 0, 0, 0]),
            Outcome::Blocked
        );
        assert_eq!(mapped(&rig, e, AT), Some(STEP));
        let (number, args) = match what {
            0 => (call::REVOKE, [memory, 0, 0, 0]),
            1 => (call::DELETE, [through, 0, 0, 0]),
            2 => (call::DOMAIN_END, [child, 0, 0, 0]),
            _ => (call::DESTROY, [pool, 0, 0, 0]),
        };
        // By steps of its own, with the mapper's between them.
        let mut other = rig.call(q, number, args);
        let mut answer = Outcome::Blocked;
        for round in 0..1000 {
            if answer == Outcome::Blocked {
                answer = rig.step(p);
            }
            if other == Outcome::Blocked && rig.working[q].is_some() {
                other = rig.step(q);
            }
            rig.check_step(round);
            if answer != Outcome::Blocked && (other != Outcome::Blocked || rig.working[q].is_none()) {
                break;
            }
        }
        assert_eq!(answer, failed(status::GONE), "case {what}");
        // The domain's end is finished by a thread of its own.
        rig.paused = false;
        while let Some(u) = rig.undertaker() {
            rig.finish_work(u);
        }
        assert_eq!(mapped(&rig, e, AT), None, "case {what}");
        rig.check();
    }
}

/// A mapping that cannot be finished (an address taken further on, a page
/// table the budget cannot pay) leaves nothing, however far it had got.
#[test]
fn a_map_refused_half_way_unmaps_what_it_mapped() {
    let (mut rig, p, budget) = one(2000);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 100, 0, 0])[1];
    let small = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    // Something is in the way at page 50.
    rig.ok(p, call::MAP, [small, AT + 50 * PAGE, 0, 0]);
    let left = rig.left(budget);
    rig.paused = true;
    assert_eq!(rig.call(p, call::MAP, [memory, AT, 0, 0]), Outcome::Blocked);
    assert_eq!(mapped(&rig, d, AT), Some(STEP));
    let (n, outcome) = steps(&mut rig, p, 0);
    assert_eq!(outcome, failed(status::BAD_ADDRESS));
    // Two more holds reach page 50; four unmap the 50 pages.
    assert_eq!(n, 3 + 3);
    assert_eq!(mapped(&rig, d, AT), None);
    assert!(!rig.can_read(p, AT as usize));
    assert!(rig.can_read(p, (AT + 50 * PAGE) as usize), "what was in the way stays");
    assert_eq!(rig.left(budget), left, "the record's page is back; no table was needed");
    rig.check();
    // The budget at its edge: the mapping needs page tables further on.
    rig.paused = false;
    let far = AT + (1 << 30);
    let rest = rig.left(budget) as u64 - 2;
    let kept = rig.ok(p, call::SPLIT, [B, rest, 0, 0])[1];
    // Tables for the first 2 MiB can be paid, not the one that 100 pages
    // from just under a 2 MiB boundary need next.
    let at = far + (2 << 20) - 20 * PAGE;
    assert_eq!(rig.call(p, call::MAP, [memory, at, 0, 0]), failed(status::NO_MEMORY));
    assert_eq!(mapped(&rig, d, at), None);
    assert!(!rig.can_read(p, at as usize));
    rig.check();
    rig.ok(p, call::DELETE, [kept, 0, 0, 0]);
    rig.ok(p, call::MAP, [memory, at, 0, 0]);
    assert!(rig.can_read(p, (at + 99 * PAGE) as usize));
}

/// A thread stopped in the middle of freeing leaves the memory being freed,
/// still charged; the next `ALLOCATE` that the budget cannot pay frees it
/// first, and is then served.
#[test]
fn memory_left_being_freed_by_a_stopped_thread_is_freed_by_the_next_allocate() {
    let (mut rig, p, budget) = one(600);
    let memory = rig.ok(p, call::ALLOCATE, [B, 300, 0, 0])[1];
    let q = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(q, call::DELETE, [memory, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.step(q), Outcome::Blocked);
    let held = rig.scheduler.freeing_frames(Some(budget));
    assert!(held > 250);
    // The thread is ended where it stands (its domain's own doing).
    let thread_slot = (0..crate::cap::SLOTS as u64)
        .find(|&slot| {
            let object = rig.object_in(p, slot);
            let global = rig.scheduler.global();
            matches!(object.and_then(|o| global.objects.get(o)), Some(Object::Thread { .. }))
        })
        .unwrap();
    rig.paused = false;
    rig.working[q] = None;
    let stopped = rig.call(p, call::THREAD_STOP, [thread_slot, 0, 0, 0]);
    assert_eq!(stopped, Outcome::Blocked, "core 1 holds it");
    assert!(rig.scheduler.park(rig.scheduler.id(q)).is_none());
    rig.collect();
    assert!(!rig.scheduler.alive(q));
    // Nobody frees it: it stays charged.
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), held);
    rig.check();
    // The budget cannot pay for 300 pages again without them.
    assert!(rig.left(budget) < cost(300));
    rig.paused = true;
    assert_eq!(rig.call(p, call::ALLOCATE, [B, 300, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), held, "nothing in the hold that asked");
    assert_eq!(rig.step(p), Outcome::Blocked);
    // A hold's pages, and the frames of the tree that listed them.
    let now = rig.scheduler.freeing_frames(Some(budget));
    assert!((STEP..=STEP + 3).contains(&(held - now)), "{held} then {now}");
    let (_, outcome) = steps(&mut rig, p, STEP);
    assert!(matches!(outcome, Outcome::Reply([status::OK, ..])), "{outcome:?}");
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), 0);
    rig.check();
    // With nothing being freed, a budget that cannot pay is refused at once.
    assert_eq!(rig.call(p, call::ALLOCATE, [B, 300, 0, 0]), failed(status::NO_MEMORY));
}

/// A half-made `ALLOCATE` is memory being freed too: one that is refused
/// half way frees what it took before it answers; one whose thread is ended
/// leaves it for the domain's end.
#[test]
fn an_allocation_dropped_half_way_is_freed_in_steps() {
    let (mut rig, p, budget) = one(1000);
    let start = rig.left(budget);
    let through = rig.ok(p, call::DERIVE, [B, rights::ALL, 0, 0])[1];
    let q = second_thread(&mut rig, p);
    let before = rig.left(budget);
    rig.paused = true;
    assert_eq!(rig.call(p, call::ALLOCATE, [through, 300, 0, 0]), Outcome::Blocked);
    for _ in 0..9 {
        assert_eq!(rig.step(p), Outcome::Blocked);
    }
    assert_eq!(before - rig.left(budget), cost(300), "charged whole, first");
    // The capability it spends through goes: the call will answer `GONE`,
    // once what it took is free again.
    rig.paused = false;
    rig.ok(q, call::DELETE, [through, 0, 0, 0]);
    rig.paused = true;
    assert_eq!(rig.step(p), Outcome::Blocked);
    let held = rig.scheduler.freeing_frames(Some(budget));
    assert!(held >= 160, "the frames it had taken are being freed: {held}");
    assert_eq!(before - rig.left(budget), held, "what it never took is refunded at once");
    rig.check();
    let (n, outcome) = steps(&mut rig, p, STEP);
    assert_eq!(outcome, failed(status::GONE));
    assert!(n >= 160 / STEP);
    assert_eq!(rig.left(budget), before);
    rig.check();
    // And one whose domain ends in the middle: the steps that free the
    // domain free it.
    assert_eq!(rig.call(p, call::ALLOCATE, [B, 300, 0, 0]), Outcome::Blocked);
    for _ in 0..9 {
        assert_eq!(rig.step(p), Outcome::Blocked);
    }
    rig.paused = false;
    rig.working[p] = None;
    assert_eq!(rig.call(q, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(rig.scheduler.park(rig.scheduler.id(p)).is_none());
    rig.collect();
    while let Some(u) = rig.undertaker() {
        rig.finish_work(u);
    }
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), 0);
    assert_eq!(rig.left(budget), 1000, "everything the domain used is back");
    let _ = start;
    rig.check();
}

/// A domain's end with a large object mapped, and the last capability to
/// another: both go in bounded steps, by a thread of the domain's own.
#[test]
fn a_domain_holding_large_memory_ends_in_bounded_steps() {
    let (mut rig, p, budget) = one(2000);
    let first = rig.ok(p, call::ALLOCATE, [B, 300, 0, 0])[1];
    let _second = rig.ok(p, call::ALLOCATE, [B, 200, 0, 0])[1];
    rig.ok(p, call::MAP, [first, AT, 0, 0]);
    rig.paused = true;
    let free = rig.world.free_count();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    // The hold that ended it took one step, and no more than a step's pages.
    assert!(rig.world.free_count() - free <= STEP + 8);
    rig.check();
    let u = rig.undertaker().expect("a thread to free it");
    let (n, outcome) = steps(&mut rig, u, STEP + 8);
    assert_eq!(outcome, Outcome::Ended);
    assert!(n >= 500 / STEP, "{n} steps");
    assert_eq!(rig.left(budget), 2000);
    assert_eq!(rig.scheduler.freeing_frames(Some(budget)), 0);
    rig.check();
}

/// `DESTROY` frees what a budget has being freed, a step a step, before the
/// budget goes; and an object it destroys goes the same way.
#[test]
fn destroying_a_budget_frees_its_large_memory_in_steps() {
    let (mut rig, p, budget) = one(3000);
    let start = rig.left(budget);
    let pool = rig.ok(p, call::SPLIT, [B, 1200, 0, 0])[1];
    let first = rig.ok(p, call::ALLOCATE, [pool, 300, 0, 0])[1];
    let second = rig.ok(p, call::ALLOCATE, [pool, 300, 0, 0])[1];
    rig.ok(p, call::MAP, [second, AT, 0, 0]);
    let q = second_thread(&mut rig, p);
    // One of them is left half freed by a thread that is then stopped.
    rig.paused = true;
    assert_eq!(rig.call(q, call::DELETE, [first, 0, 0, 0]), Outcome::Blocked);
    let pool_budget = rig.object_in(p, pool).unwrap();
    assert!(rig.scheduler.freeing_frames(Some(pool_budget)) > 0);
    assert_eq!(rig.call(p, call::DESTROY, [pool, 0, 0, 0]), Outcome::Blocked);
    let (n, outcome) = steps(&mut rig, p, STEP);
    assert_eq!(outcome, Outcome::Reply(OK));
    assert!(n >= 600 / STEP, "{n} steps");
    assert!(!rig.exists(pool_budget));
    assert!(!rig.can_read(p, AT as usize));
    // The thread that was freeing finds nothing left to free.
    assert_eq!(rig.step(q), Outcome::Reply(OK));
    let tables = start - rig.left(budget);
    assert!(tables <= 4, "all but the page tables is back: {tables}");
    rig.check();
}

/// What `MOVE`, `REVOKE` and a second `DELETE` find of a mapping that is
/// half removed: it is at the head of its ring, and goes on from where it is.
#[test]
fn a_half_removed_mapping_is_finished_by_whoever_comes_next() {
    let (mut rig, p, _) = one(2000);
    let d = rig.domain(p);
    let memory = rig.ok(p, call::ALLOCATE, [B, 100, 0, 0])[1];
    let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
    rig.ok(p, call::MAP, [through, AT, 0, 0]);
    let q = second_thread(&mut rig, p);
    rig.paused = true;
    assert_eq!(rig.call(q, call::DELETE, [through, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(mapped(&rig, d, AT), Some(100 - STEP));
    // Another `DELETE` of the same slot takes the next steps, and both end.
    rig.paused = false;
    rig.ok(p, call::DELETE, [through, 0, 0, 0]);
    assert_eq!(mapped(&rig, d, AT), None);
    assert_eq!(rig.step(q), Outcome::Reply(OK));
    assert_eq!(rig.scheduler.state(q), State::Ready);
    rig.check();
}

/// A program the kernel starts may have a segment of any size: one memory
/// object of its budget, as large as the segment, mapped whole (nothing runs
/// yet). And the kernel's own copy of bytes into an object (a boot image)
/// has no size of its own either.
#[test]
fn a_started_program_and_a_boot_image_may_be_larger_than_one_frame_lists() {
    use crate::tests::elf::{EXECUTE, WRITE, image, load_segment};
    let mut rig = Rig::large(8192);
    let budget = rig.budget(4000);
    // 700 pages of data after a page of code.
    let data = USER_BASE + 16 * crate::mm::PAGE;
    let segments = [
        load_segment(EXECUTE, USER_BASE, 8, 8),
        load_segment(WRITE, data, 0, 700 * PAGE),
    ];
    let bytes = image(USER_BASE as u64, 183, &segments, b"nacre!!!");
    let p = rig.try_spawn_image(&bytes, &[], budget).expect("spawn");
    let d = rig.domain(p);
    let all = rig.scheduler.progress(d);
    let found = all.iter().find(|m| m.0 == data).expect("the segment's mapping");
    assert_eq!((found.1, found.2), (700, 700), "one mapping, all of it mapped");
    assert!(rig.can_read(p, data + 699 * crate::mm::PAGE));
    rig.check();
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    while let Some(u) = rig.undertaker() {
        rig.finish_work(u);
    }
    assert_eq!(rig.left(budget), 4000);
    // The bytes of a boot image of 3 MiB, in one object.
    let bytes: Vec<u8> = (0..3 << 20).map(|i| (i % 251) as u8).collect();
    let object = Object::<Fake>::memory_holding(&bytes).expect("memory");
    match &object {
        Object::Memory { pages, .. } => {
            assert_eq!((pages.len(), pages.levels()), (768, 2));
        }
        _ => panic!("not memory"),
    }
    drop(object);
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// The mapper's next step (its `MAP`, if it has not begun).
    Map,
    /// The remover's next step (its `DELETE`, if it has not begun).
    Remove,
}

proptest! {
    /// Mapping progress against a model. One thread maps `pages` pages
    /// through a capability, another deletes that capability, their holds
    /// in any order. The model: a mapping is a count; a hold of `MAP` adds
    /// up to `map` to it; a hold of the `DELETE` takes up to `unmap` from
    /// it, and from its first hold on the mapper is out (its next step
    /// answers `GONE`); at nought the mapping is gone and the `DELETE`
    /// ends. If the `MAP` finished first it answered `OK`.
    #[test]
    fn mapping_progress_agrees_with_a_model(
        pages in 1..120usize,
        map in 1..40usize,
        unmap in 1..40usize,
        ops in prop::collection::vec(prop_oneof![Just(Op::Map), Just(Op::Remove)], 0..if cfg!(miri) { 12 } else { 60 }),
    ) {
        let (mut rig, p, _) = one(2000);
        let d = rig.domain(p);
        let memory = rig.ok(p, call::ALLOCATE, [B, pages as u64, 0, 0])[1];
        let through = rig.ok(p, call::DERIVE, [memory, rights::ALL, 0, 0])[1];
        let q = second_thread(&mut rig, p);
        {
            let mut global = rig.scheduler.global();
            global.map_step = map;
            global.unmap_step = (4, unmap);
        }
        rig.paused = true;
        // The model.
        let mut count = 0usize;
        let (mut mapper, mut remover): (Option<Outcome>, Option<Outcome>) = (None, None);
        let (mut mapping, mut removing, mut disowned, mut recorded) = (false, false, false, false);
        for op in ops {
            match op {
                Op::Map if mapper.is_none() => {
                    let outcome = if !mapping {
                        mapping = true;
                        rig.call(p, call::MAP, [through, AT, 0, 0])
                    } else {
                        rig.step(p)
                    };
                    let expected = if removing && !recorded {
                        // The capability is being deleted, or gone.
                        Some(failed(if remover.is_some() { status::NO_CAPABILITY } else { status::GONE }))
                    } else if disowned {
                        Some(failed(status::GONE))
                    } else {
                        recorded = true;
                        count = (count + map).min(pages);
                        (count == pages).then_some(Outcome::Reply(OK))
                    };
                    prop_assert_eq!(outcome, expected.unwrap_or(Outcome::Blocked));
                    if outcome != Outcome::Blocked {
                        mapper = Some(outcome);
                    }
                }
                Op::Remove if remover.is_none() => {
                    let outcome = if !removing {
                        removing = true;
                        rig.call(q, call::DELETE, [through, 0, 0, 0])
                    } else {
                        rig.step(q)
                    };
                    // One hold: what it may unmap, and, if that leaves
                    // nothing, the capability.
                    if recorded && count > 0 {
                        disowned |= mapper.is_none();
                        count -= count.min(unmap);
                    }
                    let done = count == 0;
                    prop_assert_eq!(outcome, if done { Outcome::Reply(OK) } else { Outcome::Blocked });
                    if done {
                        remover = Some(outcome);
                    }
                }
                _ => {}
            }
            let now = mapped(&rig, d, AT);
            prop_assert_eq!(now, (recorded && count > 0).then_some(count));
            prop_assert_eq!(rig.can_read(p, AT as usize), now.is_some());
            if let Some(n) = now {
                prop_assert!(rig.can_read(p, (AT + (n as u64 - 1) * PAGE) as usize));
                prop_assert!(!rig.can_read(p, (AT + n as u64 * PAGE) as usize));
            }
            rig.check();
        }
    }
}
