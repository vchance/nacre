//! The line discipline: what typed bytes become.
//!
//! In line mode the user edits one line, which can be read once it is ended.
//! In raw mode every byte can be read as it arrives, the control keys among
//! them.

use crate::protocol::{Chunk, DATA, Mode};
use crate::ring::Ring;

/// The longest line, without its `\n`.
pub const LINE: usize = 256;
/// Room for input not yet read.
pub const QUEUE: usize = 1024;

const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
const BACKSPACE: u8 = 0x08;
const CTRL_U: u8 = 0x15;
const ESC: u8 = 0x1b;
const DELETE: u8 = 0x7f;

/// What is queued: a byte, or a mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Byte(u8),
    /// A line was ended by Ctrl-D, with no `\n`.
    Break,
    /// Ctrl-D on an empty line.
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Escape {
    None,
    Started,
    Sequence,
}

/// What a typed byte asks for, besides being input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEvent {
    None,
    /// The interrupt key, in line mode.
    Interrupt,
}

/// What [`LineDiscipline::read`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Data(Chunk),
    End,
}

/// Input buffers and editing state. Echo goes to a sink that takes all of a
/// slice or returns false; a refused echo is lost, the input is not.
#[derive(Clone, Debug)]
pub struct LineDiscipline {
    mode: Mode,
    line: [u8; LINE],
    len: usize,
    queue: Ring<Item, QUEUE>,
    escape: Escape,
    after_cr: bool,
    dropped: u64,
}

impl Default for LineDiscipline {
    fn default() -> Self {
        Self::new()
    }
}

impl LineDiscipline {
    pub fn new() -> Self {
        LineDiscipline {
            mode: Mode::default(),
            line: [0; LINE],
            len: 0,
            queue: Ring::new_with(Item::Break),
            escape: Escape::None,
            after_cr: false,
            dropped: 0,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Changes the mode. Nothing typed is lost: on leaving line mode the
    /// unfinished line becomes readable, as far as the queue has room.
    pub fn set_mode(&mut self, mode: Mode) {
        if mode.raw && !self.mode.raw {
            for &byte in &self.line[..self.len] {
                if !self.queue.push(Item::Byte(byte)) {
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            self.len = 0;
        }
        if mode.raw != self.mode.raw {
            self.escape = Escape::None;
        }
        self.mode = mode;
    }

    /// Bytes of input lost because a buffer was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Whether [`read`](Self::read) would give something.
    pub fn has_input(&self) -> bool {
        !self.queue.is_empty()
    }

    /// The line being edited.
    pub fn editing(&self) -> &[u8] {
        &self.line[..self.len]
    }

    /// Takes one byte from the terminal.
    pub fn input(&mut self, byte: u8, echo: &mut dyn FnMut(&[u8]) -> bool) -> LineEvent {
        // `\r`, `\n` and `\r\n` each end one line.
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        if self.mode.raw {
            if self.queue.push(Item::Byte(byte)) {
                if self.mode.echo {
                    echo(&[byte]);
                }
            } else {
                self.dropped = self.dropped.saturating_add(1);
            }
            return LineEvent::None;
        }
        if byte == b'\n' && after_cr {
            return LineEvent::None;
        }
        // Cursor and function keys send `ESC [` or `ESC O`, parameters and a
        // final byte: swallow the whole sequence.
        match self.escape {
            Escape::Started if byte == b'[' || byte == b'O' => {
                self.escape = Escape::Sequence;
                return LineEvent::None;
            }
            Escape::Sequence if (0x20..=0x3f).contains(&byte) => return LineEvent::None,
            Escape::Sequence if (0x40..=0x7e).contains(&byte) => {
                self.escape = Escape::None;
                return LineEvent::None;
            }
            _ => self.escape = Escape::None,
        }
        let echoing = self.mode.echo;
        let mut show = |bytes: &[u8]| {
            if echoing {
                echo(bytes);
            }
        };
        match byte {
            b'\r' | b'\n' => {
                // All of the line or none of it: if there is no room the line
                // stays, and Enter can be pressed again.
                if self.queue.room() > self.len {
                    for &b in &self.line[..self.len] {
                        self.queue.push(Item::Byte(b));
                    }
                    self.queue.push(Item::Byte(b'\n'));
                    self.len = 0;
                    show(b"\r\n");
                } else {
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            CTRL_C => {
                self.len = 0;
                show(b"^C\r\n");
                return LineEvent::Interrupt;
            }
            CTRL_D => {
                if self.len == 0 {
                    if !self.queue.push(Item::End) {
                        self.dropped = self.dropped.saturating_add(1);
                    }
                } else if self.queue.room() > self.len {
                    for &b in &self.line[..self.len] {
                        self.queue.push(Item::Byte(b));
                    }
                    self.queue.push(Item::Break);
                    self.len = 0;
                } else {
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            BACKSPACE | DELETE => {
                if self.erase() {
                    show(b"\x08 \x08");
                }
            }
            CTRL_U => {
                while self.erase() {
                    show(b"\x08 \x08");
                }
            }
            ESC => self.escape = Escape::Started,
            // Other control keys do nothing.
            0..0x20 if byte != b'\t' => {}
            _ => {
                if self.len < LINE {
                    self.line[self.len] = byte;
                    self.len += 1;
                    // A tab shows as one space, so that erasing it is exact.
                    show(&[if byte == b'\t' { b' ' } else { byte }]);
                } else {
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
        }
        LineEvent::None
    }

    /// Removes the last character, all of it if it is several bytes of UTF-8.
    fn erase(&mut self) -> bool {
        if self.len == 0 {
            return false;
        }
        self.len -= 1;
        // At most three continuation bytes belong to one character.
        for _ in 0..3 {
            if self.len == 0 || self.line[self.len] & 0xc0 != 0x80 {
                break;
            }
            self.len -= 1;
        }
        true
    }

    /// Takes at most `max` bytes (1 to [`DATA`]) of queued input; in line
    /// mode no further than the end of one line. `None` if nothing is queued.
    pub fn read(&mut self, max: usize) -> Option<Read> {
        let max = max.clamp(1, DATA);
        match self.queue.peek()? {
            Item::End => {
                self.queue.pop();
                return Some(Read::End);
            }
            // A mark is taken with the last byte of its line, so it is not
            // met first; skip it if it ever is.
            Item::Break => {
                self.queue.pop();
                return self.read(max);
            }
            Item::Byte(_) => {}
        }
        let mut data = Chunk::default();
        while data.len() < max {
            let Some(Item::Byte(byte)) = self.queue.peek() else {
                break;
            };
            self.queue.pop();
            data.push(byte);
            if byte == b'\n' && !self.mode.raw {
                break;
            }
        }
        if self.queue.peek() == Some(Item::Break) {
            self.queue.pop();
        }
        Some(Read::Data(data))
    }
}
