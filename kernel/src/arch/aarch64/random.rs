//! The CPU's random number registers, FEAT_RNG (Armv8.5;
//! `docs/entropy-and-time.md`).
//!
//! `RNDR` gives 64 bits from a generator the CPU reseeds at a rate of its
//! choosing; `RNDRRS` reseeds it first. Either may fail, which sets the flags
//! to `0b0100` (Z) and gives zero (Arm ARM, DDI 0487, "RNDR, Random Number").
//! Both are named here by their encodings, so the assembler needs no feature.
//!
//! As on x86-64, zero and all ones are refused, and `probe` refuses a
//! register that fails or repeats itself. A CPU whose EL3 traps these
//! (FEAT_RNG_TRAP) reports the feature and answers through firmware, which is
//! trusted. Nothing here can detect a CPU or hypervisor that gives predictable
//! values by design.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use nacre_core::entropy::{Entropy, quality, wipe};

static HAVE: AtomicBool = AtomicBool::new(false);
/// Times a register gave nothing after its retries.
static FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn failures() -> u64 {
    FAILURES.load(Relaxed)
}

fn accept(value: u64, ok: u64) -> Option<u64> {
    (ok != 0 && value != 0 && value != u64::MAX).then_some(value)
}

/// `RNDR`, tried `tries` times.
fn rndr(tries: usize) -> Option<u64> {
    (0..tries).find_map(|_| {
        let (value, ok): (u64, u64);
        // SAFETY: `probe` found FEAT_RNG; reading RNDR (S3_3_C2_C4_0) writes
        // only the register named and the flags.
        unsafe {
            asm!("mrs {v}, s3_3_c2_c4_0", "cset {ok}, ne", v = out(reg) value, ok = out(reg) ok, options(nomem, nostack));
        }
        accept(value, ok)
    })
}

/// `RNDRRS`, tried `tries` times.
fn rndrrs(tries: usize) -> Option<u64> {
    (0..tries).find_map(|_| {
        let (value, ok): (u64, u64);
        // SAFETY: as for `rndr`; RNDRRS is S3_3_C2_C4_1.
        unsafe {
            asm!("mrs {v}, s3_3_c2_c4_1", "cset {ok}, ne", v = out(reg) value, ok = out(reg) ok, options(nomem, nostack));
        }
        accept(value, ok)
    })
}

/// Finds the registers, and refuses them if they fail or repeat themselves.
/// Once, on core 0; the other cores are taken to be alike.
pub fn probe() -> &'static str {
    let isar0: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nomem, nostack)) };
    if isar0 >> 60 == 0 {
        return "none";
    }
    let changes = |read: fn(usize) -> Option<u64>| {
        let samples = [read(8), read(8), read(8), read(8)];
        samples.iter().all(Option::is_some) && samples.windows(2).all(|pair| pair[0] != pair[1])
    };
    if changes(rndr) && changes(rndrrs) {
        HAVE.store(true, Relaxed);
        "RNDR and RNDRRS"
    } else {
        "none (the CPU's registers failed their check)"
    }
}

/// Mixes in what the CPU gives now: 32 bytes of RNDRRS, credited in full, and
/// 32 of RNDR, credited at half. On any core.
pub fn fresh(entropy: &Entropy) {
    if !HAVE.load(Relaxed) {
        return;
    }
    let gather = |read: fn(usize) -> Option<u64>, source, bits_a_word: u64| {
        let mut bytes = [0u8; 32];
        let mut got = 0;
        for chunk in bytes.chunks_exact_mut(8) {
            match read(8) {
                Some(word) => chunk.copy_from_slice(&word.to_le_bytes()),
                None => {
                    FAILURES.fetch_add(1, Relaxed);
                    break;
                }
            }
            got += 1;
        }
        if got != 0 {
            entropy.mix(source, &bytes[..8 * got], bits_a_word * got as u64);
        }
        wipe(&mut bytes);
        got
    };
    let reseeded = gather(rndrrs, quality::CPU_SEED, 64);
    // If the reseeding register gave less than a seed, twice from the other.
    for _ in 0..if reseeded == 4 { 1 } else { 2 } {
        gather(rndr, quality::CPU_GENERATOR, 32);
    }
}

/// The virtual counter, unscaled: mixed in as timing.
pub fn cycles() -> u64 {
    let ticks: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack)) };
    ticks
}
