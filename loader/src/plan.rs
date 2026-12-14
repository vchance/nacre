//! The steps a parent performs to build a child from an image. Plain data:
//! nothing here makes a system call.

use crate::elf::{Access, Image, Limits};
use crate::{MAX_MAPPINGS, MAX_OBJECT_PAGES, PAGE};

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
    /// At most [`MAX_OBJECT_PAGES`].
    pub pages: u64,
    /// Where in the object `data` goes. 0 if there is no data.
    pub offset: u64,
    pub data: &'a [u8],
    pub access: Access,
}

impl Step<'_> {
    const EMPTY: Self = Step {
        kind: StepKind::Segment,
        address: 0,
        pages: 0,
        offset: 0,
        data: &[],
        access: Access::ReadOnly,
    };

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
    /// More memory objects than a domain can map ([`MAX_MAPPINGS`]).
    TooManyMappings,
}

/// What it takes to build one child.
#[derive(Clone, Copy, Debug)]
pub struct Plan<'a> {
    entry: u64,
    stack_top: u64,
    steps: [Step<'a>; MAX_MAPPINGS],
    count: usize,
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

        let mut plan = Plan {
            entry: image.entry(),
            stack_top: stack.top,
            steps: [Step::EMPTY; MAX_MAPPINGS],
            count: 0,
        };
        for segment in image.segments() {
            let (start, end) = segment.page_range();
            if !limits.holds(start, end) {
                return Err(PlanError::OutsideUserMemory);
            }
            if start < stack.top && bottom < end {
                return Err(PlanError::StackOverlapsSegment);
            }
            plan.region(
                StepKind::Segment,
                start,
                end,
                segment.address - start,
                segment.data,
                segment.access,
            )?;
        }
        plan.region(
            StepKind::Stack,
            bottom,
            stack.top,
            0,
            &[],
            Access::ReadWrite,
        )?;
        Ok(plan)
    }

    /// Adds the steps for the pages `[start, end)`, which hold `data` from
    /// `lead` bytes in.
    fn region(
        &mut self,
        kind: StepKind,
        start: u64,
        end: u64,
        lead: u64,
        data: &'a [u8],
        access: Access,
    ) -> Result<(), PlanError> {
        let data_end = lead + data.len() as u64;
        let mut at = 0;
        while at < end - start {
            let pages = ((end - start - at) / PAGE).min(MAX_OBJECT_PAGES);
            let next = at + pages * PAGE;
            // The part of the data that falls in this object.
            let from = lead.max(at);
            let to = data_end.min(next);
            let (offset, part) = if from < to {
                (
                    from - at,
                    &data[(from - lead) as usize..(to - lead) as usize],
                )
            } else {
                (0, &data[..0])
            };
            *self
                .steps
                .get_mut(self.count)
                .ok_or(PlanError::TooManyMappings)? = Step {
                kind,
                address: start + at,
                pages,
                offset,
                data: part,
                access,
            };
            self.count += 1;
            at = next;
        }
        Ok(())
    }

    /// The child's first instruction.
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// The child's first stack pointer.
    pub fn stack_top(&self) -> u64 {
        self.stack_top
    }

    pub fn steps(&self) -> &[Step<'a>] {
        &self.steps[..self.count]
    }

    /// The pages the budget pays for the memory objects. Page tables, kernel
    /// objects and the domain itself cost more.
    pub fn memory_pages(&self) -> u64 {
        self.steps().iter().map(|s| s.pages).sum()
    }
}
