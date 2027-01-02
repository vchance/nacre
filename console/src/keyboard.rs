//! A PC keyboard: scan code set 1, as the i8042 controller translates what the
//! keyboard sends, to the bytes a serial terminal would send, US layout; and
//! the controller's setting up. Both are fed by a device that is not trusted
//! to make sense.
//!
//! Shift with Page Up or Page Down is not bytes but a [`Scroll`] of the
//! screen's view.

use crate::terminal::Scroll;

/// A chord for the windows of a desktop (docs/design-ui.md 4.4): kept by the
/// console and given to no program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    /// Alt-Tab, and with Shift.
    Next,
    Before,
    /// Alt-C and Alt-V.
    Copy,
    Paste,
}

/// What one scan code stands for: bytes, or a scroll, or a chord, or nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    bytes: [u8; 4],
    len: u8,
    scroll: Option<Scroll>,
    chord: Option<Chord>,
}

impl Keys {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    pub fn scroll(&self) -> Option<Scroll> {
        self.scroll
    }

    pub fn chord(&self) -> Option<Chord> {
        self.chord
    }

    fn one(byte: u8) -> Keys {
        Keys {
            bytes: [byte, 0, 0, 0],
            len: 1,
            ..Keys::default()
        }
    }

    fn view(way: Scroll) -> Keys {
        Keys {
            scroll: Some(way),
            ..Keys::default()
        }
    }

    fn sequence(bytes: &[u8]) -> Keys {
        let mut keys = Keys::default();
        keys.bytes[..bytes.len()].copy_from_slice(bytes);
        keys.len = bytes.len() as u8;
        keys
    }
}

/// Codes 0x02 to 0x0d, 0x10 to 0x1b, 0x1e to 0x29 and 0x2b to 0x35: the
/// printing keys, unshifted and shifted. 0 for every other code.
const PLAIN: &[u8; 0x3a] = b"\0\01234567890-=\0\0qwertyuiop[]\0\0asdfghjkl;'`\0\\zxcvbnm,./\0\0\0 ";
const SHIFTED: &[u8; 0x3a] =
    b"\0\0!@#$%^&*()_+\0\0QWERTYUIOP{}\0\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0\0\0 ";

const EXTENDED: u8 = 0xe0;
const PAUSE: u8 = 0xe1;
const RELEASE: u8 = 0x80;

const LEFT_SHIFT: u8 = 0x2a;
const RIGHT_SHIFT: u8 = 0x36;
const CONTROL: u8 = 0x1d;
const CAPS_LOCK: u8 = 0x3a;
const ALT: u8 = 0x38;
const TAB: u8 = 0x0f;
const KEY_C: u8 = 0x2e;
const KEY_V: u8 = 0x2f;

/// The modifiers held and what a prefix said of the next code.
#[derive(Clone, Copy, Debug, Default)]
pub struct Keyboard {
    /// Left and right shift, left and right control.
    shift: [bool; 2],
    control: [bool; 2],
    alt: [bool; 2],
    caps_lock: bool,
    /// Caps lock is down, so a repeat of it does not toggle again.
    caps_held: bool,
    extended: bool,
    /// Codes of a Pause sequence still to drop.
    skip: u8,
    /// There is a desktop: the chords for its windows are taken.
    chords: bool,
}

impl Keyboard {
    pub const fn new() -> Self {
        Keyboard {
            shift: [false; 2],
            control: [false; 2],
            alt: [false; 2],
            caps_lock: false,
            caps_held: false,
            extended: false,
            skip: 0,
            chords: false,
        }
    }

    /// Takes the chords of a desktop, or with `false` leaves their keys what
    /// they are without Alt.
    pub fn set_chords(&mut self, chords: bool) {
        self.chords = chords;
    }

    pub fn caps_lock(&self) -> bool {
        self.caps_lock
    }

