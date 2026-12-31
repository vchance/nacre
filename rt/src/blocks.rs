//! Which bytes of a program's heap each allocation gets. The memory itself is
//! mapped by the caller (`rt/src/heap.rs`), one run of addresses growing up.
//!
//! Small blocks, up to 2 KiB, come in power-of-two size classes with a free
//! list each, each block aligned to its size. Larger ones are whole pages,
//! reused first fit from a list in address order; free neighbours in it are
//! merged, so that a program that runs for long does not cut its free pages
//! into pieces too small to use again. Small blocks are taken a run of one
//! size at a time ([`RUN`]), and what aligning skips goes to the free lists of
//! the sizes that fit it, so the heap holds no byte that no allocation can
//! have. Small blocks are not merged, and serve their own size only from then
//! on: a program that holds many of one size, frees them and holds many of
//! another pays for both.
use core::alloc::Layout;
use core::ptr::null_mut;

/// A page, the unit of a large block.
pub const PAGE: usize = 4096;
/// The largest small block; larger ones are whole pages.
const SMALL: usize = 2048;
/// What is taken for a size's free list when it is empty: blocks of one size
/// lie together, so that aligning them skips nothing. A quarter of a page, so
/// that a program that holds little pays little for it (a block larger than
/// this is taken alone).
pub const RUN: usize = 1024;
/// The smallest.
const LEAST: usize = 16;
/// 16, 32, ... 2048 bytes.
const CLASSES: usize = 8;

struct Large {
    next: *mut Large,
    pages: usize,
}

/// The size of the next object the heap is mapped as: `first` pages, or
/// `needed` if that is more, and where `take` cannot map so many, half, half
/// again, and so on down to `needed`. None is over `room`. What `take` mapped,
/// or nothing.
///
/// Every object costs its program a capability slot, so near the end of a
/// budget the heap must take what is left in few large objects and not in one
/// for each request.
pub fn largest_object(first: usize, needed: usize, room: usize, mut take: impl FnMut(usize) -> bool) -> Option<usize> {
    if needed > room {
        return None;
    }
    let mut pages = first.max(needed);
    loop {
        if pages <= room && take(pages) {
            return Some(pages);
        }
        if pages == needed {
            return None;
        }
        pages = (pages / 2).max(needed);
    }
}

/// The heap's books: what is handed out, and what is free.
pub struct Blocks {
    /// Everything below is handed out or in a free list.
    next: usize,
    /// Everything below is mapped.
    end: usize,
    small: [*mut usize; CLASSES],
    large: *mut Large,
}

/// The size class for a small block, or `None` for a large one.
fn class(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(LEAST);
    (size <= SMALL).then(|| size.next_power_of_two().trailing_zeros() as usize - 4)
}

fn pages(layout: Layout) -> usize {
    layout.size().max(1).div_ceil(PAGE)
}

impl Blocks {
    /// An empty heap that will start at `base`, a page's address.
    pub const fn new(base: usize) -> Self {
        Self { next: base, end: base, small: [null_mut(); CLASSES], large: null_mut() }
    }

    /// Where the mapped bytes end.
    pub fn end(&self) -> usize {
        self.end
    }

    /// The bytes from the heap's start that were ever handed out or listed:
    /// what of the mapped memory is in use or was.
    pub fn used_to(&self) -> usize {
        self.next
    }

    /// The caller has mapped `bytes` more at [`Self::end`].
    ///
    /// # Safety
    /// They are mapped writable, and nothing else uses them while the heap
    /// does.
    pub unsafe fn mapped(&mut self, bytes: usize) {
        self.end += bytes;
    }

    /// A block for `layout`, or null. `grow` is asked for at least so many
    /// bytes more when there is no room, and says whether it has called
    /// [`Self::mapped`] with them.
    ///
    /// The address is as `layout` aligns it, above a page too: it is the
    /// address that is aligned, wherever the heap starts.
    pub fn allocate(&mut self, layout: Layout, grow: &mut impl FnMut(&mut Self, usize) -> bool) -> *mut u8 {
        if let Some(class) = class(layout) {
            let head = self.small[class];
            if head.is_null() {
                let size = LEAST << class;
                let run = size.max(RUN);
                let first = self.carve(run, run, grow);
                if first.is_null() {
                    // No room for a run: one block, if there is that.
                    return self.carve(size, size, grow);
                }
                for n in (1..run / size).rev() {
                    self.push(class, (first as usize + n * size) as *mut u8);
                }
                return first;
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
                if (*block).pages >= pages && (block as usize).is_multiple_of(layout.align()) {
                    let rest = (*block).pages - pages;
                    // What is left over takes the block's place in the list.
                    *link = if rest > 0 {
                        let tail = (block as usize + pages * PAGE) as *mut Large;
                        tail.write(Large { next: (*block).next, pages: rest });
                        tail
                    } else {
                        (*block).next
                    };
                    return block as *mut u8;
                }
                link = &raw mut (*block).next;
            }
        }
        self.carve(pages * PAGE, layout.align().max(PAGE), grow)
    }

    /// Takes `bytes` at `align` from the unused end of the heap.
    fn carve(&mut self, bytes: usize, align: usize, grow: &mut impl FnMut(&mut Self, usize) -> bool) -> *mut u8 {
        let Some(start) = self.next.checked_next_multiple_of(align) else { return null_mut() };
        let Some(end) = start.checked_add(bytes) else { return null_mut() };
        if end > self.end && !grow(self, end - self.end) {
            return null_mut();
        }
        if end > self.end {
            return null_mut();
        }
        self.list(self.next, start);
        self.next = end;
        start as *mut u8
    }

    /// Lists the unused bytes from `from` to `to`, mapped and in no block, as
    /// free small blocks, each the largest that is aligned where it lies.
    fn list(&mut self, mut from: usize, to: usize) {
        while to - from >= LEAST {
            let fits = 1 << (to - from).ilog2();
            let size = (from & from.wrapping_neg()).min(fits).min(SMALL);
            self.push(size.trailing_zeros() as usize - 4, from as *mut u8);
            from += size;
        }
    }

    fn push(&mut self, class: usize, block: *mut u8) {
        // SAFETY: the block is at least 16 bytes, mapped, aligned to its
        // size and ours.
        unsafe { (block as *mut usize).write(self.small[class] as usize) };
        self.small[class] = block as *mut usize;
    }

    /// Gives a block back.
    ///
    /// # Safety
    /// `block` came from [`Self::allocate`] for `layout`, and is not used
    /// after this.
    pub unsafe fn free(&mut self, block: *mut u8, layout: Layout) {
        if let Some(class) = class(layout) {
            self.push(class, block);
            return;
        }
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
