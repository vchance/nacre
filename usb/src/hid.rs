//! A boot keyboard (`HID` appendix B.1): from its 8-byte input reports to the
//! scan codes of set 1, which the console's decoder takes, and the repeat of a
//! held key. No report descriptor is read.
//!
//! A report is what a stranger's device sends, so: one of fewer than
//! [`REPORT_BYTES`] bytes changes nothing; of a longer one the rest is not
//! looked at; one whose key array holds an error code (rollover, POST failure,
//! undefined) keeps the keys as they were and still follows the modifiers; a
//! usage with no scan code here does nothing; and one report can cause no more
//! than [`CODES_MAX`] bytes of codes.
//!
//! The modifier bits and usage numbers (`HID` 8.3 and the HID Usage Tables,
//! page 7) and the set 1 codes are written here from memory of those tables;
//! QEMU's keyboard was checked against the ones the tests type.

/// Bytes of a boot keyboard's input report.
pub const REPORT_BYTES: usize = 8;

/// Bytes of a boot mouse's input report (appendix B.2): the buttons and two
/// movements. A device may send more, which the boot protocol says nothing of,
/// a wheel among it, and which is not looked at.
pub const MOUSE_BYTES: usize = 3;

/// What a boot mouse's report says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Motion {
    /// The buttons that are down: bit 0 the left, 1 the right, 2 the middle.
    pub buttons: u8,
    /// How far it moved: to the right and down.
    pub dx: i8,
    pub dy: i8,
}

/// The report of a boot mouse; `None` for one of fewer than [`MOUSE_BYTES`],
/// which changes nothing. Nothing is kept between two reports.
pub fn mouse_report(report: &[u8]) -> Option<Motion> {
    match report {
        &[buttons, x, y, ..] => Some(Motion { buttons: buttons & 7, dx: x as i8, dy: y as i8 }),
        _ => None,
    }
}
/// Keys in a report's array.
const KEYS: usize = 6;
/// Bytes of codes that one report or one [`Keyboard::release_all`] gives at
/// most: every modifier and array key released and others pressed, each with
/// its prefix.
pub const CODES_MAX: usize = 2 * (8 + KEYS) * 2;

/// A held key repeats after this long.
pub const REPEAT_DELAY_NS: u64 = 500_000_000;
/// And then this often.
pub const REPEAT_NS: u64 = 33_000_000;

/// The console's "the keyboard lost track": it forgets what it holds. Sent by a
/// driver that starts, so that what an earlier one left down is up.
pub const RESET: u8 = 0;

const EXTENDED: u8 = 0xe0;
const RELEASE: u8 = 0x80;
/// Usages of the array that say the report's keys are not to be believed.
const ERRORS: core::ops::RangeInclusive<u8> = 1..=3;
const CAPS_LOCK: u8 = 0x39;
const SCROLL_LOCK: u8 = 0x47;
const NUM_LOCK: u8 = 0x53;

/// The eight modifiers, from bit 0: left control, shift, alt and GUI, then the
/// right ones. The top bit of each says that the code follows the prefix.
const MODIFIERS: [(u8, bool); 8] = [
    (0x1d, false),
    (0x2a, false),
    (0x38, false),
    (0x5b, true),
    (0x1d, true),
    (0x36, false),
    (0x38, true),
    (0x5c, true),
];

/// Codes of usages 0x04 to 0x45: letters, digits, the other printing keys,
/// Enter, Escape, Backspace, Tab, space, Caps Lock and F1 to F12.
const PLAIN: [u8; 0x42] = [
    // a to m
    0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
    // n to z
    0x31, 0x18, 0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    // 1 to 9, 0
    0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
    // Enter, Escape, Backspace, Tab, space, - = [ ] \
    0x1c, 0x01, 0x0e, 0x0f, 0x39, 0x0c, 0x0d, 0x1a, 0x1b, 0x2b,
    // The key beside Enter of other layouts, ; ' ` , . /, Caps Lock
    0x2b, 0x27, 0x28, 0x29, 0x33, 0x34, 0x35, 0x3a,
    // F1 to F12
    0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
];

/// The code of a key's usage, and whether it follows the prefix. `None` for a
/// usage that types nothing here (Print Screen and Pause among them, and every
/// usage that is not a key).
fn code(usage: u8) -> Option<(u8, bool)> {
    let plain = |code| Some((code, false));
    let extended = |code| Some((code, true));
    match usage {
        0x04..=0x45 => plain(PLAIN[usize::from(usage - 0x04)]),
        SCROLL_LOCK => plain(0x46),
        // Insert, Home, Page Up, Delete, End, Page Down, the arrows.
        0x49 => extended(0x52),
        0x4a => extended(0x47),
        0x4b => extended(0x49),
        0x4c => extended(0x53),
        0x4d => extended(0x4f),
        0x4e => extended(0x51),
        0x4f => extended(0x4d),
        0x50 => extended(0x4b),
        0x51 => extended(0x50),
        0x52 => extended(0x48),
        NUM_LOCK => plain(0x45),
        // The keypad.
        0x54 => extended(0x35),
        0x55 => plain(0x37),
        0x56 => plain(0x4a),
        0x57 => plain(0x4e),
        0x58 => extended(0x1c),
        0x59..=0x61 => plain([0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49][usize::from(usage - 0x59)]),
        0x62 => plain(0x52),
        0x63 => plain(0x53),
        // The key beside the left shift of other layouts, and the menu key.
        0x64 => plain(0x56),
        0x65 => extended(0x5d),
        _ => None,
    }
}

