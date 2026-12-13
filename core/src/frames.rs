//! Hands out free 4 KiB frames of physical memory, zeroed. One bit per frame,
//! set while it is free; everything starts out as not free.

use core::marker::PhantomData;

use crate::arch::Arch;
use crate::mm::PAGE;
use crate::sync::atomic::Ordering::Relaxed;
use crate::sync::atomic::{AtomicU64, AtomicUsize};

/// Sole ownership of one frame. Not `Copy`, so it can only be freed once.
#[derive(Debug)]
pub struct Frame(usize);

impl Frame {
    pub fn address(&self) -> usize {
        self.0
    }
}

/// The bitmap and the counts. The bitmap is the caller's, so the kernel can put
/// one sized for the largest memory it supports in a static, and a test can
/// make a small one.
pub struct FrameAllocator {
    free: &'static [AtomicU64],
    count: AtomicUsize,
    /// No word of `free` below this one has a bit set, so searches start here.
    /// Exact on one core only; revisit before starting a second.
    first: AtomicUsize,
}

impl FrameAllocator {
    /// How many frames a bitmap of `words` words covers.
    pub const fn frames_in(words: usize) -> usize {
        words * 64
    }

    /// Everything starts out as not free. `free` must be all zero.
    #[cfg(not(loom))]
    pub const fn new(free: &'static [AtomicU64]) -> Self {
        FrameAllocator {
            free,
            count: AtomicUsize::new(0),
            first: AtomicUsize::new(usize::MAX),
        }
    }

    #[cfg(loom)]
    pub fn new(free: &'static [AtomicU64]) -> Self {
        FrameAllocator {
            free,
            count: AtomicUsize::new(0),
            first: AtomicUsize::new(usize::MAX),
        }
    }

    /// Memory at or above this address is not used.
    pub fn limit(&self) -> usize {
        self.free.len() * 64 * PAGE
    }

    fn mark_free(&self, address: usize) {
        let index = address / PAGE;
        let bit = 1 << (index % 64);
        let old = self.free[index / 64].fetch_or(bit, Relaxed);
        assert!(old & bit == 0, "frame freed twice: {address:#x}");
        self.count.fetch_add(1, Relaxed);
        self.first.fetch_min(index / 64, Relaxed);
    }

    /// Adds the whole frames inside `start..end`. Only for memory that is mapped as
    /// writable data and that nothing else uses; page 0 is skipped.
    pub fn add(&self, start: usize, end: usize) {
        let mut address = start.max(PAGE).next_multiple_of(PAGE);
        while address + PAGE <= end.min(self.limit()) {
            self.mark_free(address);
            address += PAGE;
        }
    }

    pub fn free_count(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// A zeroed frame, seen by the kernel through `A::virt`.
    pub fn allocate<A: Arch>(&self) -> Option<Frame> {
        for (word, bits) in self.free.iter().enumerate().skip(self.first.load(Relaxed)) {
            let mut value = bits.load(Relaxed);
            while value != 0 {
                let bit = value.trailing_zeros() as usize;
                let old = bits.fetch_and(!(1 << bit), Relaxed);
                if old & (1 << bit) != 0 {
                    self.count.fetch_sub(1, Relaxed);
                    self.first.store(word, Relaxed);
                    let address = (word * 64 + bit) * PAGE;
                    // So that nothing leaks from one owner to the next.
                    // SAFETY: the frame was free, so nothing refers to it, and
                    // `add` only accepts identity mapped, writable memory.
                    unsafe { core::ptr::write_bytes(A::virt(address) as *mut u8, 0, PAGE) };
                    return Some(Frame(address));
                }
                value = old;
            }
        }
        None
    }

    pub fn free(&self, frame: Frame) {
        self.mark_free(frame.0);
    }
}

/// Up to `PageList::MAX` frames, whose addresses are listed in one more frame.
/// Owns them all, and frees them when dropped.
pub struct PageList<A: Arch> {
    list: Frame,
    count: usize,
    machine: PhantomData<A>,
}

impl<A: Arch> PageList<A> {
    pub const MAX: usize = PAGE / 8;

    /// `count` zeroed frames, or `None`, with nothing kept, if memory runs out.
    pub fn allocate(count: usize) -> Option<Self> {
        assert!(count <= Self::MAX);
        let mut pages = PageList {
            list: A::frames().allocate::<A>()?,
            count: 0,
            machine: PhantomData,
        };
        while pages.count < count {
            let frame = A::frames().allocate::<A>()?;
            // SAFETY: the list frame is the kernel's own, identity mapped, and
            // `count` stays within it.
            unsafe {
                (A::virt(pages.list.0) as *mut usize)
                    .add(pages.count)
                    .write(frame.0)
            };
            pages.count += 1;
        }
        Some(pages)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn address(&self, index: usize) -> usize {
        assert!(index < self.count);
        // SAFETY: as in `allocate`; entries below `count` are written.
        unsafe { (A::virt(self.list.0) as *const usize).add(index).read() }
    }
}

impl<A: Arch> Drop for PageList<A> {
    fn drop(&mut self) {
        for index in 0..self.count {
            A::frames().free(Frame(self.address(index)));
        }
        A::frames().free(Frame(self.list.0));
    }
}
