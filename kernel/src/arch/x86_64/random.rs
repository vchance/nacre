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
//! - On some Intel CPUs another core can sample the values these instructions
//!   returned (SRBDS, `docs/speculation.md` section 5), unless microcode stops
//!   it. The microcode that does shows as `SRBDS_CTRL` in CPUID, with a switch
//!   to turn the remedy off, which is turned back before each use. On an
//!   affected CPU without it the values are mixed in and credited nothing, so
//!   they alone never make the generator count as seeded.
//!
//! Nothing here can detect a CPU or hypervisor
//! that gives predictable values by design; the generator's other sources are
//! the only defence, and a machine may have none.

use core::arch::asm;
use core::arch::x86_64::__cpuid_count;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

use nacre_core::entropy::{Entropy, cpu_values_exposed, quality, wipe};

const PROBED: u8 = 1;
const RDRAND: u8 = 2;
const RDSEED: u8 = 4;
/// Another core may see what the instructions gave: no credit.
const EXPOSED: u8 = 8;
/// The CPU is affected, and has the switch that must not turn the remedy off.
const SWITCH: u8 = 16;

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

/// `EXPOSED`, `SWITCH` or neither, for this CPU.
fn exposure(leaves: u32) -> u8 {
    let vendor = __cpuid_count(0, 0);
    // "GenuineIntel".
    if (vendor.ebx, vendor.edx, vendor.ecx) != (0x756e_6547, 0x4965_6e69, 0x6c65_746e) {
        return 0;
    }
    let first = __cpuid_count(1, 0);
    let family = first.eax >> 8 & 0xf;
    let model = first.eax >> 4 & 0xf | (first.eax >> 16 & 0xf) << 4;
    if !cpu_values_exposed(family, model, first.eax & 0xf) {
        return 0;
    }
    if leaves < 7 || __cpuid_count(7, 0).edx & 1 << 9 == 0 {
        return EXPOSED;
    }
    // Under a hypervisor the switch is the host's, and may not be there to
    // write although CPUID lists it. The bit is then taken at its word.
    if first.ecx & 1 << 31 != 0 { 0 } else { SWITCH }
}

/// Sees that this core's remedy is on (`IA32_MCU_OPT_CTRL`, bit 0 turns it
/// off). It is on after a reset; firmware could have turned it off. Only for a
/// CPU that `exposure` answered `SWITCH` for.
fn remedy_on() {
    const MCU_OPT_CTRL: u32 = 0x123;
    // SAFETY: CPUID listed the register (`exposure`). Clearing the bit makes
    // the two instructions slower and changes nothing else.
    unsafe {
        let (low, high): (u32, u32);
        asm!("rdmsr", in("ecx") MCU_OPT_CTRL, out("eax") low, out("edx") high, options(nomem, nostack));
        if low & 1 != 0 {
            asm!("wrmsr", in("ecx") MCU_OPT_CTRL, in("eax") low & !1, in("edx") high, options(nomem, nostack));
        }
    }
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
    have |= exposure(leaves);
    if have & SWITCH != 0 {
        remedy_on();
    }
    let has_rdrand = __cpuid_count(1, 0).ecx & 1 << 30 != 0;
    let has_rdseed = leaves >= 7 && __cpuid_count(7, 0).ebx & 1 << 18 != 0;
    if has_rdrand && changes(rdrand) {
        have |= RDRAND;
    }
    if has_rdseed && changes(rdseed) {
        have |= RDSEED;
    }
    HAVE.store(have, Relaxed);
    if have & EXPOSED != 0 && have & (RDSEED | RDRAND) != 0 {
        return "not counted: this CPU lets other cores see its random numbers (SRBDS), and its microcode does not stop that";
    }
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
/// bits). Either alone seeds the generator, unless the CPU is `EXPOSED`: then
/// both count for nothing. On any core.
pub fn fresh(entropy: &Entropy) {
    let have = HAVE.load(Relaxed);
    if have & SWITCH != 0 {
        remedy_on();
    }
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
            let bits = if have & EXPOSED != 0 { 0 } else { bits_a_word * got as u64 };
            entropy.mix(source, &bytes[..8 * got], bits);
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