/// The codes that one call gave, in order.
#[derive(Clone, Copy, Debug)]
pub struct Codes {
    bytes: [u8; CODES_MAX],
    len: usize,
}

impl Codes {
    fn new() -> Codes {
        Codes {
            bytes: [0; CODES_MAX],
            len: 0,
        }
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn push(&mut self, (code, extended): (u8, bool), down: bool) {
        let bytes = [EXTENDED, code | if down { 0 } else { RELEASE }];
        let bytes = if extended { &bytes[..] } else { &bytes[1..] };
        // There is room for every change one report can make.
        if let Some(to) = self.bytes.get_mut(self.len..self.len + bytes.len()) {
            to.copy_from_slice(bytes);
            self.len += bytes.len();
        }
    }
}

/// What a boot keyboard holds down, and which key repeats.
#[derive(Clone, Copy, Debug, Default)]
pub struct Keyboard {
    modifiers: u8,
    /// Usages that are down and have a code; 0 for a free place.
    keys: [u8; KEYS],
    /// The key that repeats, and when next.
    repeat: Option<(u8, u64)>,
}

impl Keyboard {
    /// Nothing held.
    pub const fn new() -> Keyboard {
        Keyboard {
            modifiers: 0,
            keys: [0; KEYS],
            repeat: None,
        }
    }

    /// Takes an input report that came at `now`: the codes of what changed
    /// since the last, releases before presses, the modifiers' before the
    /// keys'.
    pub fn report(&mut self, report: &[u8], now: u64) -> Codes {
        let mut codes = Codes::new();
        let Some(report) = report.get(..REPORT_BYTES) else {
            return codes;
        };
        let (modifiers, array) = (report[0], &report[2..]);
        let mut keys = self.keys;
        if !array.iter().any(|usage| ERRORS.contains(usage)) {
            keys = [0; KEYS];
            let mut n = 0;
            for &usage in array {
                if code(usage).is_some() && !keys.contains(&usage) {
                    keys[n] = usage;
                    n += 1;
                }
            }
        }
        for &usage in self.keys.iter().filter(|u| **u != 0 && !keys.contains(u)) {
            if let Some(code) = code(usage) {
                codes.push(code, false);
            }
        }
        let changed = self.modifiers ^ modifiers;
        for down in [false, true] {
            for (bit, &key) in MODIFIERS.iter().enumerate() {
                if changed & 1 << bit != 0 && (modifiers & 1 << bit != 0) == down {
                    codes.push(key, down);
                }
            }
        }
        if self.repeat.is_some_and(|(usage, _)| !keys.contains(&usage)) {
            self.repeat = None;
        }
        for &usage in keys.iter().filter(|u| **u != 0 && !self.keys.contains(u)) {
            let Some(code) = code(usage) else {
                continue;
            };
            codes.push(code, true);
            // The newest key repeats. A lock key does not, and ends the repeat
            // of another.
            self.repeat = (!matches!(usage, CAPS_LOCK | SCROLL_LOCK | NUM_LOCK))
                .then_some((usage, now.saturating_add(REPEAT_DELAY_NS)));
        }
        self.modifiers = modifiers;
        self.keys = keys;
        codes
    }

    /// When [`Keyboard::tick`] is next to be called.
    pub fn next_repeat(&self) -> Option<u64> {
        self.repeat.map(|(_, at)| at)
    }

    /// The press of the held key again, if its time has come. One for each
    /// call, however late.
    pub fn tick(&mut self, now: u64) -> Codes {
        let mut codes = Codes::new();
        if let Some((usage, at)) = self.repeat
            && at <= now
            && let Some(code) = code(usage)
        {
            codes.push(code, true);
            self.repeat = Some((usage, now.saturating_add(REPEAT_NS)));
        }
        codes
    }

    /// Nothing repeats until a key is pressed again. For when the keyboard's
    /// reports are not all arriving, so that a key may be up unsaid. What is
    /// held stays held, for the next report to correct.
    pub fn stop_repeat(&mut self) {
        self.repeat = None;
    }

    /// The releases of everything held: the keyboard is gone.
    pub fn release_all(&mut self) -> Codes {
        self.report(&[0; REPORT_BYTES], 0)
    }
}
