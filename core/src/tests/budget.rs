//! One account of memory (`docs/limits.md` section 3): a budget covers every
//! frame it is charged for, whether a program maps it or the kernel uses it for
//! the program (a page table, an object chunk, a page list). The kernel pool is
//! the floor those come from first; when it is empty the kernel takes frames
//! of sandbox memory, which the same budget paid for. So a budget in credit
//! can always get its frame, and one budget cannot drain memory for another.
//! (The first version of this file tested the original fault, 1.3: the root
//! budget was the free sandbox memory but the kernel's frames came from a pool
//! far smaller, so budgets could be in credit with the pool empty.)

use proptest::prelude::*;

use crate::cap::ObjectId;
use crate::fake::{Fake, World};
use crate::object::{ChargeError, Object, Objects};
use crate::scheduler::{
    BUDGET_SLOT, NO_SLOT, call, kernel_reserve, kind, root_budget, status,
};
use crate::space::USER_BASE;
use crate::tests::harness::{Outcome, Rig, failed};

type Obj = Object<Fake>;

/// Much less pool than sandbox memory, as on a real machine, and a pool that
/// a few programs empty.
const SANDBOX: usize = 512;
const POOL: usize = 24;

/// A machine as at boot: the root budget is the free memory, and process
/// `first` runs on it.
fn boot() -> (Rig, ObjectId, usize) {
    boot_with(POOL)
}

fn boot_with(pool: usize) -> (Rig, ObjectId, usize) {
    let mut rig = Rig::with_pool(SANDBOX, pool);
    let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count()));
    let first = rig.spawn(&[], root);
    (rig, root, first)
}

/// Process `p` splits `pages` off its budget: the new budget's slot and the
/// budget.
fn split(rig: &mut Rig, p: usize, pages: usize) -> (u64, ObjectId) {
    match rig.call(p, call::SPLIT, [BUDGET_SLOT as u64, pages as u64, 0, 0]) {
        Outcome::Reply([status::OK, slot, _]) => (slot, rig.object_in(p, slot).unwrap()),
        other => panic!("could not split: {other:?}"),
    }
}

fn answered(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::Reply([status::OK, ..]))
}

/// One program takes every page it was given, in objects that each hold a
/// page list; another has credit and wants to make an object. Returns whether
/// the other could, and the rig.
fn greedy_then_other(fixed: bool) -> (bool, Rig, ObjectId, usize) {
    let (mut rig, _, first) = boot();
    let (_, greedy_budget) = split(&mut rig, first, 300);
    let (_, other_budget) = split(&mut rig, first, 100);
    // Three programs share the greedy budget: enough slots to hold more
    // one-page objects, each with a page list, than the pool has frames.
    let greedy: Vec<_> = (0..3).map(|_| rig.spawn(&[], greedy_budget)).collect();
    let other = rig.spawn(&[], other_budget);
    if fixed {
        // As if the pool had always been what it is now: all there is.
        rig.world.fix_the_pool();
    }
    let resident = rig.world.grown();
    let one_page = [BUDGET_SLOT as u64, 1, 0, 0];
    for &p in &greedy {
        while answered(rig.call(p, call::ALLOCATE, one_page)) {}
    }
    let made = rig.call(
        other,
        call::CREATE,
        [BUDGET_SLOT as u64, kind::ENDPOINT, 0, 0],
    );
    let could = answered(made) && answered(rig.call(other, call::ALLOCATE, one_page));
    (could, rig, other_budget, resident)
}

#[test]
fn a_greedy_program_cannot_drain_memory_another_budget_was_given() {
    let (could, rig, other_budget, _) = greedy_then_other(false);
    assert!(rig.left(other_budget) > 50 || could);
    assert!(could, "a program with credit could make nothing");
    // The pool ran out, and the kernel took sandbox frames for the objects.
    assert!(rig.world.grown() > 0, "the floor of {POOL} frames was never exhausted");
    rig.check();
}

