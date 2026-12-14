use std::collections::BTreeSet;

use proptest::prelude::*;

use crate::arch::Arch;
use crate::fake::{Fake, World};
use crate::frames::{Class, Frame, PageList};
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
    assert!(PageList::<Fake>::allocate(8).is_none());
    assert_eq!(world.free_count(), world.total());
    assert_eq!(world.kernel_free_count(), world.kernel_total());
    assert!(PageList::<Fake>::allocate(7).is_some());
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
    fn the_allocator_never_double_allocates(frames in 2..150usize, ops in prop::collection::vec(op(), 0..if cfg!(miri) { 60 } else { 300 })) {
        let world = World::with_pool(frames, 400);
        let mut held: Vec<Frame> = Vec::new();
        let mut lists: Vec<PageList<Fake>> = Vec::new();
        let in_lists = |lists: &[PageList<Fake>]| lists.iter().map(|l| l.len()).sum::<usize>();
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
    use std::sync::atomic::AtomicU64;

    use crate::arch::Arch;
    use crate::frames::FrameAllocator;
    use crate::mm::{Kind, PAGE};

    pub const FRAMES: usize = 256;
    static MACHINE: OnceLock<(usize, &'static FrameAllocator)> = OnceLock::new();

    pub fn machine() -> &'static FrameAllocator {
        MACHINE
            .get_or_init(|| {
                let memory =
                    std::boxed::Box::leak(vec![0u8; (FRAMES + 1) * PAGE].into_boxed_slice());
                let base = (memory.as_mut_ptr() as usize).next_multiple_of(PAGE);
                let words: &'static [AtomicU64] =
                    std::boxed::Box::leak((0..FRAMES / 64).map(|_| AtomicU64::new(0)).collect());
                let allocator = std::boxed::Box::leak(std::boxed::Box::new(FrameAllocator::new(
                    words,
                    crate::frames::Class::Sandbox,
                )));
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
        fn with_window<R>(_: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
            f(Self::linear(physical) as *mut u8)
        }
        fn frames() -> &'static FrameAllocator {
            machine()
        }
        fn kernel_frames() -> &'static FrameAllocator {
            machine()
        }
        fn sync_code(_: usize, _: usize) {}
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
#[should_panic(expected = "not in the kernel pool")]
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
    assert_eq!(pool.base(), world.size());
}
