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

/// The file's first line: a file without it, an empty one too, is damaged.
const FIRST: &str = "time 1";

impl Settings {
    /// Reads the file: `FIRST`, then a line a setting. `None` for anything else.
    pub fn read(text: &[u8]) -> Option<Settings> {
        let mut lines = core::str::from_utf8(text).ok()?.lines();
        if lines.next()? != FIRST {
            return None;
        }
        let mut settings = Settings::default();
        for line in lines {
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
        writeln!(f, "{FIRST}")?;
        if let Some(zone) = self.zone {
            writeln!(f, "zone {}", Zone(zone))?;
        }
        if let Some(local) = self.local {
            writeln!(f, "hardware {}", if local { "local" } else { "utc" })?;
        }
        Ok(())
    }
}

/// The operators asked where nobody has named others.
pub const SERVERS: [&str; 2] = ["time.cloudflare.com", "nts.netnod.se"];
/// The longest name of a server (a DNS name).
pub const NAME_MOST: usize = 253;

/// What the owner has said of network time, as `.nacre/time-network` keeps it:
/// a file of its own, so that an older build still reads `.nacre/time`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network<'a> {
    pub on: bool,
    /// Two operators: two different names.
    pub servers: [&'a str; 2],
    /// The newest time two operators have agreed on, in seconds since 1970;
    /// 0 for none.
    pub last: u64,
}

const NETWORK_FIRST: &str = "time-network 1";

/// Whether `name` can be a server's: the characters of a host name.
pub fn server_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= NAME_MOST && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

impl<'a> Network<'a> {
    /// What holds where there is no file.
    pub const DEFAULT: Network<'static> = Network { on: true, servers: SERVERS, last: 0 };

