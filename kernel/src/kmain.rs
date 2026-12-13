//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;

use crate::arch;

/// Entered once, on one core, after the architecture code has set up a stack.
pub fn kmain() -> ! {
    // A failed console write has nowhere to be reported.
    let _ = writeln!(arch::Console, "hello from newos ({})", arch::NAME);
    #[cfg(feature = "fault-test")]
    arch::test_faults();
    arch::halt()
}
