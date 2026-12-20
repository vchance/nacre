use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;

use proptest::prelude::*;

use crate::arch::Arch;
use crate::fake::{Fake, World};
use crate::frames::{Class, Cursor, Extents, Frame, FrameAllocator, PageTree, Planner, Reservation};
use crate::mm::{Kind, PAGE};

/// Leaked storage for an allocator of `extents`, each word `value`.
fn storage(extents: &Extents, value: u64) -> &'static [AtomicU64] {
    std::boxed::Box::leak((0..extents.words()).map(|_| AtomicU64::new(value)).collect())
}

/// A machine for allocators over addresses nothing backs: zeroing does nothing.
struct NoMemory;

impl Arch for NoMemory {
    const ELF_MACHINE: u16 = 0;
    fn linear(physical: usize) -> usize {
        physical
    }
    fn kernel_virt(physical: usize) -> usize {
        physical
    }
    fn kernel_map(_: usize) {}
    fn kernel_unmap(_: usize) {}
    fn with_window<R>(_: usize, _: usize, f: impl FnOnce(*mut u8) -> R) -> R {
        f(vec![0u8; PAGE].as_mut_ptr())
    }
    fn core() -> usize {
        0
    }
    fn frames() -> &'static FrameAllocator {
        unreachable!()
    }
    fn kernel_frames() -> &'static FrameAllocator {
        unreachable!()
    }
    fn clean_code(_: usize, _: usize) {}
    fn table_entry(_: usize) -> u64 {
        0
    }
    fn table_address(_: u64) -> usize {
        0
    }
    fn is_block(_: u64) -> bool {
        false
    }
    fn leaf_entry(_: usize, _: Kind, _: bool) -> u64 {
        0
    }
    fn user_table_entry(_: usize) -> u64 {
        0
    }
    fn user_leaf_entry(_: usize, _: Kind) -> u64 {
        0
    }
    fn user_frame(_: u64) -> Option<usize> {
        None
    }
    fn prepare_user_root(_: &mut [u64; 512]) {}
}

