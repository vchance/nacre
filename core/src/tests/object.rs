use proptest::prelude::*;

use crate::arch::Arch;
use crate::cap::ObjectId;
use crate::fake::{Fake, World};
use crate::object::{Account, ChargeError, Object, Objects, PER_CHUNK};

type Obj = Object<Fake>;

#[test]
fn a_memory_object_costs_its_pages_and_their_list() {
    assert_eq!(Obj::memory_cost(0), 1);
    assert_eq!(Obj::memory_cost(5), 6);
}

#[test]
fn charging_takes_pages_and_refusing_takes_none() {
    let _world = World::new(8);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(10, 10)).unwrap();
    assert!(objects.charge(budget, 4, 0));
    assert_eq!(objects.left(budget), 6);
    assert!(!objects.charge(budget, 7, 0));
    assert_eq!(objects.left(budget), 6);
    objects.refund(budget, 4, 0);
    assert_eq!(objects.left(budget), 10);
    // Only budgets have anything left.
    let endpoint = objects.create_unowned(Obj::endpoint()).unwrap();
    assert_eq!(objects.left(endpoint), 0);
    assert!(!objects.charge(endpoint, 0, 0));
}

#[test]
fn an_object_goes_when_its_last_reference_does() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let id = objects.create_unowned(Obj::notification()).unwrap();
    objects.acquire_id(id);
    objects.acquire_id(id);
    assert!(!objects.release_id(id));
    assert!(objects.get(id).is_some());
    assert!(objects.release_id(id));
    assert!(objects.get(id).is_none());
}

#[test]
fn objects_are_not_limited_by_a_table_but_paid_for_in_chunks() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(10, 10)).unwrap();
    objects.acquire_id(budget);
    let base = world.kernel_free_count();
    // Far more than the old fixed table held; each chunk costs a page.
    let count = 3 * PER_CHUNK + 1;
    let ids: Vec<_> = (0..count)
        .map(|_| {
            let id = objects
                .create_charged_unowned(budget, 0, 0, |_| Some(Obj::endpoint()))
                .unwrap();
            objects.acquire_id(id);
            id
        })
        .collect();
    assert_eq!(objects.chunks_paid_by(budget), 4);
    assert_eq!(objects.left(budget), 6);
    assert_eq!(world.kernel_free_count(), base - 4);
    for id in ids {
        assert!(objects.release_id(id));
    }
    assert_eq!(objects.chunks_paid_by(budget), 0);
    assert_eq!(objects.left(budget), 10);
    assert_eq!(world.kernel_free_count(), base);
}

#[test]
fn one_budget_making_objects_cannot_stop_another() {
    let _world = World::new(64);
    let objects = Objects::<Fake>::new();
    let greedy = objects.create_unowned(Obj::budget(3, 3)).unwrap();
    let other = objects.create_unowned(Obj::budget(3, 3)).unwrap();
    objects.acquire_id(greedy);
    objects.acquire_id(other);
    let mut made = 0;
    while objects
        .create_charged_unowned(greedy, 0, 0, |_| Some(Obj::endpoint()))
        .is_ok()
    {
        made += 1;
    }
    // Its own budget ran out, after three chunks' worth.
    assert_eq!(made, 3 * PER_CHUNK);
    assert_eq!(objects.left(greedy), 0);
    assert!(
        objects
            .create_charged_unowned(other, 0, 0, |_| Some(Obj::endpoint()))
            .is_ok()
    );
}

#[test]
fn chunks_and_their_ids_are_reused() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let first = objects.create_unowned(Obj::endpoint()).unwrap();
    objects.acquire_id(first);
    let used = world.kernel_free_count();
    assert!(objects.release_id(first));
    assert_eq!(objects.chunk_count(), 0);
    let again = objects.create_unowned(Obj::endpoint()).unwrap();
    // The place is the same; the object, and so its id, is not.
    assert_eq!(again.index(), first.index());
    assert_ne!(again, first);
    assert_eq!(world.kernel_free_count(), used);
}

