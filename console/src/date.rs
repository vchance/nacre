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

/// A zone as it is typed and written: a fixed offset east of UTC in minutes.
/// `+01:00`, `-05:30`, `+1`, `utc`. At most 14 hours, the furthest there is.
pub fn parse_zone(text: &str) -> Option<i16> {
    if text.eq_ignore_ascii_case("utc") {
        return Some(0);
    }
    let (sign, rest) = match text.split_at_checked(1)? {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "00"));
    if hours.is_empty() || hours.len() > 2 || !hours.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = (hours.parse::<i16>().ok()?, number(minutes, 2)? as i16);
    let total = hours.checked_mul(60)?.checked_add(minutes)?;
    (minutes < 60 && total <= 14 * 60).then_some(sign * total)
}

/// `+01:00`.
pub struct Zone(pub i16);

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.unsigned_abs();
        write!(f, "{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    }
}

/// A time as it is shown: seconds since 1970 UTC, in the zone if one is given
/// (`2027-03-01 13:00:00 +01:00`), else as `Stamp`.
pub struct Local(pub u64, pub Option<i16>);

impl fmt::Display for Local {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(zone) = self.1 else { return Stamp(self.0).fmt(f) };
        let seconds = self.0.saturating_add_signed(i64::from(zone) * 60);
        let (y, m, d) = civil_from_days((seconds / 86_400) as i64);
        let s = seconds % 86_400;
        write!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} {}", s / 3600, s % 3600 / 60, s % 60, Zone(zone))
    }
}

/// What the owner has said of time, as `.nacre/time` on the pool keeps it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `date zone`.
    pub zone: Option<i16>,
    /// `date hardware`: whether the machine's clock keeps local time.
    pub local: Option<bool>,
}

impl Settings {
    /// Reads the file: a line a setting. `None` if a line is none of them.
    pub fn read(text: &[u8]) -> Option<Settings> {
        let mut settings = Settings::default();
        for line in core::str::from_utf8(text).ok()?.lines() {
            match line.split_once(' ')? {
                ("zone", zone) => settings.zone = Some(parse_zone(zone)?),
                ("hardware", "local") => settings.local = Some(true),
                ("hardware", "utc") => settings.local = Some(false),
                _ => return None,
            }
        }
        Some(settings)
    }
}

impl fmt::Display for Settings {
    /// The file.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(zone) = self.zone {
            writeln!(f, "zone {}", Zone(zone))?;
        }
        if let Some(local) = self.local {
            writeln!(f, "hardware {}", if local { "local" } else { "utc" })?;
        }
        Ok(())
    }
}

/// What the clock's reading is, as far as the settings are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The machine's clock as read at boot, about which the firmware said no
    /// zone.
    Hardware,
    /// The same, and the firmware gave a zone, so the kernel has UTC already
    /// (by the firmware's word).
    FirmwareZoned,
    /// The machine's clock, set again by these settings.
    Corrected,
    /// Typed, or from the network, or there is none.
    Other,
}

/// What is to be done to the kernel's clock so that it is as the settings say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Nothing,
    /// Give or take away the zone; the time stays.
    Zone(Option<i16>),
    /// Set the time `shift` minutes from what it is, as the machine's clock
    /// read with `zone`; `taken` is then what has been taken from that clock.
    Correct { shift: i32, zone: i16, taken: i16 },
    /// Nothing now: the time was worked out with what was said before.
    NextStart,
}

/// `held` is the zone the kernel has; `taken` is how many minutes have been
/// taken from the machine's clock to make the time (0 unless `Corrected`).
///
/// The machine's clock is set again only when both its keeping (`date
/// hardware`) and the zone are said: with only one, nothing is known that was
/// not known before.
pub fn change(reading: Reading, held: Option<i16>, taken: i16, settings: Settings) -> Change {
    let said = settings.local.zip(settings.zone);
    match (reading, said) {
        (Reading::Hardware | Reading::Corrected, Some((local, zone))) => {
            let now = if local { zone } else { 0 };
            let shift = i32::from(taken) - i32::from(now);
            if reading == Reading::Corrected && shift == 0 && held == Some(zone) {
                Change::Nothing
            } else {
                Change::Correct { shift, zone, taken: now }
            }
        }
        (Reading::Corrected, None) => Change::NextStart,
        _ if held != settings.zone => Change::Zone(settings.zone),
        _ => Change::Nothing,
    }
}

#[cfg(test)]
mod zone_tests {
    extern crate std;
    use super::*;
    use std::string::ToString;

    #[test]
    fn a_zone_is_read_and_written() {
        for (text, minutes) in [("+01:00", 60), ("-05:30", -330), ("+1", 60), ("utc", 0), ("-0", 0), ("+14", 840)] {
            assert_eq!(parse_zone(text), Some(minutes), "{text}");
        }
        for text in ["", "1", "+", "+15", "+01:60", "+1:5", "+001", "CET", "+14:01", "é"] {
            assert_eq!(parse_zone(text), None, "{text}");
        }
        assert_eq!(Zone(-330).to_string(), "-05:30");
        assert_eq!(Local(0, Some(60)).to_string(), "1970-01-01 01:00:00 +01:00");
        assert_eq!(Local(0, None).to_string(), "1970-01-01 00:00:00 UTC");
    }

    #[test]
    fn the_settings_file_is_read_back() {
        let settings = Settings { zone: Some(-330), local: Some(true) };
        assert_eq!(Settings::read(settings.to_string().as_bytes()), Some(settings));
        assert_eq!(Settings::read(b""), Some(Settings::default()));
        assert_eq!(Settings::read(b"zone here\n"), None);
    }

    #[test]
    fn the_machines_clock_is_corrected_once_and_only_when_both_are_said() {
        use Reading::{Corrected, FirmwareZoned, Hardware, Other};
        let both = Settings { zone: Some(60), local: Some(true) };
        let correct = |shift, taken| Change::Correct { shift, zone: 60, taken };
        assert_eq!(change(Hardware, None, 0, both), correct(-60, 60));
        assert_eq!(change(Corrected, Some(60), 60, both), Change::Nothing);
        assert_eq!(change(Corrected, Some(120), 120, both), correct(60, 60));
        let utc = Settings { local: Some(false), ..both };
        assert_eq!(change(Hardware, None, 0, utc), correct(0, 0));
        assert_eq!(change(Corrected, Some(60), 60, utc), correct(60, 0));
        let zone = Settings { local: None, ..both };
        assert_eq!(change(Hardware, None, 0, zone), Change::Zone(Some(60)));
        assert_eq!(change(Corrected, Some(60), 60, zone), Change::NextStart);
        assert_eq!(change(FirmwareZoned, None, 0, both), Change::Zone(Some(60)));
        assert_eq!(change(Other, Some(60), 0, Settings::default()), Change::Zone(None));
        assert_eq!(change(Other, Some(60), 0, both), Change::Nothing);
    }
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