#[test]
fn frames_come_out_zeroed_and_page_zero_is_never_used() {
    let world = World::new(8);
    assert_eq!(world.total(), 7);
    let mut seen = Vec::new();
    while let Some(frame) = Fake::frames().allocate::<Fake>() {
        let address = frame.address();
        assert!(address >= PAGE && address < world.size() && address % PAGE == 0);
        // SAFETY: the frame is ours, inside the world's memory.
        let bytes = unsafe { std::slice::from_raw_parts(crate::fake::host(address) as *const u8, PAGE) };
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
    unsafe { (crate::fake::host(address) as *mut u8).write(0x5a) };
    Fake::frames().free(frame);
    let again = Fake::frames().allocate::<Fake>().unwrap();
    assert_eq!(again.address(), address, "the lowest free frame goes first");
    // SAFETY: as above.
    assert_eq!(unsafe { (crate::fake::host(address) as *const u8).read() }, 0);
    drop(world);
}

#[test]
#[should_panic(expected = "freed twice")]
fn adding_a_frame_already_free_panics() {
    let _world = World::new(4);
    Fake::frames().add(PAGE, 2 * PAGE);
}

#[test]
fn add_ignores_partial_frames_and_what_the_bitmap_does_not_cover() {
    let world = World::new(4);
    let before = world.free_count();
    // Everything in 0..4 pages is already there; this only checks the bounds
    // are clamped, not extended.
    let allocator = Fake::frames();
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
    let list = PageTree::<Fake>::allocate(10).unwrap();
    assert_eq!(list.len(), 10);
    assert_eq!(world.free_count(), world.total() - 10, "pages are sandbox frames");
    assert_eq!(world.kernel_free_count(), world.kernel_total() - 1, "the list is a kernel one");
    let addresses: BTreeSet<_> = (0..list.len()).map(|i| list.address(i)).collect();
    assert_eq!(addresses.len(), 10);
    drop(list);
    assert_eq!(world.free_count(), world.total());
    assert_eq!(world.kernel_free_count(), world.kernel_total());
}

#[test]
fn a_page_list_that_runs_out_of_memory_keeps_nothing() {
    let world = World::new(8);
    assert!(PageTree::<Fake>::allocate(8).is_none());
    assert_eq!(world.free_count(), world.total());
    assert_eq!(world.kernel_free_count(), world.kernel_total());
    assert!(PageTree::<Fake>::allocate(7).is_some());
}

#[test]
fn a_tree_has_as_many_levels_as_its_size_needs_and_costs_what_it_holds() {
    type Tree = PageTree<Fake>;
    let fan = Tree::FAN_LOG;
    // One level is the old page list: a page more than its pages.
    assert_eq!(Tree::levels_for(512, fan), Some(1));
    assert_eq!(Tree::cost(1, fan), Some(2));
    assert_eq!(Tree::cost(512, fan), Some(513));
    // Two: a root of 509 lists (three of its words are kept for the list of
    // trees being freed), 1 018 MiB.
    assert_eq!(Tree::levels_for(513, fan), Some(2));
    assert_eq!(Tree::cost(513, fan), Some(513 + 2 + 1));
    assert_eq!(Tree::capacity(2, fan), 509 * 512);
    assert_eq!(Tree::levels_for(509 * 512, fan), Some(2));
    // Three: 509 GiB, all a program can map.
    assert_eq!(Tree::levels_for(509 * 512 + 1, fan), Some(3));
    assert_eq!(Tree::cost(509 * 512 + 1, fan), Some(509 * 512 + 1 + 510 + 1 + 1));
    assert_eq!(Tree::most(fan), 509 * 512 * 512);
    assert_eq!(Tree::levels_for(Tree::most(fan) + 1, fan), None);
    assert_eq!(Tree::cost(Tree::most(fan) + 1, fan), None);
    let _world = World::new(8);
    assert!(Tree::empty(Tree::most(fan) + 1, fan).is_none());
}

/// What the interface says an object costs is what the kernel charges.
#[test]
fn the_cost_the_interface_states_is_the_cost_of_a_tree() {
    type Tree = PageTree<Fake>;
    let fan = Tree::FAN_LOG;
    assert_eq!(abi::MEMORY_PAGES_MAX, Tree::most(fan) as u64);
    assert_eq!(abi::memory_cost(0), None);
    assert_eq!(abi::memory_cost(abi::MEMORY_PAGES_MAX + 1), None);
    let edges = [1, 511, 512, 513, 1024, 1025, 509 * 512, 509 * 512 + 1, 1 << 18, (1 << 18) + 1];
    for pages in edges.into_iter().chain([1 << 21, (1 << 22) + 77, Tree::most(fan)]) {
        let cost = Tree::cost(pages, fan).map(|cost| cost as u64);
        assert_eq!(abi::memory_cost(pages as u64), cost, "{pages} pages");
    }
}

#[derive(Debug, Clone)]
enum TreeOp {
    Extend(usize),
    Free(usize),
    /// Onto a list of trees and back, as one being freed is between steps.
    List(u64),
}

fn tree_op() -> impl Strategy<Value = TreeOp> {
    prop_oneof![
        4 => (0..40usize).prop_map(TreeOp::Extend),
        3 => (0..40usize).prop_map(TreeOp::Free),
        1 => any::<u64>().prop_map(TreeOp::List),
    ]
}

proptest! {
    /// A tree against a plain list of pages: it holds pages 0 to its length
    /// in the order they were taken, whatever was added and taken from the
    /// end and in whatever steps; it holds exactly the frames its length
    /// costs, of both kinds; running out of memory keeps what it got; and
    /// everything comes back in the end.
    #[test]
    fn a_tree_is_a_list_of_pages_whatever_its_levels(
        fan in 3..=5u32,
        size in 1..400usize,
        sandbox in 2..420usize,
        ops in prop::collection::vec(tree_op(), 0..if cfg!(miri) { 12 } else { 60 }),
    ) {
        type Tree = PageTree<Fake>;
        let world = World::with_pool(sandbox, 600);
        let size = size.min(Tree::most(fan));
        let levels = Tree::levels_for(size, fan).unwrap();
        let mut tree = Some(Tree::empty(size, fan).unwrap());
        let mut model: Vec<usize> = Vec::new();
        for op in ops {
            let mut t = tree.take().unwrap();
            prop_assert_eq!(t.levels(), levels);
            match op {
                TreeOp::Extend(n) => {
                    let n = n.min(t.room() - t.len());
                    let free = world.free_count();
                    let all = t.extend(n);
                    prop_assert_eq!(all, free >= n, "it fails only when memory is out");
                    prop_assert_eq!(t.len(), model.len() + n.min(free), "and keeps what it got");
                    for i in model.len()..t.len() {
                        model.push(t.address(i));
                    }
                }
                TreeOp::Free(n) => {
                    let before = t.frames();
                    let freed = t.free(n);
                    model.truncate(model.len().saturating_sub(n));
                    prop_assert_eq!(before - t.frames(), freed, "it says what it freed");
                }
                TreeOp::List(ticket) if t.is_large() => {
                    let root = t.list(ticket);
                    prop_assert_eq!(Tree::listed_ticket(root), ticket);
                    prop_assert_eq!(Tree::listed_next(root), root, "alone, it is its own next");
                    t = Tree::listed(root);
                }
                TreeOp::List(_) => {}
            }
            prop_assert_eq!(t.len(), model.len());
            for (i, &address) in model.iter().enumerate() {
                prop_assert_eq!(t.address(i), address, "page {}", i);
            }
            let distinct: BTreeSet<_> = model.iter().copied().collect();
            prop_assert_eq!(distinct.len(), model.len(), "no frame twice");
            prop_assert_eq!(t.frames(), Tree::frames_of(model.len(), levels, fan));
            prop_assert_eq!(world.free_count() + model.len(), world.total(), "its pages");
            prop_assert_eq!(
                world.kernel_free_count() + t.frames() - model.len(),
                world.kernel_total(),
                "the frames that list them, and no more"
            );
            if t.len() == t.room() {
                prop_assert_eq!(Some(t.frames()), Tree::cost(t.len(), fan));
            }
            tree = Some(t);
        }
        drop(tree);
        prop_assert_eq!(world.free_count(), world.total());
        prop_assert_eq!(world.kernel_free_count(), world.kernel_total());
    }
}

#[test]
fn a_large_tree_is_freed_in_steps_of_as_many_pages_as_asked() {
    type Tree = PageTree<Fake>;
    let world = World::with_pool(300, 200);
    // Three levels: frames of 8 entries, a root of 5.
    let mut tree = Tree::allocate_with(200, 3).unwrap();
    assert_eq!(tree.levels(), 3);
    assert!(tree.is_large());
    assert_eq!(tree.frames(), 200 + 25 + 4 + 1);
    let mut steps = 0;
    while !tree.is_empty() {
        let before = tree.len();
        let freed = tree.free(16);
        assert_eq!(before - tree.len(), 16.min(before), "a step frees what it is asked");
        // The frames of the tree that emptied go with it: two lists of 8,
        // and now and then the frame above them.
        assert!((16.min(before)..=16.min(before) + 3).contains(&freed));
        assert_eq!(world.free_count() + tree.len(), world.total());
        steps += 1;
    }
    assert_eq!(steps, 13);
    assert_eq!(tree.frames(), 1, "the root is left, to be dropped");
    drop(tree);
    assert_eq!(world.kernel_free_count(), world.kernel_total());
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
    fn the_allocator_never_double_allocates(frames in 2..150usize, ops in prop::collection::vec(op(), 0..if cfg!(miri) { 60 } else { 300 })) {
        let world = World::with_pool(frames, 400);
        let mut held: Vec<Frame> = Vec::new();
        let mut lists: Vec<PageTree<Fake>> = Vec::new();
        let in_lists = |lists: &[PageTree<Fake>]| lists.iter().map(|l| l.len()).sum::<usize>();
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
                    match PageTree::<Fake>::allocate(n) {
                        Some(l) => { prop_assert!(free >= n); lists.push(l); }
                        None => {
                            prop_assert!(free < n);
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
            prop_assert_eq!(world.free_count() + owned.len(), world.total());
            prop_assert_eq!(in_lists(&lists) + held.len() + world.free_count(), world.total());
            prop_assert_eq!(world.kernel_free_count() + lists.len(), world.kernel_total());
        }
        drop(lists);
        for f in held { Fake::frames().free(f); }
        prop_assert_eq!(world.free_count(), world.total());
    }
}

/// A machine whose memory is one leaked buffer and whose frames can be used
/// from any thread, unlike `Fake`'s, which belong to one.
mod shared {
    use std::sync::OnceLock;

    use crate::arch::Arch;
    use crate::frames::{Extents, FrameAllocator};
    use crate::mm::{Kind, PAGE};

    pub const FRAMES: usize = 256;
    static MACHINE: OnceLock<(usize, &'static FrameAllocator)> = OnceLock::new();

    pub fn machine() -> &'static FrameAllocator {
        MACHINE
            .get_or_init(|| {
                let memory =
                    std::boxed::Box::leak(vec![0u8; (FRAMES + 1) * PAGE].into_boxed_slice());
                let base = (memory.as_mut_ptr() as usize).next_multiple_of(PAGE);
                let mut extents = Extents::new();
                extents.add(PAGE, FRAMES * PAGE);
                let words = super::storage(&extents, 0);
                let allocator = std::boxed::Box::leak(std::boxed::Box::new(FrameAllocator::new(
                    crate::frames::Class::Sandbox,
                )));
                allocator.install(&extents, words);
                (base, &*allocator)
            })
            .1
    }

    pub struct Flat;

    impl Arch for Flat {
        const ELF_MACHINE: u16 = 0;
        fn linear(physical: usize) -> usize {
            machine();
            MACHINE.get().unwrap().0 + physical
        }
        fn kernel_virt(physical: usize) -> usize {
            Self::linear(physical)
        }
        fn kernel_map(_: usize) {}
        fn kernel_unmap(_: usize) {}
        fn with_window<R>(_: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
            f(Self::linear(physical) as *mut u8)
        }
        fn core() -> usize {
            0
        }
        fn frames() -> &'static FrameAllocator {
            machine()
        }
        fn kernel_frames() -> &'static FrameAllocator {
            machine()
        }
        fn clean_code(_: usize, _: usize) {}
        fn table_entry(_: usize) -> u64 {
            0
        }
        fn table_address(_: u64) -> usize {
            0
        }
        fn is_block(_: u64) -> bool {
            false
        }
        fn leaf_entry(_: usize, _: Kind, _: bool) -> u64 {
            0
        }
        fn user_table_entry(_: usize) -> u64 {
            0
        }
        fn user_leaf_entry(_: usize, _: Kind) -> u64 {
            0
        }
        fn user_frame(_: u64) -> Option<usize> {
            None
        }
        fn prepare_user_root(_: &mut [u64; 512]) {}
    }
}

