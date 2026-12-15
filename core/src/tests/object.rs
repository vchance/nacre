use proptest::prelude::*;

use crate::arch::Arch;
use crate::cap::ObjectId;
use crate::fake::{Fake, World};
use crate::object::{ChargeError, Object, Objects, PER_CHUNK};

type Obj = Object<Fake>;

#[test]
fn a_memory_object_costs_its_pages_and_their_list() {
    assert_eq!(Obj::memory_cost(0), 1);
    assert_eq!(Obj::memory_cost(5), 6);
}

#[test]
fn charging_takes_pages_and_refusing_takes_none() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10, 10)).unwrap();
    assert!(objects.charge(budget, 4, 0));
    assert_eq!(objects.left(budget), 6);
    assert!(!objects.charge(budget, 7, 0));
    assert_eq!(objects.left(budget), 6);
    objects.refund(budget, 4, 0);
    assert_eq!(objects.left(budget), 10);
    // Only budgets have anything left.
    let endpoint = objects.create(Obj::endpoint()).unwrap();
    assert_eq!(objects.left(endpoint), 0);
    assert!(!objects.charge(endpoint, 0, 0));
}

#[test]
fn an_object_goes_when_its_last_reference_does() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let id = objects.create(Obj::notification()).unwrap();
    objects.acquire(id);
    objects.acquire(id);
    assert!(!objects.release(id));
    assert!(objects.get(id).is_some());
    assert!(objects.release(id));
    assert!(objects.get(id).is_none());
}

#[test]
fn objects_are_not_limited_by_a_table_but_paid_for_in_chunks() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10, 10)).unwrap();
    objects.acquire(budget);
    let base = world.kernel_free_count();
    // Far more than the old fixed table held; each chunk costs a page.
    let count = 3 * PER_CHUNK + 1;
    let ids: Vec<_> = (0..count)
        .map(|_| {
            let id = objects
                .create_charged(budget, 0, 0, |_| Some(Obj::endpoint()))
                .unwrap();
            objects.acquire(id);
            id
        })
        .collect();
    assert_eq!(objects.chunks_paid_by(budget), 4);
    assert_eq!(objects.left(budget), 6);
    assert_eq!(world.kernel_free_count(), base - 4);
    for id in ids {
        assert!(objects.release(id));
    }
    assert_eq!(objects.chunks_paid_by(budget), 0);
    assert_eq!(objects.left(budget), 10);
    assert_eq!(world.kernel_free_count(), base);
}

#[test]
fn one_budget_making_objects_cannot_stop_another() {
    let _world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let greedy = objects.create(Obj::budget(3, 3)).unwrap();
    let other = objects.create(Obj::budget(3, 3)).unwrap();
    objects.acquire(greedy);
    objects.acquire(other);
    let mut made = 0;
    while objects
        .create_charged(greedy, 0, 0, |_| Some(Obj::endpoint()))
        .is_ok()
    {
        made += 1;
    }
    // Its own budget ran out, after three chunks' worth.
    assert_eq!(made, 3 * PER_CHUNK);
    assert_eq!(objects.left(greedy), 0);
    assert!(
        objects
            .create_charged(other, 0, 0, |_| Some(Obj::endpoint()))
            .is_ok()
    );
}

#[test]
fn chunks_and_their_ids_are_reused() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let first = objects.create(Obj::endpoint()).unwrap();
    objects.acquire(first);
    let used = world.kernel_free_count();
    assert!(objects.release(first));
    assert_eq!(objects.chunk_count(), 0);
    let again = objects.create(Obj::endpoint()).unwrap();
    assert_eq!(again, first);
    assert_eq!(world.kernel_free_count(), used);
}

