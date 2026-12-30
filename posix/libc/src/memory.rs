//! `malloc` and its relatives over the program's heap, which takes its memory
//! from the program's budget. Each block has its size in the 16 bytes before
//! it.

use alloc::alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc as resize};
use core::ptr::null_mut;

use crate::{error, __errno_location};

const HEADER: usize = 16;

fn layout(bytes: usize) -> Option<Layout> {
    Layout::from_size_align(bytes.checked_add(HEADER)?, HEADER).ok()
}

fn none() -> *mut u8 {
    // SAFETY: C's `errno`, and one thread.
    unsafe { *__errno_location() = error::ENOMEM };
    null_mut()
}

/// The block at `base`, of `bytes` bytes, as C is given it.
///
/// # Safety
///
/// `base` is null or a block of `layout(bytes)`.
unsafe fn give(base: *mut u8, bytes: usize) -> *mut u8 {
    if base.is_null() {
        return none();
    }
    // SAFETY: the block holds the header and then `bytes` bytes.
    unsafe {
        base.cast::<usize>().write(bytes);
        base.add(HEADER)
    }
}

/// The start and the size of a block that was given to C.
///
/// # Safety
///
/// `at` was given by one of these and not freed.
unsafe fn taken(at: *mut u8) -> (*mut u8, usize) {
    // SAFETY: the caller's.
    unsafe {
        let base = at.sub(HEADER);
        (base, base.cast::<usize>().read())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc(bytes: usize) -> *mut u8 {
    let Some(layout) = layout(bytes) else {
        return none();
    };
    // SAFETY: the layout is not of size 0: it holds the header.
    unsafe { give(alloc(layout), bytes) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut u8 {
    let Some((bytes, layout)) = count.checked_mul(size).and_then(|bytes| Some((bytes, layout(bytes)?))) else {
        return none();
    };
    // SAFETY: as `malloc`.
    unsafe { give(alloc_zeroed(layout), bytes) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(at: *mut u8) {
    if at.is_null() {
        return;
    }
    // SAFETY: C gives back what it was given, once.
    unsafe {
        let (base, bytes) = taken(at);
        dealloc(base, Layout::from_size_align_unchecked(bytes + HEADER, HEADER));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(at: *mut u8, bytes: usize) -> *mut u8 {
    // SAFETY: C's promises about `at`, as `free`.
    unsafe {
        if at.is_null() {
            return malloc(bytes);
        }
        if bytes == 0 {
            free(at);
            return null_mut();
        }
        let (Some(_), (base, old)) = (layout(bytes), taken(at)) else {
            return none();
        };
        let now = Layout::from_size_align_unchecked(old + HEADER, HEADER);
        give(resize(base, now, bytes + HEADER), bytes)
    }
}
