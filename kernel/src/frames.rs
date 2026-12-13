//! The machine's free memory, from `nacre-core`: one bit per frame, up to
//! `LIMIT`.

use core::sync::atomic::AtomicU64;

use nacre_core::frames::FrameAllocator;
use nacre_core::mm::PAGE;

#[cfg(feature = "memory-test")]
use crate::machine::Hw;

#[cfg(feature = "memory-test")]
pub use nacre_core::frames::Frame;

/// Memory at or above this address is not used.
pub const LIMIT: usize = 8 << 30;

static FREE: [AtomicU64; LIMIT / PAGE / 64] = [const { AtomicU64::new(0) }; LIMIT / PAGE / 64];
pub static ALLOCATOR: FrameAllocator = FrameAllocator::new(&FREE);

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
