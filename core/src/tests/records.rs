//! Mapping records (`records.rs`) against a model: pools of pages that come
//! and go with their records, and the rings, with whole rings handed from one
//! head to another.

use std::collections::BTreeMap;

use proptest::prelude::*;

use crate::cap::DEAD;
use crate::fake::{Fake, World};
use crate::records::{DOMAIN, MOST, OBJECT, Pool, RecordId, Records, TIE};

/// How many heads the model has: capabilities' rings, each with a tag.
const HEADS: usize = 4;
/// How many pools: domains.
const POOLS: usize = 2;

#[derive(Clone, Debug)]
enum Op {
    /// A new record in a pool, on its domain's ring and a head's ring (or on
    /// none, past `HEADS`).
    Insert(usize, usize),
    /// Removes the `n`th record there is.
    Remove(usize),
    /// Hands the ring of one head to another, or to nobody (past `HEADS`).
    Splice(usize, usize),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        4 => (0..POOLS, 0..HEADS + 1).prop_map(|(p, h)| Op::Insert(p, h)),
        3 => (0..1000usize).prop_map(Op::Remove),
        1 => (0..HEADS, 0..HEADS + 1).prop_map(|(a, b)| Op::Splice(a, b)),
    ];
    prop::collection::vec(op, 0..if cfg!(miri) { 40 } else { 300 })
}

/// The ring whose first is `first`, in order.
fn ring(records: &Records<Fake>, which: usize, first: Option<RecordId>) -> Vec<RecordId> {
    let mut found = Vec::new();
    let Some(first) = first else {
        return found;
    };
    let mut at = first;
    loop {
        found.push(at);
        assert!(found.len() < 100_000, "a ring that does not close");
        at = records.next(which, at);
        if at == first {
            return found;
        }
    }
}

struct Model {
    /// Per pool: its records, in the order of its ring.
    pools: Vec<Vec<RecordId>>,
    /// Per head: its ring, in order.
    heads: Vec<Vec<RecordId>>,
    /// Which pool each record is in, by the address it was given.
    owner: BTreeMap<RecordId, usize>,
}

