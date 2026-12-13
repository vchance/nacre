//! Portable kernel code: no assembly, no `unsafe`, no CPU-specific conditions.
#![forbid(unsafe_code)]

use core::fmt::Write;

use crate::arch;
use crate::cap::{ObjectId, Rights, rights};
use crate::frames;
use crate::mm::PAGE;
use crate::object::Object;
use crate::process::Scheduler;

/// Programs from the `user` crate, built by `build.rs` for this architecture.
mod programs {
    pub const PRODUCER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/producer"));
    pub const CONSUMER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/consumer"));
    pub const SPINNER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/spinner"));
    pub const INTRUDER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/intruder"));
}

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
    run_programs();
    assert_eq!(frames::free_count(), before, "a program's memory leaked");
    let _ = writeln!(
        arch::Console,
        "all programs done, kernel still running, {free} MiB free"
    );

    #[cfg(feature = "memory-test")]
    test_memory();
    #[cfg(feature = "stack-test")]
    overflow(0);
    #[cfg(feature = "fault-test")]
    arch::test_faults();
    arch::halt()
}

fn run_programs() {
    let mut scheduler = Scheduler::new();
    let channel = scheduler.create(Object::Endpoint);
    let ring = scheduler.create(Object::memory(1).expect("out of memory"));
    let ready = scheduler.create(Object::notification());
    let space = scheduler.create(Object::notification());
    // Slot order must match the constants in the programs. The consumer gets
    // only a way to receive; the producer hands it the rest.
    let programs: [(&'static str, &[u8], usize, &[(ObjectId, Rights)]); 4] = [
        ("spinner", programs::SPINNER, 0, &[]),
        (
            "producer",
            programs::PRODUCER,
            0,
            &[
                (channel, rights::SEND),
                (ring, rights::ALL),
                (ready, rights::ALL),
                (space, rights::ALL),
            ],
        ),
        (
            "consumer",
            programs::CONSUMER,
            0,
            &[(channel, rights::RECEIVE)],
        ),
        // Hand it the address of kernel code to try to read.
        (
            "intruder",
            programs::INTRUDER,
            kmain as *const () as usize,
            &[],
        ),
    ];
    for (name, image, argument, capabilities) in programs {
        if let Err(error) = scheduler.spawn(name, image, argument, capabilities) {
            let _ = writeln!(arch::Console, "[kernel] could not start {name}: {error}");
        }
    }
    arch::start_timer();
    scheduler.run();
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

/// Recurses until the stack runs into its guard page.
#[cfg(feature = "stack-test")]
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let frame = core::hint::black_box([depth; 64]);
    overflow(depth + 1) + frame[0]
}
