//! The machine's memory, from `nacre-core`, in two allocators. Sandbox memory
//! (what programs use) is every other frame of RAM. The kernel pool (page
//! tables, kernel objects) is a range of RAM reserved at boot, the **floor**,
//! which the kernel keeps mapped (`docs/no-direct-map.md`); when it is empty
//! the kernel takes a frame of sandbox memory and maps it until it is freed
//! (`linear`, `docs/limits.md` section 3), so there is one account of memory,
//! the budgets'. The bitmaps of both lie in RAM after the pool, sized at boot
//! for the machine's memory (both cover all of RAM), so nothing here has a
//! fixed limit on it: what RAM can be used is what page table entries can
//! name (`arch::PHYSICAL_LIMIT`) and the kernel's linear layout can reach
//! (`MAPPABLE`), and the pool and bitmaps must lie where the kernel can map
//! them.

use core::sync::atomic::AtomicBool;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::arch::Arch;
use nacre_core::frames::{Class, Cursor, Extents, FrameAllocator, Planner, Reservation};

use crate::arch;
use crate::machine::Hw;

#[cfg(feature = "memory-test")]
pub use nacre_core::frames::Frame;

pub static ALLOCATOR: FrameAllocator = FrameAllocator::new(Class::Sandbox);
pub static KERNEL: FrameAllocator = FrameAllocator::new(Class::Kernel);

/// The kernel's linear layout reaches physical addresses below this: from
/// `DIRECT` to the window, which takes the last 512 GiB of the address space.
pub const MAPPABLE: usize = crate::percore::BASE - arch::DIRECT;

/// The highest physical address the allocators cover.
pub const LIMIT: usize = if arch::PHYSICAL_LIMIT < MAPPABLE {
    arch::PHYSICAL_LIMIT
} else {
    MAPPABLE
};

/// What each core but the first takes from the pool at boot: its stacks, its
/// counters and queues, and the tables that map them, and some to spare.
const PER_CORE: usize = 256 * 1024;

static POOL_START: AtomicUsize = AtomicUsize::new(0);
static POOL_END: AtomicUsize = AtomicUsize::new(0);
static BITMAPS_END: AtomicUsize = AtomicUsize::new(0);

/// Chooses where the kernel pool and the bitmaps go, from the ranges of RAM
/// nobody uses, which `unused` passes to what it is given, and records it.
/// Before `init`, and before the tables that map them are built.
/// `cores` is how many the machine says it has, or 1 if it does not say: the
/// pool is made that much larger (`percore`).
pub fn reserve(
    cores: usize,
    unused: impl FnOnce(&mut dyn FnMut(usize, usize)),
) -> Reservation {
    let mut planner = Planner::new();
    unused(&mut |start, end| planner.see(start, end.min(LIMIT), MAPPABLE));
    let reservation = planner.choose(cores.saturating_sub(1).saturating_mul(PER_CORE));
    POOL_START.store(reservation.pool_start, Relaxed);
    POOL_END.store(reservation.pool_end, Relaxed);
    BITMAPS_END.store(reservation.end, Relaxed);
    reservation
}

/// What `reserve` chose; all zeroes before it.
pub fn reservation() -> Reservation {
    Reservation {
        pool_start: POOL_START.load(Relaxed),
        pool_end: POOL_END.load(Relaxed),
        end: BITMAPS_END.load(Relaxed),
    }
}

/// The kernel pool, `start..end` by physical address; empty before `reserve`.
pub fn pool() -> (usize, usize) {
    let reservation = reservation();
    (reservation.pool_start, reservation.pool_end)
}

/// Gives both allocators their bitmaps and the free memory, once, with the
/// kernel's own tables in use.
pub fn init() {
    static DONE: AtomicBool = AtomicBool::new(false);
    assert!(!DONE.swap(true, Relaxed), "the allocators were set up twice");
    let reservation = reservation();
    let mut ram = Extents::new();
    arch::free_ram(|start, end| ram.add(start, end.min(LIMIT)));
    // The kernel's bitmap covers all RAM, and has a tag a frame.
    let words = ram.words() * 2 + ram.tag_words();
    assert!(
        reservation.pool_end + words * 8 <= reservation.end,
        "the bitmaps do not fit what was reserved for them"
    );
    // SAFETY: `reserve` took `pool_end..end` from RAM nobody uses, and the
    // kernel's tables map it writable there; neither allocator is given it, and
    // this runs once, so the slice is the only way to it. It is page aligned,
    // and any bits are a valid `AtomicU64`.
    let storage: &'static [AtomicU64] = unsafe {
        core::slice::from_raw_parts(Hw::linear(reservation.pool_end) as *const AtomicU64, words)
    };
    let (ram_words, pool_words) = storage.split_at(ram.words());
    ALLOCATOR.install(&ram, ram_words);
    KERNEL.install(&ram, pool_words);
    KERNEL.add(reservation.pool_start, reservation.pool_end);
    arch::free_memory(add);
    // After the floor has frames: a table for every 2 MiB of RAM the kernel
    // may later map a frame of.
    crate::linear::prepare();
}

fn add(start: usize, end: usize) {
    ALLOCATOR.add(start, end.min(LIMIT));
}

/// Gives each of `cores` cores its cursor in each allocator
/// (`nacre_core::frames`), once their numbers can be read.
pub fn set_cursors(cores: usize) {
    ALLOCATOR.set_cursors(crate::percore::slice(cores, |_| Cursor::new()));
    KERNEL.set_cursors(crate::percore::slice(cores, |_| Cursor::new()));
}

pub fn free_count() -> usize {
    ALLOCATOR.free_count()
}

/// Only the memory test takes frames directly.
#[cfg(feature = "memory-test")]
pub fn allocate() -> Option<Frame> {
    ALLOCATOR.allocate::<Hw>()
}

#[cfg(feature = "memory-test")]
pub fn free(frame: Frame) {
    ALLOCATOR.free(frame);
}
