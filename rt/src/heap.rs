//! The program's heap, so `Box`, `Vec`, `String` and the rest of `alloc` work.
//!
//! Memory comes from the kernel in memory objects, mapped one after another
//! from 256 GiB into program memory, or a random place (`aslr.rs`), up, each twice the size of the last, or as large as the
//! request that needs it: one object whatever the size, so a heap of any
//! size takes few of the program's capability slots (the 2 MiB an object
//! could have, and the 1 GiB the heap could reach, are gone: `docs/limits.md`
//! 4.4 step 4). What a program can have is what its budget pays for: the
//! pages, a page for every 512 of them for the object's tree, and the page
//! tables. Small blocks,
//! up to 2 KiB, come in power-of-two size classes with a free list each.
//! Larger ones are whole pages, reused first fit from a list in address order;
//! free neighbours in it are merged, so that a program that runs for long does
//! not cut its free pages into pieces too small to use again. Small blocks are
//! not merged.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};

use crate::mapping::Addr;
use crate::{allocate, delete, map};

/// Where the heap of a program that is not placed starts: 256 GiB into
/// program memory, clear of its image at the bottom, its stack below 1 GiB and
/// its mapping windows from 384 GiB up (`mapping.rs`).
// A host test builds this file too (`files/tests/memory.rs`), where that
// address is not one a program may map.
const BASE: usize = if cfg!(target_os = "none") { 0x4040_0000_0000 } else { 0x0600_0000_0000 };
/// The addresses kept for it, not a limit on memory: 128 GiB.
const ROOM: usize = loader::place::HEAP_MOST as usize;
/// Where the heap starts: `BASE`, or where this program's parent said
/// (`aslr.rs`).
static START: AtomicUsize = AtomicUsize::new(BASE);

/// Starts the heap at `base` instead, before anything is allocated.
pub(crate) fn set_base(base: usize) {
    HEAP.with(|state| {
        if state.end == BASE {
            START.store(base, Relaxed);
            state.next = base;
            state.end = base;
        }
    })
}
const PAGE: usize = 4096;
/// The largest small block; larger ones are whole pages.
const SMALL: usize = 2048;
/// 16, 32, ... 2048 bytes.
const CLASSES: usize = 8;
const FIRST_GROWTH: usize = 16;

struct Large {
    next: *mut Large,
    pages: usize,
}

struct State {
    /// Everything below is handed out or in a free list.
    next: usize,
    /// Everything below is mapped.
    end: usize,
    growth: usize,
    small: [*mut usize; CLASSES],
    large: *mut Large,
}

pub struct Heap {
    locked: AtomicBool,
    state: core::cell::UnsafeCell<State>,
}

// SAFETY: `locked` gives one caller at a time the state.
unsafe impl Sync for Heap {}

#[global_allocator]
static HEAP: Heap = Heap {
    locked: AtomicBool::new(false),
    state: core::cell::UnsafeCell::new(State {
        next: BASE,
        end: BASE,
        growth: FIRST_GROWTH,
        small: [null_mut(); CLASSES],
        large: null_mut(),
    }),
};

/// How many bytes of heap are mapped.
pub fn mapped() -> usize {
    HEAP.with(|state| state.end - START.load(Relaxed))
}

/// Maps at least `bytes` more of heap now, as one memory object, whatever
/// has been asked for so far: for a program that knows what it will need
/// and has few capability slots to spend on it (the heap otherwise grows by
/// an object at a time, each twice the last). `false` if the budget does
/// not pay for it; the heap then grows as it always does.
pub fn reserve(bytes: usize) -> bool {
    HEAP.with(|state| state.grow(bytes))
}

impl Heap {
    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        while self
            .locked
            .compare_exchange_weak(false, true, Acquire, Acquire)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held.
        let result = f(unsafe { &mut *self.state.get() });
        self.locked.store(false, Release);
        result
    }
}

/// The size class for a small block, or `None` for a large one.
fn class(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(16);
    (size <= SMALL).then(|| size.next_power_of_two().trailing_zeros() as usize - 4)
}

