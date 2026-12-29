//! Dates for the shell's `date` command (docs/design-tls.md 7): seconds since 1970 (UTC, no leap seconds) and
//! `YYYY-MM-DD HH:MM:SS`, in one form that is read and one that is written.

use core::fmt;

/// Seconds since 1970-01-01 00:00:00 UTC of the time `date` and `time` (`HH:MM` or `HH:MM:SS`) say, and nothing else
/// is taken: no zone, no other order, no two-digit year, no day that the month does not have. The year is 1970 to
/// 2261, which is what the system's clock can carry (2^63 ns).
pub fn parse(date: &str, time: &str) -> Option<u64> {
    let time = time.strip_suffix('Z').unwrap_or(time);
    let mut d = date.split('-');
    let (y, m, day) = (number(d.next()?, 4)?, number(d.next()?, 2)?, number(d.next()?, 2)?);
    if d.next().is_some() || !(1970..=2261).contains(&y) || !(1..=12).contains(&m) || day < 1 || day > days_in(y, m) {
        return None;
    }
    let mut t = time.split(':');
    let (h, min) = (number(t.next()?, 2)?, number(t.next()?, 2)?);
    let s = match t.next() {
        Some(s) => number(s, 2)?,
        None => 0,
    };
    if t.next().is_some() || h > 23 || min > 59 || s > 59 {
        return None;
    }
    let days = u64::try_from(days_from_civil(y as i64, m as i64, day as i64)).ok()?;
    let seconds = days * 86_400 + h * 3600 + min * 60 + s;
    // 2^63 ns is the year 2262.
    (seconds < (1 << 63) / 1_000_000_000).then_some(seconds)
}

/// Exactly `width` decimal digits.
fn number(text: &str, width: usize) -> Option<u64> {
    if text.len() != width || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn days_in(year: u64, month: u64) -> u64 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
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

/// The day of a time as `YYYY-MM-DD`, for seconds since 1970.
pub struct Day(pub u64);

impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = civil_from_days((self.0 / 86_400) as i64);
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

/// A time as `YYYY-MM-DD HH:MM:SS UTC`, for seconds since 1970.
pub struct Stamp(pub u64);

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = civil_from_days((self.0 / 86_400) as i64);
        let s = self.0 % 86_400;
        write!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", s / 3600, s % 3600 / 60, s % 60)
    }
}
