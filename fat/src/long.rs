//! Long names (VFAT), for reading only: the entries before a file's short one
//! that hold its name in UTF-16. They are taken only if their order, count and
//! checksum hold together and the name is one another system could have made;
//! else the file has its short name and no other.

use alloc::string::String;

use crate::boot::u16_at;
use crate::dir::{find_name, ENTRY};

/// The most UTF-16 units of a long name.
const MAX_UNITS: usize = 255;
/// The most bytes of one as UTF-8: a unit is at most three of them.
pub const MAX_LONG: usize = MAX_UNITS * 3;
/// The units of one entry, and the most entries of one name.
const PER: usize = 13;
const PARTS: usize = MAX_UNITS.div_ceil(PER);
/// Where an entry's units are.
const AT: [usize; PER] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
/// What no long name holds, beside control characters.
const FORBIDDEN: &str = "\"*/:<>?\\|";

/// The checksum of a short name that the parts of its long name carry.
pub(crate) fn checksum(short: &[u8]) -> u8 {
    short.iter().fold(0, |sum: u8, &byte| sum.rotate_right(1).wrapping_add(byte))
}

/// Whether `name` is one a long name may be.
pub(crate) fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= MAX_UNITS
        && !name.chars().any(|c| c.is_control() || FORBIDDEN.contains(c))
        // Other systems drop these, so no name ends with one; `.` and `..`
        // are among them.
        && !name.ends_with([' ', '.'])
}

/// The parts of one long name, as a walk through a folder meets them.
pub(crate) struct Parts {
    units: [u16; PARTS * PER],
    /// Entries of this name; 0 while none is being gathered.
    count: usize,
    /// The number the next entry is to carry; 0 when all have come.
    expected: u8,
    sum: u8,
    start: usize,
}

impl Parts {
    pub fn new() -> Self {
        Parts { units: [0; PARTS * PER], count: 0, expected: 0, sum: 0, start: 0 }
    }

    /// Anything else than a part or its short entry came.
    pub fn reset(&mut self) {
        self.count = 0;
    }

    /// The entry number at which what is being gathered begins.
    pub fn start(&self) -> Option<usize> {
        (self.count != 0).then_some(self.start)
    }

    /// A long name's entry, `index` in its folder.
    pub fn part(&mut self, entry: &[u8; ENTRY], index: usize) {
        let (number, first) = (entry[0] & !0x40, entry[0] & 0x40 != 0);
        // The type and the cluster are 0 in every one.
        let sound = entry[12] == 0 && u16_at(entry, 26) == 0 && (1..=PARTS).contains(&usize::from(number));
        if sound && first {
            (self.count, self.sum, self.start) = (usize::from(number), entry[13], index);
        } else if !sound || self.count == 0 || number != self.expected || entry[13] != self.sum {
            self.count = 0;
            return;
        }
        self.expected = number - 1;
        let from = (usize::from(number) - 1) * PER;
        for (unit, &at) in self.units[from..from + PER].iter_mut().zip(&AT) {
            *unit = u16_at(entry, at);
        }
    }

    /// The long name of the short entry `short` that follows, if what was
    /// gathered is one. Gathering begins anew.
    pub fn take(&mut self, short: &[u8]) -> Option<String> {
        let count = core::mem::take(&mut self.count);
        if count == 0 || self.expected != 0 || self.sum != checksum(&short[..11]) {
            return None;
        }
        let units = &self.units[..count * PER];
        let length = match units.iter().position(|&unit| unit == 0) {
            // The terminator is in the last part, and only padding follows it.
            Some(end) if end > (count - 1) * PER && units[end + 1..].iter().all(|&unit| unit == 0xFFFF) => end,
            Some(_) => return None,
            None => units.len(),
        };
        if length > MAX_UNITS {
            return None;
        }
        // An unpaired surrogate is no name.
        let name: String = char::decode_utf16(units[..length].iter().copied()).collect::<Result<_, _>>().ok()?;
        if !valid(&name) {
            return None;
        }
        beside(name, &short[..11])
    }
}

/// `name` if it says something the short name does not. One that is itself an
/// 8.3 name must be the short name's, in its own case: else it could be taken
/// for another file's. (A name with a space is given a short name without.)
fn beside(name: String, short: &[u8]) -> Option<String> {
    if !name.contains(' ') && let Ok(found) = find_name(&name) {
        let mut entry = [0; 11];
        entry.copy_from_slice(short);
        if entry[0] == 0x05 {
            entry[0] = 0xE5;
        }
        let same_case = !name.bytes().any(|byte| byte.is_ascii_lowercase());
        return (found == entry && !same_case).then_some(name);
    }
    Some(name)
}