#[test]
#[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
fn a_deep_chain_of_budgets_is_destroyed_without_recursion() {
    let world = World::with_pool(8, if cfg!(miri) { 600 } else { 4096 });
    let mut objects = Objects::<Fake>::new();
    // Under Miri, only deep enough to need a second directory.
    let depth = if cfg!(miri) { 520 } else { 2000 };
    let root = objects.create(Obj::budget(2 * depth + 10, 2 * depth + 10)).unwrap();
    objects.acquire(root);
    let mut chain = vec![root];
    for _ in 0..depth {
        let parent = *chain.last().unwrap();
        // Each costs what it holds, plus a chunk page in its parent.
        let pages = objects.left(parent) - 2;
        let child = objects
            .create_charged(parent, pages, 0, |p| {
                Some(Object::Budget {
                    left: pages,
                    total: pages,
                    kernel_left: 0,
                    kernel_total: 0,
                    parent: Some(p),
                    depth: 1,
                    dying: false,
                })
            })
            .unwrap();
        objects.grant_kernel(parent, child, objects.kernel_left(parent).saturating_sub(1));
        objects.acquire(child);
        chain.push(child);
    }
    // Let go of all but the root's own reference, deepest last, so the whole
    // chain goes at once when the deepest goes.
    for &id in &chain[1..chain.len() - 1] {
        assert!(!objects.release(id));
    }
    assert!(objects.release(*chain.last().unwrap()));
    // Every chunk lived in a budget somewhere down the chain, so directory
    // frames were paid for by it, and the root's total shrank to match.
    let Some(&Object::Budget {
        left,
        total,
        kernel_left,
        kernel_total,
        ..
    }) = objects.get(root)
    else {
        panic!("not a budget");
    };
    assert_eq!(left, total, "the root's accounts balance");
    assert_eq!(kernel_left, kernel_total, "and its kernel pages");
    assert_eq!(2 * depth + 10 - total, 2 * depth + 10 - kernel_total);
    assert!(
        total < 2 * depth + 10,
        "some directory frames were paid for"
    );
    assert_eq!(objects.chunks_paid_by(root), 0);
    objects.release(root);
    // Directory frames stay, for the next chunks.
    assert_eq!(objects.chunk_count(), 0);
    assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
}

#[test]
fn memory_charged_to_a_budget_is_refunded_when_it_goes() {
    let world = World::new(64);
    let base = world.kernel_free_count();
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(20, 20)).unwrap();
    objects.acquire(budget);
    let memory = objects
        .create_charged(budget, Obj::memory_cost(5), 1, |b| Obj::memory(5, Some(b)))
        .unwrap();
    objects.acquire(memory);
    // Five pages, their list, and a page for the chunk holding the object.
    assert_eq!(objects.left(budget), 13);
    // The list and the chunk are from the pool, the five pages are not.
    assert_eq!(objects.kernel_left(budget), 18);
    assert_eq!(objects.get(memory).unwrap().page_count(), 5);
    assert!(objects.release(memory));
    assert_eq!(objects.left(budget), 20);
    assert_eq!(objects.kernel_left(budget), 20);
    assert_eq!(objects.chunks_paid_by(budget), 0);
    // Only the kernel's chunk, for the budget, and its directory remain.
    assert_eq!(world.kernel_free_count(), base - objects.frames_used());
    assert_eq!(world.free_count(), world.total(), "every page is back");
}

#[test]
fn creating_over_budget_or_out_of_memory_changes_nothing() {
    let world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(100, 100)).unwrap();
    objects.acquire(budget);
    let base = (world.free_count(), world.kernel_free_count());
    // Over the budget.
    let over = objects.create_charged(budget, 101, 0, |_| unreachable!());
    assert_eq!(over, Err(ChargeError::NoMemory));
    // Within it, but the machine has too little.
    let big = objects.create_charged(budget, 50, 1, |b| Obj::memory(50, Some(b)));
    assert_eq!(big, Err(ChargeError::NoMemory));
    assert_eq!(objects.left(budget), 100);
    assert_eq!((world.free_count(), world.kernel_free_count()), base);
}

#[test]
fn no_memory_for_a_chunk_refunds_the_charge() {
    let world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10, 10)).unwrap();
    objects.acquire(budget);
    let mut hog = Vec::new();
    while world.kernel_free_count() > 0 {
        hog.push(objects.create(Obj::memory(0, None).unwrap()).unwrap());
    }
    let result = objects.create_charged(budget, 3, 0, |_| Some(Obj::endpoint()));
    assert_eq!(result, Err(ChargeError::NoMemory));
    assert_eq!(objects.left(budget), 10);
}

