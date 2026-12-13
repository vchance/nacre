use proptest::prelude::*;

use crate::cap::ObjectId;
use crate::fake::{Fake, World};
use crate::object::{ChargeError, MAX_OBJECTS, Object, Objects};

type Obj = Object<Fake>;

#[test]
fn a_memory_object_costs_its_pages_and_their_list() {
    assert_eq!(Obj::memory_cost(0), 1);
    assert_eq!(Obj::memory_cost(5), 6);
}

#[test]
fn charging_takes_pages_and_refusing_takes_none() {
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10)).unwrap();
    assert!(objects.charge(budget, 4));
    assert_eq!(objects.left(budget), 6);
    assert!(!objects.charge(budget, 7));
    assert_eq!(objects.left(budget), 6);
    objects.refund(budget, 4);
    assert_eq!(objects.left(budget), 10);
    // Only budgets have anything left.
    let endpoint = objects.create(Obj::Endpoint).unwrap();
    assert_eq!(objects.left(endpoint), 0);
    assert!(!objects.charge(endpoint, 0));
}

#[test]
fn an_object_goes_when_its_last_reference_does() {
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
fn the_object_table_is_finite() {
    let mut objects = Objects::<Fake>::new();
    for _ in 0..MAX_OBJECTS {
        objects.create(Obj::Endpoint).unwrap();
    }
    assert!(objects.create(Obj::Endpoint).is_none());
    objects.clear();
    assert!(objects.create(Obj::Endpoint).is_some());
}

#[test]
fn memory_charged_to_a_budget_is_refunded_when_it_goes() {
    let world = World::new(64);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(20)).unwrap();
    objects.acquire(budget);
    let memory = objects
        .create_charged(budget, Obj::memory_cost(5), |b| Obj::memory(5, Some(b)))
        .unwrap();
    objects.acquire(memory);
    assert_eq!(objects.left(budget), 14);
    assert_eq!(world.free_count(), world.total() - 6);
    assert_eq!(objects.get(memory).unwrap().page_count(), 5);
    assert!(objects.release(memory));
    assert_eq!(objects.left(budget), 20);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn creating_over_budget_or_out_of_memory_changes_nothing() {
    let world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(100)).unwrap();
    objects.acquire(budget);
    // Over the budget.
    let over = objects.create_charged(budget, 101, |_| unreachable!());
    assert_eq!(over, Err(ChargeError::NoMemory));
    // Within it, but the machine has too little.
    let big = objects.create_charged(budget, 50, |b| Obj::memory(50, Some(b)));
    assert_eq!(big, Err(ChargeError::NoMemory));
    assert_eq!(objects.left(budget), 100);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn a_full_object_table_refunds_the_charge() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10)).unwrap();
    objects.acquire(budget);
    while objects.create(Obj::Endpoint).is_some() {}
    let result = objects.create_charged(budget, 3, |_| Some(Obj::Endpoint));
    assert_eq!(result, Err(ChargeError::Full));
    assert_eq!(objects.left(budget), 10);
}

#[test]
#[should_panic(expected = "budget destroyed with pages still charged")]
fn destroying_a_budget_with_pages_out_is_a_bug() {
    let _world = World::new(8);
    let mut objects = Objects::<Fake>::new();
    let budget = objects.create(Obj::budget(10)).unwrap();
    objects.acquire(budget);
    assert!(objects.charge(budget, 1));
    objects.release(budget);
}

/// What the model knows of an object: the budget that paid for it, and how
/// much, if it was paid for.
struct Made {
    id: ObjectId,
    paid_by: Option<ObjectId>,
    cost: usize,
    budget: bool,
    /// Capabilities that refer to it.
    handles: usize,
}

#[derive(Debug, Clone)]
enum Op {
    Budget(usize),
    Split(usize, usize),
    Allocate(usize, usize),
    Release(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => (1..80usize).prop_map(Op::Budget),
        4 => (any::<usize>(), 0..40usize).prop_map(|(b, n)| Op::Split(b, n)),
        4 => (any::<usize>(), 1..12usize).prop_map(|(b, n)| Op::Allocate(b, n)),
        4 => any::<usize>().prop_map(Op::Release),
    ]
}

proptest! {
    /// Whatever is allocated, split and released, in any order, each live
    /// budget has `left` plus what was charged to it still live equal to its
    /// total, and when every capability is gone so is every object, every page
    /// is back, and the roots are whole.
    #[test]
    fn budgets_balance(ops in prop::collection::vec(op(), 0..150)) {
        let world = World::new(200);
        let mut objects = Objects::<Fake>::new();
        let mut made: Vec<Made> = Vec::new();
        for op in ops {
            match op {
                Op::Budget(pages) => {
                    if let Some(id) = objects.create(Obj::budget(pages)) {
                        objects.acquire(id);
                        made.push(Made { id, paid_by: None, cost: pages, budget: true, handles: 1 });
                    }
                }
                Op::Split(b, pages) | Op::Allocate(b, pages) if made.iter().any(|m| m.budget && m.handles > 0) => {
                    let spenders: Vec<_> = made.iter().filter(|m| m.budget && m.handles > 0).map(|m| m.id).collect();
                    let from = spenders[b % spenders.len()];
                    let split = matches!(op, Op::Split(..));
                    let cost = if split { pages } else { Obj::memory_cost(pages) };
                    let left = objects.left(from);
                    let result = objects.create_charged(from, cost, |parent| if split {
                        Some(Object::Budget { left: pages, total: pages, parent: Some(parent) })
                    } else {
                        Obj::memory(pages, Some(parent))
                    });
                    match result {
                        Ok(id) => {
                            objects.acquire(id);
                            prop_assert_eq!(objects.left(from), left - cost);
                            made.push(Made { id, paid_by: Some(from), cost, budget: split, handles: 1 });
                        }
                        Err(_) => prop_assert_eq!(objects.left(from), left, "a failure charges nothing"),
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
            for m in &made {
                if let Some(Object::Budget { left, total, .. }) = objects.get(m.id) {
                    let charged: usize = made.iter().filter(|c| c.paid_by == Some(m.id)).map(|c| c.cost).sum();
                    prop_assert_eq!(left + charged, *total);
                }
                if !m.budget && m.paid_by.is_some() {
                    pages_held += m.cost;
                }
            }
            prop_assert_eq!(world.free_count() + pages_held, world.total());
        }
        // Everything still held is a root or has a holder; check the roots are
        // whole, then let every capability go.
        for m in made.iter().filter(|m| m.paid_by.is_none()) {
            let charged: usize = made.iter().filter(|c| c.paid_by == Some(m.id)).map(|c| c.cost).sum();
            prop_assert_eq!(objects.left(m.id) + charged, m.cost);
        }
        let ids: Vec<_> = made.iter().flat_map(|m| std::iter::repeat_n(m.id, m.handles)).collect();
        for id in ids {
            objects.release(id);
        }
        prop_assert!(made.iter().all(|m| objects.get(m.id).is_none()), "every object is gone");
        prop_assert_eq!(world.free_count(), world.total());
    }
}
