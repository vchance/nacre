//! What x86-64 gives the random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the CPU's instructions, the firmware's
//! generator and time, and the CMOS clock.

use nacre_core::entropy::{Entropy, quality};
use nacre_core::wallclock::source;

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use super::{firmware, random, rtc, timer};

/// How the CMOS clock compared with the firmware's time: 0 not compared, 1
/// within two seconds, 2 not.
static CMOS_AGREES: AtomicU8 = AtomicU8::new(0);

/// Finds the CPU's instructions; says which, for the log.
pub fn probe_entropy() -> &'static str {
    random::probe()
}

/// Everything the machine has at boot. Core 0, once.
pub fn boot_entropy(entropy: &Entropy) {
    // The firmware's bytes are credited in full: it is trusted
    // (ARCHITECTURE.md section 3), and it says nothing of where they are from.
    firmware::take_seed(|bytes| entropy.mix(quality::FIRMWARE, bytes, 8 * bytes.len() as u64));
    fresh_entropy(entropy);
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
/// 1970 UTC, and what the monotonic clock read then. The firmware's time if it
/// gave one, else the CMOS clock's, read now. After the timer has started.
pub fn boot_time() -> Option<(u64, u64, u64)> {
    let cmos = rtc::read().and_then(|civil| civil.unix_seconds()).map(|seconds| (seconds, timer::now_ns()));
    if let Some((wall, cycles)) = firmware::time() {
        let at = timer::ns_of_cycles(cycles);
        // The firmware's time is usually the CMOS clock's. Reading that too
        // costs little and says when it is not: a clock kept in local time,
        // or a firmware that has a zone.
        if let Some((seconds, now)) = cmos {
            let then = (seconds * 1_000_000_000).saturating_sub(now.saturating_sub(at));
            let agrees = then.abs_diff(wall) <= 2_000_000_000;
            CMOS_AGREES.store(if agrees { 1 } else { 2 }, Relaxed);
        }
        return Some((source::FIRMWARE, wall, at));
    }
    let (seconds, now) = cmos?;
    Some((source::CMOS, seconds.checked_mul(1_000_000_000)?, now))
}

/// What else there is to say of the boot time, for the log.
pub fn boot_time_note() -> &'static str {
    match CMOS_AGREES.load(Relaxed) {
        1 => "; the CMOS clock agrees",
        2 => "; the CMOS clock does NOT agree: it may keep local time",
        _ => "",
    }
}