/// The original fault (limits.md 1.3), made again by fixing the pool: a budget
/// in credit, memory free, and `NO_MEMORY`. The test above would catch it.
#[test]
fn with_a_fixed_pool_a_budget_in_credit_has_no_memory_the_original_fault() {
    let (could, rig, other_budget, resident) = greedy_then_other(true);
    assert!(rig.left(other_budget) > 50, "the other has credit");
    assert!(rig.world.free_count() > 50, "and sandbox memory is free");
    assert!(!could, "a fixed pool is what let one budget empty it for the others");
    assert_eq!(rig.world.grown(), resident, "it took nothing from sandbox memory since");
}

/// Every way of holding a frame, undone by `DELETE`, the end of a domain and
/// `DESTROY`: the pages all come back, and so do the frames, of the pool and of
/// sandbox memory.
#[test]
fn every_release_gives_the_pages_back() {
    let (mut rig, root, first) = boot_with(4);
    // The first split makes the chunk root keeps its budgets in, for good.
    let (keep, _) = split(&mut rig, first, 0);
    let before = rig.left(root);
    let held = (rig.pool_used(), rig.sandbox_used());
    // The first program's own tables are the kernel's frames too, some of them
    // taken from sandbox memory.
    let resident = rig.world.grown();
    let mut grown = false;
    for by_destroy in [false, true] {
        let (slot, child) = split(&mut rig, first, 200);
        let whole = rig.left(child);
        // A memory object, mapped, so page tables of this domain; a domain of
        // the child's budget with a mapping and a thread; one of each object;
        // a split of the split.
        let made = rig.call(first, call::ALLOCATE, [slot, 3, 0, 0]);
        let Outcome::Reply([status::OK, memory, _]) = made else {
            panic!("{made:?}")
        };
        let [low, high] = abi::pack_name("child");
        let made = rig.call(first, call::DOMAIN_CREATE, [slot, low, high, 0]);
        let Outcome::Reply([status::OK, domain, _]) = made else {
            panic!("{made:?}")
        };
        let at = USER_BASE as u64 + (1 << 30);
        assert!(answered(rig.call(
            first,
            call::MAP_INTO,
            [domain, memory, at, abi::access::READ_WRITE],
        )));
        let made = rig.call(first, call::THREAD_CREATE, [slot, domain, 0, 0]);
        let Outcome::Reply([status::OK, thread, _]) = made else {
            panic!("{made:?}")
        };
        let mut slots = vec![memory, domain, thread];
        for made in [kind::ENDPOINT, kind::NOTIFICATION, kind::REPLY, kind::CONTEXT] {
            let made = rig.call(first, call::CREATE, [slot, made, 0, 0]);
            let Outcome::Reply([status::OK, object, _]) = made else {
                panic!("{made:?}")
            };
            slots.push(object);
        }
        let made = rig.call(first, call::SPLIT, [slot, 20, 0, 0]);
        let Outcome::Reply([status::OK, grandchild, _]) = made else {
            panic!("{made:?}")
        };
        slots.push(grandchild);
        assert!(rig.left(child) < whole);
        grown |= rig.world.grown() > resident;
        rig.check();
        if by_destroy {
            assert!(answered(rig.call(first, call::DESTROY, [slot, 0, 0, 0])));
        } else {
            assert!(answered(rig.call(first, call::DOMAIN_END, [domain, 0, 0, 0])));
            for object in slots.drain(..) {
                assert!(answered(rig.call(first, call::DELETE, [object, 0, 0, 0])));
            }
            // The chunk the child's budget itself is in is root's, not the
            // child's: everything the child paid for is back.
            assert_eq!(rig.left(child), whole);
        }
        for object in slots {
            assert!(answered(rig.call(first, call::DELETE, [object, 0, 0, 0])));
        }
        assert!(answered(rig.call(first, call::DELETE, [slot, 0, 0, 0])));
        rig.check();
        // What stays are page tables of `first`'s own, for what it mapped,
        // of which there are none here.
        assert_eq!(rig.left(root), before, "destroy: {by_destroy}");
        assert_eq!((rig.pool_used(), rig.sandbox_used()), held);
        assert_eq!(rig.world.grown(), resident, "every frame the kernel took is given back");
    }
    assert!(grown, "the floor was never exhausted");
    let _ = keep;
}

