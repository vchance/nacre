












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
    /// Runs of small blocks are a page taken as a large block is, free pages first.
    pub runs_from_free: bool,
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
        Self { next: base, end: base, small: [null_mut(); CLASSES], large: null_mut(), runs_from_free: false }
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
                if self.runs_from_free {
                    let page = self.allocate(Layout::from_size_align(PAGE, PAGE).unwrap(), grow);
                    if page.is_null() {
                        return page;
                    }
                    for n in (1..PAGE / size).rev() {
                        self.push(class, (page as usize + n * size) as *mut u8);
                    }
                    return page;
                }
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

    /// Makes a large block of `old` bytes one of `new` where it lies, if the pages behind it are free.
    ///
    /// # Safety
    /// `block` is a live large block of `old`.
    pub unsafe fn resize(&mut self, block: *mut u8, old: Layout, new: Layout, grow: &mut impl FnMut(&mut Self, usize) -> bool) -> bool {
        if class(old).is_some() || class(new).is_some() {
            return false;
        }
        let (had, wants) = (pages(old), pages(new));
        if wants == had {
            return true;
        }
        let end = block as usize + had * PAGE;
        unsafe {
            if wants < had {
                let tail = (block as usize + wants * PAGE) as *mut u8;
                self.free(tail, Layout::from_size_align((had - wants) * PAGE, PAGE).unwrap());
                return true;
            }
            let extra = wants - had;
            let mut link: *mut *mut Large = &mut self.large;
            while !(*link).is_null() {
                let free = *link;
                if free as usize == end && (*free).pages >= extra {
                    let rest = (*free).pages - extra;
                    *link = if rest > 0 {
                        let tail = (end + extra * PAGE) as *mut Large;
                        tail.write(Large { next: (*free).next, pages: rest });
                        tail
                    } else {
                        (*free).next
                    };
                    return true;
                }
                link = &raw mut (*free).next;
            }
        }
        end == self.next && !self.carve((wants - had) * PAGE, PAGE, grow).is_null()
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
