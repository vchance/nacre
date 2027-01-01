//! Wall-clock time (`docs/entropy-and-time.md`): nanoseconds of UTC since
//! 1970-01-01T00:00:00, not counting leap seconds (Unix time).
//!
//! The kernel reads a hardware clock once, at boot, and from then on the wall
//! clock is that reading carried forward by the monotonic clock: one number,
//! `offset`, the wall-clock time at which the monotonic clock read 0. So it
//! never goes back unless it is set (`set`), which replaces the offset and
//! counts a step. Nothing here slews, disciplines or knows of leap seconds:
//! that is a time service's work, through `TIME_SET_FROM`.
//!
//! **A reading is one moment's.** The clock is a few words (the offset, the
//! info word of source and count of steps, the bound and when it was given,
//! the zone and the boot's standing), and `TIME_READ` gives them together: a
//! reader that sees the same count in two readings must be able to take the
//! difference of their times as time that passed, and no reading may pair a
//! time with the bound of another. So they are read as one, by a sequence
//! count (as Linux's `seqcount`): a writer makes the count odd, replaces the
//! words and makes it even again; a reader loads the count, the words, and
//! the count again, and tries again if the count was odd or has changed.
//! Writers exclude each other with a lock. A reader
//! takes no lock and writes nothing shared unless a writer was in its way
//! `TRIES` times running, and then it takes the writers' lock once, so a
//! read is bounded whatever writers do.

use crate::sync::SpinLock;
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Relaxed, SeqCst};

pub use abi::time::{BOUND_UNKNOWN, EARLIEST, SOURCE_MASK, STEPS_SHIFT, ZONE_CLEAR, source, standing};
use abi::time::{BOUND_GROWTH, zone_minutes};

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
    /// How far off the time may be, in nanoseconds, grown to `monotonic`; or
    /// `BOUND_UNKNOWN`.
    pub bound: u64,
    /// A zone word (`abi::time::zone_word`), or 0.
    pub zone: u64,
    /// `standing`.
    pub standing: u64,
}

/// The words a writer replaces together.
#[derive(Clone, Copy)]
struct Words {
    /// Wall-clock time less monotonic time. Meaningless while `info` is 0.
    offset: u64,
    /// 0 until the clock is first given a time: then the source and steps.
    info: u64,
    /// The bound as it was given, and what the monotonic clock read then.
    bound: u64,
    since: u64,
    /// The zone word, and the standing above `STANDING_SHIFT`.
    rests: u64,
}

const STANDING_SHIFT: u32 = 16;
const ZONE_MASK: u64 = (1 << STANDING_SHIFT) - 1;

/// The words' places in `WallClock::words`.
const OFFSET: usize = 0;
const INFO: usize = 1;
const BOUND: usize = 2;
const SINCE: usize = 3;
const RESTS: usize = 4;

pub struct WallClock {
    /// Even while `words` belong together; odd while a writer is replacing
    /// them. Changed with `writer` held.
    sequence: AtomicU64,
    /// `Words`, each at its place.
    words: [AtomicU64; 5],
    reads: AtomicU64,
    /// One writer at a time.
    writer: SpinLock<()>,
}

