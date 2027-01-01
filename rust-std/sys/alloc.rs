//! The heap of `rt/src/heap.rs`, for `std`: the same free lists
//! (`rt/src/blocks.rs`), grown by one memory object at a time, each twice the
//! last, paid for by the program's budget.

use crate::alloc::Layout;
use crate::cell::UnsafeCell;
use crate::sync::atomic::AtomicBool;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sys::pal::abi;
use crate::sys::pal::blocks::{Blocks, PAGE, largest_object};
use crate::sys::pal::rt::{self, check};
use crate::sys::pal::slots;
use crate::sys::pal::sys::{HEAP, syscall};

const FIRST_GROWTH: usize = 16;
/// The addresses kept for the heap (`loader::place::HEAP_MOST`).
const ROOM: usize = 128 << 30;

struct State {
    growth: usize,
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
    state: UnsafeCell::new(State { growth: FIRST_GROWTH, blocks: None }),
};

fn with<T>(f: impl FnOnce(&mut usize, &mut Blocks) -> T) -> T {
    while STATE.locked.compare_exchange_weak(false, true, Acquire, Acquire).is_err() {
        crate::hint::spin_loop();
    }
    // SAFETY: the lock is held.
    let state = unsafe { &mut *STATE.state.get() };
    let blocks = state.blocks.get_or_insert_with(|| Blocks::new(HEAP.load(Relaxed)));
    let result = f(&mut state.growth, blocks);
    STATE.locked.store(false, Release);
    result
}

/// A new memory object of `pages` pages, in a free slot of the table (`rt/src/slots.rs`, which the
/// file layer takes its slots from too, so that the two never hand out one slot twice).
fn allocate(pages: usize) -> Option<u64> {
    slots::placed(|slot| {
        let args = [abi::BUDGET_SLOT as u64, pages as u64, slot, 0, 0, 0, 0, 0];
        // SAFETY: makes an object and maps nothing.
        check(unsafe { syscall(abi::call::ALLOCATE, args) }[0])
    })
    .ok()
}

/// As `rt/src/heap.rs`: one object, twice the last, or half of that and half
/// again where the budget does not pay for so large a one
/// (`blocks::largest_object`).
fn grow(growth: &mut usize, blocks: &mut Blocks, bytes: usize) -> bool {
    let needed = bytes.div_ceil(PAGE);
    let end = blocks.end();
    let room = (HEAP.load(Relaxed) + ROOM - end) / PAGE;
    let taken = largest_object(*growth, needed, room, |pages| {
        let Some(slot) = allocate(pages) else { return false };
        let args = [slot, end as u64, 0, 0, 0, 0, 0, 0];
        // SAFETY: maps new memory above the heap's end, where nothing is.
        if unsafe { syscall(abi::call::MAP, args) }[0] != abi::status::OK {
            // The budget paid for the pages and cannot pay for their page
            // tables: the pages go back, and the slot is free again.
            let _ = rt::delete(slot);
            return false;
        }
        true
    });
    let Some(pages) = taken else { return false };
    // SAFETY: just mapped there, writable, and nothing else is given these
    // addresses.
    unsafe { blocks.mapped(pages * PAGE) };
    *growth = growth.saturating_mul(2);
    true
}

#[inline]
pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    with(|growth, blocks| blocks.allocate(layout, &mut |blocks, bytes| grow(growth, blocks, bytes)))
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
    with(|_, blocks| unsafe { blocks.free(block, layout) });
}

#[inline]
pub unsafe fn realloc(block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    // SAFETY: the caller's.
    unsafe { super::realloc_fallback(block, layout, new_size) }
}
