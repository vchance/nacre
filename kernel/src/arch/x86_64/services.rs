//! What x86-64 gives the random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the CPU's instructions, the firmware's
//! generator and time, and the CMOS clock.

use nacre_core::entropy::{Entropy, quality};
use nacre_core::wallclock::source;

use super::{firmware, random, rtc, timer};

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
    if let Some((wall, cycles)) = firmware::time() {
        return Some((source::FIRMWARE, wall, timer::ns_of_cycles(cycles)));
    }
    let seconds = rtc::read()?.unix_seconds()?;
    Some((source::CMOS, seconds.checked_mul(1_000_000_000)?, timer::now_ns()))
}