    /// Takes the next byte from the controller.
    pub fn code(&mut self, code: u8) -> Keys {
        match code {
            // The keyboard lost track: forget what is held.
            0x00 | 0xff => {
                self.shift = [false; 2];
                self.control = [false; 2];
                self.alt = [false; 2];
                self.caps_held = false;
                self.extended = false;
                self.skip = 0;
                return Keys::default();
            }
            _ if self.skip > 0 => {
                self.skip -= 1;
                return Keys::default();
            }
            EXTENDED => {
                self.extended = true;
                return Keys::default();
            }
            PAUSE => {
                // E1 1D 45, and E1 9D C5.
                self.skip = 2;
                return Keys::default();
            }
            _ => {}
        }
        let extended = core::mem::take(&mut self.extended);
        let down = code & RELEASE == 0;
        let key = code & !RELEASE;
        match (extended, key) {
            (false, LEFT_SHIFT) => self.shift[0] = down,
            (false, RIGHT_SHIFT) => self.shift[1] = down,
            (false, CONTROL) => self.control[0] = down,
            (true, CONTROL) => self.control[1] = down,
            (false, ALT) => self.alt[0] = down,
            (true, ALT) => self.alt[1] = down,
            (false, CAPS_LOCK) => {
                if down && !self.caps_held {
                    self.caps_lock = !self.caps_lock;
                }
                self.caps_held = down;
            }
            // The shifts an extended key is sent with are not keys.
            (true, LEFT_SHIFT | RIGHT_SHIFT) => {}
            _ if down => return self.press(extended, key),
            _ => {}
        }
        Keys::default()
    }

    fn press(&mut self, extended: bool, key: u8) -> Keys {
        if extended {
            let shift = self.shift[0] || self.shift[1];
            return match key {
                0x49 if shift => Keys::view(Scroll::Up),
                0x51 if shift => Keys::view(Scroll::Down),
                // Keypad Enter and slash.
                0x1c => Keys::one(b'\r'),
                0x35 => Keys::one(b'/'),
                0x48 => Keys::sequence(b"\x1b[A"),
                0x50 => Keys::sequence(b"\x1b[B"),
                0x4d => Keys::sequence(b"\x1b[C"),
                0x4b => Keys::sequence(b"\x1b[D"),
                0x47 => Keys::sequence(b"\x1b[H"),
                0x4f => Keys::sequence(b"\x1b[F"),
                // Delete.
                0x53 => Keys::one(0x7f),
                _ => Keys::default(),
            };
        }
        if self.chords && (self.alt[0] || self.alt[1]) {
            let shift = self.shift[0] || self.shift[1];
            let chord = match key {
                TAB if shift => Some(Chord::Before),
                TAB => Some(Chord::Next),
                KEY_C => Some(Chord::Copy),
                KEY_V => Some(Chord::Paste),
                _ => None,
            };
            if chord.is_some() {
                return Keys { chord, ..Keys::default() };
            }
        }
        match key {
            0x01 => return Keys::one(0x1b),
            // Backspace sends what a terminal's does.
            0x0e => return Keys::one(0x7f),
            0x0f => return Keys::one(b'\t'),
            0x1c => return Keys::one(b'\r'),
            // The keypad, as with Num Lock on.
            0x37 => return Keys::one(b'*'),
            0x47..=0x53 => return Keys::one(b"789-456+1230."[usize::from(key - 0x47)]),
            _ => {}
        }
        let Some(&plain) = PLAIN.get(usize::from(key)).filter(|&&b| b != 0) else {
            return Keys::default();
        };
        let shift = self.shift[0] || self.shift[1];
        // Caps lock shifts the letters only.
        let shift = shift ^ (self.caps_lock && plain.is_ascii_lowercase());
        let byte = if shift {
            SHIFTED[usize::from(key)]
        } else {
            plain
        };
        if !(self.control[0] || self.control[1]) {
            return Keys::one(byte);
        }
        match byte {
            // Ctrl-letter, and `@ [ \ ] ^ _`: Ctrl-C is 3, Ctrl-] 0x1d.
            b'a'..=b'z' | b'@'..=b'_' => Keys::one(byte & 0x1f),
            b' ' => Keys::one(0),
            _ => Keys::default(),
        }
    }
}