#[test]
#[should_panic(expected = "budget destroyed with pages still charged")]
fn destroying_a_budget_with_pages_out_is_a_bug() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10, 10)).unwrap();
    objects.acquire(budget);
    assert!(objects.charge(budget, 1, 0));
    objects.release(budget);
}

/// What the model knows of an object: the budget that paid for it, and how
/// much, if it was paid for.
struct Made {
    id: ObjectId,
    paid_by: Option<ObjectId>,
    cost: usize,
    /// How much of the budget's kernel pages it took.
    kernel: usize,
    budget: bool,
    /// Capabilities that refer to it.
    handles: usize,
}

#[derive(Debug, Clone)]
enum Op {
    Budget(usize),
    Split(usize, usize, usize),
    Allocate(usize, usize),
    Release(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => (1..80usize).prop_map(Op::Budget),
        4 => (any::<usize>(), 0..40usize, 0..40usize).prop_map(|(b, n, k)| Op::Split(b, n, k)),
        4 => (any::<usize>(), 1..12usize).prop_map(|(b, n)| Op::Allocate(b, n)),
        4 => any::<usize>().prop_map(Op::Release),
    ]
}

proptest! {
    /// Whatever is allocated, split and released, in any order, each live
    /// budget has `left` plus what was charged to it still live equal to its
    /// total, the same of its kernel pages, the pool frames held never exceed
    /// what the roots were given of it, and when every capability is gone so is
    /// every object, every page is back, and the roots are whole.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
    fn budgets_balance(ops in prop::collection::vec(op(), 0..150)) {
        let world = World::with_pool(200, 200);
        let mut objects = Objects::<Fake>::new();
        let mut made: Vec<Made> = Vec::new();
        for op in ops {
            match op {
                Op::Budget(pages) => {
                    // Less of the pool than pages, as a real root has.
                    let kernel = pages / 3;
                    if let Some(id) = objects.create(Obj::budget(pages, kernel)) {
                        objects.acquire(id);
                        made.push(Made { id, paid_by: None, cost: pages, kernel, budget: true, handles: 1 });
                    }
                }
                Op::Split(b, pages, _) | Op::Allocate(b, pages) if made.iter().any(|m| m.budget && m.handles > 0) => {
                    let spenders: Vec<_> = made.iter().filter(|m| m.budget && m.handles > 0).map(|m| m.id).collect();
                    let from = spenders[b % spenders.len()];
                    let split = matches!(op, Op::Split(..));
                    let cost = if split { pages } else { Obj::memory_cost(pages) };
                    let kernel = if split { 0 } else { Obj::MEMORY_KERNEL };
                    let before = (objects.left(from), objects.kernel_left(from));
                    let result = objects.create_charged(from, cost, kernel, |parent| if split {
                        Some(Object::Budget { left: pages, total: pages, kernel_left: 0, kernel_total: 0, parent: Some(parent), depth: 1, dying: false })
                    } else {
                        Obj::memory(pages, Some(parent))
                    });
                    match result {
                        Ok(id) => {
                            objects.acquire(id);
                            // A chunk may have been paid for too.
                            let chunk = before.0 - objects.left(from) - cost;
                            prop_assert!(chunk <= 1);
                            prop_assert_eq!(objects.kernel_left(from) + kernel + chunk, before.1);
                            let kernel = if let Op::Split(_, _, share) = op {
                                let share = share.min(objects.kernel_left(from));
                                objects.grant_kernel(from, id, share);
                                share
                            } else {
                                kernel
                            };
                            made.push(Made { id, paid_by: Some(from), cost, kernel, budget: split, handles: 1 });
                        }
                        Err(_) => prop_assert_eq!(
                            (objects.left(from), objects.kernel_left(from)),
                            before,
                            "a failure charges nothing"
                        ),
                    }
                }
                Op::Release(n) => {
                    let held: Vec<_> = (0..made.len()).filter(|&i| made[i].handles > 0).collect();
                    if !held.is_empty() {
                        let i = held[n % held.len()];
                        made[i].handles -= 1;
                        objects.release(made[i].id);
                        // Ids are reused, so forget what has gone before more is made.
                        made.retain(|m| objects.get(m.id).is_some());
                    }
                }
                _ => {}
            }
            // Conservation, per budget and over memory.
            let mut pages_held = 0;
            let mut lists = 0;
            let mut given = 0;
            for m in &made {
                if let Some(&Object::Budget { left, total, kernel_left, kernel_total, parent, .. }) = objects.get(m.id) {
                    let charged: usize = made.iter().filter(|c| c.paid_by == Some(m.id)).map(|c| c.cost).sum();
                    let kernel: usize = made.iter().filter(|c| c.paid_by == Some(m.id)).map(|c| c.kernel).sum();
                    let chunks = objects.chunks_paid_by(m.id);
                    prop_assert_eq!(left + charged + chunks, total);
                    prop_assert_eq!(kernel_left + kernel + chunks, kernel_total);
                    if parent.is_none() {
                        given += kernel_total;
                    }
                }
                if !m.budget && m.paid_by.is_some() {
                    pages_held += m.cost;
                    lists += m.kernel;
                }
            }
            prop_assert_eq!(
                world.free_count() + world.kernel_free_count() + pages_held + objects.frames_used(),
                world.total() + world.kernel_total()
            );
            // Held for budgets: their chunks and lists, not the kernel's own.
            let chunks: usize = made.iter().filter(|m| m.budget).map(|m| objects.chunks_paid_by(m.id)).sum();
            prop_assert!(chunks + lists <= given, "{} pool frames held, {} given", chunks + lists, given);
        }
        // Everything still held is a root or has a holder; check the roots are
        // whole, then let every capability go.
        for m in made.iter().filter(|m| m.paid_by.is_none()) {
            let charged: usize = made.iter().filter(|c| c.paid_by == Some(m.id)).map(|c| c.cost).sum();
            prop_assert_eq!(objects.left(m.id) + charged + objects.chunks_paid_by(m.id), m.cost);
        }
        let ids: Vec<_> = made.iter().flat_map(|m| std::iter::repeat_n(m.id, m.handles)).collect();
        for id in ids {
            objects.release(id);
        }
        prop_assert!(made.iter().all(|m| objects.get(m.id).is_none()), "every object is gone");
        prop_assert_eq!(objects.chunk_count(), 0);
        prop_assert_eq!(world.free_count(), world.total());
        prop_assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
    }
}

