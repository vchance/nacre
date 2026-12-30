//! The program's heap, so `Box`, `Vec`, `String` and the rest of `alloc` work.
//!
//! Memory comes from the kernel in memory objects, mapped one after another
//! from 256 GiB into program memory, or a random place (`aslr.rs`), up, each twice the size of the last, or as large as the
//! request that needs it: one object whatever the size, so a heap of any
//! size takes few of the program's capability slots (the 2 MiB an object
//! could have, and the 1 GiB the heap could reach, are gone: `docs/limits.md`
//! 4.4 step 4). What a program can have is what its budget pays for: the
//! pages, a page for every 512 of them for the object's tree, and the page
//! tables. Which bytes of it each allocation gets is `nacre_heap`.

use core::alloc::{GlobalAlloc, Layout};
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
        if state.blocks.end() == BASE {
            START.store(base, Relaxed);
            state.blocks = Blocks::new(base);
        }
    })
}
use nacre_heap::{Blocks, PAGE};

const FIRST_GROWTH: usize = 16;

struct State {
    growth: usize,
    blocks: Blocks,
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
    state: core::cell::UnsafeCell::new(State { growth: FIRST_GROWTH, blocks: Blocks::new(BASE) }),
};

/// How many bytes of heap are mapped.
pub fn mapped() -> usize {
    HEAP.with(|state| state.blocks.end() - START.load(Relaxed))
}

/// Maps at least `bytes` more of heap now, as one memory object, whatever
/// has been asked for so far: for a program that knows what it will need
/// and has few capability slots to spend on it (the heap otherwise grows by
/// an object at a time, each twice the last). `false` if the budget does
/// not pay for it; the heap then grows as it always does.
pub fn reserve(bytes: usize) -> bool {
    HEAP.with(|state| grow(&mut state.growth, &mut state.blocks, bytes))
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

/// Maps at least `bytes` more, in as few memory objects as it can.
fn grow(growth: &mut usize, blocks: &mut Blocks, bytes: usize) -> bool {
    let needed = bytes.div_ceil(PAGE);
    let mut pages = (*growth).max(needed);
    let fits = |pages: usize| pages <= (START.load(Relaxed) + ROOM - blocks.end()) / PAGE;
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
    if map(slot, Addr::fixed(blocks.end())).is_err() {
        // The budget paid for the pages and cannot pay for their page
        // tables: the pages go back.
        let _ = delete(slot);
        return false;
    }
    // SAFETY: just mapped there, writable, and nothing else is given these
    // addresses.
    unsafe { blocks.mapped(pages * PAGE) };
    *growth = growth.saturating_mul(2);
    true
}

// SAFETY: blocks are mapped, aligned as asked, at least as large as asked, and
// handed out once until freed.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.with(|state| {
            let growth = &mut state.growth;
            state.blocks.allocate(layout, &mut |blocks, bytes| grow(growth, blocks, bytes))
        })
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: the caller's: the block is this heap's, of this layout.
        self.with(|state| unsafe { state.blocks.free(block, layout) });
    }
}
