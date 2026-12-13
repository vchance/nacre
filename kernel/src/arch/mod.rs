//! What each architecture must provide:
//!
//! * `NAME`: the architecture's name.
//! * `Console`: a `core::fmt::Write` text output.
//! * `halt()`: stop this core for good.
//! * `test_faults()` (with the `fault-test` feature): fault on purpose.
//! * fault decoding that calls `fault::handle`, once it owns the CPU's vectors.
//! * a boot entry point that sets up a stack and calls `kmain`.

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
pub use aarch64::{Console, NAME, halt};
#[cfg(all(target_arch = "aarch64", feature = "fault-test"))]
pub use aarch64::test_faults;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::{Console, NAME, halt};
#[cfg(all(target_arch = "x86_64", feature = "fault-test"))]
pub use x86_64::test_faults;
