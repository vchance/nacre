//! The CPU's random number instructions (`docs/entropy-and-time.md`).
//!
//! RDSEED gives conditioned noise from the CPU's entropy source; RDRAND gives
//! the output of a generator the CPU seeds from it (AES-CTR with a 128-bit
//! key on Intel's: Intel's "Digital Random Number Generator Software
//! Implementation Guide", revision 2.2). Either may fail, clearing the carry
//! flag: RDSEED when the source has run dry, which another program draining
//! it can cause, and RDRAND only if the hardware is broken. The guide's
//! advice is followed: RDRAND is tried ten times, RDSEED a few times with
//! `pause` between, and then given up on until the next reseed.
//!
//! Known ways they have been wrong while reporting success, and what is done:
//!
//! - AMD family 15h and 16h, and Zen 2 before a microcode fix, gave all ones
//!   from RDRAND after suspend. All ones and zero are refused from both
//!   instructions (two values of 2^64 lost), and `probe` refuses an
//!   instruction that does not change from one call to the next.
//! - AMD Zen 5 gives zero from the 16-bit and 32-bit forms of RDSEED with the
//!   carry flag set (AMD-SB-7055, CVE-2025-62626). Only the 64-bit forms are
//!   used here, and zero is refused, as the bulletin advises.
//!
//! Not done: the check for SRBDS (`docs/speculation.md` section 5), where on
//! some Intel CPUs without a microcode fix another core can sample the values
//! these instructions returned. Nothing here can detect a CPU or hypervisor
//! that gives predictable values by design; the generator's other sources are
//! the only defence, and a machine may have none.

use core::arch::asm;
use core::arch::x86_64::__cpuid_count;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

use nacre_core::entropy::{Entropy, quality, wipe};

const PROBED: u8 = 1;
const RDRAND: u8 = 2;
const RDSEED: u8 = 4;

/// Which instructions the CPU has and `probe` did not refuse.
static HAVE: AtomicU8 = AtomicU8::new(0);
/// Times an instruction gave nothing after its retries.
static FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn failures() -> u64 {
    FAILURES.load(Relaxed)
}

/// A value an instruction may have given while broken.
fn suspect(value: u64) -> bool {
    value == 0 || value == u64::MAX
}

/// One RDSEED, tried `tries` times.
fn rdseed(tries: usize) -> Option<u64> {
    for _ in 0..tries {
        let (value, ok): (u64, u8);
        // SAFETY: `probe` found RDSEED in CPUID; it writes only the two
        // registers and the flags.
        unsafe {
            asm!("rdseed {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack));
        }
        if ok != 0 && !suspect(value) {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

/// One RDRAND, tried `tries` times.
fn rdrand(tries: usize) -> Option<u64> {
    for _ in 0..tries {
        let (value, ok): (u64, u8);
        // SAFETY: `probe` found RDRAND in CPUID; it writes only the two
        // registers and the flags.
        unsafe {
            asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack));
        }
        if ok != 0 && !suspect(value) {
            return Some(value);
        }
    }
    None
}

/// Finds the instructions, and refuses one that fails or repeats itself.
/// Once, on core 0; the other cores are taken to be the same CPU.
pub fn probe() -> &'static str {
    let mut have = PROBED;
    let changes = |read: fn(usize) -> Option<u64>| {
        let samples = [read(32), read(32), read(32), read(32)];
        samples.iter().all(Option::is_some) && samples.windows(2).all(|pair| pair[0] != pair[1])
    };
    let leaves = __cpuid_count(0, 0).eax;
    let has_rdrand = __cpuid_count(1, 0).ecx & 1 << 30 != 0;
    let has_rdseed = leaves >= 7 && __cpuid_count(7, 0).ebx & 1 << 18 != 0;
    if has_rdrand && changes(rdrand) {
        have |= RDRAND;
    }
    if has_rdseed && changes(rdseed) {
        have |= RDSEED;
    }
    HAVE.store(have, Relaxed);
    match (have & RDSEED != 0, have & RDRAND != 0, has_rdseed || has_rdrand) {
        (true, true, _) => "RDSEED and RDRAND",
        (true, false, _) => "RDSEED",
        (false, true, _) => "RDRAND",
        (false, false, true) => "none (the CPU's instructions failed their check)",
        (false, false, false) => "none",
    }
}

/// Mixes in what the CPU gives now: 32 bytes of RDSEED, credited in full, and
/// 32 of RDRAND, credited at half (its generator is no stronger than 128
/// bits). Either alone seeds the generator. On any core.
pub fn fresh(entropy: &Entropy) {
    let have = HAVE.load(Relaxed);
    let gather = |read: fn(usize) -> Option<u64>, tries, source, bits_a_word: u64| {
        let mut bytes = [0u8; 32];
        let mut got = 0;
        for chunk in bytes.chunks_exact_mut(8) {
            match read(tries) {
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
    // A seed's worth from RDSEED: four words. It gives fewer when the CPU's
    // source has run dry, which another program can cause.
    let seeded = have & RDSEED != 0 && gather(rdseed, 16, quality::CPU_SEED, 64) == 4;
    if have & RDRAND != 0 {
        // If RDSEED gave less than a seed this time (or there is none),
        // twice as much, so that RDRAND alone can seed: as on AArch64.
        for _ in 0..if seeded { 1 } else { 2 } {
            gather(rdrand, 10, quality::CPU_GENERATOR, 32);
        }
    }
}

/// The time-stamp counter, unscaled: mixed in as timing.
pub fn cycles() -> u64 {
    // SAFETY: reads the time stamp counter.
    unsafe { core::arch::x86_64::_rdtsc() }
}
