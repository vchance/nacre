//! What each architecture must provide:
//!
//! * `NAME`, and `ELF_MACHINE`: its number in an ELF header.
//! * `Console`: a `core::fmt::Write` text output.
//! * `protect_memory()`: build the kernel's page tables and switch to them.
//! * `free_memory(add)`: report the unused RAM, after `protect_memory()`.
//! * `paging`: page table entry bits and switching tables, used by `mm` and `space`.
//! * `Context` and `run(context)`: a program's registers, and running it until
//!   it traps. `sync_code` makes freshly written instructions runnable.
//! * `start_timer()`: interrupt programs regularly, so none can keep the CPU.
//! * `MAX_CORES`, `start_cores()`: start the other cores, each of which calls
//!   `kmain::secondary`; returns how many cores run.
//! * `interrupt_core(core)`: make that core leave the program it runs.
//! * `halt()`: stop this core for good.
//! * `test_faults()` (with the `fault-test` feature): fault on purpose.
//! * a boot entry point, and fault decoding that calls `fault::handle`.

pub use crate::trap::Trap;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64::*;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;
