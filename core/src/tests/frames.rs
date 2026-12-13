use std::collections::BTreeSet;

use proptest::prelude::*;

use crate::arch::Arch;
use crate::fake::{Fake, World};
use crate::frames::{Frame, PageList};
use crate::mm::PAGE;

#[test]
fn frames_come_out_zeroed_and_page_zero_is_never_used() {
    let world = World::new(8);
    assert_eq!(world.total(), 7);
    let mut seen = Vec::new();
    while let Some(frame) = Fake::frames().allocate::<Fake>() {
        let address = frame.address();
        assert!(address >= PAGE && address < world.size() && address % PAGE == 0);
        // SAFETY: the frame is ours, inside the world's memory.
        let bytes = unsafe { std::slice::from_raw_parts(Fake::virt(address) as *const u8, PAGE) };
        assert!(bytes.iter().all(|&b| b == 0), "fresh frame is zeroed");
        seen.push(frame);
    }
    assert_eq!(seen.len(), 7);
    assert_eq!(world.free_count(), 0);
}

#[test]
fn a_freed_frame_is_zeroed_for_its_next_owner() {
    let world = World::new(4);
    let frame = Fake::frames().allocate::<Fake>().unwrap();
    let address = frame.address();
    // SAFETY: the frame is ours.
    unsafe { (Fake::virt(address) as *mut u8).write(0x5a) };
    Fake::frames().free(frame);
    let again = Fake::frames().allocate::<Fake>().unwrap();
    assert_eq!(again.address(), address, "the lowest free frame goes first");
    // SAFETY: as above.
    assert_eq!(unsafe { (Fake::virt(address) as *const u8).read() }, 0);
    drop(world);
}

#[test]
#[should_panic(expected = "freed twice")]
fn adding_a_frame_already_free_panics() {
    let _world = World::new(4);
    Fake::frames().add(PAGE, 2 * PAGE);
}

#[test]
fn add_ignores_partial_frames_and_what_is_past_the_limit() {
    let world = World::new(4);
    let before = world.free_count();
    // Everything in 0..4 pages is already there; this only checks the bounds
    // are clamped, not extended.
    let allocator = Fake::frames();
    assert_eq!(allocator.limit(), 64 * PAGE);
    while allocator.allocate::<Fake>().is_some() {}
    allocator.add(PAGE + 1, 3 * PAGE);
    assert_eq!(world.free_count(), 1, "only the whole frame inside counts");
    allocator.add(100 * PAGE, 200 * PAGE);
    assert_eq!(world.free_count(), 1);
    assert_eq!(before, 3);
}

#[test]
fn a_page_list_gives_back_everything_when_dropped() {
    let world = World::new(32);
    let list = PageList::<Fake>::allocate(10).unwrap();
    assert_eq!(list.len(), 10);
    assert_eq!(world.free_count(), world.total() - 11);
    let addresses: BTreeSet<_> = (0..list.len()).map(|i| list.address(i)).collect();
    assert_eq!(addresses.len(), 10);
    drop(list);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn a_page_list_that_runs_out_of_memory_keeps_nothing() {
    let world = World::new(8);
    assert!(PageList::<Fake>::allocate(7).is_none());
    assert_eq!(world.free_count(), world.total());
    assert!(PageList::<Fake>::allocate(6).is_some());
}

#[test]
#[should_panic]
fn a_page_list_has_a_maximum() {
    let _world = World::new(8);
    let _ = PageList::<Fake>::allocate(PageList::<Fake>::MAX + 1);
}

#[derive(Debug, Clone)]
enum Op {
    Allocate,
    Free(usize),
    List(usize),
    DropList(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => Just(Op::Allocate),
        3 => any::<usize>().prop_map(Op::Free),
        2 => (0..20usize).prop_map(Op::List),
        2 => any::<usize>().prop_map(Op::DropList),
    ]
}

proptest! {
    /// No frame is handed out twice, the count always matches what is held, and
    /// everything comes back in the end.
    #[test]
    fn the_allocator_never_double_allocates(frames in 2..150usize, ops in prop::collection::vec(op(), 0..300)) {
        let world = World::new(frames);
        let mut held: Vec<Frame> = Vec::new();
        let mut lists: Vec<PageList<Fake>> = Vec::new();
        let in_lists = |lists: &[PageList<Fake>]| lists.iter().map(|l| l.len() + 1).sum::<usize>();
        for op in ops {
            match op {
                Op::Allocate => {
                    let free = world.free_count();
                    match Fake::frames().allocate::<Fake>() {
                        Some(f) => { held.push(f); prop_assert!(free > 0); }
                        None => prop_assert_eq!(free, 0),
                    }
                }
                Op::Free(n) if !held.is_empty() => {
                    let f = held.swap_remove(n % held.len());
                    Fake::frames().free(f);
                }
                Op::List(n) => {
                    let free = world.free_count();
                    match PageList::<Fake>::allocate(n) {
                        Some(l) => { prop_assert!(free >= n + 1); lists.push(l); }
                        None => {
                            prop_assert!(free < n + 1);
                            prop_assert_eq!(world.free_count(), free, "a failure keeps nothing");
                        }
                    }
                }
                Op::DropList(n) if !lists.is_empty() => { lists.swap_remove(n % lists.len()); }
                _ => {}
            }
            let mut owned: Vec<usize> = held.iter().map(Frame::address).collect();
            for l in &lists {
                owned.extend((0..l.len()).map(|i| l.address(i)));
            }
            let distinct: BTreeSet<_> = owned.iter().copied().collect();
            prop_assert_eq!(distinct.len(), owned.len(), "no frame is owned twice");
            prop_assert!(owned.iter().all(|&a| a >= PAGE && a < world.size() && a % PAGE == 0));
            prop_assert_eq!(world.free_count() + owned.len() + lists.len(), world.total());
            prop_assert_eq!(in_lists(&lists) + held.len() + world.free_count(), world.total());
        }
        drop(lists);
        for f in held { Fake::frames().free(f); }
        prop_assert_eq!(world.free_count(), world.total());
    }
}
