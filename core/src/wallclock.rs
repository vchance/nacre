//! Wall-clock time (`docs/entropy-and-time.md`): nanoseconds of UTC since
//! 1970-01-01T00:00:00, not counting leap seconds (Unix time).
//!
//! The kernel reads a hardware clock once, at boot, and from then on the wall
//! clock is that reading carried forward by the monotonic clock: one number,
//! `offset`, the wall-clock time at which the monotonic clock read 0. So it
//! never goes back unless it is set (`set`), which replaces the offset and
//! counts a step. Nothing here slews, disciplines or knows of leap seconds:
//! that is a time service's work, through `TIME_SET`.
//!
//! No lock: a reader loads two words. One that races a `set` may pair the new
//! offset with the old count of steps, or the other way round; it could not
//! have said which side of the step it was on anyway.

use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};

pub use abi::time::{EARLIEST, SOURCE_MASK, STEPS_SHIFT, source};

/// What `TIME_READ` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub wall: u64,
    pub monotonic: u64,
    /// The source, and the steps above `STEPS_SHIFT`.
    pub info: u64,
    /// The wall-clock time when the monotonic clock read 0.
    pub boot: u64,
}

pub struct WallClock {
    /// Wall-clock time less monotonic time. Meaningless while `info` is 0.
    offset: AtomicU64,
    /// 0 until the clock is first given a time: then the source and steps.
    info: AtomicU64,
    reads: AtomicU64,
}

impl WallClock {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        WallClock { offset: AtomicU64::new(0), info: AtomicU64::new(0), reads: AtomicU64::new(0) }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        WallClock { offset: AtomicU64::new(0), info: AtomicU64::new(0), reads: AtomicU64::new(0) }
    }

    /// The hardware clock `from` read `wall` when the monotonic clock read
    /// `monotonic`. At boot, once. False, and nothing changes, if the reading
    /// is before `EARLIEST`: a clock that has lost its battery is no clock.
    pub fn start(&self, from: u64, wall: u64, monotonic: u64) -> bool {
        if wall < EARLIEST || from == source::NONE {
            return false;
        }
        self.offset.store(wall - monotonic.min(wall), Relaxed);
        self.info.store(from, Release);
        true
    }

    /// `TIME_SET`: it is `wall` now, at `monotonic`. False for a time before
    /// `EARLIEST`.
    pub fn set(&self, wall: u64, monotonic: u64) -> bool {
        if wall < EARLIEST {
            return false;
        }
        self.offset.store(wall - monotonic.min(wall), Relaxed);
        let mut info = self.info.load(Relaxed);
        loop {
            let steps = (info >> STEPS_SHIFT) + 1;
            let next = steps << STEPS_SHIFT | source::SET;
            match self.info.compare_exchange_weak(info, next, Release, Relaxed) {
                Ok(_) => return true,
                Err(now) => info = now,
            }
        }
    }

    /// The time at `monotonic` on the monotonic clock; `None` if the clock
    /// was never started or set.
    pub fn read(&self, monotonic: u64) -> Option<Reading> {
        let info = self.info.load(Acquire);
        if info & SOURCE_MASK == source::NONE {
            return None;
        }
        let boot = self.offset.load(Relaxed);
        Some(Reading { wall: boot.saturating_add(monotonic), monotonic, info, boot })
    }

    /// A `TIME_READ` was answered. Counted with a read-modify-write: the
    /// clock is one object for every core, and this is not a hot path.
    pub fn count_read(&self) {
        self.reads.fetch_add(1, Relaxed);
    }

    pub fn reads(&self) -> u64 {
        self.reads.load(Relaxed)
    }

    pub fn steps(&self) -> u64 {
        self.info.load(Relaxed) >> STEPS_SHIFT
    }
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

/// A date and time of day as a hardware clock keeps it, taken to be UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Civil {
    /// Seconds since 1970-01-01T00:00:00Z, counting every day as 86400
    /// seconds; `None` if a field is out of range (the year must be 1970 to
    /// 9999). A second of 60, which a clock may show during a leap second,
    /// is read as 59: Unix time has no name for it.
    pub fn unix_seconds(&self) -> Option<u64> {
        let Civil { year, month, day, hour, minute, second } = *self;
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        if !(1970..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || day < 1
            || day > days[month as usize - 1]
            || hour > 23
            || minute > 59
            || second > 60
        {
            return None;
        }
        // Days from the civil date, after Howard Hinnant's `days_from_civil`:
        // years start in March, so the leap day is the last of its year.
        let y = u64::from(if month <= 2 { year - 1 } else { year });
        let era = y / 400;
        let year_of_era = y - era * 400;
        let month_from_march = u64::from((month + 9) % 12);
        let day_of_year = (153 * month_from_march + 2) / 5 + u64::from(day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        // 719468 days from 0000-03-01 to 1970-01-01.
        let days = era * 146_097 + day_of_era - 719_468;
        Some(days * 86_400 + u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second.min(59)))
    }
}

/// `seconds` since 1970 and `nanosecond` within the second (taken as
/// 999 999 999 if more) as nanoseconds since 1970; `None` for a time a `u64`
/// of nanoseconds cannot hold, which is one after July 2554. Every hardware
/// clock's reading goes through this: a clock that reads such a year is no
/// clock, and must not be an overflow.
pub fn nanoseconds(seconds: u64, nanosecond: u32) -> Option<u64> {
    seconds.checked_mul(1_000_000_000)?.checked_add(u64::from(nanosecond.min(999_999_999)))
}

/// The value of UEFI's `EFI_TIME.TimeZone` that means the clock has no zone
/// (`EFI_UNSPECIFIED_TIMEZONE`, UEFI 2.10 section 8.3).
pub const UNSPECIFIED_ZONE: i16 = 0x7ff;

/// The firmware's time (UEFI `GetTime`) in nanoseconds of UTC since 1970, and
/// whether the firmware gave a time zone. `zone` is in minutes, and "Localtime
/// = UTC - TimeZone" (UEFI 2.10 section 8.3), so UTC is the time shown plus
/// the zone. With no zone, or one outside a day either way, the time shown is
/// taken to be UTC and the answer says the firmware did not vouch for that.
/// `None` for a date that is not one, or a time before 1970 or past what a
/// `u64` of nanoseconds holds.
pub fn firmware_time(shown: Civil, nanosecond: u32, zone: i16) -> Option<(u64, bool)> {
    let zoned = zone != UNSPECIFIED_ZONE && (-1440..=1440).contains(&zone);
    let offset = if zoned { i64::from(zone) * 60 } else { 0 };
    let seconds = shown.unix_seconds()?.checked_add_signed(offset)?;
    Some((nanoseconds(seconds, nanosecond)?, zoned))
}