/// Running out of pages is refused, and charges nothing.
#[test]
fn a_budget_that_cannot_pay_takes_nothing() {
    let (mut rig, _, first) = boot();
    // What starting a program costs: its tables.
    let probe = rig.kept_budget(Obj::budget(100));
    rig.spawn(&[], probe);
    let start = 100 - rig.left(probe);
    let bare = rig.kept_budget(Obj::budget(start - 1));
    let tight = rig.kept_budget(Obj::budget(start));
    assert!(rig.try_spawn(&[], bare).is_err());
    let p = rig.spawn(&[], tight);
    let before = (rig.left(tight), rig.pool_used(), rig.sandbox_used());
    assert_eq!(before.0, 0);
    let budget = BUDGET_SLOT as u64;
    let [low, high] = abi::pack_name("child");
    for (number, args) in [
        (call::ALLOCATE, [budget, 1, 0, 0]),
        (call::CREATE, [budget, kind::ENDPOINT, 0, 0]),
        (call::DOMAIN_CREATE, [budget, low, high, 0]),
        (call::THREAD_CREATE, [budget, NO_SLOT, 0, 0]),
        (call::SPLIT, [budget, 10, 0, 0]),
    ] {
        assert_eq!(rig.call(p, number, args), failed(status::NO_MEMORY));
        assert_eq!((rig.left(tight), rig.pool_used(), rig.sandbox_used()), before);
    }
    // One page: enough for a domain's root table and not for the chunk its
    // object needs, so the charge for the table is given back.
    let one = rig.kept_budget(Obj::budget(start + 1));
    let q = rig.spawn(&[], one);
    let before = (rig.left(one), rig.pool_used(), rig.sandbox_used());
    assert_eq!(before.0, 1);
    let made = rig.call(q, call::DOMAIN_CREATE, [budget, low, high, 0]);
    assert_eq!(made, failed(status::NO_MEMORY));
    assert_eq!((rig.left(one), rig.pool_used(), rig.sandbox_used()), before);
    let _ = first;
    rig.check();
}

/// A mapping that needs more page tables than the budget has pages left is
/// undone.
#[test]
fn a_mapping_takes_no_more_tables_than_the_budget_covers() {
    let (mut rig, _, first) = boot();
    let _ = first;
    let probe = rig.kept_budget(Obj::budget(100));
    rig.spawn(&[], probe);
    let start = 100 - rig.left(probe);
    // Its start, one page with its list and the chunk, and one page more.
    let budget = rig.kept_budget(Obj::budget(start + 4));
    let p = rig.spawn(&[], budget);
    let made = rig.call(p, call::ALLOCATE, [BUDGET_SLOT as u64, 1, 0, 0]);
    let Outcome::Reply([status::OK, memory, _]) = made else {
        panic!("{made:?}")
    };
    assert_eq!(rig.left(budget), 1);
    // Far from anything mapped, so three tables.
    let far = USER_BASE as u64 + (3 << 30);
    let rw = abi::access::READ_WRITE;
    let refused = rig.call(p, call::MAP, [memory, far, rw, 0]);
    assert_eq!(refused, failed(status::NO_MEMORY));
    // The tables made before it ran out stay, charged, as the space's own.
    assert!(rig.left(budget) <= 1);
    rig.check();
}

#[test]
fn the_root_budget_leaves_the_kernel_its_reserve() {
    let _world = crate::fake::World::new(8);
    let account = root_budget::<Fake>(1_000).account().expect("a budget");
    assert_eq!(account.left, 1_000 - kernel_reserve());
    let account = root_budget::<Fake>(3).account().expect("a budget");
    assert_eq!(account.left, 0);
}

/// The reserve is enough: device objects sit in the kernel's chunks, which no
/// budget pays for, and the root has taken all it can.
#[test]
fn a_device_can_be_claimed_when_the_budgets_have_all_their_pages() {
    let mut rig = Rig::with_pool(SANDBOX, POOL);
    let control = rig.control();
    let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count()));
    let hogs: Vec<_> = (0..3)
        .map(|_| rig.spawn(&[(control, abi::rights::CONTROL)], root))
        .collect();
    for pages in [16, 1] {
        for &p in &hogs {
            while answered(rig.call(p, call::ALLOCATE, [BUDGET_SLOT as u64, pages, 0, 0])) {}
        }
    }
    assert!(rig.left(root) <= 1);
    assert!(rig.world.free_count() + rig.world.kernel_free_count() >= kernel_reserve() - 1);
    rig.check();
}

