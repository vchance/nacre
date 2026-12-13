//! Hands out free 4 KiB frames of physical memory, zeroed. One bit per frame,
//! set while it is free; everything starts out as not free.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::mm::PAGE;

/// Memory at or above this address is not used.
pub const LIMIT: usize = 8 << 30;

static FREE: [AtomicU64; LIMIT / PAGE / 64] = [const { AtomicU64::new(0) }; LIMIT / PAGE / 64];
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// No word of `FREE` below this one has a bit set, so searches start here.
/// Exact on one core only; revisit before starting a second.
static FIRST: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Sole ownership of one frame. Not `Copy`, so it can only be freed once.
pub struct Frame(usize);

impl Frame {
    pub fn address(&self) -> usize {
        self.0
    }
}

fn mark_free(address: usize) {
    let index = address / PAGE;
    let bit = 1 << (index % 64);
    let old = FREE[index / 64].fetch_or(bit, Relaxed);
    assert!(old & bit == 0, "frame freed twice: {address:#x}");
    COUNT.fetch_add(1, Relaxed);
    FIRST.fetch_min(index / 64, Relaxed);
}

/// Adds the whole frames inside `start..end`. Only for memory that is mapped as
/// writable data and that nothing else uses; page 0 is skipped.
pub fn add(start: usize, end: usize) {
    let mut address = start.max(PAGE).next_multiple_of(PAGE);
    while address + PAGE <= end.min(LIMIT) {
        mark_free(address);
        address += PAGE;
    }
}

pub fn free_count() -> usize {
    COUNT.load(Relaxed)
}

pub fn allocate() -> Option<Frame> {
    for (word, bits) in FREE.iter().enumerate().skip(FIRST.load(Relaxed)) {
        let mut value = bits.load(Relaxed);
        while value != 0 {
            let bit = value.trailing_zeros() as usize;
            let old = bits.fetch_and(!(1 << bit), Relaxed);
            if old & (1 << bit) != 0 {
                COUNT.fetch_sub(1, Relaxed);
                FIRST.store(word, Relaxed);
                let address = (word * 64 + bit) * PAGE;
                // So that nothing leaks from one owner to the next.
                // SAFETY: the frame was free, so nothing refers to it, and
                // `add` only accepts identity mapped, writable memory.
                unsafe { core::ptr::write_bytes(crate::mm::virt(address) as *mut u8, 0, PAGE) };
                return Some(Frame(address));
            }
            value = old;
        }
    }
    None
}

pub fn free(frame: Frame) {
    mark_free(frame.0);
}

/// Up to `PageList::MAX` frames, whose addresses are listed in one more frame.
/// Owns them all, and frees them when dropped.
pub struct PageList {
    list: Frame,
    count: usize,
}

impl PageList {
    pub const MAX: usize = PAGE / 8;

    /// `count` zeroed frames, or `None`, with nothing kept, if memory runs out.
    pub fn allocate(count: usize) -> Option<Self> {
        assert!(count <= Self::MAX);
        let mut pages = PageList {
            list: allocate()?,
            count: 0,
        };
        while pages.count < count {
            let frame = allocate()?;
            // SAFETY: the list frame is the kernel's own, identity mapped, and
            // `count` stays within it.
            unsafe {
                (crate::mm::virt(pages.list.0) as *mut usize)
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

    pub fn address(&self, index: usize) -> usize {
        assert!(index < self.count);
        // SAFETY: as in `allocate`; entries below `count` are written.
        unsafe {
            (crate::mm::virt(self.list.0) as *const usize)
                .add(index)
                .read()
        }
    }
}

impl Drop for PageList {
    fn drop(&mut self) {
        for index in 0..self.count {
            free(Frame(self.address(index)));
        }
        free(Frame(self.list.0));
    }
}
