//! A budget covers what it takes from the kernel pool, not only its pages
//! (`docs/limits.md` 1.3): the root budget is the free sandbox memory, the
//! pool is far smaller, and page tables, object chunks and page lists come
//! from the pool.

use proptest::prelude::*;

use crate::cap::ObjectId;
use crate::fake::Fake;
use crate::object::Object;
use crate::scheduler::{
    BUDGET_SLOT, NO_SLOT, SPLIT_KERNEL_FLOOR, call, kernel_reserve, kernel_share, kind,
    root_budget, status,
};
use crate::space::USER_BASE;
use crate::tests::harness::{Outcome, Rig, failed};

/// Much less pool than sandbox memory, as on a real machine.
const SANDBOX: usize = 512;
const POOL: usize = 96;

/// A machine as at boot: the root budget is the free memory, and process
/// `first` runs on it.
fn boot() -> (Rig, ObjectId, usize) {
    let mut rig = Rig::with_pool(SANDBOX, POOL);
    let pool = rig.world.kernel_free_count();
    let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count(), pool));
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

#[test]
fn a_greedy_program_cannot_empty_the_kernel_pool() {
    let (mut rig, _, first) = boot();
    let (_, greedy_budget) = split(&mut rig, first, 300);
    let (_, other_budget) = split(&mut rig, first, 100);
    let given = rig.kernel_left(greedy_budget);
    // Three programs share the greedy budget: enough slots to hold more
    // one-page objects, each a page list in the pool, than the pool has.
    let greedy: Vec<_> = (0..3).map(|_| rig.spawn(&[], greedy_budget)).collect();
    let other = rig.spawn(&[], other_budget);
    let one_page = [BUDGET_SLOT as u64, 1, 0, 0];
    for &p in &greedy {
        while answered(rig.call(p, call::ALLOCATE, one_page)) {}
    }
    assert_eq!(rig.kernel_left(greedy_budget), 0, "it took all it was given");
    assert!(given < POOL / 2);
    let left = rig.left(other_budget);
    assert!(left > 50, "the other has credit: {left}");
    let made = rig.call(
        other,
        call::CREATE,
        [BUDGET_SLOT as u64, kind::ENDPOINT, 0, 0],
    );
    assert!(
        answered(made),
        "a program with credit for {left} pages could make nothing: {made:?}, \
         {} pool frames free",
        rig.world.kernel_free_count()
    );
    assert!(answered(rig.call(other, call::ALLOCATE, one_page)));
    rig.check();
}

/// Every way of holding a pool frame, undone by `DELETE`, the end of a domain
/// and `DESTROY`: the kernel pages all come back.
#[test]
fn every_release_gives_the_kernel_pages_back() {
    let (mut rig, root, first) = boot();
    let settled = |rig: &Rig, budget| (rig.left(budget), rig.kernel_left(budget));
    // The first split makes the chunk root keeps its budgets in, for good.
    let (keep, _) = split(&mut rig, first, 0);
    let before = settled(&rig, root);
    let held = rig.pool_used();
    for by_destroy in [false, true] {
        let (slot, child) = split(&mut rig, first, 200);
        let whole = settled(&rig, child);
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
        assert!(rig.kernel_left(child) < whole.1);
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
            assert_eq!(settled(&rig, child), whole);
        }
        for object in slots {
            assert!(answered(rig.call(first, call::DELETE, [object, 0, 0, 0])));
        }
        assert!(answered(rig.call(first, call::DELETE, [slot, 0, 0, 0])));
        rig.check();
        // What stays are page tables of `first`'s own, for what it mapped,
        // of which there are none here.
        assert_eq!(settled(&rig, root), before, "destroy: {by_destroy}");
        assert_eq!(rig.pool_used(), held);
    }
    let _ = keep;
}

/// Running out of pool credit is refused, and charges nothing.
#[test]
fn a_budget_with_no_kernel_pages_takes_none() {
    let (mut rig, _, first) = boot();
    // Pages but no kernel pages: a budget of the kernel's making.
    let bare = rig.kept_budget(Object::budget(100, 0));
    let tables_only = rig.kept_budget(Object::budget(100, 5));
    assert_eq!(rig.try_spawn(&[], bare), Err("over its budget"));
    let p = rig.spawn(&[], tables_only);
    let before = (rig.left(tables_only), rig.pool_used());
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
        assert_eq!((rig.left(tables_only), rig.pool_used()), before);
    }
    // One kernel page: enough for a domain's root table and not for the chunk
    // its object needs, so the charge for the table is given back.
    let one = rig.kept_budget(Object::budget(100, 6));
    let q = rig.spawn(&[], one);
    let before = (rig.left(one), rig.kernel_left(one), rig.pool_used());
    assert_eq!(before.1, 1);
    let made = rig.call(q, call::DOMAIN_CREATE, [budget, low, high, 0]);
    assert_eq!(made, failed(status::NO_MEMORY));
    assert_eq!((rig.left(one), rig.kernel_left(one), rig.pool_used()), before);
    let _ = first;
    rig.check();
}