#[test]
#[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
fn a_deep_chain_of_budgets_is_destroyed_without_recursion() {
    let world = World::with_pool(8, if cfg!(miri) { 600 } else { 4096 });
    let mut objects = Objects::<Fake>::new();
    let depth = if cfg!(miri) { 520 } else { 2000 };
    let root = objects.create_unowned(Obj::budget(2 * depth + 10, 2 * depth + 10)).unwrap();
    objects.acquire_id(root);
    let mut chain = vec![root];
    for _ in 0..depth {
        let parent = *chain.last().unwrap();
        // Each costs what it holds, plus a chunk page in its parent.
        let pages = objects.left(parent) - 2;
        let child = objects
            .create_charged_unowned(parent, pages, 0, |p| {
                Some(Obj::child_budget(pages, p, 1))
            })
            .unwrap();
        objects.grant_kernel(parent, child, objects.kernel_left(parent).saturating_sub(1));
        objects.acquire_id(child);
        chain.push(child);
    }
    // Let go of all but the root's own reference, deepest last, so the whole
    // chain goes at once when the deepest goes.
    for &id in &chain[1..chain.len() - 1] {
        assert!(!objects.release_id(id));
    }
    assert!(objects.release_id(*chain.last().unwrap()));
    // Every chunk lived in a budget somewhere down the chain, and was paid for
    // by it, and given back when it went.
    let Account {
        left,
        total,
        kernel_left,
        kernel_total,
        ..
    } = objects.get(root).and_then(Object::account).expect("a budget");
    assert_eq!(left, total, "the root's accounts balance");
    assert_eq!(kernel_left, kernel_total, "and its kernel pages");
    assert_eq!(total, 2 * depth + 10, "nothing but chunks was paid for");
    assert_eq!(kernel_total, 2 * depth + 10, "nor was a kernel page lost");
    assert_eq!(objects.chunks_paid_by(root), 0);
    objects.release_id(root);
    assert_eq!(objects.chunk_count(), 0);
    assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
}

#[test]
fn memory_charged_to_a_budget_is_refunded_when_it_goes() {
    let world = World::new(64);
    let base = world.kernel_free_count();
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(20, 20)).unwrap();
    objects.acquire_id(budget);
    let memory = objects
        .create_charged_unowned(budget, Obj::memory_cost(5), 1, |b| Obj::memory(5, Some(b)))
        .unwrap();
    objects.acquire_id(memory);
    // Five pages, their list, and a page for the chunk holding the object.
    assert_eq!(objects.left(budget), 13);
    // The list and the chunk are from the pool, the five pages are not.
    assert_eq!(objects.kernel_left(budget), 18);
    assert_eq!(objects.get(memory).unwrap().page_count(), 5);
    assert!(objects.release_id(memory));
    assert_eq!(objects.left(budget), 20);
    assert_eq!(objects.kernel_left(budget), 20);
    assert_eq!(objects.chunks_paid_by(budget), 0);
    // Only the kernel's chunk, for the budget, remains.
    assert_eq!(world.kernel_free_count(), base - objects.frames_used());
    assert_eq!(world.free_count(), world.total(), "every page is back");
}

#[test]
fn creating_over_budget_or_out_of_memory_changes_nothing() {
    let world = World::new(8);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(100, 100)).unwrap();
    objects.acquire_id(budget);
    let base = (world.free_count(), world.kernel_free_count());
    // Over the budget.
    let over = objects.create_charged_unowned(budget, 101, 0, |_| unreachable!());
    assert_eq!(over, Err(ChargeError::NoMemory));
    // Within it, but the machine has too little.
    let big = objects.create_charged_unowned(budget, 50, 1, |b| Obj::memory(50, Some(b)));
    assert_eq!(big, Err(ChargeError::NoMemory));
    assert_eq!(objects.left(budget), 100);
    assert_eq!((world.free_count(), world.kernel_free_count()), base);
}

#[test]
fn no_memory_for_a_chunk_refunds_the_charge() {
    let world = World::new(8);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(10, 10)).unwrap();
    objects.acquire_id(budget);
    let mut hog = Vec::new();
    while world.kernel_free_count() > 0 {
        hog.push(objects.create_unowned(Obj::memory(0, None).unwrap()).unwrap());
    }
    let result = objects.create_charged_unowned(budget, 3, 0, |_| Some(Obj::endpoint()));
    assert_eq!(result, Err(ChargeError::NoMemory));
    assert_eq!(objects.left(budget), 10);
}

