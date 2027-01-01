//! What x86-64 gives the random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the CPU's instructions, the firmware's
//! generator and time, and the CMOS clock.

use nacre_core::entropy::{Entropy, all_one_value, quality};
use nacre_core::wallclock::{Standing, nanoseconds, pc_boot_time};

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use super::{firmware, random, rtc, timer};

/// What the boot time rests on: a `wallclock::Standing` plus one, or 0 before
/// `boot_time` has found a clock.
static STANDING: AtomicU8 = AtomicU8::new(0);

/// Finds the CPU's instructions; says which, for the log.
pub fn probe_entropy() -> &'static str {
    random::probe()
}

/// Everything the machine has at boot. Core 0, once. Says which seed was
/// refused for being all one value, if one was.
pub fn boot_entropy(entropy: &Entropy) -> Option<&'static str> {
    let mut refused = None;
    firmware::take_seed(|bytes| {
        if all_one_value(bytes) {
            // Success, and a buffer the firmware did not fill.
            refused = Some("the firmware's seed");
        } else {
            // Credited in full: the firmware is trusted (ARCHITECTURE.md
            // section 3), and it says nothing of where the bytes are from.
            entropy.mix(quality::FIRMWARE, bytes, 8 * bytes.len() as u64);
        }
    });
    fresh_entropy(entropy);
    refused
}

/// What the machine can give at any time, on any core.
pub fn fresh_entropy(entropy: &Entropy) {
    random::fresh(entropy);
    entropy.mix(quality::TIMING, &random::cycles().to_le_bytes(), 0);
}

/// Times a CPU instruction gave nothing.
pub fn entropy_failures() -> u64 {
    random::failures()
}

/// The wall-clock time at boot: its source, the time in nanoseconds since
/// 1970 UTC, and what the monotonic clock read then. The CMOS clock is always
/// read, now; the firmware's time, if it gave one, was read before boot
/// services ended. Which is used, and what the log may say of it, is
/// `wallclock::pc_boot_time`'s to decide. After the timer has started.
pub fn boot_time() -> Option<(u64, u64, u64, u64)> {
    let cmos = rtc::read()
        .and_then(|civil| civil.unix_seconds())
        .and_then(|seconds| nanoseconds(seconds, 0))
        .map(|wall| (wall, timer::now_ns()));
    let firmware = firmware::time().map(|(wall, cycles, zoned)| (wall, timer::ns_of_cycles(cycles), zoned));
    let (from, wall, monotonic, standing) = pc_boot_time(firmware, cmos)?;
    STANDING.store(standing as u8 + 1, Relaxed);
    Some((from, wall, monotonic, standing.code()))
}

/// What else there is to say of the boot time, for the log: what the clock
/// rests on. "confirmed" only when the firmware gave a time zone.
pub fn boot_time_note() -> &'static str {
    const ALL: [Standing; 7] = [
        Standing::CmosAlone,
        Standing::Confirmed,
        Standing::Unconfirmed,
        Standing::FirmwareZoned,
        Standing::FirmwareUnzoned,
        Standing::DisagreesZoned,
        Standing::DisagreesUnzoned,
    ];
    let stored = STANDING.load(Relaxed);
    ALL.iter().find(|&&standing| standing as u8 + 1 == stored).map_or("", |standing| standing.note())
}