#[test]
fn concurrent_allocation_and_freeing_never_hides_a_free_frame() {
    use shared::{FRAMES, Flat, machine};
    let allocator = machine();
    allocator.add(PAGE, FRAMES * PAGE);
    let total = allocator.free_count();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut held = Vec::new();
                for round in 0..if cfg!(miri) { 100 } else { 2000 } {
                    if let Some(frame) = allocator.allocate::<Flat>() {
                        held.push(frame);
                    }
                    // Free in an order that puts frames back into low words
                    // while others are searching past them.
                    if round % 3 == 0 && !held.is_empty() {
                        allocator.free(held.remove(0));
                    }
                }
                for frame in held {
                    allocator.free(frame);
                }
            });
        }
    });
    assert_eq!(allocator.free_count(), total);
    let mut drained = 0;
    let mut frames = Vec::new();
    while let Some(frame) = allocator.allocate::<Flat>() {
        drained += 1;
        frames.push(frame);
    }
    assert_eq!(drained, total, "a free frame was hidden by the search hint");
}

#[test]
fn a_frame_keeps_the_class_of_the_allocator_it_came_from() {
    let world = World::new(8);
    let sandbox = Fake::frames().allocate::<Fake>().unwrap();
    let kernel = Fake::kernel_frames().allocate::<Fake>().unwrap();
    assert_eq!(sandbox.class(), Class::Sandbox);
    assert_eq!(kernel.class(), Class::Kernel);
    assert!(sandbox.address() < world.size(), "sandbox frames come first");
    assert!(kernel.address() >= world.size(), "the pool is its own range");
    crate::frames::release::<Fake>(sandbox);
    crate::frames::release::<Fake>(kernel);
    assert_eq!(world.free_count(), world.total());
    assert_eq!(world.kernel_free_count(), world.kernel_total());
}

