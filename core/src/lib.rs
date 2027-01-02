//! The kernel's portable logic: capabilities, objects, frames, page tables,
//! address spaces, the ELF loader, and the data structures the scheduler is
//! built on. It has no hardware in it, so it builds for the host and its tests
//! run there. What differs between machines comes in through the `Arch` trait.
#![cfg_attr(not(any(test, feature = "fake")), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod arch;
pub mod cap;
pub mod cores;
pub mod dma;
pub mod elf;
pub mod entropy;
pub mod frames;
pub mod ipc;
pub mod memory;
pub mod metrics;
pub mod mm;
pub mod name;
pub mod object;
pub mod pager;
pub mod queue;
pub mod rate;
pub mod records;
pub mod admit;
pub mod reserve;
pub mod scheduler;
pub mod secureboot;
pub mod serial;
pub mod shootdown;
pub mod slots;
pub mod space;
pub mod sync;
pub mod tally;
pub mod timer;
pub mod tree;
pub mod wallclock;
pub mod world;

#[cfg(any(test, feature = "fake"))]
pub mod fake;
#[cfg(any(test, feature = "fake"))]
pub mod fake_dma;

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;

#[cfg(all(test, loom))]
mod loom_services;
