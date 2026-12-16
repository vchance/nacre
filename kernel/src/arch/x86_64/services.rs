//! What x86-64 gives the random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the CPU's instructions, the firmware's
//! generator and time, and the CMOS clock.

use nacre_core::entropy::{Entropy, all_one_value, quality};
use nacre_core::wallclock::{nanoseconds, source};

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use super::{firmware, random, rtc, timer};

/// How the CMOS clock compared with the firmware's time: 0 not compared, 1
/// within five minutes, 2 not.
static CMOS_AGREES: AtomicU8 = AtomicU8::new(0);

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
/// 1970 UTC, and what the monotonic clock read then. The firmware's time if it
/// gave one, else the CMOS clock's, read now. After the timer has started.
pub fn boot_time() -> Option<(u64, u64, u64)> {
    let cmos = rtc::read()
        .and_then(|civil| civil.unix_seconds())
        .and_then(|seconds| nanoseconds(seconds, 0))
        .map(|wall| (wall, timer::now_ns()));
    let Some((wall, cycles)) = firmware::time() else {
        let (wall, now) = cmos?;
        return Some((source::CMOS, wall, now));
    };
    let at = timer::ns_of_cycles(cycles);
    // The firmware's time is the CMOS clock's, with the zone the firmware
    // knows of, and by now it is old: the firmware may have spent a minute
    // after it was asked, and that minute is measured by a counter whose rate
    // is only as good as its calibration (seconds out, on a loaded emulator).
    // So where the CMOS clock, read now, is within five minutes of it, the
    // firmware has shown that clock to keep UTC, and the fresher reading is
    // used. Further apart is a clock kept in local time (zones are a quarter
    // of an hour apart at the least): the firmware's time is used.
    if let Some((fresh, now)) = cmos {
        let carried = wall.saturating_add(now.saturating_sub(at));
        if carried.abs_diff(fresh) <= 300_000_000_000 {
            CMOS_AGREES.store(1, Relaxed);
            return Some((source::CMOS, fresh, now));
        }
        CMOS_AGREES.store(2, Relaxed);
    }
    Some((source::FIRMWARE, wall, at))
}

/// What else there is to say of the boot time, for the log.
pub fn boot_time_note() -> &'static str {
    match CMOS_AGREES.load(Relaxed) {
        1 => ", which the firmware's time confirms",
        2 => "; the CMOS clock does NOT agree: it may keep local time",
        _ => "",
    }
}