#[test]
#[should_panic(expected = "wrong allocator")]
fn a_frame_freed_to_the_other_allocator_panics() {
    let _world = World::new(8);
    let kernel = Fake::kernel_frames().allocate::<Fake>().unwrap();
    Fake::frames().free(kernel);
}

#[test]
fn zeroing_a_sandbox_frame_uses_the_window_and_a_kernel_frame_does_not() {
    let world = World::new(8);
    let kernel = Fake::kernel_frames().allocate::<Fake>().unwrap();
    assert_eq!(world.window_maps(), 0);
    let sandbox = Fake::frames().allocate::<Fake>().unwrap();
    assert_eq!(world.window_maps(), 1);
    // Both are zero, as the machine's memory started out as 0xa5.
    for frame in [&kernel, &sandbox] {
        // SAFETY: frames of the world, which we own.
        let bytes = unsafe {
            std::slice::from_raw_parts(crate::fake::host(frame.address()) as *const u8, PAGE)
        };
        assert!(bytes.iter().all(|&b| b == 0));
    }
}

#[test]
fn the_low_water_mark_tracks_the_fewest_free() {
    let world = World::new(8);
    let allocator = Fake::kernel_frames();
    assert_eq!(allocator.low_water(), usize::MAX);
    let a = allocator.allocate::<Fake>().unwrap();
    let b = allocator.allocate::<Fake>().unwrap();
    assert_eq!(allocator.low_water(), world.kernel_total() - 2);
    allocator.free(a);
    allocator.free(b);
    assert_eq!(allocator.low_water(), world.kernel_total() - 2, "it stays");
}

#[test]
#[should_panic(expected = "does not have mapped")]
fn the_kernel_cannot_reach_a_sandbox_frame_except_through_the_window() {
    let _world = World::new(8);
    let sandbox = Fake::frames().allocate::<Fake>().unwrap();
    let _ = Fake::kernel_virt(sandbox.address());
}

