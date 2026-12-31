//! The heap of `rt/src/heap.rs`, for `std`: the same free lists
//! (`rt/src/blocks.rs`), grown by one memory object at a time, each twice the
//! last, paid for by the program's budget.

use crate::alloc::Layout;
use crate::cell::UnsafeCell;
use crate::sync::atomic::AtomicBool;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sys::pal::abi;
use crate::sys::pal::blocks::{Blocks, PAGE};
use crate::sys::pal::sys::{HEAP, syscall};

const FIRST_GROWTH: usize = 16;
/// The addresses kept for the heap (`loader::place::HEAP_MOST`).
const ROOM: usize = 128 << 30;

struct State {
    growth: usize,
    /// The next capability slot to try, from the top down, as `rt/src/slots.rs`
    /// hands them out: what a parent gave is at the bottom.
    slot: u64,
    blocks: Option<Blocks>,
}

struct Heap {
    locked: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `locked` gives one caller at a time the state.
unsafe impl Sync for Heap {}

static STATE: Heap = Heap {
    locked: AtomicBool::new(false),
    state: UnsafeCell::new(State { growth: FIRST_GROWTH, slot: abi::PRINT_SLOT as u64, blocks: None }),
};

fn with<T>(f: impl FnOnce(&mut usize, &mut u64, &mut Blocks) -> T) -> T {
    while STATE.locked.compare_exchange_weak(false, true, Acquire, Acquire).is_err() {
        crate::hint::spin_loop();
    }
    // SAFETY: the lock is held.
    let state = unsafe { &mut *STATE.state.get() };
    let blocks = state.blocks.get_or_insert_with(|| Blocks::new(HEAP.load(Relaxed)));
    let result = f(&mut state.growth, &mut state.slot, blocks);
    STATE.locked.store(false, Release);
    result
}

/// A new memory object of `pages` pages, in the next free slot.
fn allocate(next: &mut u64, pages: usize) -> Option<u64> {
    let mut slot = *next;
    while slot > 0 {
        slot -= 1;
        if slot == abi::BUDGET_SLOT as u64 {
            continue;
        }
        let args = [abi::BUDGET_SLOT as u64, pages as u64, slot, 0, 0, 0, 0, 0];
        // SAFETY: makes an object and maps nothing.
        match unsafe { syscall(abi::call::ALLOCATE, args) }[0] {
            abi::status::OK => {
                *next = slot;
                return Some(slot);
            }
            abi::status::OCCUPIED => {}
            _ => return None,
        }
    }
    None
}

fn grow(growth: &mut usize, next: &mut u64, blocks: &mut Blocks, bytes: usize) -> bool {
    let needed = bytes.div_ceil(PAGE);
    let mut pages = (*growth).max(needed);
    let fits = |pages: usize| pages <= (HEAP.load(Relaxed) + ROOM - blocks.end()) / PAGE;
    if !fits(needed) {
        return false;
    }
    if !fits(pages) {
        pages = needed;
    }
    let slot = match allocate(next, pages) {
        Some(slot) => slot,
        // Near the end of the budget, ask for only what is needed.
        None if pages > needed => {
            pages = needed;
            match allocate(next, pages) {
                Some(slot) => slot,
                None => return false,
            }
        }
        None => return false,
    };
    let args = [slot, blocks.end() as u64, 0, 0, 0, 0, 0, 0];
    // SAFETY: maps new memory above the heap's end, where nothing is.
    if unsafe { syscall(abi::call::MAP, args) }[0] != abi::status::OK {
        // The budget paid for the pages and cannot pay for their page tables:
        // the pages go back, and the slot is tried again.
        // SAFETY: the object is mapped nowhere.
        unsafe { syscall(abi::call::DELETE, [slot, 0, 0, 0, 0, 0, 0, 0]) };
        *next = slot + 1;
        return false;
    }
    // SAFETY: just mapped there, writable, and nothing else is given these
    // addresses.
    unsafe { blocks.mapped(pages * PAGE) };
    *growth = growth.saturating_mul(2);
    true
}

#[inline]
pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    with(|growth, next, blocks| blocks.allocate(layout, &mut |blocks, bytes| grow(growth, next, blocks, bytes)))
}

#[inline]
pub unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
    // SAFETY: the caller's; a block that was freed before is not zero.
    let block = unsafe { alloc(layout) };
    if !block.is_null() {
        // SAFETY: `layout.size()` bytes were just allocated there.
        unsafe { block.write_bytes(0, layout.size()) };
    }
    block
}

#[inline]
pub unsafe fn dealloc(block: *mut u8, layout: Layout) {
    // SAFETY: the caller's: the block is this heap's, of this layout.
    with(|_, _, blocks| unsafe { blocks.free(block, layout) });
}

#[inline]
pub unsafe fn realloc(block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    // SAFETY: the caller's.
    unsafe { super::realloc_fallback(block, layout, new_size) }
}