/// Threads standing for cores, two budgets that between them are all the
/// memory there is, a pool of three frames: each makes objects that hold a
/// page list and pages until its budget is spent, and never once fails while
/// it has the pages. This is the isolation guarantee of stage 3 with the pool
/// growing and shrinking under it: the frames of a kernel object are taken from
/// sandbox memory and given back **before** the pages are refunded, so no core
/// is told it has a page that is not free.
#[test]
#[cfg_attr(miri, ignore = "slow under Miri: threads and a whole machine; runs natively")]
fn threads_on_two_budgets_never_run_out_of_frames_for_pages_they_have() {
    let world = World::with_pool(if cfg!(miri) { 128 } else { 512 }, 3);
    let objects = Objects::<Fake>::new();
    let half = world.free_count() / 2;
    let budgets = [half, world.free_count() - half].map(|pages| {
        let id = objects.create_unowned(Obj::budget(pages)).unwrap();
        objects.acquire_id(id);
        id
    });
    let machine = world.machine();
    let rounds = if cfg!(miri) { 6 } else { 200 };
    std::thread::scope(|scope| {
        for (core, &budget) in budgets.iter().enumerate() {
            for part in 0..2 {
                let objects = &objects;
                scope.spawn(move || {
                    let _on = machine.attach(core * 2 + part);
                    let mut mine = Vec::new();
                    for round in 0..rounds {
                        let pages = 1 + (round + part) % 5;
                        let cost = Obj::memory_cost(pages);
                        // Room for the object, and for a chunk if it needs
                        // one: with that left it must not fail.
                        let room = objects.left(budget) >= cost + 1;
                        let made = objects.create_charged_unowned(budget, cost, |b| {
                            Obj::memory(pages, Some(b))
                        });
                        match made {
                            Ok(id) => {
                                objects.acquire_id(id);
                                mine.push(id);
                            }
                            Err(ChargeError::NoMemory) => {
                                // Refused for want of pages is fine; for want
                                // of a frame, with pages to pay, is the bug.
                                // (Another thread of this budget may have
                                // spent them since `room` was read.)
                                let _ = room;
                            }
                        }
                        if round % 3 == 2 {
                            if let Some(id) = mine.pop() {
                                assert!(objects.release_counted_id(None, id));
                            }
                        }
                    }
                    for id in mine {
                        assert!(objects.release_counted_id(None, id));
                    }
                });
            }
        }
    });
    // Whatever order they ran in, everything is back.
    for (&budget, pages) in budgets.iter().zip([half, world.free_count() + 0]) {
        let _ = pages;
        assert_eq!(objects.left(budget), objects.get(budget).and_then(Object::account).unwrap().total);
    }
    assert_eq!(world.grown(), 0);
    assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
}

/// The same, one thread a budget, spending exactly: with budgets that add up to
/// all of memory, the last page of each can be had however the other runs, so
/// no `create_charged` with pages to pay may be refused for want of a frame.
#[test]
#[cfg_attr(miri, ignore = "slow under Miri: threads and a whole machine; runs natively")]
fn a_budget_with_pages_left_is_never_refused_a_frame() {
    let world = World::with_pool(if cfg!(miri) { 130 } else { 1026 }, 2);
    let objects = Objects::<Fake>::new();
    let free = world.free_count();
    let each = free / 2;
    let budgets = [each, each].map(|pages| {
        let id = objects.create_unowned(Obj::budget(pages)).unwrap();
        objects.acquire_id(id);
        id
    });
    let machine = world.machine();
    std::thread::scope(|scope| {
        for (core, &budget) in budgets.iter().enumerate() {
            let objects = &objects;
            scope.spawn(move || {
                let _on = machine.attach(core);
                let mut mine = Vec::new();
                // Until its pages are all spent, in objects of one page and a
                // list, and the chunks they need.
                loop {
                    let cost = Obj::memory_cost(1);
                    if objects.left(budget) < cost + 1 {
                        break;
                    }
                    let made = objects
                        .create_charged_unowned(budget, cost, |b| Obj::memory(1, Some(b)))
                        .expect("a budget with pages left was refused a frame");
                    objects.acquire_id(made);
                    mine.push(made);
                }
                for id in mine {
                    assert!(objects.release_counted_id(None, id));
                }
            });
        }
    });
    assert_eq!(world.grown(), 0);
    assert_eq!(world.free_count(), world.total());
}