fn run(per_page: usize, ops: &[Op]) {
    let world = World::new(256);
    let (free, kernel_free) = (world.free_count(), world.kernel_free_count());
    let mut records = Records::<Fake>::new();
    records.per_page = per_page;
    let mut pools: Vec<Pool<Fake>> = (0..POOLS).map(|_| Pool::new()).collect();
    let mut heads: Vec<Option<RecordId>> = vec![None; HEADS];
    // All on one object's ring, too.
    let mut object: Option<RecordId> = None;
    let mut model = Model {
        pools: vec![Vec::new(); POOLS],
        heads: vec![Vec::new(); HEADS],
        owner: BTreeMap::new(),
    };
    let mut serial = 0;
    for op in ops {
        match *op {
            Op::Insert(p, h) => {
                let pages_before = pools[p].pages();
                let needs = records.needs_page(&pools[p]);
                serial += 1;
                let id = records.insert(&mut pools[p], p, DEAD, serial * 4096, serial).unwrap();
                assert_eq!(pools[p].pages(), pages_before + usize::from(needs));
                assert!(!model.owner.contains_key(&id), "an id given twice");
                records.link(DOMAIN, &mut pools[p].first, id);
                records.link(OBJECT, &mut object, id);
                if h < HEADS {
                    records.tie(&mut heads[h], h as u32, id);
                    model.heads[h].push(id);
                }
                model.pools[p].push(id);
                model.owner.insert(id, p);
            }
            Op::Remove(n) => {
                if model.owner.is_empty() {
                    continue;
                }
                let (&id, &p) = model.owner.iter().nth(n % model.owner.len()).unwrap();
                records.unlink(DOMAIN, &mut pools[p].first, id);
                records.unlink(OBJECT, &mut object, id);
                if let Some((tag, first)) = records.untie(id) {
                    heads[tag as usize] = first;
                }
                let pages_before = pools[p].pages();
                let freed = records.remove(&mut pools[p], id);
                assert_eq!(pools[p].pages(), pages_before - usize::from(freed));
                model.owner.remove(&id);
                model.pools[p].retain(|&r| r != id);
                for head in &mut model.heads {
                    head.retain(|&r| r != id);
                }
            }
            Op::Splice(a, b) => {
                if b == a {
                    continue;
                }
                let mut from = heads[a].take();
                if b < HEADS {
                    let mut to = heads[b];
                    records.splice(&mut from, Some((&mut to, b as u32)));
                    heads[b] = to;
                    let moved = std::mem::take(&mut model.heads[a]);
                    model.heads[b].extend(moved);
                } else {
                    records.splice(&mut from, None);
                    model.heads[a].clear();
                }
                assert!(from.is_none());
            }
        }
        // The rings are the model's, in order; only a head's first record
        // carries its tag; and a pool holds as many pages as its records need
        // at most (each page it has holds a record).
        let mut tagged = 0;
        for h in 0..HEADS {
            let found = ring(&records, TIE, heads[h]);
            assert_eq!(found, model.heads[h], "head {h}");
            if let Some(&first) = found.first() {
                assert_eq!(records.tag(first), Some(h as u32));
                tagged += 1;
            }
        }
        assert_eq!(model.owner.keys().filter(|&&id| records.tag(id).is_some()).count(), tagged);
        for p in 0..POOLS {
            assert_eq!(ring(&records, DOMAIN, pools[p].first), model.pools[p], "pool {p}");
            assert_eq!(pools[p].len(), model.pools[p].len());
            assert!(pools[p].pages() <= pools[p].len());
            assert!(pools[p].pages() >= pools[p].len().div_ceil(per_page.clamp(1, MOST)));
            for &id in &model.pools[p] {
                assert_eq!(usize::from(records.get(id).domain), p);
            }
        }
        assert_eq!(ring(&records, OBJECT, object).len(), model.owner.len());
        let pages: usize = pools.iter().map(Pool::pages).sum();
        assert_eq!(kernel_free + free - world.kernel_free_count() - world.free_count(), pages);
    }
    // Dropping the pools frees what is left, all at once.
    drop(pools);
    assert_eq!(world.kernel_free_count() + world.free_count(), kernel_free + free);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 8 } else { 256 }))]

    #[test]
    fn records_and_rings_agree_with_a_model(per_page in 1..6usize, ops in ops()) {
        run(per_page, &ops);
    }

    /// With whole pages, as the kernel has them.
    #[test]
    fn full_pages_of_records_agree_with_a_model(ops in ops()) {
        run(MOST, &ops);
    }
}

#[test]
fn a_page_of_records_goes_with_its_last_record_and_comes_back() {
    let world = World::new(64);
    let free = world.kernel_free_count() + world.free_count();
    let used = |world: &World| free - world.kernel_free_count() - world.free_count();
    let mut records = Records::<Fake>::new();
    let mut pool = Pool::<Fake>::new();
    assert!(records.needs_page(&pool));
    let ids: Vec<_> = (0..MOST + 1)
        .map(|k| records.insert(&mut pool, 0, DEAD, k * 4096, 1).unwrap())
        .collect();
    assert_eq!((pool.pages(), used(&world)), (2, 2));
    assert!(!records.needs_page(&pool), "the second page has room");
    // The second page's only record: the page goes with it.
    assert!(records.remove(&mut pool, ids[MOST]));
    assert_eq!((pool.pages(), used(&world)), (1, 1));
    assert!(records.needs_page(&pool), "the first is full");
    // One of the first page's: the page has room again, and is used first.
    assert!(!records.remove(&mut pool, ids[3]));
    assert!(!records.needs_page(&pool));
    let again = records.insert(&mut pool, 0, DEAD, 0, 1).unwrap();
    assert_eq!(again, ids[3]);
    for &id in ids[..MOST].iter() {
        records.remove(&mut pool, id);
    }
    assert_eq!((pool.pages(), pool.len(), used(&world)), (0, 0, 0));
}
