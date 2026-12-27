//! The serial port as the kernel's log and the console program share it
//! (`docs/terminal.md`): what of the program's line is open, so that a line
//! of the kernel's starts on one of its own.

use abi::serial::Within;

/// Under the console lock.
#[derive(Default)]
pub struct SerialLine {
    within: Within,
    /// Something shows on the line the program has not ended.
    open: bool,
    /// A colour, or concealing, was set and not reset. It outlives the line.
    coloured: bool,
    /// It was set on the line the program has not ended.
    painted: bool,
    /// How much of `ESC [ 0 m` or `ESC [ m`, the reset, has gone by.
    reset: u8,
    /// The kernel ended a line of the program's, which has not been told.
    cut: bool,
}

/// What goes before the kernel's own line.
pub struct Break {
    bytes: [u8; 8],
    length: usize,
}

impl Break {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

impl SerialLine {
    pub const fn new() -> Self {
        SerialLine { within: Within::Nothing, open: false, coloured: false, painted: false, reset: 0, cut: false }
    }

    /// The program's `bytes`, given to `write`, which takes what the port does
    /// now: how many it took, and whether the line was cut since the last
    /// call, in which case nothing is written.
    pub fn program(&mut self, bytes: &[u8], write: impl FnOnce(&[u8]) -> usize) -> (usize, bool) {
        if core::mem::take(&mut self.cut) {
            return (0, true);
        }
        let taken = write(bytes).min(bytes.len());
        for &byte in &bytes[..taken] {
            let within = self.within;
            self.within = within.after(byte);
            if byte == b'\n' {
                (self.open, self.painted) = (false, false);
            } else if within == Within::Nothing && byte >= 0x20 && byte != 0x7f && byte != 0xc2 {
                self.open = true;
            } else if within == Within::C1 && self.within == Within::Nothing {
                self.open = true;
            }
            // A control sequence that ends in `m` sets how text looks.
            if within == Within::Control && byte == b'm' {
                self.coloured = !matches!(self.reset, 2 | 3);
                self.painted = self.coloured;
            }
            self.reset = match (self.reset, byte) {
                (_, 0x1b) => 1,
                (1, b'[') => 2,
                (2, b'0') => 3,
                _ => 0,
            };
        }
        (taken, false)
    }

    /// Before the kernel writes: CAN if a sequence is open, so that it takes
    /// nothing of the kernel's, the plain colours if the line had any, and a
    /// line's end if something shows on it.
    pub fn kernel(&mut self) -> Break {
        let mut out = Break { bytes: [0; 8], length: 0 };
        let mut add = |bytes: &[u8]| {
            out.bytes[out.length..out.length + bytes.len()].copy_from_slice(bytes);
            out.length += bytes.len();
        };
        let escaped = self.within.escaped();
        if escaped {
            add(b"\x18");
        }
        if self.coloured {
            add(b"\x1b[0m");
        }
        if self.open {
            add(b"\r\n");
        }
        // A colour alone too: writing the line again brings it back.
        self.cut |= self.open || self.painted || escaped;
        (self.within, self.open) = (Within::Nothing, false);
        (self.coloured, self.painted, self.reset) = (false, false, 0);
        out
    }
}
