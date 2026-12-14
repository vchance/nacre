//! The machine's memory, from `nacre-core`, in two allocators. Sandbox memory
//! (what programs use) is one bit per frame, up to `LIMIT`. The kernel pool
//! (page tables, kernel objects) is a fixed range of RAM reserved at boot,
//! which the kernel keeps mapped; `docs/no-direct-map.md`.

use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicU64, AtomicUsize};

use nacre_core::frames::{Class, FrameAllocator};
use nacre_core::mm::{BLOCK, PAGE};

#[cfg(feature = "memory-test")]
use crate::machine::Hw;

#[cfg(feature = "memory-test")]
pub use nacre_core::frames::Frame;

/// Memory at or above this address is not used.
pub const LIMIT: usize = 8 << 30;

static FREE: [AtomicU64; LIMIT / PAGE / 64] = [const { AtomicU64::new(0) }; LIMIT / PAGE / 64];
pub static ALLOCATOR: FrameAllocator = FrameAllocator::new(&FREE, Class::Sandbox);

/// The most the kernel pool may be: 256 MiB.
pub const POOL_MAX: usize = 256 << 20;
/// The least it may be: 4 MiB, unless the machine has less than 8 MiB free, and
/// then half of that.
pub const POOL_MIN: usize = 4 << 20;

static POOL_FREE: [AtomicU64; POOL_MAX / PAGE / 64] =
    [const { AtomicU64::new(0) }; POOL_MAX / PAGE / 64];
pub static KERNEL: FrameAllocator = FrameAllocator::new(&POOL_FREE, Class::Kernel);

static POOL_START: AtomicUsize = AtomicUsize::new(0);
static POOL_END: AtomicUsize = AtomicUsize::new(0);

/// Picks where the kernel pool goes, from the ranges of RAM nobody uses: a
/// sixteenth of them (the page tables of all the RAM take a 512th, and the
/// kernel's objects are charged to budgets), between `POOL_MIN` and
/// `POOL_MAX`, taken from the start of the largest range, aligned to 2 MiB so
/// it is mapped in blocks.
pub struct PoolChooser {
    total: usize,
    best: (usize, usize),
}

impl PoolChooser {
    pub const fn new() -> Self {
        PoolChooser {
            total: 0,
            best: (0, 0),
        }
    }

    /// One range of unused RAM, up to `LIMIT`.
    pub fn see(&mut self, start: usize, end: usize) {
        let end = end.min(LIMIT);
        if start >= end {
            return;
        }
        self.total += end - start;
        let (from, to) = (start.next_multiple_of(BLOCK), end & !(BLOCK - 1));
        if from < to && to - from > self.best.1 - self.best.0 {
            self.best = (from, to);
        }
    }

    /// The pool: `start..end`, physical. Panics if no range can hold one.
    pub fn choose(self) -> (usize, usize) {
        let want = (self.total / 16)
            .next_multiple_of(BLOCK)
            .clamp(POOL_MIN, POOL_MAX)
            .min((self.total / 2) & !(BLOCK - 1))
            .max(BLOCK);
        let (from, to) = self.best;
        assert!(to > from, "no 2 MiB of free memory for the kernel pool");
        (from, to.min(from + want))
    }
}

/// Records the pool, which `add_pool` will hand to the allocator.
pub fn set_pool((start, end): (usize, usize)) {
    POOL_START.store(start, Relaxed);
    POOL_END.store(end, Relaxed);
}

/// The kernel pool, `start..end` by physical address; empty before `set_pool`.
pub fn pool() -> (usize, usize) {
    (POOL_START.load(Relaxed), POOL_END.load(Relaxed))
}

/// Gives the allocator the pool, once.
pub fn add_pool() {
    let (start, end) = pool();
    KERNEL.set_base(start);
    KERNEL.add(start, end);
}

/// Takes the pool out of `start..end`, the unused RAM, and passes what is
/// left, in up to two pieces, to `add`.
pub fn without_pool(start: usize, end: usize, mut add: impl FnMut(usize, usize)) {
    let (pool_start, pool_end) = pool();
    if end <= pool_start || pool_end <= start {
        add(start, end);
        return;
    }
    if start < pool_start {
        add(start, pool_start);
    }
    if pool_end < end {
        add(pool_end, end);
    }
}

pub fn add(start: usize, end: usize) {
    ALLOCATOR.add(start, end);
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
