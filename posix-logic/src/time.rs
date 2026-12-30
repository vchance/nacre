//! The calendar (proleptic Gregorian, UTC) and `strftime` of the "C" locale.

/// A time taken apart, as C's `struct tm` has it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tm {
    /// Seconds, 0 to 60.
    pub sec: i32,
    /// Minutes.
    pub min: i32,
    /// Hours, 0 to 23.
    pub hour: i32,
    /// Day of the month, from 1.
    pub mday: i32,
    /// Month, from 0.
    pub mon: i32,
    /// Years since 1900.
    pub year: i32,
    /// Day of the week, from Sunday.
    pub wday: i32,
    /// Day of the year, from 0.
    pub yday: i32,
}

/// Days from 1970-01-01 to the first day of `month` (0 to 11) of `year`.
fn days_to_month(year: i64, month: i64) -> i64 {
    // Count in years that start in March, so that a leap day is a year's last.
    let (year, month) = if month < 2 { (year - 1, month + 10) } else { (year, month - 2) };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * month + 2) / 5;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The year and month (0 to 11) and day (from 1) of a day counted from 1970.
fn date(days: i64) -> (i64, i64, i64) {
    let from_march = days + 719_468;
    let era = from_march.div_euclid(146_097);
    let of_era = from_march.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let year = era * 400 + year_of_era;
    if month < 10 { (year, month + 2, day) } else { (year + 1, month - 10, day) }
}

/// `seconds` since 1970 taken apart; `None` if the year does not fit.
pub fn split(seconds: i64) -> Option<Tm> {
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, mon, mday) = date(days);
    Some(Tm {
        sec: (of_day % 60) as i32,
        min: (of_day / 60 % 60) as i32,
        hour: (of_day / 3600) as i32,
        mday: mday as i32,
        mon: mon as i32,
        year: i32::try_from(year.checked_sub(1900)?).ok()?,
        wday: (days + 4).rem_euclid(7) as i32,
        yday: (days - days_to_month(year, 0)) as i32,
    })
}

/// The seconds since 1970 of `tm`, whose fields may be out of their ranges
/// (`mktime` allows it); `wday` and `yday` are not looked at.
pub fn join(tm: &Tm) -> i64 {
    let months = i64::from(tm.mon);
    let year = i64::from(tm.year) + 1900 + months.div_euclid(12);
    let days = days_to_month(year, months.rem_euclid(12)) + i64::from(tm.mday) - 1;
    days * 86_400 + i64::from(tm.hour) * 3600 + i64::from(tm.min) * 60 + i64::from(tm.sec)
}

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
    "December",
];

