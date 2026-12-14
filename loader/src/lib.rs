//! The user-space program loader of docs/domains.md section 4 and decision 2:
//! what a parent does to start a program in a new domain.
//!
//! Three layers, each usable alone:
//!
//! 1. [`parse`] checks an ELF64 image strictly and returns its segments.
//! 2. [`Plan`] turns them, and a stack, into the steps the parent performs.
//!    It is plain data.
//! 3. [`execute`] performs a plan through a [`Builder`], which the `user`
//!    library implements with system calls and the tests with a recorder.
//!
//! No heap, no `unsafe`, no system calls of its own. An image is untrusted
//! input: nothing here panics on any bytes.
#![no_std]
#![forbid(unsafe_code)]

mod elf;
mod exec;
mod plan;

pub use elf::{Access, ElfError, Image, Limits, Segment, machine, parse};
pub use exec::{Builder, Give, SpawnError, SpawnRequest, Spawned, Stage, execute};
pub use plan::{Plan, PlanError, Stack, Step, StepKind};

/// The size of a page.
pub const PAGE: u64 = 4096;
/// The most loadable segments of non-zero size an image may have.
pub const MAX_SEGMENTS: usize = 16;
/// The most pages one `ALLOCATE` gives (the kernel's `PageList::MAX`). A plan
/// splits anything larger into several objects.
pub const MAX_OBJECT_PAGES: u64 = 512;
/// The most mappings a domain holds (the kernel's `MAX_MAPPINGS`), and so the
/// most steps a plan has, the stack's among them.
pub const MAX_MAPPINGS: usize = 16;
