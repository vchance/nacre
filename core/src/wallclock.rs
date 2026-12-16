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
//! **A reading is one moment's.** The clock is two words, the offset and the
//! info word (the source and the count of steps), and `TIME_READ` gives both:
//! a reader that sees the same count in two readings must be able to take
//! the difference of their times as time that passed. So the two are read as
//! a pair, by a sequence count (as Linux's `seqcount`): a writer makes the
//! count odd, replaces both words and makes it even again; a reader loads the
//! count, the words, and the count again, and tries again if the count was
//! odd or has changed. Writers exclude each other with a lock. A reader
//! takes no lock and writes nothing shared unless a writer was in its way
//! `TRIES` times running, and then it takes the writers' lock once, so a
//! read is bounded whatever writers do.

use crate::sync::SpinLock;
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Relaxed, SeqCst};

pub use abi::time::{EARLIEST, SOURCE_MASK, STEPS_SHIFT, source};

/// The first time `TIME_SET` does not take: 2^63 ns, in the year 2262. Past
/// it a reading could not be carried forward by the monotonic clock without
/// saturating, and the clock would stop.
pub const LATEST: u64 = 1 << 63;

/// How often a reader tries without a lock before it waits for the writers.
const TRIES: usize = 4;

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
    /// Even while `offset` and `info` are a pair; odd while a writer is
    /// replacing them. Changed with `writer` held.
    sequence: AtomicU64,
    /// Wall-clock time less monotonic time. Meaningless while `info` is 0.
    offset: AtomicU64,
    /// 0 until the clock is first given a time: then the source and steps.
    info: AtomicU64,
    reads: AtomicU64,
    /// One writer at a time.
    writer: SpinLock<()>,
}

macro_rules! wall_clock_new {
    () => {
        WallClock {
            sequence: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            info: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            writer: SpinLock::new(()),
        }
    };
}

impl WallClock {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        wall_clock_new!()
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        wall_clock_new!()
    }

    /// Replaces the offset, and the info word with what `next` makes of it,
    /// as one change to every reader.
    ///
    /// Every access to the three words is `SeqCst`: the sequence count's
    /// argument is about one order of all of them (a reader whose two loads
    /// of the count are equal and even has no writer's stores between them
    /// in that order), and that is the ordering that gives one.
    fn replace(&self, offset: u64, next: impl FnOnce(u64) -> u64) {
        let _writer = self.writer.lock();
        let sequence = self.sequence.load(SeqCst);
        self.sequence.store(sequence.wrapping_add(1), SeqCst);
        self.offset.store(offset, SeqCst);
        self.info.store(next(self.info.load(SeqCst)), SeqCst);
        self.sequence.store(sequence.wrapping_add(2), SeqCst);
    }

    /// The offset and the info word of one moment.
    fn pair(&self) -> (u64, u64) {
        for _ in 0..TRIES {
            let before = self.sequence.load(SeqCst);
            if before & 1 == 0 {
                let pair = (self.offset.load(SeqCst), self.info.load(SeqCst));
                if self.sequence.load(SeqCst) == before {
                    return pair;
                }
            }
            core::hint::spin_loop();
        }
        // Writers kept coming: wait for them, once.
        let _writer = self.writer.lock();
        (self.offset.load(SeqCst), self.info.load(SeqCst))
    }

    /// The hardware clock `from` read `wall` when the monotonic clock read
    /// `monotonic`. At boot, once. False, and nothing changes, if the reading
    /// is before `EARLIEST`: a clock that has lost its battery is no clock.
    pub fn start(&self, from: u64, wall: u64, monotonic: u64) -> bool {
        if wall < EARLIEST || from == source::NONE {
            return false;
        }
        self.replace(wall - monotonic.min(wall), |_| from);
        true
    }

    /// `TIME_SET`: it is `wall` now, at `monotonic`. False for a time before
    /// `EARLIEST` or not before `LATEST`.
    pub fn set(&self, wall: u64, monotonic: u64) -> bool {
        if !(EARLIEST..LATEST).contains(&wall) {
            return false;
        }
        self.replace(wall - monotonic.min(wall), |info| ((info >> STEPS_SHIFT) + 1) << STEPS_SHIFT | source::SET);
        true
    }

    /// The time at `monotonic` on the monotonic clock; `None` if the clock
    /// was never started or set. The time and the count of steps are of one
    /// moment: no reading has the time of after a step with the count of
    /// before it, or the other way round.
    pub fn read(&self, monotonic: u64) -> Option<Reading> {
        let (boot, info) = self.pair();
        if info & SOURCE_MASK == source::NONE {
            return None;
        }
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
        self.info.load(SeqCst) >> STEPS_SHIFT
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

/// How far apart, at most, the CMOS clock and the firmware's time may be and
/// still be the same time: five minutes. The firmware's time is old by the
/// time it is compared (the firmware may run for a minute after it is asked,
/// measured by a counter whose calibration is seconds out on a loaded
/// emulator); time zones are a quarter of an hour apart at the least.
pub const AGREE_NS: u64 = 300_000_000_000;

/// What a PC's wall clock at boot rests on, for the log. The firmware's time
/// is the CMOS clock's, read by the firmware, so the two agreeing shows
/// nothing by itself: only a firmware that gives a time zone says what the
/// clock keeps (UEFI 2.10 section 8.3: with no zone, "the time is interpreted
/// as a local time").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The CMOS clock, with no firmware time to hold against it.
    CmosAlone,
    /// The CMOS clock; the firmware gave a time with a zone, and as UTC it
    /// is the CMOS clock's: the clock keeps UTC.
    Confirmed,
    /// The CMOS clock; the firmware gave the same time and no zone, which
    /// shows only that both read the same clock.
    Unconfirmed,
    /// The firmware's time, with its zone; there was no CMOS reading.
    FirmwareZoned,
    /// The firmware's time, which had no zone; there was no CMOS reading.
    FirmwareUnzoned,
    /// The firmware's time, with its zone; the CMOS clock is more than
    /// `AGREE_NS` from it, as a clock kept in local time is.
    DisagreesZoned,
    /// The firmware's time, which had no zone; the CMOS clock is more than
    /// `AGREE_NS` from it, which nothing here explains.
    DisagreesUnzoned,
}

