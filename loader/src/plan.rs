//! The steps a parent performs to build a child from an image. Plain data:
//! nothing here makes a system call.

use crate::elf::{Access, Image, Limits, Relocations, Segments};
use crate::PAGE;

/// Where the child's first stack goes. The caller chooses its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stack {
    /// The first stack pointer: the address just past the stack, page aligned.
    pub top: u64,
    pub pages: u64,
}

impl Stack {
    /// `pages` of stack below 1 GiB into program memory, where the kernel
    /// puts the stacks of the programs it starts.
    pub fn at_default(limits: &Limits, pages: u64) -> Stack {
        Stack {
            top: limits.user_base.saturating_add(1 << 30),
            pages,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    Segment,
    Stack,
}

/// One memory object: allocate `pages`, copy `data` into it at `offset`, map
/// it into the child at `address` with `access`. The rest of it is zero, as
/// `ALLOCATE` gives it, so zero fill takes no work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step<'a> {
    pub kind: StepKind,
    /// In the child, page aligned.
    pub address: u64,
    /// Any number: a segment or a stack is one object, whatever its size.
    pub pages: u64,
    /// Where in the object `data` goes. 0 if there is no data.
    pub offset: u64,
    pub data: &'a [u8],
    /// Addresses in `data` to be rewritten as it is copied: offsets from
    /// where `data` goes.
    pub relocations: Relocations<'a>,
    pub access: Access,
}

impl Step<'_> {
    /// The object's size in bytes.
    pub fn size(&self) -> u64 {
        self.pages * PAGE
    }

    /// How many of its bytes stay zero, before and after `data`.
    pub fn zero_fill(&self) -> u64 {
        self.size() - self.data.len() as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The limits given are empty or not page aligned.
    BadLimits,
    /// A stack of no pages.
    EmptyStack,
    /// The stack's top is not page aligned.
    StackAlignment,
    /// The stack is not inside program memory.
    StackOutsideUserMemory,
    /// The stack shares a page with a segment.
    StackOverlapsSegment,
    /// The segments or the entry point are outside these limits: the image
    /// was parsed with others.
    OutsideUserMemory,
    /// The note is not a multiple of 16 bytes, or leaves no stack.
    Note,
}

/// What it takes to build one child: plain data, and no table of steps, so
/// as many as the image has segments.
#[derive(Clone, Debug)]
pub struct Plan<'a> {
    entry: u64,
    stack: Stack,
    segments: Segments<'a>,
    /// Bytes at the top of the stack, above the first stack pointer.
    note: &'a [u8],
}

impl<'a> Plan<'a> {
    /// The plan for `image`, with `stack`, inside `limits` (those `image` was
    /// parsed with). Segments come first, in the image's order, then the
    /// stack.
    pub fn new(image: &Image<'a>, stack: Stack, limits: &Limits) -> Result<Plan<'a>, PlanError> {
        if !limits.valid() {
            return Err(PlanError::BadLimits);
        }
        if stack.pages == 0 {
            return Err(PlanError::EmptyStack);
        }
        if !stack.top.is_multiple_of(PAGE) {
            return Err(PlanError::StackAlignment);
        }
        let bottom = stack
            .pages
            .checked_mul(PAGE)
            .and_then(|size| stack.top.checked_sub(size))
            .filter(|&bottom| limits.holds(bottom, stack.top))
            .ok_or(PlanError::StackOutsideUserMemory)?;

        for segment in image.segments() {
            let (start, end) = segment.page_range();
            if !limits.holds(start, end) {
                return Err(PlanError::OutsideUserMemory);
            }
            if start < stack.top && bottom < end {
                return Err(PlanError::StackOverlapsSegment);
            }
        }
        Ok(Plan {
            entry: image.entry(),
            stack,
            segments: image.segments(),
            note: &[],
        })
    }

    /// The same plan with `note` at the top of the child's first stack, and
    /// the first stack pointer at the note's first byte, which keeps it 16
    /// aligned: what a parent tells a child at its start.
    pub fn with_note(mut self, note: &'a [u8]) -> Result<Plan<'a>, PlanError> {
        let size = self.stack.pages * PAGE;
        if !note.len().is_multiple_of(16) || note.len() as u64 >= size {
            return Err(PlanError::Note);
        }
        self.note = note;
        Ok(self)
    }

    /// The child's first instruction.
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// The child's first stack pointer.
    pub fn stack_top(&self) -> u64 {
        self.stack.top - self.note.len() as u64
    }

    /// One step a segment, in the image's order, then the stack's.
    pub fn steps(&self) -> Steps<'a> {
        Steps {
            segments: self.segments.clone(),
            stack: Some(self.stack),
            note: self.note,
        }
    }

    /// The pages the budget pays for the memory objects. The frames that
    /// list each object's pages, page tables, kernel objects and the domain
    /// itself cost more.
    pub fn memory_pages(&self) -> u64 {
        self.steps().map(|s| s.pages).sum()
    }
}

/// The steps of a [`Plan`].
#[derive(Clone, Debug)]
pub struct Steps<'a> {
    segments: Segments<'a>,
    stack: Option<Stack>,
    note: &'a [u8],
}

impl<'a> Iterator for Steps<'a> {
    type Item = Step<'a>;

    fn next(&mut self) -> Option<Step<'a>> {
        if let Some(segment) = self.segments.next() {
            let (start, end) = segment.page_range();
            return Some(Step {
                kind: StepKind::Segment,
                address: start,
                pages: (end - start) / PAGE,
                offset: segment.address - start,
                data: segment.data,
                relocations: segment.relocations,
                access: segment.access,
            });
        }
        let stack = self.stack.take()?;
        Some(Step {
            kind: StepKind::Stack,
            // `Plan::new` checked that this does not overflow.
            address: stack.top - stack.pages * PAGE,
            pages: stack.pages,
            offset: if self.note.is_empty() { 0 } else { stack.pages * PAGE - self.note.len() as u64 },
            data: self.note,
            relocations: Relocations::NONE,
            access: Access::ReadWrite,
        })
    }
}
