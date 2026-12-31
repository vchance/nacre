//! Fiber stacks from the program, with a guard page. In a build with no virtual memory Wasmtime makes a fiber stack out of heap
//! memory, "without mmap or guard pages" (`crates/fiber/src/nostd.rs`), so a host frame that goes past the end writes into
//! whatever the heap has beside it. `Config::with_host_stack` lets the host supply the stacks instead; the program that links the
//! engine maps each with the page below it left unmapped (a touch of it ends the domain).

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ops::Range;

use wasmtime::{Error, Result, StackCreator, StackMemory};

/// The page below a stack that nobody maps.
pub const GUARD: usize = 4096;

/// Where the stacks come from. The program implements it with `MAP`.
pub trait StackSource: Send + Sync + 'static {
    /// A stack of `size` bytes, a whole number of pages, zero, aligned to a page, with the page below it (`GUARD` bytes) unmapped.
    /// The addresses of the part that can be used.
    fn take(&self, size: usize) -> Option<Range<usize>>;
    /// The stack comes back: its memory goes, and with it the mapping.
    fn give(&self, range: Range<usize>);
}

struct Stack {
    range: Range<usize>,
    source: Arc<dyn StackSource>,
}

// SAFETY: `top` and `range` are the page-aligned bounds of memory that `StackSource::take` gave and that stays mapped until
// this value is dropped; `guard_range` is the page below it, which `take` promises is not mapped.
unsafe impl StackMemory for Stack {
    fn top(&self) -> *mut u8 {
        self.range.end as *mut u8
    }
    fn range(&self) -> Range<usize> {
        self.range.clone()
    }
    fn guard_range(&self) -> Range<*mut u8> {
        (self.range.start - GUARD) as *mut u8..self.range.start as *mut u8
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        self.source.give(self.range.clone());
    }
}

/// The stack creator Wasmtime is given.
pub struct Stacks(Arc<dyn StackSource>);

impl Stacks {
    pub fn new(source: Arc<dyn StackSource>) -> Stacks {
        Stacks(source)
    }
}

// SAFETY: every stack is memory the source gave with a guard page below it (see `Stack`); `zeroed` is honoured because the
// source gives zero pages and a stack is never handed out twice.
unsafe impl StackCreator for Stacks {
    fn new_stack(&self, size: usize, _zeroed: bool) -> Result<Box<dyn StackMemory>> {
        let range = self.0.take(size).ok_or_else(|| Error::msg("no fiber stack: the runner has no more to give"))?;
        Ok(Box::new(Stack { range, source: self.0.clone() }))
    }
}