#[test]
#[should_panic(expected = "budget destroyed with pages still charged")]
fn destroying_a_budget_with_pages_out_is_a_bug() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(10, 10)).unwrap();
    objects.acquire_id(budget);
    assert!(objects.charge(budget, 1, 0));
    objects.release_id(budget);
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
                    if let Some(id) = objects.create_unowned(Obj::budget(pages, kernel)) {
                        objects.acquire_id(id);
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
                    let result = objects.create_charged_unowned(from, cost, kernel, |parent| if split {
                        Some(Obj::child_budget(pages, parent, 1))
                    } else {
                        Obj::memory(pages, Some(parent))
                    });
                    match result {
                        Ok(id) => {
                            objects.acquire_id(id);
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
                        objects.release_id(made[i].id);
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
                if let Some(Account { left, total, kernel_left, kernel_total, parent, .. }) = objects.get(m.id).and_then(Object::account) {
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
            objects.release_id(id);
        }
        prop_assert!(made.iter().all(|m| objects.get(m.id).is_none()), "every object is gone");
        prop_assert_eq!(objects.chunk_count(), 0);
        prop_assert_eq!(world.free_count(), world.total());
        prop_assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
    }
}

#[test]
fn a_chunk_costs_its_budget_one_page_and_there_is_no_directory_to_pay_for() {
    let _world = World::with_pool(8, 2048);
    let objects = Objects::<Fake>::new();
    // Ids are the frame numbers of chunks, so what lists the chunks costs nothing.
    for _ in 0..if cfg!(miri) { 60 } else { 600 } {
        let budget = objects.create_unowned(Obj::budget(10, 10)).unwrap();
        objects.acquire_id(budget);
        objects
            .create_charged_unowned(budget, 0, 0, |_| Some(Obj::endpoint()))
            .unwrap();
        assert_eq!(objects.left(budget), 9, "a first object pays for its chunk alone");
    }
}

#[test]
fn a_chunk_that_cannot_get_its_frame_charges_nothing() {
    let _world = World::new(8);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(1000, 1000)).unwrap();
    let left = objects.left(budget);
    // Take every kernel frame, so no chunk can be made.
    let mut held = Vec::new();
    while let Some(frame) = Fake::kernel_frames().allocate::<Fake>() {
        held.push(frame);
    }
    assert!(
        objects
            .create_charged_unowned(budget, 0, 0, |_| Some(Obj::endpoint()))
            .is_err()
    );
    assert_eq!(objects.left(budget), left, "a failure charges nothing");
    for frame in held {
        Fake::kernel_frames().free(frame);
    }
}

/// Threads standing for cores charge, refund, make and let go of objects of one
/// budget at once, as calls in shared sections do (stage 3): when they are done
/// the budget has all it had, and no chunk is left of theirs.
#[test]
fn threads_on_one_budget_keep_its_books() {
    let world = World::with_pool(8, 4096);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(3_000, 3_000)).unwrap();
    objects.acquire_id(budget);
    let base = objects.frames_used();
    let machine = world.machine();
    let (threads, rounds) = if cfg!(miri) { (3, 12) } else { (4, 600) };
    std::thread::scope(|scope| {
        for core in 0..threads {
            let objects = &objects;
            scope.spawn(move || {
                let _on = machine.attach(core);
                let mut mine = Vec::new();
                for round in 0..rounds {
                    match (round + core) % 5 {
                        0 | 1 => {
                            // A reference of the creator's own, as a capability's.
                            if let Ok(id) =
                                objects.create_charged_unowned(budget, 0, 0, |_| Some(Obj::endpoint()))
                            {
                                objects.acquire_id(id);
                                mine.push(id);
                            }
                        }
                        2 => {
                            if objects.charge(budget, 3, 1) {
                                assert!(objects.left(budget) <= 3_000 - 3);
                                objects.refund(budget, 3, 1);
                            }
                        }
                        3 => {
                            // Another reference and one of them let go: the
                            // object stays, and so does its chunk.
                            if let Some(&id) = mine.last() {
                                objects.acquire_id(id);
                                assert!(!objects.release_counted_id(None, id));
                                assert!(objects.get(id).is_some());
                            }
                        }
                        _ => {
                            if let Some(id) = mine.pop() {
                                assert!(objects.release_counted_id(None, id));
                            }
                        }
                    }
                }
                for id in mine {
                    assert!(objects.release_counted_id(None, id));
                }
            });
        }
    });
    assert_eq!(objects.left(budget), 3_000);
    assert_eq!(objects.kernel_left(budget), 3_000);
    assert_eq!(objects.chunks_paid_by(budget), 0);
    assert_eq!(objects.frames_used(), base);
    assert_eq!(world.kernel_free_count() + objects.frames_used(), world.kernel_total());
}

