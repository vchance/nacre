//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;

use crate::arch;

/// Entered once, on one core, after the architecture code has set up a stack.
pub fn kmain() -> ! {
    // A failed console write has nowhere to be reported.
    let _ = writeln!(arch::Console, "hello from newos ({})", arch::NAME);
    arch::protect_memory();
    let _ = writeln!(arch::Console, "page tables on");
    #[cfg(feature = "stack-test")]
    overflow(0);
    #[cfg(feature = "fault-test")]
    arch::test_faults();
    arch::halt()
}

/// Recurses until the stack runs into its guard page.
#[cfg(feature = "stack-test")]
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let frame = core::hint::black_box([depth; 64]);
    overflow(depth + 1) + frame[0]
}
