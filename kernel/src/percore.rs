//! Memory for what there is one of per core, taken at boot from the kernel
//! pool once the number of cores is known, and kept for ever: stacks, with
//! unmapped pages below them, and the tables of per-core state.
//!
//! It has its own region of the kernel's addresses, mapped a page at a time,
//! so that the memory need not be contiguous and a guard page is only an
//! address that is never mapped. Only the pool's frames are ever mapped here
//! (`docs/no-direct-map.md`).
//!
//! Only core 0 takes memory here, and only before the programs start.

use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nacre_core::arch::Arch;
use nacre_core::metrics::CoreCounters;

use crate::arch::{self, paging};
use crate::frames::KERNEL;
use crate::machine::Hw;
use crate::mm::{Kind, PAGE};

/// The root entry below the window's: 512 GiB, far more than boot ever takes.
pub const BASE: usize = arch::DIRECT + (254 << 39);

static NEXT: AtomicUsize = AtomicUsize::new(BASE);

/// A zeroed frame of the pool, by its physical address.
fn frame() -> usize {
    let frame = KERNEL
        .allocate::<Hw>()
        .expect("the kernel pool is too small for this many cores");
    let physical = frame.address();
    // SAFETY: the pool is mapped, and the frame is the caller's alone. `Frame`
    // does not free on drop: the memory is kept for ever.
    unsafe { core::ptr::write_bytes(Hw::linear(physical) as *mut u8, 0, PAGE) };
    physical
}

/// The entry for `at` in the kernel's table `level` levels below the root
/// (0 to 3), making the tables on the way.
fn entry(at: usize, level: usize) -> *mut u64 {
    let mut table = paging::kernel_root();
    for depth in 0..=level {
        let index = (at >> (39 - 9 * depth)) & 511;
        let slot = (Hw::linear(table) as *mut u64).wrapping_add(index);
        if depth == level {
            return slot;
        }
        // SAFETY: `slot` is in one of the kernel's tables, which the linear
        // layout maps, and only core 0 writes them, at boot.
        let found = unsafe { slot.read_volatile() };
        table = if found == 0 {
            let next = frame();
            // SAFETY: as above.
            unsafe { slot.write_volatile(<Hw as Arch>::table_entry(next)) };
            next
        } else {
            assert!(!<Hw as Arch>::is_block(found), "overlapping mappings");
            <Hw as Arch>::table_address(found)
        };
    }
    unreachable!("level is at most 3")
}

/// Maps the table at physical address `table` into the kernel's tables as the
/// level-1 table (of 4 KiB pages) for the 2 MiB from `at`.
pub fn link(at: usize, table: usize) {
    let slot = entry(at, 2);
    // SAFETY: as in `entry`; the slot is empty, so nothing is cached for it.
    unsafe {
        assert!(slot.read_volatile() == 0, "linked twice");
        slot.write_volatile(<Hw as Arch>::table_entry(table));
    }
    paging::publish_tables();
    paging::window_published();
}

/// `bytes` of zeroed memory, page aligned, with an unmapped page below it.
pub fn pages(bytes: usize) -> *mut u8 {
    let length = bytes.max(1).next_multiple_of(PAGE);
    // The guard page first.
    let start = NEXT.fetch_add(PAGE + length, Relaxed) + PAGE;
    for at in (start..start + length).step_by(PAGE) {
        let physical = frame();
        let slot = entry(at, 3);
        // SAFETY: as in `entry`; nothing was mapped here before.
        unsafe { slot.write_volatile(<Hw as Arch>::leaf_entry(physical, Kind::Data, false)) };
    }
    paging::publish_tables();
    // This core's walks see the new entries before the memory is used.
    paging::window_published();
    start as *mut u8
}

/// A stack of `bytes`, guarded: the address of its top.
pub fn stack(bytes: usize) -> usize {
    pages(bytes) as usize + bytes.next_multiple_of(PAGE)
}

/// `len` of `make`'s values, for ever.
pub fn slice<T>(len: usize, mut make: impl FnMut(usize) -> T) -> &'static [T] {
    const { assert!(align_of::<T>() <= PAGE) };
    let first = pages(len * size_of::<T>()).cast::<T>();
    for i in 0..len {
        // SAFETY: the memory is fresh, aligned to a page, and long enough.
        unsafe { first.add(i).write(make(i)) };
    }
    // SAFETY: all `len` were written, and the memory is never given back.
    unsafe { core::slice::from_raw_parts(first, len) }
}

/// `len` values of all zero bytes, for ever, without building one on the
/// stack.
///
/// # Safety
/// All zero bytes must be a valid `T`.
pub unsafe fn zeroed<T>(len: usize) -> &'static [T] {
    const { assert!(align_of::<T>() <= PAGE) };
    let first = pages(len * size_of::<T>()).cast::<T>();
    // SAFETY: fresh zeroed memory, aligned and long enough, which the caller
    // says is a valid `T`, and never given back.
    unsafe { core::slice::from_raw_parts(first, len) }
}

/// What each of `cores` cores counts for the scheduler, nothing counted yet.
pub fn counters(cores: usize) -> &'static [CoreCounters] {
    // SAFETY: the counters are plain integers, for which zero is nothing
    // counted.
    unsafe { zeroed(cores) }
}

/// The physical address of memory from this region.
pub fn physical(at: usize) -> usize {
    let slot = entry(at, 3);
    // SAFETY: as in `entry`.
    <Hw as Arch>::table_address(unsafe { slot.read_volatile() }) + at % PAGE
}