    /// Reads the file. `None` for anything that is not it: then the network is
    /// not asked, and that is said.
    pub fn read(text: &'a [u8]) -> Option<Network<'a>> {
        let mut lines = core::str::from_utf8(text).ok()?.lines();
        if lines.next()? != NETWORK_FIRST {
            return None;
        }
        let (mut network, mut named) = (Network::DEFAULT, 0);
        for line in lines {
            match line.split_once(' ')? {
                ("network", "on") => network.on = true,
                ("network", "off") => network.on = false,
                ("server", name) if named < 2 && server_name(name) => {
                    network.servers[named] = name;
                    named += 1;
                }
                ("last", seconds) => network.last = seconds.parse().ok()?,
                _ => return None,
            }
        }
        // One operator cannot agree with itself.
        let two = named != 1 && !network.servers[0].eq_ignore_ascii_case(network.servers[1]);
        two.then_some(network)
    }
}

impl fmt::Display for Network<'_> {
    /// The file.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{NETWORK_FIRST}")?;
        writeln!(f, "network {}", if self.on { "on" } else { "off" })?;
        if self.servers != SERVERS {
            for name in self.servers {
                writeln!(f, "server {name}")?;
            }
        }
        if self.last != 0 {
            writeln!(f, "last {}", self.last)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod network_tests {
    extern crate std;
    use super::*;
    use std::string::ToString;

    #[test]
    fn the_network_file_is_read_back() {
        for network in [Network::DEFAULT, Network { on: false, servers: ["a.test", "b.test"], last: 1_800_000_000 }] {
            assert_eq!(Network::read(network.to_string().as_bytes()), Some(network));
        }
        assert_eq!(Network::read(b"time-network 1\n"), Some(Network::DEFAULT));
    }

    #[test]
    fn a_file_that_is_not_it_is_refused() {
        for text in [
            &b""[..],
            b"time 1\n",
            b"time-network 1\nnetwork maybe\n",
            b"time-network 1\nserver a.test\n",
            b"time-network 1\nserver a.test\nserver A.TEST\n",
            b"time-network 1\nserver a.test\nserver b.test\nserver c.test\n",
            b"time-network 1\nserver a test\nserver b.test\n",
            b"time-network 1\nlast soon\n",
        ] {
            assert_eq!(Network::read(text), None, "{text:?}");
        }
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
    /// The machine's clock, already set again by settings in this start.
    Corrected,
    /// Typed, or from the network, or there is none.
    Other,
}

/// What is to be done to the kernel's clock for the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Nothing,
    /// Give or take away the zone; the time stays.
    Zone(Option<i16>),
    /// Set the time `shift` minutes from what it is, as the machine's clock
    /// read with `zone`.
    Correct { shift: i32, zone: i16 },
}

/// `held` is the zone the kernel has.
///
/// The machine's clock is set again **once in a start**, when both its keeping
/// (`date hardware`) and the zone are first said: with only one, nothing is
/// known that was not known before. After that **no setting moves the time**.
/// A time already worked out is right across a change of daylight saving, and
/// only the zone it is shown in is new; nothing tells that from a zone that was
/// mistyped. The next start reads the machine's clock by what is saved. The
/// kernel keeps the zone the time was worked out with.
pub fn change(reading: Reading, held: Option<i16>, settings: Settings) -> Change {
    match (reading, settings.local.zip(settings.zone)) {
        (Reading::Hardware, Some((local, zone))) => {
            Change::Correct { shift: if local { -i32::from(zone) } else { 0 }, zone }
        }
        (Reading::Corrected, _) => Change::Nothing,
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
        for settings in [Settings { zone: Some(-330), local: Some(true) }, Settings::default()] {
            assert_eq!(Settings::read(settings.to_string().as_bytes()), Some(settings));
        }
        assert_eq!(Settings::read(b""), None);
        assert_eq!(Settings::read(b"zone +01:00\n"), None);
        assert_eq!(Settings::read(b"time 1\nzone here\n"), None);
    }

    /// The machine's clock shows `clock` minutes of some day; a start reads it
    /// with the settings; the answer is UTC in the same minutes.
    fn start(clock: i32, settings: Settings) -> i32 {
        match change(Reading::Hardware, None, settings) {
            Change::Correct { shift, .. } => clock + shift,
            _ => clock,
        }
    }

    fn local(zone: i16) -> Settings {
        Settings { zone: Some(zone), local: Some(true) }
    }

    #[test]
    fn the_machines_clock_is_corrected_once_and_only_when_both_are_said() {
        use Reading::{Corrected, FirmwareZoned, Hardware, Other};
        let both = local(60);
        assert_eq!(change(Hardware, None, both), Change::Correct { shift: -60, zone: 60 });
        let utc = Settings { local: Some(false), ..both };
        assert_eq!(change(Hardware, None, utc), Change::Correct { shift: 0, zone: 60 });
        let zone = Settings { local: None, ..both };
        assert_eq!(change(Hardware, None, zone), Change::Zone(Some(60)));
        // Once corrected, nothing moves it: not the zone, not the keeping.
        for settings in [local(120), utc, zone, Settings::default()] {
            assert_eq!(change(Corrected, Some(60), settings), Change::Nothing);
        }
        assert_eq!(change(FirmwareZoned, None, both), Change::Zone(Some(60)));
        assert_eq!(change(Other, Some(60), Settings::default()), Change::Zone(None));
        assert_eq!(change(Other, Some(60), both), Change::Nothing);
    }

    #[test]
    fn a_change_of_daylight_saving_while_running_keeps_the_time() {
        // Started at 14:00 on the machine's clock, local, +01:00: 13:00 UTC.
        let utc = start(14 * 60, local(60));
        assert_eq!(utc, 13 * 60);
        // The clocks change and the owner gives the new zone: UTC stays, and
        // what is shown moves to 15:00.
        assert_eq!(change(Reading::Corrected, Some(60), local(120)), Change::Nothing);
        assert_eq!(utc + 120, 15 * 60);
    }

    #[test]
    fn a_mistyped_zone_is_right_after_a_restart() {
        // +03:00 for +02:00: UTC an hour early, and it stays so until the next
        // start, which reads the machine's clock by the zone then saved.
        assert_eq!(start(14 * 60, local(180)), 11 * 60);
        assert_eq!(change(Reading::Corrected, Some(180), local(120)), Change::Nothing);
        assert_eq!(start(14 * 60, local(120)), 12 * 60);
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