macro_rules! wall_clock_new {
    () => {
        WallClock {
            sequence: AtomicU64::new(0),
            words: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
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

    fn load(&self) -> Words {
        Words {
            offset: self.words[OFFSET].load(SeqCst),
            info: self.words[INFO].load(SeqCst),
            bound: self.words[BOUND].load(SeqCst),
            since: self.words[SINCE].load(SeqCst),
            rests: self.words[RESTS].load(SeqCst),
        }
    }

    /// Replaces the words with what `next` makes of them, as one change to
    /// every reader; nothing changes, and false, if it makes `None`.
    ///
    /// Every access to the words and the count is `SeqCst`: the sequence
    /// count's argument is about one order of all of them (a reader whose two
    /// loads of the count are equal and even has no writer's stores between
    /// them in that order), and that is the ordering that gives one.
    fn replace(&self, next: impl FnOnce(Words) -> Option<Words>) -> bool {
        let _writer = self.writer.lock();
        let Some(new) = next(self.load()) else {
            return false;
        };
        let sequence = self.sequence.load(SeqCst);
        self.sequence.store(sequence.wrapping_add(1), SeqCst);
        self.words[OFFSET].store(new.offset, SeqCst);
        self.words[INFO].store(new.info, SeqCst);
        self.words[BOUND].store(new.bound, SeqCst);
        self.words[SINCE].store(new.since, SeqCst);
        self.words[RESTS].store(new.rests, SeqCst);
        self.sequence.store(sequence.wrapping_add(2), SeqCst);
        true
    }

    /// The words of one moment.
    fn snapshot(&self) -> Words {
        for _ in 0..TRIES {
            let before = self.sequence.load(SeqCst);
            if before & 1 == 0 {
                let words = self.load();
                if self.sequence.load(SeqCst) == before {
                    return words;
                }
            }
            core::hint::spin_loop();
        }
        // Writers kept coming: wait for them, once.
        let _writer = self.writer.lock();
        self.load()
    }

    /// The hardware clock `from` read `wall` when the monotonic clock read
    /// `monotonic`, and `standing` is what that rests on. At boot, once.
    /// False, and nothing changes, if the reading is before `EARLIEST`: a
    /// clock that has lost its battery is no clock.
    pub fn start(&self, from: u64, wall: u64, monotonic: u64, standing: u64) -> bool {
        if wall < EARLIEST || from == source::NONE {
            return false;
        }
        self.replace(|_| {
            Some(Words {
                offset: wall - monotonic.min(wall),
                info: from,
                bound: BOUND_UNKNOWN,
                since: monotonic,
                rests: standing << STANDING_SHIFT,
            })
        })
    }

    /// `TIME_SET`: it is `wall` now, at `monotonic`, and nothing says how good
    /// that is. False for a time before `EARLIEST` or not before `LATEST`.
    pub fn set(&self, wall: u64, monotonic: u64) -> bool {
        self.set_from(wall, monotonic, source::SET, BOUND_UNKNOWN, 0)
    }

    /// `TIME_SET_FROM` with a time: as `set`, with where it is from, how far
    /// off it may be and the zone word (0 leaves the zone, `ZONE_CLEAR` takes
    /// it away). False, and nothing changes, for what the call refuses.
    pub fn set_from(&self, wall: u64, monotonic: u64, from: u64, bound: u64, zone: u64) -> bool {
        let settable = [source::SET, source::NETWORK, source::UNPROVEN, source::ZONE];
        if !(EARLIEST..LATEST).contains(&wall) || !settable.contains(&from) || !zone_to_set(zone) {
            return false;
        }
        self.replace(|old| {
            let zone = zoned(old.rests, zone);
            if from == source::ZONE && zone == 0 {
                return None;
            }
            Some(Words {
                offset: wall - monotonic.min(wall),
                info: ((old.info >> STEPS_SHIFT) + 1) << STEPS_SHIFT | from,
                bound,
                since: monotonic,
                rests: zone,
            })
        })
    }

    /// `TIME_SET_FROM` with no time: the zone word alone. `Err` says why not:
    /// `NoZone` for a word that is no zone, or that would change the zone of a
    /// time worked out with it (source `ZONE`: the caller sets the time again,
    /// with `set_from`), `NoTime` if there is no time yet.
    pub fn set_zone(&self, zone: u64) -> Result<(), ZoneRefused> {
        if zone == 0 || !zone_to_set(zone) {
            return Err(ZoneRefused::NoZone);
        }
        let mut why = ZoneRefused::NoTime;
        let done = self.replace(|old| {
            if old.info & SOURCE_MASK == source::NONE {
                return None;
            }
            let new = zoned(old.rests, zone);
            if old.info & SOURCE_MASK == source::ZONE && new != old.rests & ZONE_MASK {
                why = ZoneRefused::NoZone;
                return None;
            }
            Some(Words { rests: old.rests & !ZONE_MASK | new, ..old })
        });
        if done { Ok(()) } else { Err(why) }
    }

    /// The time at `monotonic` on the monotonic clock; `None` if the clock
    /// was never started or set. Everything in it is of one moment: no
    /// reading has the time of after a step with the count, the bound or the
    /// source of before it, or the other way round.
    pub fn read(&self, monotonic: u64) -> Option<Reading> {
        let words = self.snapshot();
        if words.info & SOURCE_MASK == source::NONE {
            return None;
        }
        let bound = match words.bound {
            BOUND_UNKNOWN => BOUND_UNKNOWN,
            given => given.saturating_add(monotonic.saturating_sub(words.since) / BOUND_GROWTH),
        };
        Some(Reading {
            wall: words.offset.saturating_add(monotonic),
            monotonic,
            info: words.info,
            boot: words.offset,
            bound,
            zone: words.rests & ZONE_MASK,
            standing: words.rests >> STANDING_SHIFT,
        })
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
        self.words[INFO].load(SeqCst) >> STEPS_SHIFT
    }
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Why `set_zone` changed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneRefused {
    NoZone,
    NoTime,
}

/// Whether `word` is a zone word a caller may give: 0, `ZONE_CLEAR` or a zone.
fn zone_to_set(word: u64) -> bool {
    word == 0 || word == ZONE_CLEAR || zone_minutes(word).is_some()
}

/// The zone word after `word` is set over `rests`.
fn zoned(rests: u64, word: u64) -> u64 {
    match word {
        0 => rests & ZONE_MASK,
        ZONE_CLEAR => 0,
        word => word,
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
    /// Its number in `TIME_READ`'s eighth result.
    pub fn code(self) -> u64 {
        match self {
            Standing::CmosAlone => standing::CMOS_ALONE,
            Standing::Confirmed => standing::CONFIRMED,
            Standing::Unconfirmed => standing::UNCONFIRMED,
            Standing::FirmwareZoned => standing::FIRMWARE_ZONED,
            Standing::FirmwareUnzoned => standing::FIRMWARE_UNZONED,
            Standing::DisagreesZoned => standing::DISAGREES_ZONED,
            Standing::DisagreesUnzoned => standing::DISAGREES_UNZONED,
        }
    }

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