/// A mapping that needs more page tables than the kernel pages left is undone.
#[test]
fn a_mapping_takes_no_more_tables_than_the_budget_covers() {
    let (mut rig, _, first) = boot();
    let _ = first;
    // Five tables to start, one list, one chunk, and one table more.
    let budget = rig.kept_budget(Object::budget(100, 8));
    let p = rig.spawn(&[], budget);
    let made = rig.call(p, call::ALLOCATE, [BUDGET_SLOT as u64, 1, 0, 0]);
    let Outcome::Reply([status::OK, memory, _]) = made else {
        panic!("{made:?}")
    };
    assert_eq!(rig.kernel_left(budget), 1);
    // Far from anything mapped, so three tables.
    let far = USER_BASE as u64 + (3 << 30);
    let rw = abi::access::READ_WRITE;
    let refused = rig.call(p, call::MAP, [memory, far, rw, 0]);
    assert_eq!(refused, failed(status::NO_MEMORY));
    rig.check();
}

#[test]
fn a_split_takes_its_share_of_the_kernel_pages() {
    // In proportion, for a large one.
    assert_eq!(kernel_share(1_000, 10_000, 2_000), 200);
    // A small one is limited by its pages alone.
    assert_eq!(kernel_share(40, 10_000, 2_000), 40);
    // The floor, and not all of what a parent has for it.
    assert_eq!(kernel_share(100, 10_000, 2_000), SPLIT_KERNEL_FLOOR);
    assert_eq!(kernel_share(100, 10_000, 50), 25);
    // An eighth of the pages where the proportion is less, as the shell's
    // budget is on a machine with a small pool for its memory.
    assert_eq!(kernel_share(4_096, 30_000, 2_500), 512);
    assert_eq!(kernel_share(4_096, 1_500_000, 65_000), 512);
    // All the pages take all the kernel pages; more takes nothing.
    assert_eq!(kernel_share(10_000, 10_000, 2_000), 2_000);
    assert_eq!(kernel_share(0, 0, 5), 0);
    assert_eq!(kernel_share(11, 10, 5), 0);
    for (pages, left, kernel) in [(999, 1_000, 3), (1, 2, 1), (63, 64, 64), (7, 9, 100)] {
        assert!(kernel_share(pages, left, kernel) < kernel.max(1));
    }
    assert!(kernel_share(usize::MAX - 1, usize::MAX, usize::MAX) < usize::MAX);
}

#[test]
fn the_root_budget_leaves_the_kernel_its_reserve() {
    let _world = crate::fake::World::new(8);
    let Object::Budget { left, kernel_left, .. } = root_budget::<Fake>(1_000, 500) else {
        panic!("not a budget");
    };
    assert_eq!((left, kernel_left), (1_000, 500 - kernel_reserve(500)));
    let Object::Budget { kernel_left, .. } = root_budget::<Fake>(1_000, 3) else {
        panic!("not a budget");
    };
    assert_eq!(kernel_left, 0);
}

/// The reserve is enough: device objects sit in the kernel's chunks, which no
/// budget pays for, and the root has taken all it can.
#[test]
fn a_device_can_be_claimed_when_the_budgets_have_all_their_pool() {
    let mut rig = Rig::with_pool(SANDBOX, POOL);
    let control = rig.control();
    let pool = rig.world.kernel_free_count();
    let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count(), pool));
    let hogs: Vec<_> = (0..3)
        .map(|_| rig.spawn(&[(control, abi::rights::CONTROL)], root))
        .collect();
    let one_page = [BUDGET_SLOT as u64, 1, 0, 0];
    for &p in &hogs {
        while answered(rig.call(p, call::ALLOCATE, one_page)) {}
    }
    assert_eq!(rig.kernel_left(root), 0);
    assert!(rig.world.kernel_free_count() >= kernel_reserve(pool) - 1);
    rig.check();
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

    /// Whatever programs do, the pool frames held for them are those their
    /// budgets were charged, and never more than the root was given.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
    fn pool_frames_held_never_exceed_what_budgets_hold(
        ops in prop::collection::vec(op(), 0..120)
    ) {
        let mut rig = Rig::with_pool(SANDBOX, 160);
        let pool = rig.world.kernel_free_count();
        let root = rig.kept_budget(root_budget::<Fake>(rig.world.free_count(), pool));
        let given = rig.kernel_left(root);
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
            // The kernel's own chunks are the only others.
            prop_assert!(rig.pool_used() <= given + 2, "{} of {given}", rig.pool_used());
        }
    }
}
