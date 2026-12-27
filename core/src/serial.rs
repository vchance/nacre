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
    /// An escape sequence was written on it, so a colour may be on.
    coloured: bool,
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
        SerialLine { within: Within::Nothing, open: false, coloured: false, cut: false }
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
                (self.open, self.coloured) = (false, false);
            } else if within == Within::Nothing && byte >= 0x20 && byte != 0x7f {
                self.open = true;
            }
            self.coloured |= byte == 0x1b;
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
        self.cut |= self.open || escaped;
        (self.within, self.open, self.coloured) = (Within::Nothing, false, false);
        out
    }
}
