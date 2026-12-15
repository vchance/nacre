//! The world lock and the slot pools, with real threads. Their orderings are
//! checked by the loom models.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::thread;

use crate::metrics::FAKE_CORES;
use crate::slots::Slots;
use crate::world::WorldLock;

/// Under Miri, which is slow and runs these with the data race detector on,
/// the threads go round a fiftieth as often: the interleavings that matter
/// are in the first few rounds, and Miri's scheduler adds its own.
fn rounds(full: usize) -> usize {
    if cfg!(miri) { (full / 50).max(5) } else { full }
}

#[test]
fn exclusive_holds_exclude_shared_sections_and_each_other() {
    let world = WorldLock::new(0u64);
    let (shared, exclusive) = (AtomicUsize::new(0), AtomicUsize::new(0));
    thread::scope(|scope| {
        for core in 0..3 {
            let (world, shared, exclusive) = (&world, &shared, &exclusive);
            scope.spawn(move || {
                for _ in 0..rounds(2_000) {
                    let inside = world.shared(core);
                    shared.fetch_add(1, SeqCst);
                    assert_eq!(exclusive.load(SeqCst), 0);
                    shared.fetch_sub(1, SeqCst);
                    drop(inside);
                }
            });
        }
        for _ in 0..2 {
            let (world, shared, exclusive) = (&world, &shared, &exclusive);
            scope.spawn(move || {
                for _ in 0..rounds(500) {
                    let mut held = world.exclusive();
                    assert_eq!(exclusive.fetch_add(1, SeqCst), 0);
                    assert_eq!(shared.load(SeqCst), 0);
                    *held += 1;
                    exclusive.fetch_sub(1, SeqCst);
                }
            });
        }
    });
    assert_eq!(*world.exclusive(), 2 * rounds(500) as u64);
}

#[test]
fn capability_ids_differ_between_cores_and_are_never_zero() {
    let world = WorldLock::new(());
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..100 {
        for core in 0..FAKE_CORES {
            let id = world.next_id(core);
            assert_ne!(id, 0);
            assert!(ids.insert(id), "{id} given twice");
        }
    }
}

#[test]
#[should_panic(expected = "lock order violated")]
fn a_shared_section_cannot_take_the_lock_exclusively() {
    let world = WorldLock::new(());
    let _in = world.shared(0);
    let _held = world.exclusive();
}

#[test]
fn a_pool_gives_each_slot_once_lowest_first_and_only_as_many_as_it_has() {
    let pool = Slots::<70, 2>::new();
    for slot in 0..70 {
        assert_eq!(pool.take(), Some(slot));
    }
    assert_eq!(pool.take(), None);
    pool.give_back(65);
    pool.give_back(3);
    assert_eq!(pool.take(), Some(3));
    assert_eq!(pool.take(), Some(65));
    assert_eq!(pool.take(), None);
    pool.clear();
    assert_eq!(pool.take(), Some(0));
}

#[test]
#[should_panic(expected = "slot freed twice")]
fn a_slot_is_not_freed_twice() {
    let pool = Slots::<8, 1>::new();
    pool.take();
    pool.give_back(0);
    pool.give_back(0);
}

#[test]
fn threads_that_share_a_pool_never_hold_one_slot_at_once() {
    let pool = Slots::<3, 1>::new();
    let held: [AtomicUsize; 3] = core::array::from_fn(|_| AtomicUsize::new(0));
    thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                for _ in 0..rounds(3_000) {
                    let slot = pool.take().expect("a slot for each thread");
                    assert_eq!(held[slot].fetch_add(1, SeqCst), 0);
                    held[slot].fetch_sub(1, SeqCst);
                    pool.give_back(slot);
                }
            });
        }
    });
}
