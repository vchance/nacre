use std::collections::BTreeMap;

use proptest::prelude::*;

use crate::arch::Arch;
use crate::fake::{Fake, World};
use crate::frames::Frame;
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, MapError, USER_BASE, USER_END};

type Space = AddressSpace<Fake>;

#[test]
fn a_new_space_holds_only_its_root() {
    let world = World::new(32);
    let space = Space::new().unwrap();
    assert_eq!(space.frame_count(), 1);
    assert_eq!(world.free_count(), world.total(), "the root is a kernel frame");
    assert_eq!(world.kernel_free_count(), world.kernel_total() - 1);
    drop(space);
    assert_eq!(world.kernel_free_count(), world.kernel_total());
}

#[test]
fn a_mapped_page_is_filled_and_readable() {
    let world = World::new(32);
    let mut space = Space::new().unwrap();
    let at = USER_BASE + 5 * PAGE;
    space
        .map(at, Kind::Data, |bytes| {
            bytes[..4].copy_from_slice(b"nacre"[..4].as_ref())
        })
        .unwrap();
    // Root, three tables, and the page.
    assert_eq!(space.frame_count(), 5);
    // The page was reached through the window twice.
    assert_eq!(world.window_maps(), 2, "zeroing it, then filling it");
    let mut out = [0u8; 6];
    assert!(space.read(at, &mut out));
    assert_eq!(&out, b"nacr\0\0");
    drop(space);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn mapping_twice_is_refused_without_a_leak_of_ownership() {
    let world = World::new(32);
    let mut space = Space::new().unwrap();
    let at = USER_BASE;
    space.map(at, Kind::Data, |_| {}).unwrap();
    let count = space.frame_count();
    assert!(space.map(at, Kind::Data, |_| {}).is_none());
    assert_eq!(space.frame_count(), count);
    drop(space);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn reads_cross_pages_and_stop_at_what_is_not_mapped() {
    let _world = World::new(32);
    let mut space = Space::new().unwrap();
    for page in 0..2 {
        space
            .map(USER_BASE + page * PAGE, Kind::Data, |b| {
                b.fill(page as u8 + 1)
            })
            .unwrap();
    }
    let mut out = [0u8; 8];
    assert!(space.read(USER_BASE + PAGE - 4, &mut out));
    assert_eq!(out, [1, 1, 1, 1, 2, 2, 2, 2]);
    assert!(
        !space.read(USER_BASE + 2 * PAGE - 4, &mut out),
        "runs off the end"
    );
    assert!(!space.read(USER_BASE - 1, &mut out), "below program memory");
    assert!(!space.read(USER_END - 4, &mut out), "above it");
    assert!(!space.read(usize::MAX - 3, &mut out), "wraps");
    assert!(
        space.read(USER_BASE, &mut []),
        "nothing to read always works"
    );
}

#[test]
fn the_limit_caps_frames_and_a_failure_keeps_the_count_in_bounds() {
    let world = World::new(32);
    let mut space = Space::new().unwrap();
    // The root, the three tables, and one page: the fifth frame is the limit.
    space.set_limit(5);
    space.map(USER_BASE, Kind::Data, |_| {}).unwrap();
    assert_eq!(space.frame_count(), 5);
    assert!(space.map(USER_BASE + PAGE, Kind::Data, |_| {}).is_none());
    assert!(space.frame_count() <= 5);
    space.set_limit(6);
    space.map(USER_BASE + PAGE, Kind::Data, |_| {}).unwrap();
    // Lowering the limit below what it holds only stops it growing.
    space.set_limit(1);
    assert!(
        space
            .map(USER_BASE + 2 * PAGE, Kind::Data, |_| {})
            .is_none()
    );
    drop(space);
    assert_eq!(world.free_count(), world.total());
}

#[test]
fn running_out_of_memory_is_reported_not_fatal() {
    // Sandbox memory for one page only: the second is refused, but tables
    // still come from the kernel pool.
    let world = World::new(2);
    let mut space = Space::new().unwrap();
    assert!(space.map(USER_BASE, Kind::Data, |_| {}).is_some());
    assert_eq!(world.free_count(), 0);
    assert!(space.map(USER_BASE + PAGE, Kind::Data, |_| {}).is_none());
    drop(space);
    assert_eq!(world.free_count(), world.total());
    assert_eq!(world.kernel_free_count(), world.kernel_total());
}

#[test]
fn running_out_of_a_fixed_pool_is_reported_and_leaves_sandbox_memory() {
    // A pool of the root and two tables; a page needs three tables.
    let world = World::with_pool(32, 3);
    world.fix_the_pool();
    let mut space = Space::new().unwrap();
    assert!(space.map(USER_BASE, Kind::Data, |_| {}).is_none());
    assert_eq!(world.kernel_free_count(), 0);
    assert_eq!(world.free_count(), world.total(), "no sandbox page was taken");
    assert_eq!(space.map_shared(USER_BASE, PAGE, Kind::ReadOnly), Err(MapError::NoMemory));
    drop(space);
    assert_eq!(world.kernel_free_count(), world.kernel_total());
    // Sandbox memory is still there for anything that needs none of the pool.
    assert!(Fake::frames().allocate::<Fake>().is_some());
}

/// With the pool empty a table is a frame of sandbox memory, mapped for the
/// kernel until the space goes.
#[test]
fn an_empty_pool_takes_sandbox_frames_for_tables_and_gives_them_back() {
    let world = World::with_pool(32, 3);
    let mut space = Space::new().unwrap();
    assert!(space.map(USER_BASE, Kind::Data, |_| {}).is_some());
    // The root and two tables from the pool; the third from sandbox memory,
    // with the page.
    assert_eq!(world.kernel_free_count(), 0);
    assert_eq!(world.grown(), 1);
    assert_eq!(world.free_count(), world.total() - 2);
    drop(space);
    assert_eq!(world.kernel_free_count(), world.kernel_total());
    assert_eq!(world.grown(), 0);
    assert_eq!(world.free_count(), world.total(), "every frame is back where it came from");
}

#[test]
fn a_shared_frame_is_read_but_never_owned_or_freed() {
    let world = World::new(32);
    let shared = Fake::frames().allocate::<Fake>().unwrap();
    // SAFETY: the frame is ours.
    unsafe { (crate::fake::host(shared.address()) as *mut u8).write(7) };
    let mut space = Space::new().unwrap();
    space
        .map_shared(USER_BASE, shared.address(), Kind::ReadOnly)
        .unwrap();
    let mut out = [0u8; 1];
    assert!(space.read(USER_BASE, &mut out));
    assert_eq!(out, [7]);
    assert!(space.map_shared(USER_BASE, shared.address(), Kind::ReadOnly) == Err(MapError::Taken));
    space.unmap(USER_BASE);
    assert!(!space.read(USER_BASE, &mut out));
    // Unmapping what is not mapped is harmless, however far off.
    space.unmap(USER_BASE + (1 << 30));
    space.unmap(USER_BASE + 7 * PAGE);
    drop(space);
    assert_eq!(
        world.free_count(),
        world.total() - 1,
        "the shared frame is still ours"
    );
    Fake::frames().free(shared);
    assert_eq!(world.free_count(), world.total());
}

#[test]
#[should_panic]
fn mapping_outside_program_memory_is_a_bug() {
    let _world = World::new(8);
    let _ = Space::new().unwrap().map(USER_END, Kind::Data, |_| {});
}

#[derive(Debug, Clone)]
enum Op {
    Map(usize, u8),
    Share(usize),
    Unmap(usize),
    Read(usize, usize),
    Limit(usize),
}

/// Few enough pages that they share tables, and some far apart that do not.
fn page() -> impl Strategy<Value = usize> {
    prop_oneof![
        0..8usize,
        (0..4usize).prop_map(|n| n << 18),
        (0..4usize).prop_map(|n| n << 9)
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (page(), 1..255u8).prop_map(|(p, v)| Op::Map(p, v)),
        2 => page().prop_map(Op::Share),
        2 => page().prop_map(Op::Unmap),
        4 => (page(), 0..2 * PAGE).prop_map(|(p, n)| Op::Read(p, n)),
        1 => (1..40usize).prop_map(Op::Limit),
    ]
}

proptest! {
    /// Against a model of what is mapped and what it holds: reads agree, the
    /// frame count never passes the limit, frames are conserved, and dropping
    /// the space gives every one back.
    #[test]
    fn a_space_matches_a_model(ops in prop::collection::vec(op(), 0..120), frames in 8..80usize) {
        let world = World::with_pool(frames, 200);
        let mut space = Space::new().unwrap();
        let mut limit = usize::MAX;
        // Page number to its first byte; shared pages hold 0xee. The rest is 0.
        let mut model: BTreeMap<usize, u8> = BTreeMap::new();
        let shared: Frame = match Fake::frames().allocate::<Fake>() {
            Some(f) => f,
            None => return Ok(()),
        };
        // SAFETY: the frame is ours.
        unsafe { (crate::fake::host(shared.address()) as *mut u8).write(0xee) };
        for op in ops {
            match op {
                Op::Map(p, v) => {
                    let at = USER_BASE + p * PAGE;
                    let r = space.map(at, Kind::Data, |b| b[0] = v);
                    if r.is_some() {
                        prop_assert!(!model.contains_key(&p));
                        prop_assert!(space.frame_count() <= limit);
                        model.insert(p, v);
                    } else if !model.contains_key(&p) {
                        // Refused only for lack of room.
                        prop_assert!(space.frame_count() >= limit || world.free_count() == 0);
                    }
                }
                Op::Share(p) => {
                    if space.map_shared(USER_BASE + p * PAGE, shared.address(), Kind::ReadOnly).is_ok() {
                        prop_assert!(!model.contains_key(&p));
                        model.insert(p, 0xee);
                    }
                }
                Op::Unmap(p) => {
                    // Only shared pages are unmapped; an owned one stays.
                    if model.get(&p) == Some(&0xee) {
                        space.unmap(USER_BASE + p * PAGE);
                        model.remove(&p);
                    }
                }
                Op::Read(p, n) => {
                    let mut out = [0u8; 1];
                    let at = USER_BASE + p * PAGE + n;
                    let expect = model.get(&(at / PAGE - USER_BASE / PAGE)).copied();
                    let got = space.read(at, &mut out);
                    prop_assert_eq!(got, expect.is_some());
                    if let Some(v) = expect {
                        // Only the first byte of a page is written.
                        prop_assert_eq!(out[0], if n % PAGE == 0 { v } else { 0 });
                    }
                }
                Op::Limit(n) => { space.set_limit(n); limit = n; }
            }
            // The root and its tables are in the count; the limit only stops
            // growth, so it can be passed by lowering it.
            prop_assert!(space.frame_count() >= 1);
            // Tables are kernel frames, pages sandbox ones; with the shared
            // frame, every one of them is accounted for.
            prop_assert_eq!(
                world.free_count() + world.kernel_free_count() + space.frame_count() + 1,
                world.total() + world.kernel_total()
            );
        }
        drop(space);
        prop_assert_eq!(world.kernel_free_count(), world.kernel_total());
        prop_assert_eq!(world.free_count() + 1, world.total());
        Fake::frames().free(shared);
        prop_assert_eq!(world.free_count(), world.total());
    }
}

#[test]
fn reading_a_frame_another_core_is_writing_copies_without_a_reference() {
    let world = World::new(32);
    let shared = Fake::frames().allocate::<Fake>().unwrap();
    let address = crate::fake::host(shared.address());
    let mut space = Space::new().unwrap();
    space
        .map_shared(USER_BASE, shared.address(), Kind::Data)
        .unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut value = 0u8;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                value = value.wrapping_add(1);
                for k in 0..64 {
                    // SAFETY: inside the shared frame, which outlives the scope.
                    // A program on another core writes with plain stores, which
                    // the Rust model cannot express across the user boundary;
                    // here the stand-in writes atomically so the test itself
                    // has no data race.
                    let cell = unsafe { std::sync::atomic::AtomicU8::from_ptr((address + k) as *mut u8) };
                    cell.store(value, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        let mut out = [0u8; 64];
        for _ in 0..if cfg!(miri) { 50 } else { 2000 } {
            assert!(space.read(USER_BASE, &mut out));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
    });
    // Once the writer is done, what is read is what is there.
    // SAFETY: the writer has stopped; the frame is ours.
    unsafe { core::ptr::write_volatile((address + 5) as *mut u8, 0x42) };
    let mut out = [0u8; 8];
    assert!(space.read(USER_BASE + 2, &mut out));
    assert_eq!(out[3], 0x42);
    drop(space);
    Fake::frames().free(shared);
    assert_eq!(world.free_count(), world.total());
}