#[test]
#[should_panic(expected = "sandbox frames")]
fn the_window_refuses_a_kernel_frame() {
    let _world = World::new(8);
    let kernel = Fake::kernel_frames().allocate::<Fake>().unwrap();
    Fake::with_window(0, kernel.address(), |_| ());
}

#[test]
#[should_panic(expected = "used twice")]
fn a_window_slot_cannot_be_used_twice_at_once() {
    let _world = World::new(8);
    let a = Fake::frames().allocate::<Fake>().unwrap();
    let b = Fake::frames().allocate::<Fake>().unwrap();
    Fake::with_window(0, a.address(), |_| Fake::with_window(0, b.address(), |_| ()));
}

#[test]
fn two_slots_hold_two_frames_at_once_and_a_slot_is_free_again_after() {
    let world = World::new(8);
    let a = Fake::frames().allocate::<Fake>().unwrap();
    let b = Fake::frames().allocate::<Fake>().unwrap();
    let before = world.window_maps();
    Fake::with_window(0, a.address(), |_| Fake::with_window(1, b.address(), |_| ()));
    Fake::with_window(0, b.address(), |_| ());
    assert_eq!(world.window_maps() - before, 3);
}

#[test]
fn the_pool_allocator_covers_its_own_range_only() {
    let world = World::new(8);
    let pool = Fake::kernel_frames();
    assert!(pool.contains(world.size()));
    assert!(!pool.contains(PAGE));
    assert!(!pool.contains(world.size() + (world.kernel_total() + 1) * PAGE));
    // Its bitmap covers all memory, to take frames of sandbox memory from;
    // only the pool's own are free to start with.
    assert_eq!(pool.base(), PAGE);
    assert_eq!(pool.free_count(), world.kernel_total());
}

/// An allocator of `ranges`, all free, with its bitmap leaked.
fn over(ranges: &[(usize, usize)]) -> (&'static FrameAllocator, Extents) {
    let mut extents = Extents::new();
    for &(start, end) in ranges {
        extents.add(start, end);
    }
    let words = storage(&extents, u64::MAX);
    let allocator = std::boxed::Box::leak(std::boxed::Box::new(FrameAllocator::new(Class::Sandbox)));
    allocator.install(&extents, words);
    assert_eq!(allocator.free_count(), 0);
    for &(start, end) in ranges {
        allocator.add(start, end);
    }
    (allocator, extents)
}

/// Takes every frame; `World` supplies the window to zero them through, which
/// these addresses are far outside of, so this goes through the bitmap only.
fn drain(allocator: &FrameAllocator) -> Vec<Frame> {
    std::iter::from_fn(|| allocator.allocate::<NoMemory>()).collect()
}

const GIB: usize = 1 << 30;
const TIB: usize = 1 << 40;

#[test]
fn a_hole_of_terabytes_costs_no_bitmap() {
    let ranges = [(PAGE, 640 * 1024), (TIB, TIB + 8 * PAGE), (100 * TIB, 100 * TIB + 70 * PAGE)];
    let (allocator, extents) = over(&ranges);
    assert_eq!(extents.ranges().len(), 3);
    assert_eq!(extents.frames(), 159 + 8 + 70);
    assert!(extents.words() <= 5);
    assert_eq!(allocator.free_count(), extents.frames());
    let top = allocator.allocate_highest::<NoMemory>().unwrap();
    assert_eq!(top.address(), 100 * TIB + 69 * PAGE);
    allocator.free(top);
    let held = drain(allocator);
    let addresses: Vec<_> = held.iter().map(Frame::address).collect();
    assert!(addresses.is_sorted(), "lowest first");
    assert_eq!(addresses.len(), extents.frames());
    for &(start, end) in &ranges {
        assert!(addresses.contains(&start) && addresses.contains(&(end - PAGE)));
    }
    for frame in held {
        allocator.free(frame);
    }
    assert_eq!(allocator.free_count(), extents.frames());
}

#[test]
fn a_map_with_more_ranges_than_extents_loses_no_memory() {
    // 200 pieces of 3 frames, 1 GiB apart but for a few closer ones.
    let ranges: Vec<_> = (0..200)
        .map(|i| {
            let at = 4 * GIB + i * GIB - if i % 7 == 0 { GIB / 2 } else { 0 };
            (at, at + 3 * PAGE)
        })
        .collect();
    let mut extents = Extents::new();
    for &(start, end) in ranges.iter().rev() {
        extents.add(start, end);
    }
    assert_eq!(extents.ranges().len(), crate::frames::MAX_EXTENTS);
    for &(start, end) in &ranges {
        let inside = |&(from, to): &(usize, usize)| from * PAGE <= start && end <= to * PAGE;
        assert!(extents.ranges().iter().any(inside));
    }
    let (allocator, _) = over(&ranges[..40]);
    assert_eq!(allocator.free_count(), 120, "only what was added is free");
    assert_eq!(drain(allocator).len(), 120);
}