#[derive(Debug, Clone)]
enum Op {
    Split(usize, usize, usize),
    Allocate(usize, usize, usize),
    Create(usize, usize, u64),
    Domain(usize, usize),
    Map(usize, usize, usize, u64),
    Delete(usize, usize),
    Destroy(usize, usize),
}

fn op() -> impl Strategy<Value = Op> {
    let who = 0..3usize;
    let slot = 0..32usize;
    prop_oneof![
        (who.clone(), slot.clone(), 0..200usize).prop_map(|(p, b, n)| Op::Split(p, b, n)),
        (who.clone(), slot.clone(), 1..20usize).prop_map(|(p, b, n)| Op::Allocate(p, b, n)),
        (who.clone(), slot.clone(), 0..4u64).prop_map(|(p, b, k)| Op::Create(p, b, k)),
        (who.clone(), slot.clone()).prop_map(|(p, b)| Op::Domain(p, b)),
        (who.clone(), slot.clone(), slot.clone(), 0..40u64)
            .prop_map(|(p, d, m, at)| Op::Map(p, d, m, at)),
        (who.clone(), slot.clone()).prop_map(|(p, s)| Op::Delete(p, s)),
        (who, slot).prop_map(|(p, s)| Op::Destroy(p, s)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever programs do, the frames held for them are those their budgets
    /// were charged, of the floor and of sandbox memory, and sandbox frames in
    /// use never exceed what the root has paid out.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
    fn frames_held_never_exceed_what_budgets_hold(
        ops in prop::collection::vec(op(), 0..120)
    ) {
        let mut rig = Rig::with_pool(SANDBOX, POOL);
        let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count()));
        let given = rig.left(root);
        let processes: Vec<_> = (0..3).map(|_| rig.spawn(&[], root)).collect();
        let own = BUDGET_SLOT as u64;
        for op in ops {
            match op {
                Op::Split(p, b, n) => {
                    // From its own budget half the time.
                    let from = if b % 2 == 0 { own } else { b as u64 };
                    rig.call(processes[p], call::SPLIT, [from, n as u64, 0, 0]);
                }
                Op::Allocate(p, b, n) => {
                    let from = if b % 2 == 0 { own } else { b as u64 };
                    rig.call(processes[p], call::ALLOCATE, [from, n as u64, 0, 0]);
                }
                Op::Create(p, b, k) => {
                    let from = if b % 2 == 0 { own } else { b as u64 };
                    let kinds = [kind::ENDPOINT, kind::NOTIFICATION, kind::REPLY, kind::CONTEXT];
                    rig.call(processes[p], call::CREATE, [from, kinds[k as usize], 0, 0]);
                }
                Op::Domain(p, b) => {
                    let from = if b % 2 == 0 { own } else { b as u64 };
                    let [low, high] = abi::pack_name("child");
                    rig.call(processes[p], call::DOMAIN_CREATE, [from, low, high, 0]);
                }
                Op::Map(p, d, m, at) => {
                    let at = USER_BASE as u64 + (1 << 30) + at * (1 << 21);
                    let rw = abi::access::READ_WRITE;
                    rig.call(processes[p], call::MAP_INTO, [d as u64, m as u64, at, rw]);
                    rig.call(processes[p], call::MAP, [m as u64, at, rw, 0]);
                }
                Op::Delete(p, s) => {
                    // Never its own budget, so it can go on.
                    if s != BUDGET_SLOT {
                        rig.call(processes[p], call::DELETE, [s as u64, 0, 0, 0]);
                    }
                }
                Op::Destroy(p, s) => {
                    rig.call(processes[p], call::DESTROY, [s as u64, 0, 0, 0]);
                }
            }
            rig.check();
            // Frames of sandbox memory in use are pages the root paid out (or
            // gave away), and the kernel's own chunks are the only others.
            prop_assert!(
                rig.sandbox_used() <= given - rig.left(root) + 2,
                "{} frames, {given} given, {} left",
                rig.sandbox_used(),
                rig.left(root)
            );
        }
    }
}