fn named(names: &[&'static str], at: i32) -> &'static str {
    usize::try_from(at).ok().and_then(|at| names.get(at)).copied().unwrap_or("?")
}

/// Where `strftime` writes: nothing is written past the end, and `length`
/// tells that there was more.
struct Out<'a> {
    into: &'a mut [u8],
    length: usize,
}

impl Out<'_> {
    fn put(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if let Some(to) = self.into.get_mut(self.length) {
                *to = byte;
            }
            self.length = self.length.saturating_add(1);
        }
    }

    fn text(&mut self, text: &str) {
        self.put(text.as_bytes());
    }

    /// `value` in at least `width` characters, filled with `fill`.
    fn number(&mut self, value: i64, width: usize, fill: u8) {
        let mut digits = [0u8; 20];
        let mut rest = value.unsigned_abs();
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        let written = digits.len() - at + usize::from(value < 0);
        if value < 0 && fill == b'0' {
            self.put(b"-");
        }
        for _ in written..width {
            self.put(&[fill]);
        }
        if value < 0 && fill != b'0' {
            self.put(b"-");
        }
        self.put(&digits[at..]);
    }

    /// One conversion. An unknown one is written as it stands.
    fn convert(&mut self, what: u8, tm: &Tm) {
        let year = i64::from(tm.year) + 1900;
        let hour12 = match tm.hour.rem_euclid(12) {
            0 => 12,
            h => h,
        };
        match what {
            b'a' => self.put(&named(&DAYS, tm.wday).as_bytes()[..named(&DAYS, tm.wday).len().min(3)]),
            b'A' => self.text(named(&DAYS, tm.wday)),
            b'b' | b'h' => self.put(&named(&MONTHS, tm.mon).as_bytes()[..named(&MONTHS, tm.mon).len().min(3)]),
            b'B' => self.text(named(&MONTHS, tm.mon)),
            b'c' => self.all(b"%a %b %e %H:%M:%S %Y", tm),
            b'C' => self.number(year.div_euclid(100), 2, b'0'),
            b'd' => self.number(tm.mday.into(), 2, b'0'),
            b'D' | b'x' => self.all(b"%m/%d/%y", tm),
            b'e' => self.number(tm.mday.into(), 2, b' '),
            b'F' => self.all(b"%Y-%m-%d", tm),
            b'g' | b'G' | b'V' => {
                // The ISO week belongs to the year its Thursday is in.
                let monday = (i64::from(tm.wday) + 6).rem_euclid(7);
                let thursday = days_to_month(year, tm.mon.into()) + i64::from(tm.mday) - 1 - monday + 3;
                let (of, _, _) = date(thursday);
                match what {
                    b'g' => self.number(of.rem_euclid(100), 2, b'0'),
                    b'G' => self.number(of, 1, b'0'),
                    _ => self.number((thursday - days_to_month(of, 0)) / 7 + 1, 2, b'0'),
                }
            }
            b'H' => self.number(tm.hour.into(), 2, b'0'),
            b'I' => self.number(hour12.into(), 2, b'0'),
            b'j' => self.number(i64::from(tm.yday) + 1, 3, b'0'),
            b'm' => self.number(i64::from(tm.mon) + 1, 2, b'0'),
            b'M' => self.number(tm.min.into(), 2, b'0'),
            b'n' => self.put(b"\n"),
            b'p' => self.text(if tm.hour < 12 { "AM" } else { "PM" }),
            b'r' => self.all(b"%I:%M:%S %p", tm),
            b'R' => self.all(b"%H:%M", tm),
            b'S' => self.number(tm.sec.into(), 2, b'0'),
            b't' => self.put(b"\t"),
            b'T' | b'X' => self.all(b"%H:%M:%S", tm),
            b'u' => self.number(if tm.wday == 0 { 7 } else { tm.wday.into() }, 1, b'0'),
            b'U' => self.number((i64::from(tm.yday) + 7 - i64::from(tm.wday)) / 7, 2, b'0'),
            b'w' => self.number(tm.wday.into(), 1, b'0'),
            b'W' => self.number((i64::from(tm.yday) + 7 - (i64::from(tm.wday) + 6).rem_euclid(7)) / 7, 2, b'0'),
            b'y' => self.number(year.rem_euclid(100), 2, b'0'),
            b'Y' => self.number(year, 1, b'0'),
            b'z' => self.put(b"+0000"),
            b'Z' => self.put(b"UTC"),
            b'%' => self.put(b"%"),
            other => self.put(&[b'%', other]),
        }
    }

    /// A format; the ones used within `convert` hold no conversion that uses
    /// another.
    fn all(&mut self, format: &[u8], tm: &Tm) {
        let mut bytes = format.iter().copied();
        while let Some(byte) = bytes.next() {
            if byte != b'%' {
                self.put(&[byte]);
                continue;
            }
            // `E` and `O` ask for a locale's other forms, of which "C" has none.
            let what = match bytes.next() {
                Some(b'E' | b'O') => bytes.next(),
                what => what,
            };
            match what {
                Some(what) => self.convert(what, tm),
                None => self.put(b"%"),
            }
        }
    }
}

/// `strftime`: writes `format` of `tm` and a NUL into `into`; the length
/// without the NUL, or `None` if it does not fit.
pub fn format(into: &mut [u8], format: &[u8], tm: &Tm) -> Option<usize> {
    let mut out = Out { into, length: 0 };
    out.all(format, tm);
    let length = out.length;
    *out.into.get_mut(length)? = 0;
    Some(length)
}