/// Threads splitting one budget at once, each child with the one lock hold that
/// charges the parent and places the child: the parent's pages are exactly
/// what the children and chunks hold, and destroying the children by letting go
/// gives it all back.
#[test]
fn threads_splitting_one_budget_lose_no_page() {
    let world = World::with_pool(8, 4096);
    let objects = Objects::<Fake>::new();
    let budget = objects.create_unowned(Obj::budget(1_000, 1_000)).unwrap();
    objects.acquire_id(budget);
    let machine = world.machine();
    let (threads, rounds) = if cfg!(miri) { (3, 6) } else { (4, 100) };
    std::thread::scope(|scope| {
        for core in 0..threads {
            let objects = &objects;
            scope.spawn(move || {
                let _on = machine.attach(core);
                let mut children = Vec::new();
                for _ in 0..rounds {
                    if let Ok(child) = objects.split_unowned(budget, 2, |left, kernel| {
                        (kernel * 2 / left.max(1)).min(kernel / 2)
                    }) {
                        objects.acquire_id(child);
                        children.push(child);
                    }
                }
                for child in children {
                    assert!(objects.release_counted_id(None, child));
                }
            });
        }
    });
    assert_eq!(objects.left(budget), 1_000);
    assert_eq!(objects.kernel_left(budget), 1_000);
    assert_eq!(objects.chunks_paid_by(budget), 0);
}

// Handles, generations and what is caught (`object.rs`, "References").

#[test]
fn an_object_starts_with_one_reference_its_handle_owns() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let handle = objects.create(Obj::notification()).unwrap();
    assert_eq!(objects.references(handle.id()), 1);
    assert!(matches!(objects.view(&handle), Object::Notification(_)));
    // A copy is counted, and ends on its own.
    let more = objects.retain(handle.id());
    assert_eq!(objects.references(handle.id()), 2);
    assert!(!objects.release(more));
    // Kept: the count now belongs to whatever stores the id.
    let id = handle.keep();
    assert_eq!(objects.references(id), 1);
    let again = objects.reclaim(id);
    assert!(objects.release(again));
    assert!(objects.get(id).is_none());
}

#[test]
fn a_stale_id_finds_nothing_even_where_another_object_now_is() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let first = objects.create(Obj::endpoint()).unwrap();
    let stale = first.id();
    let used = world.kernel_free_count();
    assert!(objects.release(first));
    let second = objects.create(Obj::notification()).unwrap();
    let new = second.id();
    // The same place, and it holds a live object, but not the one `stale` named.
    assert_eq!(new.index(), stale.index());
    assert_ne!(new, stale);
    assert_eq!(world.kernel_free_count(), used);
    assert!(objects.get(stale).is_none());
    assert!(objects.get_mut(stale).is_none());
    assert_eq!(objects.references(stale), 0);
    assert!(objects.owner(stale).is_none());
    assert!(!objects.charge(stale, 0, 0));
    assert!(objects.get(new).is_some());
    assert_eq!(objects.references(new), 1, "the newcomer is not touched");
    assert!(objects.release(second));
}

#[test]
#[should_panic(expected = "no such object")]
fn a_stale_id_cannot_be_retained() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let handle = objects.create(Obj::endpoint()).unwrap();
    let id = handle.id();
    assert!(objects.release(handle));
    let _ = objects.create(Obj::endpoint()).unwrap().keep();
    objects.retain(id).keep();
}

#[test]
#[should_panic(expected = "no such object")]
fn a_reference_given_back_twice_is_caught_once_the_object_is_gone() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    // One count, kept by a holder that lets go of it twice.
    let id = objects.create(Obj::endpoint()).unwrap().keep();
    let first = objects.reclaim(id);
    assert!(objects.release(first));
    let second = objects.reclaim(id);
    objects.release(second);
}

#[test]
#[should_panic(expected = "no reference to give back")]
fn a_reference_nobody_counted_cannot_be_given_back() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    // An object made by hand with no count, as tests and boot code once had.
    let id = objects.create_unowned(Obj::endpoint()).unwrap();
    objects.release_id(id);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "leaked reference")]
fn a_handle_dropped_without_being_released_or_kept_is_caught() {
    let _world = World::new(8);
    let objects = Objects::<Fake>::new();
    let handle = objects.create(Obj::endpoint()).unwrap();
    drop(handle);
}

#[test]
fn a_kept_or_released_handle_is_not_a_leak() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let kept = objects.create(Obj::endpoint()).unwrap().keep();
    let released = objects.create(Obj::endpoint()).unwrap();
    assert!(objects.release(released));
    let handle = objects.reclaim(kept);
    assert!(objects.release(handle));
}

#[test]
fn a_budget_that_pays_for_a_chunk_is_kept_by_it_and_found_by_its_generation() {
    let _world = World::new(16);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10, 10)).unwrap();
    let id = budget.id();
    let object = objects
        .create_charged(id, 0, 0, |_| Some(Obj::endpoint()))
        .unwrap();
    // The chunk counts the budget, as the handle does.
    assert_eq!(objects.references(id), 2);
    assert_eq!(objects.owner(object.id()), Some(id));
    assert!(!objects.release(budget));
    assert!(objects.get(id).is_some(), "its chunk still counts it");
    assert!(objects.release(object));
    assert!(objects.get(id).is_none());
}