#[test]
#[cfg_attr(miri, ignore = "2^24 frames: hours under Miri; runs natively")]
fn every_level_of_the_summaries_finds_the_last_frame() {
    // 2^24 + 3 frames: the bitmap and three levels of counts, the last entries
    // of each part full.
    let frames = (1 << 24) + 3;
    let (allocator, _) = over(&[(PAGE, (frames + 1) * PAGE)]);
    let count = allocator.free_count();
    assert_eq!(count, frames);
    let first = allocator.allocate::<NoMemory>().unwrap();
    let last = allocator.allocate_highest::<NoMemory>().unwrap();
    assert_eq!((first.address(), last.address()), (PAGE, frames * PAGE));
    allocator.free(last);
    allocator.free(first);
}

#[test]
#[cfg_attr(miri, ignore)]
fn the_search_does_not_grow_with_an_empty_bitmap() {
    // 64 GiB with only the top frame free: found at once, however often.
    let end = 64 * GIB;
    let mut extents = Extents::new();
    extents.add(PAGE, end);
    let words = storage(&extents, 0);
    let allocator = FrameAllocator::new(Class::Sandbox);
    allocator.install(&extents, words);
    allocator.add(end - PAGE, end);
    for _ in 0..100_000 {
        let frame = allocator.allocate::<NoMemory>().unwrap();
        assert_eq!(frame.address(), end - PAGE);
        allocator.free(frame);
    }
}

proptest! {
    #[test]
    fn the_bitmap_agrees_with_a_set(
        pieces in prop::collection::vec((0usize..40, 1usize..5000), 1..6),
        steps in prop::collection::vec((0u8..3, any::<usize>()), 1..300),
    ) {
        let ranges: Vec<_> = pieces
            .iter()
            .enumerate()
            .map(|(i, &(skip, frames))| {
                // Every other piece is close enough to the one before to be joined.
                let at = (i / 2 + 1) * GIB + (i % 2) * 6000 * PAGE + skip * PAGE;
                (at, at + frames * PAGE)
            })
            .collect();
        let (allocator, _) = over(&ranges);
        let mut free: BTreeSet<usize> = ranges
            .iter()
            .flat_map(|&(start, end)| (start..end).step_by(PAGE))
            .collect();
        let mut held = Vec::new();
        for (what, n) in steps {
            match what {
                0 => {
                    let frame = allocator.allocate::<NoMemory>();
                    prop_assert_eq!(frame.as_ref().map(Frame::address), free.pop_first());
                    held.extend(frame);
                }
                1 => {
                    let frame = allocator.allocate_highest::<NoMemory>();
                    prop_assert_eq!(frame.as_ref().map(Frame::address), free.pop_last());
                    held.extend(frame);
                }
                _ if !held.is_empty() => {
                    let frame: Frame = held.swap_remove(n % held.len());
                    free.insert(frame.address());
                    allocator.free(frame);
                }
                _ => {}
            }
            prop_assert_eq!(allocator.free_count(), free.len());
        }
    }
}

/// The plan for unused RAM `ranges`, on a kernel that maps below `mappable`.
fn plan(ranges: &[(usize, usize)], mappable: usize) -> Reservation {
    let mut planner = Planner::new();
    for &(start, end) in ranges {
        planner.see(start, end, mappable);
    }
    planner.choose(0)
}

const MIB: usize = 1 << 20;
const LINEAR: usize = 255 << 39;

#[test]
fn a_laptop_of_32_gib_has_a_256_mib_pool_and_1_mib_of_bitmaps() {
    let ranges = [(PAGE, 0xa0000), (MIB, 2 * GIB), (4 * GIB, 34 * GIB)];
    let r = plan(&ranges, LINEAR);
    // 256 MiB, and the last level tables for all 32 GiB (about 64 MiB, twice
    // that is asked for).
    assert_eq!((r.pool_start, r.pool_end), (4 * GIB, 4 * GIB + 256 * MIB + 128 * MIB));
    // The sandbox bitmap, the kernel's (both cover all of RAM) and its tags.
    let bitmaps = r.end - r.pool_end;
    assert!((3 * MIB..3 * MIB + 192 * 1024).contains(&bitmaps), "{bitmaps}");
    let mut left = Vec::new();
    r.without(4 * GIB, 34 * GIB, |s, e| left.push((s, e)));
    assert_eq!(left, [(r.end, 34 * GIB)]);
}

