//! The user-space program loader of docs/domains.md section 4 and decision 2:
//! what a parent does to start a program in a new domain.
//!
//! Three layers, each usable alone:
//!
//! 1. [`parse`] checks an ELF64 image strictly and returns its segments.
//!    A position independent one can be moved ([`Image::slid`]): its steps
//!    then carry the relocations the parent writes into its copy.
//! 2. [`Plan`] turns them, and a stack, into the steps the parent performs.
//!    It is plain data.
//! 3. [`execute`] performs a plan through a [`Builder`], which the `user`
//!    library implements with system calls and the tests with a recorder.
//!
//! No heap, no `unsafe`, no system calls of its own. An image is untrusted
//! input: nothing here panics on any bytes.
//!
//! No table either, so no limit of its own (`docs/limits.md` 4.4 step 4): an
//! image has as many segments as its file holds, each of any size, and a
//! plan is one memory object a segment and one for the stack, read from the
//! image as it is performed. What bounds a program is its budget.
#![no_std]
#![forbid(unsafe_code)]

pub mod place;
mod elf;
mod exec;
mod plan;

pub use elf::{
    Access, ElfError, Image, Limits, Relocations, Segment, Segments, headers, machine, parse, parse_needing, segment, PROGRAM_HEADER,
};

pub use exec::{Builder, Give, SpawnError, SpawnRequest, Spawned, Stage, execute};
pub use plan::{Plan, PlanError, Stack, Step, StepKind, Steps};

/// The size of a page.
pub const PAGE: u64 = 4096;