#[test]
#[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
fn a_directory_frame_is_charged_to_the_budget_whose_chunk_needs_it() {
    let _world = World::with_pool(8, 2048);
    let mut objects = Objects::<Fake>::new();
    // The kernel's own chunk made the first directory, at no one's expense.
    // Every budget's first object takes a chunk of its own, so after enough of
    // them one needs a second directory.
    let mut paid = Vec::new();
    // One directory lists 512 chunks.
    for _ in 0..if cfg!(miri) { 520 } else { 600 } {
        let budget = objects.create(Obj::budget(10, 10)).unwrap();
        objects
            .create_charged(budget, 0, 0, |_| Some(Obj::endpoint()))
            .unwrap();
        paid.push(10 - objects.left(budget));
    }
    assert_eq!(
        paid.iter().filter(|&&p| p == 2).count(),
        1,
        "one paid for a directory"
    );
    assert_eq!(paid.iter().filter(|&&p| p == 1).count(), paid.len() - 1);
}

#[test]
fn a_chunk_that_cannot_get_its_directory_charges_nothing() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(1000, 1000)).unwrap();
    let left = objects.left(budget);
    // Take every kernel frame, so neither a directory nor a chunk can be made.
    let mut held = Vec::new();
    while let Some(frame) = Fake::kernel_frames().allocate::<Fake>() {
        held.push(frame);
    }
    assert!(
        objects
            .create_charged(budget, 0, 0, |_| Some(Obj::endpoint()))
            .is_err()
    );
    assert_eq!(objects.left(budget), left, "a failure charges nothing");
    for frame in held {
        Fake::kernel_frames().free(frame);
    }
}
