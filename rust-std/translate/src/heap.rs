//! `translate`'s own heap, in place of `std`'s: `talc`, which joins freed blocks and gives any size out of any free
//! block. The compiler needs about two thirds of the memory it needs with `std`'s, whose large blocks are whole pages
//! and whose small ones serve one size for good (docs/plan-rust-std.md, section 9). Every other program keeps `std`'s.
//!
//! Its memory is one run of addresses, grown by one memory object at a time, each twice the last or, where the budget
//! does not pay for that, half of it, down to what is needed; all out of the program's `--mem`, and none given back.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::UnsafeCell;
use std::io::Write;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use talc::{OomHandler, Span, Talc};

use crate::sys;

const PAGE: usize = 4096;
/// The first object's pages.
const FIRST_GROWTH: usize = 16;
/// The heap lies somewhere in the 512 MiB from here, and may grow as far as `ROOM` beyond, below where the input and the
/// output are mapped (sys.rs). A parent starts its mapping windows below 448 GiB (`loader::place`) and they may span up to
/// 64 GiB from there; what holds is that the windows in use are near their start (the furthest so far about 30 GiB in).
/// Should one reach here, MAP refuses and nothing is harmed.
const HEAP_AT: usize = 0x4000_0000_0000 + (480 << 30);
const ROOM: usize = 8 << 30;

/// What `talc` asks when no free block serves.
struct Grow {
    /// What `talc` holds, once it holds something.
    span: Span,
    /// Where the next object is mapped; 0 before the first.
    end: usize,
    growth: usize,
}

impl OomHandler for Grow {
    fn handle_oom(talc: &mut Talc<Self>, layout: Layout) -> Result<(), ()> {
        if talc.oom_handler.end == 0 {
            // From where the stack is, which the parent drew: a heap cannot be asked here.
            let on_the_stack = 0u8;
            talc.oom_handler.end = HEAP_AT + sys::shift_by((&raw const on_the_stack).cast(), 5);
        }
        let end = talc.oom_handler.end;
        // The block, its alignment and `talc`'s words about it; the first object holds `talc`'s lists too.
        let needed = layout.size().checked_add(layout.align() + 2 * PAGE).ok_or(())?.div_ceil(PAGE);
        let room = (HEAP_AT + ROOM - end.min(HEAP_AT + ROOM)) / PAGE;
        if needed > room {
            return Err(());
        }
        let mut pages = talc.oom_handler.growth.max(needed).min(room);
        while !sys::map_new(pages, end) {
            if pages == needed {
                return Err(());
            }
            pages = (pages / 2).max(needed);
        }
        talc.oom_handler.end = end + pages * PAGE;
        talc.oom_handler.growth = talc.oom_handler.growth.saturating_mul(2);
        let span = talc.oom_handler.span;
        // SAFETY: `pages` pages were just mapped at `end`, writable, right behind what `talc` has, and nothing else is
        // given these addresses.
        talc.oom_handler.span = unsafe {
            if span.is_empty() {
                talc.claim(Span::from_base_size(end as *mut u8, pages * PAGE))?
            } else {
                talc.extend(span, span.extend(0, pages * PAGE))
            }
        };
        Ok(())
    }
}

struct Heap {
    locked: AtomicBool,
    talc: UnsafeCell<Talc<Grow>>,
}

// SAFETY: `locked` gives one caller at a time the allocator, and it holds only its own memory.
unsafe impl Sync for Heap {}

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The most bytes of the heap asked for at once.
pub fn peak() -> usize {
    PEAK.load(Relaxed)
}

fn counted(bytes: usize) {
    let now = NOW.fetch_add(bytes, Relaxed) + bytes;
    PEAK.fetch_max(now, Relaxed);
}

/// Memory that runs out in the middle of the work: said in a sentence and ended with [`crate::NO_MEMORY`], where `std` would end the program
/// by a fault. Nothing here asks the heap for anything, and the lock is not held.
fn out_of_memory() -> ! {
    let said = b"translate: the memory ran out before the work was done: give it more (--mem), if the shell has it\n";
    let _ = std::io::stderr().write_all(said);
    // Into the output too, which the shell says: the translator has no console of its own when the shell runs it. Nothing is allocated.
    crate::sys::say("the memory ran out before the work was done");
    std::process::exit(crate::NO_MEMORY)
}

impl Heap {
    fn with<T>(&self, f: impl FnOnce(&mut Talc<Grow>) -> T) -> T {
        while self.locked.compare_exchange_weak(false, true, Acquire, Relaxed).is_err() {
            std::hint::spin_loop();
        }
        // SAFETY: the lock is held.
        let result = f(unsafe { &mut *self.talc.get() });
        self.locked.store(false, Release);
        result
    }
}

// SAFETY: blocks are `talc`'s, of the layout asked, and stay where they are until given back.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `GlobalAlloc`'s caller asks for no layout of size 0.
        let block = self.with(|talc| unsafe { talc.malloc(layout) });
        let Ok(block) = block else { out_of_memory() };
        counted(layout.size());
        block.as_ptr()
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Relaxed);
        if let Some(block) = NonNull::new(block) {
            // SAFETY: the caller's: the block is this heap's, of this layout.
            self.with(|talc| unsafe { talc.free(block, layout) });
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Some(old) = NonNull::new(block) else { return null_mut() };
        let grows = new_size > layout.size();
        // SAFETY: the caller's: the block is this heap's, of this layout, and `new_size` is not 0.
        let new = self.with(|talc| unsafe {
            if grows {
                talc.grow(old, layout, new_size)
            } else {
                talc.shrink(old, layout, new_size);
                Ok(old)
            }
        });
        let Ok(new) = new else { out_of_memory() };
        if grows {
            counted(new_size - layout.size());
        } else {
            NOW.fetch_sub(layout.size() - new_size, Relaxed);
        }
        new.as_ptr()
    }
}

#[global_allocator]
static HEAP: Heap = Heap {
    locked: AtomicBool::new(false),
    talc: UnsafeCell::new(Talc::new(Grow { span: Span::empty(), end: 0, growth: FIRST_GROWTH })),
};