/// The controller's two ports: status and command (0x64), and data (0x60).
pub trait Controller {
    fn status(&mut self) -> u8;
    fn data(&mut self) -> u8;
    fn command(&mut self, command: u8);
    fn write_data(&mut self, byte: u8);
}

const OUTPUT_FULL: u8 = 1;
const INPUT_FULL: u8 = 1 << 1;
/// The byte to read is from the second port, the mouse's.
const FROM_MOUSE: u8 = 1 << 5;
/// Looks at the status before giving up: a port read takes about a
/// microsecond, so a tenth of a second or more.
const PATIENCE: usize = 200_000;

const INTERRUPT_KEYBOARD: u8 = 1;
const INTERRUPT_MOUSE: u8 = 1 << 1;
const DISABLE_KEYBOARD: u8 = 1 << 4;
const TRANSLATE: u8 = 1 << 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absent {
    /// The ports read all ones: no controller.
    NoController,
    /// It never took a command or never answered.
    Silent,
    /// It will not translate to scan code set 1.
    NoTranslation,
}

/// Waits until the controller takes a byte.
fn ready(c: &mut impl Controller) -> Result<(), Absent> {
    (0..PATIENCE)
        .any(|_| c.status() & INPUT_FULL == 0)
        .then_some(())
        .ok_or(Absent::Silent)
}

fn command(c: &mut impl Controller, byte: u8) -> Result<(), Absent> {
    ready(c)?;
    c.command(byte);
    Ok(())
}

fn answer(c: &mut impl Controller) -> Result<u8, Absent> {
    (0..PATIENCE)
        .any(|_| c.status() & OUTPUT_FULL != 0)
        .then(|| c.data())
        .ok_or(Absent::Silent)
}

/// Discards what waits to be read, up to a bound.
fn drain(c: &mut impl Controller) {
    for _ in 0..64 {
        if c.status() & OUTPUT_FULL == 0 {
            break;
        }
        c.data();
    }
}

fn configuration(c: &mut impl Controller) -> Result<u8, Absent> {
    command(c, 0x20)?;
    answer(c)
}

/// Sets the controller up for the keyboard alone, translating to set 1, with
/// its interrupt on: what firmware usually leaves, but not relied on. Never
/// waits without bound.
pub fn set_up(c: &mut impl Controller) -> Result<(), Absent> {
    if c.status() == 0xff {
        return Err(Absent::NoController);
    }
    // Both ports off while it is set up, so nothing else arrives.
    command(c, 0xad)?;
    command(c, 0xa7)?;
    drain(c);
    let old = configuration(c)?;
    let new = (old | INTERRUPT_KEYBOARD | TRANSLATE) & !(INTERRUPT_MOUSE | DISABLE_KEYBOARD);
    command(c, 0x60)?;
    ready(c)?;
    c.write_data(new);
    if configuration(c)? & TRANSLATE == 0 {
        return Err(Absent::NoTranslation);
    }
    command(c, 0xae)?;
    // Enable scanning. A keyboard that does not acknowledge is left as it is.
    ready(c)?;
    c.write_data(0xf4);
    let _ = answer(c);
    drain(c);
    Ok(())
}

/// What a keyboard sends back for an echo.
pub const ECHO: u8 = 0xee;

/// Asks the keyboard for an echo, which comes as a byte of its own ([`ECHO`]):
/// a controller alone does not give it. Never waits without bound.
pub fn echo(c: &mut impl Controller) -> Result<(), Absent> {
    ready(c)?;
    c.write_data(ECHO);
    Ok(())
}

/// The next byte from the keyboard, if one waits. Bytes from the mouse are
/// discarded, at most a few per call.
pub fn read(c: &mut impl Controller) -> Option<u8> {
    for _ in 0..16 {
        let status = c.status();
        if status == 0xff || status & OUTPUT_FULL == 0 {
            return None;
        }
        let byte = c.data();
        if status & FROM_MOUSE == 0 {
            return Some(byte);
        }
    }
    None
}
