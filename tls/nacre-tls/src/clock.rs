//! The clock rules (docs/design-tls.md 7). The check of dates is rustls' and webpki's, with the
//! clock as read; the rules here only refuse to *start* when the clock cannot be right.
use alloc::string::String;
use alloc::sync::Arc;
use core::fmt;

/// 2024-01-01 00:00:00 UTC: no clock of ours is earlier (`abi::time::EARLIEST`).
pub const EARLIEST: u64 = 1_704_067_200;

/// The day the list of trust anchors in this build was published (`third_party/ROOTS_DATE`),
/// as seconds since 1970 at 00:00 UTC. No honest clock is earlier than the data in the image.
pub const ROOTS_PUBLISHED: u64 = parse_published(include_str!("../../../third_party/ROOTS_DATE"));

/// The clock a program has: seconds since 1970, taken to be UTC, and where it came from.
pub trait Clock: Send + Sync {
    /// `None`: the system has no clock (not read, not set).
    fn unix_time(&self) -> Option<u64>;
    /// Where the time came from, for the message ("the firmware's clock", "set by hand").
    fn source(&self) -> &str {
        "the system clock"
    }
}

/// What the clock said when something failed, for the user to judge the clock and not only the
/// server (design 7, rule 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub unix: u64,
    pub source: String,
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the clock says ")?;
        date(self.unix, f)?;
        write!(f, ", from {}, not confirmed as UTC", self.source)
    }
}

/// `YYYY-MM-DD HH:MM` for a time since 1970.
pub fn date(unix: u64, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    write!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// Howard Hinnant's `civil_from_days`.
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// Evaluated while compiling (ROOTS_PUBLISHED): a panic here is a build error, never a run-time one.
#[allow(clippy::indexing_slicing, clippy::panic)]
const fn num(b: &[u8], from: usize, n: usize) -> i64 {
    let mut v = 0i64;
    let mut k = 0;
    while k < n {
        let c = b[from + k];
        assert!(c.is_ascii_digit(), "ROOTS_DATE: published is not YYYY-MM-DD");
        v = v * 10 + (c - b'0') as i64;
        k += 1;
    }
    v
}

/// `published=YYYY-MM-DD` of `ROOTS_DATE`, at compile time. A build fails if it is not there.
// Evaluated while compiling (ROOTS_PUBLISHED): a panic here is a build error, never a run-time one.
#[allow(clippy::indexing_slicing, clippy::panic)]
const fn parse_published(text: &str) -> u64 {
    let b = text.as_bytes();
    let key = b"published=";
    let mut i = 0;
    while i + key.len() + 10 <= b.len() {
        let mut j = 0;
        while j < key.len() && b[i + j] == key[j] {
            j += 1;
        }
        if j == key.len() && (i == 0 || b[i - 1] == b'\n') {
            let s = i + key.len();
            assert!(b[s + 4] == b'-' && b[s + 7] == b'-', "ROOTS_DATE: published is not YYYY-MM-DD");
            return (days_from_civil(num(b, s, 4), num(b, s + 5, 2), num(b, s + 8, 2)) * 86_400) as u64;
        }
        i += 1;
    }
    panic!("ROOTS_DATE has no published= line")
}

/// A year of 365 days: the age at which the list of authorities in the image is said to be old (design 5).
pub const STALE_AFTER: u64 = 365 * 86_400;

/// When the list of authorities was published, if `now` is more than a year after it: the line "the list of authorities in this image
/// is from ..." is for that (design 5). It never refuses.
pub const fn stale_roots(now: u64) -> Option<u64> {
    if now > ROOTS_PUBLISHED && now - ROOTS_PUBLISHED > STALE_AFTER { Some(ROOTS_PUBLISHED) } else { None }
}

/// The earliest time we accept from a clock: never before the data in the image.
pub const fn floor() -> u64 {
    if ROOTS_PUBLISHED > EARLIEST { ROOTS_PUBLISHED } else { EARLIEST }
}

/// Rule 1 and 2 of design 7. `Ok(now)` when the clock may be used.
pub(crate) fn check(clock: &dyn Clock, floor: u64) -> Result<u64, crate::Refusal> {
    match clock.unix_time() {
        None => Err(crate::Refusal::NoClock),
        Some(now) if now < floor => Err(crate::Refusal::ClockTooEarly {
            reading: Reading { unix: now, source: clock.source().into() },
            floor,
        }),
        Some(now) => Ok(now),
    }
}

/// What rustls asks for the time: the clock, never earlier than the floor. A clock that goes
/// back below it in the middle of a connection is "no time", which rustls refuses.
pub(crate) struct Provider {
    pub clock: Arc<dyn Clock>,
    pub floor: u64,
}

impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("clock::Provider")
    }
}

impl rustls::time_provider::TimeProvider for Provider {
    fn current_time(&self) -> Option<rustls::pki_types::UnixTime> {
        let now = self.clock.unix_time()?;
        if now < self.floor {
            return None;
        }
        Some(rustls::pki_types::UnixTime::since_unix_epoch(core::time::Duration::from_secs(now)))
    }
}
