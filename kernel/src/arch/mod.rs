//! What each architecture must provide:
//!
//! * `NAME`: the architecture's name.
//! * `Console`: a `core::fmt::Write` text output.
//! * `paging`: page table entry bits, used by `mm`.
//! * `protect_memory()`: build the kernel's page tables and switch to them.
//! * `free_memory(add)`: report the unused RAM, after `protect_memory()`.
//! * `Context` and `run(context)`: a program's registers, and running it until
//!   it traps. `sync_code` makes freshly written instructions runnable.
//! * `hello_program()`, `intruder_program()`: tiny programs to run.
//! * `halt()`: stop this core for good.
//! * `test_faults()` (with the `fault-test` feature): fault on purpose.
//! * fault decoding that calls `fault::handle`, once it owns the CPU's vectors.
//! * a boot entry point that sets up a stack and calls `kmain`.

pub use crate::trap::Trap;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64::{Console, NAME, halt, free_memory, paging, protect_memory};
#[cfg(target_arch = "aarch64")]
pub use aarch64::{Context, hello_program, intruder_program, run, sync_code};
#[cfg(all(target_arch = "aarch64", feature = "fault-test"))]
pub use aarch64::test_faults;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::{Console, NAME, halt, free_memory, paging, protect_memory};
#[cfg(target_arch = "x86_64")]
pub use x86_64::{Context, hello_program, intruder_program, run, sync_code};
#[cfg(all(target_arch = "x86_64", feature = "fault-test"))]
pub use x86_64::test_faults;