#[test]
fn a_small_machine_keeps_most_of_its_memory() {
    let r = plan(&[(MIB, 128 * MIB)], LINEAR);
    // 8 MiB, and 2 MiB for the tables that map 127 MiB.
    assert_eq!((r.pool_start, r.pool_end), (2 * MIB, 12 * MIB));
    assert_eq!(r.end - r.pool_end, 4 * PAGE);
}

#[test]
fn the_pool_grows_with_a_large_machine_and_stays_where_it_can_be_mapped() {
    let ranges = [(2 * MIB, 8 * GIB), (TIB, 2 * TIB), (200 * TIB, 201 * TIB)];
    let r = plan(&ranges, LINEAR);
    // The largest range below what can be mapped, though one above is as large.
    assert_eq!(r.pool_start, TIB);
    let total = 2 * TIB + 8 * GIB - 2 * MIB;
    assert_eq!(
        r.pool_end - r.pool_start,
        ((total / 128) & !(2 * MIB - 1)) + (total / 256).next_multiple_of(2 * MIB)
    );
    assert!(r.end < 2 * TIB);
}

#[test]
fn a_pool_that_shares_its_range_with_the_bitmaps_shrinks_to_fit() {
    // 2 TiB of RAM in small pieces, but for one of 40 MiB that can be mapped.
    let mut ranges: Vec<_> = (0..2000).map(|i| (TIB + i * GIB, TIB + i * GIB + GIB - PAGE)).collect();
    ranges.push((2 * MIB, 42 * MIB));
    let mut planner = Planner::new();
    for &(start, end) in &ranges {
        planner.see(start, end, 512 * GIB);
    }
    // The bitmaps of 2 TiB are some 200 MiB: nowhere to put them.
    assert!(std::panic::catch_unwind(|| planner.choose(0)).is_err());
    let mut planner = Planner::new();
    planner.see(2 * MIB, 330 * MIB, 512 * GIB);
    for &(start, end) in &ranges[..2000] {
        planner.see(start, end, 512 * GIB);
    }
    let r = planner.choose(0);
    assert!(r.pool_start == 2 * MIB && r.end <= 330 * MIB && r.pool_end > r.pool_start);
}

#[test]
fn cores_churning_across_many_counts_are_never_refused_a_free_frame() {
    // Three counts' worth of frames, of which the threads hold at most half,
    // so an allocation that answers `None` has hidden a free one. Under Miri
    // only just over one count's worth: draining three takes too long.
    const FRAMES: usize = if cfg!(miri) { 4096 + 64 } else { 3 * 4096 };
    let (allocator, _) = over(&[(PAGE, (FRAMES + 1) * PAGE)]);
    // Leave a frame here and there: the searches cross many words and counts.
    let mut held = drain(allocator);
    let mut i = 0;
    let parked: Vec<_> = held.extract_if(.., |_| {
        i += 1;
        i % 97 != 0
    }).collect();
    for frame in held {
        allocator.free(frame);
    }
    let free = allocator.free_count();
    let each = free / 8;
    std::thread::scope(|scope| {
        for thread in 0..4 {
            scope.spawn(move || {
                let mut mine = Vec::new();
                for round in 0..if cfg!(miri) { 50 } else { 20_000 } {
                    if mine.len() < each && (round / 7 + thread) % 3 != 0 {
                        mine.push(allocator.allocate::<NoMemory>().expect("a free frame was hidden"));
                    } else if !mine.is_empty() {
                        allocator.free(mine.swap_remove(round % mine.len()));
                    }
                }
                for frame in mine {
                    allocator.free(frame);
                }
            });
        }
    });
    assert_eq!(allocator.free_count(), free);
    let addresses: BTreeSet<_> = drain(allocator).iter().map(Frame::address).collect();
    assert_eq!(addresses.len(), free, "a frame was handed out twice or lost");
    drop(parked);
}

/// Frames of one group of the bitmap (`GROUP` words).
const GROUP_FRAMES: usize = 64 * crate::frames::GROUP;

/// An allocator of `groups` groups, all free, with a cursor for each of
/// `cores` cores.
fn with_cursors(groups: usize, cores: usize) -> (FrameAllocator, &'static [Cursor]) {
    let allocator = FrameAllocator::new(Class::Sandbox);
    let mut extents = Extents::new();
    extents.add(PAGE, (groups * GROUP_FRAMES + 1) * PAGE);
    allocator.install(&extents, storage(&extents, 0));
    allocator.add(PAGE, (groups * GROUP_FRAMES + 1) * PAGE);
    let cursors = crate::cores::leaked(cores, |_| Cursor::new());
    allocator.set_cursors(cursors);
    (allocator, cursors)
}