impl Standing {
    /// What follows the source's name in the boot log. "confirmed" is said
    /// only when the firmware gave a zone.
    pub fn note(self) -> &'static str {
        match self {
            Standing::CmosAlone => ", taken to be UTC",
            Standing::Confirmed => ", confirmed as UTC by the firmware's time and zone",
            Standing::Unconfirmed | Standing::FirmwareUnzoned => {
                ", taken to be UTC: unconfirmed (firmware gave no zone)"
            }
            Standing::FirmwareZoned => "",
            Standing::DisagreesZoned => "; the CMOS clock does NOT agree: it may keep local time",
            Standing::DisagreesUnzoned => {
                ", taken to be UTC: unconfirmed (firmware gave no zone); the CMOS clock does NOT agree"
            }
        }
    }
}

/// A PC's wall-clock time at boot: the source, the time, what the monotonic
/// clock read then, and what it rests on. `firmware` is the firmware's time
/// as UTC, when on the monotonic clock it was read, and whether it had a
/// zone (`firmware_time`); `cmos` is the CMOS clock's reading, taken to be
/// UTC, and when it was read, which is later.
///
/// Where the two are within `AGREE_NS` the CMOS reading is used, being the
/// fresher. Further apart, the firmware's is: with a zone it is UTC, and
/// without one it is no worse a guess.
pub fn pc_boot_time(
    firmware: Option<(u64, u64, bool)>,
    cmos: Option<(u64, u64)>,
) -> Option<(u64, u64, u64, Standing)> {
    let Some((wall, at, zoned)) = firmware else {
        let (wall, now) = cmos?;
        return Some((source::CMOS, wall, now, Standing::CmosAlone));
    };
    let Some((fresh, now)) = cmos else {
        let standing = if zoned { Standing::FirmwareZoned } else { Standing::FirmwareUnzoned };
        return Some((source::FIRMWARE, wall, at, standing));
    };
    let carried = wall.saturating_add(now.saturating_sub(at));
    if carried.abs_diff(fresh) <= AGREE_NS {
        let standing = if zoned { Standing::Confirmed } else { Standing::Unconfirmed };
        return Some((source::CMOS, fresh, now, standing));
    }
    let standing = if zoned { Standing::DisagreesZoned } else { Standing::DisagreesUnzoned };
    Some((source::FIRMWARE, wall, at, standing))
}