fn pages(layout: Layout) -> usize {
    layout.size().max(1).div_ceil(PAGE)
}

impl State {
    /// Maps at least `bytes` more, in as few memory objects as it can.
    fn grow(&mut self, bytes: usize) -> bool {
        let needed = bytes.div_ceil(PAGE);
        let mut pages = self.growth.max(needed);
        let fits = |pages: usize| pages <= (START.load(Relaxed) + ROOM - self.end) / PAGE;
        if !fits(needed) {
            return false;
        }
        if !fits(pages) {
            pages = needed;
        }
        let slot = match allocate(pages) {
            Ok(slot) => slot,
            // Near the end of the budget, ask for only what is needed.
            Err(_) if pages > needed => {
                pages = needed;
                match allocate(pages) {
                    Ok(slot) => slot,
                    Err(_) => return false,
                }
            }
            Err(_) => return false,
        };
        if map(slot, Addr::fixed(self.end)).is_err() {
            // The budget paid for the pages and cannot pay for their page
            // tables: the pages go back.
            let _ = delete(slot);
            return false;
        }
        self.end += pages * PAGE;
        self.growth = self.growth.saturating_mul(2);
        true
    }

    /// Takes `bytes` at `align` from the unused end of the heap.
    fn carve(&mut self, bytes: usize, align: usize) -> *mut u8 {
        let start = self.next.next_multiple_of(align);
        let end = start + bytes;
        if end > self.end && !self.grow(end - self.end) {
            return null_mut();
        }
        self.next = end;
        start as *mut u8
    }

    fn allocate(&mut self, layout: Layout) -> *mut u8 {
        if let Some(class) = class(layout) {
            let head = self.small[class];
            if head.is_null() {
                let size = 16 << class;
                return self.carve(size, size);
            }
            // SAFETY: free small blocks hold the next one's address.
            self.small[class] = unsafe { *head } as *mut usize;
            return head as *mut u8;
        }
        let pages = pages(layout);
        let mut link: *mut *mut Large = &mut self.large;
        // SAFETY: free large blocks hold a `Large`, linked from `self.large`.
        unsafe {
            while !(*link).is_null() {
                let block = *link;
                if (*block).pages >= pages && (block as usize) % layout.align() == 0 {
                    let rest = (*block).pages - pages;
                    // What is left over takes the block's place in the list.
                    *link = if rest > 0 {
                        let tail = (block as usize + pages * PAGE) as *mut Large;
                        tail.write(Large {
                            next: (*block).next,
                            pages: rest,
                        });
                        tail
                    } else {
                        (*block).next
                    };
                    return block as *mut u8;
                }
                link = &raw mut (*block).next;
            }
        }
        self.carve(pages * PAGE, layout.align().max(PAGE))
    }

    fn free(&mut self, block: *mut u8, layout: Layout) {
        if let Some(class) = class(layout) {
            // SAFETY: the block is at least 16 bytes and ours again.
            unsafe { (block as *mut usize).write(self.small[class] as usize) };
            self.small[class] = block as *mut usize;
        } else {
            let block = block as *mut Large;
            let mut pages = pages(layout);
            // SAFETY: the block is whole pages and ours again, and every free
            // large block holds a `Large`, linked in address order from
            // `self.large`.
            unsafe {
                let mut link: *mut *mut Large = &mut self.large;
                let mut before: *mut Large = null_mut();
                while !(*link).is_null() && *link < block {
                    before = *link;
                    link = &raw mut (*before).next;
                }
                let mut next = *link;
                if !next.is_null() && block as usize + pages * PAGE == next as usize {
                    pages += (*next).pages;
                    next = (*next).next;
                }
                if !before.is_null() && before as usize + (*before).pages * PAGE == block as usize {
                    (*before).pages += pages;
                    (*before).next = next;
                } else {
                    block.write(Large { next, pages });
                    *link = block;
                }
            }
        }
    }
}

// SAFETY: blocks are mapped, aligned as asked, at least as large as asked, and
// handed out once until freed.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.with(|state| state.allocate(layout))
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        self.with(|state| state.free(block, layout));
    }
}