/// The group a frame at `address` is in.
fn group_of(address: usize) -> usize {
    (address / PAGE - 1) / GROUP_FRAMES
}

fn batch(allocator: &FrameAllocator, cursor: &Cursor, want: usize) -> Vec<usize> {
    let mut got = Vec::new();
    let n = allocator.claim_for(Some(cursor), want, |a| got.push(a));
    assert_eq!(n, got.len());
    got
}

#[test]
fn cores_take_batches_from_groups_of_their_own() {
    let (allocator, cursors) = with_cursors(8, 4);
    let mut mine: Vec<Vec<usize>> = vec![Vec::new(); 4];
    // Turn about, a chunk at a time, until each has a group's worth.
    for _ in 0..GROUP_FRAMES / 16 {
        for (core, cursor) in cursors.iter().enumerate() {
            let got = batch(&allocator, cursor, 16);
            assert_eq!(got.len(), 16);
            mine[core].extend(got);
        }
    }
    let mut groups = BTreeSet::new();
    for frames in &mine {
        let of: BTreeSet<usize> = frames.iter().map(|&a| group_of(a)).collect();
        assert_eq!(of.len(), 1, "a core spread over {of:?}");
        groups.extend(of);
    }
    assert_eq!(groups.len(), 4, "two cores share a group");
    assert_eq!(allocator.free_count(), 4 * GROUP_FRAMES);
    allocator.give_back_all(mine.into_iter().flatten());
    assert_eq!(allocator.free_count(), 8 * GROUP_FRAMES);
}

/// A core whose group is empty goes on to the next with room, and any free
/// frame is found wherever it is.
#[test]
fn a_batch_takes_what_there_is_wherever_it_is() {
    let (allocator, cursors) = with_cursors(4, 2);
    let all = batch(&allocator, &cursors[1], 4 * GROUP_FRAMES + 16);
    assert_eq!(all.len(), 4 * GROUP_FRAMES);
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
    assert!(batch(&allocator, &cursors[0], 1).is_empty());
    // One behind each cursor and one far off.
    let back = [all[0], all[1], all[3 * GROUP_FRAMES]];
    for &frame in &back {
        allocator.give_back(frame);
    }
    let mut got = batch(&allocator, &cursors[0], 16);
    got.sort_unstable();
    let mut back = back.to_vec();
    back.sort_unstable();
    assert_eq!(got, back);
    assert_eq!(allocator.low_water(), 0);
}

#[test]
#[should_panic(expected = "freed twice")]
fn a_batch_that_names_a_frame_twice_is_refused() {
    let (allocator, cursors) = with_cursors(1, 1);
    let got = batch(&allocator, &cursors[0], 2);
    allocator.give_back_all([got[0], got[0]].into_iter());
}

/// Random batches and batch frees against a set, with several cursors.
#[test]
fn batches_match_a_model() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..if cfg!(miri) { 2 } else { 100 } {
        let groups = 1 + random(5);
        let (allocator, cursors) = with_cursors(groups, 1 + random(7));
        let total = groups * GROUP_FRAMES;
        let mut held: Vec<usize> = Vec::new();
        for _ in 0..200 {
            if random(2) == 0 {
                let want = random(700);
                let got = batch(&allocator, &cursors[random(cursors.len())], want);
                assert_eq!(got.len(), want.min(total - held.len()));
                held.extend(got);
            } else if !held.is_empty() {
                let give = random(held.len()) + 1;
                let from = random(held.len() - give + 1);
                allocator.give_back_all(held.drain(from..from + give));
            }
            assert_eq!(allocator.free_count(), total - held.len());
        }
        assert_eq!(held.iter().collect::<BTreeSet<_>>().len(), held.len());
    }
}

#[test]
fn concurrent_batches_hand_out_each_frame_once() {
    let (allocator, cursors) = with_cursors(4, 4);
    let total = allocator.free_count();
    let owned: Vec<_> = (0..total).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
    std::thread::scope(|scope| {
        for cursor in cursors {
            let (allocator, owned) = (&allocator, &owned);
            scope.spawn(move || {
                use std::sync::atomic::Ordering::SeqCst;
                for round in 0..if cfg!(miri) { 20 } else { 2000 } {
                    let got = batch(allocator, cursor, 1 + round % 700);
                    for &a in &got {
                        assert!(!owned[a / PAGE - 1].swap(true, SeqCst), "handed out twice");
                    }
                    for &a in &got {
                        owned[a / PAGE - 1].store(false, SeqCst);
                    }
                    allocator.give_back_all(got.into_iter());
                }
            });
        }
    });
    assert_eq!(allocator.free_count(), total);
}
