//! Why a machine is slow (`docs/laptop-measurements.md`): what the memory,
//! the clock and a system call cost, on core 0, and what the processor says
//! about caching, throttling and the firmware's own interrupts.

use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::arch::DIRECT;
use crate::frames;
use crate::machine::Hw;
use crate::raw_cell::RawCell;

use super::report::Lines;
use super::{msr, word};

const NAMES: [&str; 20] = [
    "CR0",
    "PAT low",
    "MTRR default",
    "MTRR type of the image",
    "MTRR type of a frame",
    "perf status (ratio << 8)",
    "clock modulation",
    "thermal status",
    "SMIs before the cases",
    "SMIs after the cases",
    "kernel: cycles of 1000 additions",
    "kernel: cycles a line, image, 64 KiB",
    "kernel: cycles a line, frame, 4 KiB",
    "program: cycles of 1000 additions",
    "program: cycles of a VERSION call",
    "program: cycles of a CLOCK call",
    "program: cycles a line, 64 KiB",
    "calls timed in the kernel",
    "of them, cycles in the kernel each",
    "program: probe finished",
];
pub const WORDS: usize = NAMES.len();
/// Where the program's figures go, by `abi::bench::PROBE`'s index.
const PROGRAM: usize = 13;
const SMI_AFTER: usize = 9;
const CALLS: usize = 17;
const LINES: usize = 1024;

static MEMORY: RawCell<[[u64; 8]; LINES]> = RawCell::new([[0; 8]; LINES]);
/// While the program probes: what its calls take in the kernel.
static TIMING: AtomicBool = AtomicBool::new(false);
static OUT: AtomicU64 = AtomicU64::new(0);
static INSIDE: AtomicU64 = AtomicU64::new(0);
static TRAPS: AtomicU64 = AtomicU64::new(0);

fn cycles() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reads the time stamp counter.
    unsafe {
        asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nostack))
    };
    u64::from(high) << 32 | u64::from(low)
}

/// The memory type the range registers give physical address `at`.
fn mtrr_type(at: u64) -> u64 {
    let count = msr(0xfe) & 0xff;
    let mut found = None;
    for n in 0..count as u32 {
        let (base, mask) = (msr(0x200 + 2 * n), msr(0x201 + 2 * n));
        let bits = mask & 0x000f_ffff_ffff_f000;
        if mask & 1 << 11 != 0 && at & bits == base & bits {
            // Where two overlap the lower wins, as uncached (0) does.
            found = Some(found.map_or(base & 0xff, |f: u64| f.min(base & 0xff)));
        }
    }
    found.unwrap_or(msr(0x2ff) & 0xff)
}

fn additions() -> u64 {
    let from = cycles();
    for n in 0..1000u64 {
        core::hint::black_box(n);
    }
    cycles() - from
}

/// Cycles a line of the second of two passes over `count` lines at `at`.
fn lines(at: *mut u64, count: usize) -> u64 {
    let pass = || {
        for n in 0..count {
            // SAFETY: the caller's `count` lines of 64 bytes, its own.
            unsafe {
                let word = at.add(n * 8);
                word.write_volatile(word.read_volatile().wrapping_add(1));
            }
        }
    };
    pass();
    let from = cycles();
    pass();
    (cycles() - from) / count as u64
}

/// Core 0, before any program runs.
pub fn run(out: &mut [u32]) {
    let image = MEMORY.get() as usize;
    let frame = frames::ALLOCATOR.allocate::<Hw>().expect("out of memory for the probe");
    out[0] = {
        let cr0: u64;
        // SAFETY: reads CR0.
        unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack)) };
        word(cr0)
    };
    out[1] = msr(0x277) as u32;
    out[2] = msr(0x2ff) as u32;
    out[3] = word(mtrr_type((image - DIRECT) as u64));
    out[4] = word(mtrr_type(frame.address() as u64));
    // Model-specific: an emulator may not have them.
    if core::arch::x86_64::__cpuid(1).ecx & 1 << 31 == 0 {
        out[5] = msr(0x198) as u32 & 0xffff;
        out[6] = msr(0x19a) as u32;
        out[7] = msr(0x19c) as u32;
        out[8] = msr(0x34) as u32;
    }
    out[10] = word(additions());
    // SAFETY: core 0 alone; `MEMORY` is this function's.
    out[11] = word(lines(image as *mut u64, LINES));
    out[12] = word(lines((DIRECT + frame.address()) as *mut u64, 64));
    frames::ALLOCATOR.free(frame);
}

/// `abi::bench::PROBE`: the program's figure `index`. Index 0 starts the
/// timing of its calls, and the last ends it.
pub fn given(out: &mut [u32], index: usize, value: u64) {
    if index >= WORDS - PROGRAM {
        return;
    }
    if index == 0 {
        TIMING.store(true, Relaxed);
    }
    match PROGRAM + index {
        CALLS => {
            TIMING.store(false, Relaxed);
            let traps = TRAPS.load(Relaxed);
            out[CALLS] = word(traps);
            out[CALLS + 1] = word(INSIDE.load(Relaxed).checked_div(traps).unwrap_or(0));
        }
        at if at == CALLS + 1 => {}
        at => out[at] = word(value),
    }
}

pub fn done(out: &mut [u32]) {
    if core::arch::x86_64::__cpuid(1).ecx & 1 << 31 == 0 {
        out[SMI_AFTER] = msr(0x34) as u32;
    }
}

/// The program has trapped.
pub fn left_program() {
    if TIMING.load(Relaxed) {
        OUT.store(cycles(), Relaxed);
    }
}

/// A program is about to run.
pub fn entering_program() {
    if TIMING.load(Relaxed) {
        let out = OUT.swap(0, Relaxed);
        if out != 0 {
            INSIDE.fetch_add(cycles() - out, Relaxed);
            TRAPS.fetch_add(1, Relaxed);
        }
    }
}

pub fn write(out: &mut Lines, words: &[u32]) {
    let _ = writeln!(out, "\nprobe: core 0; cycles of the TSC; memory types: 0 uncached, 6 write-back");
    for (name, value) in NAMES.iter().zip(words) {
        let _ = writeln!(out, "{name:<38} {value:>10} {value:#010x}");
    }
}
