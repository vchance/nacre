//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;

use crate::mm::PAGE;
use crate::{arch, frames, process};

/// Entered once, on one core, after the architecture code has set up a stack.
pub fn kmain() -> ! {
    // A failed console write has nowhere to be reported.
    let _ = writeln!(arch::Console, "hello from newos ({})", arch::NAME);
    arch::protect_memory();
    let _ = writeln!(arch::Console, "page tables on");
    // Once only, and only after our own page tables are in use.
    arch::free_memory(frames::add);
    let free = frames::free_count() * PAGE >> 20;
    let _ = writeln!(arch::Console, "{free} MiB free");
    let before = frames::free_count();
    process::run(arch::hello_program(), 0);
    // Hand the second program the address of kernel code to read.
    process::run(arch::intruder_program(), kmain as *const () as usize);
    assert_eq!(frames::free_count(), before, "a program's memory leaked");
    let free = frames::free_count() * PAGE >> 20;
    let _ = writeln!(arch::Console, "kernel still running, {free} MiB free");
    #[cfg(feature = "memory-test")]
    test_memory();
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

/// Takes every frame, which writes to all free memory, then gives one back and
/// expects to get it again.
#[cfg(feature = "memory-test")]
fn test_memory() {
    let total = frames::free_count();
    let mut taken = 0;
    let mut last = None;
    while let Some(frame) = frames::allocate() {
        taken += 1;
        last = Some(frame);
    }
    assert_eq!(taken, total);
    let last = last.expect("no free memory");
    let address = last.address();
    frames::free(last);
    assert_eq!(frames::allocate().map(|f| f.address()), Some(address));
    let _ = writeln!(arch::Console, "memory test passed: {taken} frames");
}
