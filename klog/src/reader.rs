//! The pager: a screenful at a time, oldest first.

use core::fmt::{self, Write};

use crate::View;

/// Where a reading of the log has got to. It ends where the log ended when it
/// began, so that it does not run after lines logged since.
pub struct Reader {
    at: u64,
    end: u64,
    /// Lines before `at` are gone and have not been said to be.
    lost: bool,
}

/// What is said where lines are missing.
pub const LOST: &str = "[older lines were lost]";

/// Printed text, in pieces: each piece is one call to the console.
struct Piece<'a, W: Write> {
    out: &'a mut W,
    held: [u8; 128],
    len: usize,
}

impl<W: Write> Piece<'_, W> {
    fn flush(&mut self) -> fmt::Result {
        // Only ASCII is put in.
        let text = core::str::from_utf8(&self.held[..self.len]).unwrap_or("?");
        self.len = 0;
        self.out.write_str(text)
    }

    fn put(&mut self, byte: u8) -> fmt::Result {
        self.held[self.len] = byte;
        self.len += 1;
        if byte == b'\n' || self.len == self.held.len() {
            self.flush()?;
        }
        Ok(())
    }
}

impl Reader {
    pub fn new(view: View<'_>) -> Self {
        let end = view.head();
        let at = view.oldest();
        Reader { at, end, lost: at != 0 }
    }

    /// Passes the rest of the line `at` is in.
    fn skip_line(&mut self, view: View<'_>) {
        while self.at < self.end {
            let byte = view.get(self.at);
            self.at += 1;
            if byte == Some(b'\n') {
                break;
            }
        }
    }

    /// Prints whole lines until they fill `rows` rows of `columns` columns,
    /// at least one line; whether there is more.
    ///
    /// The bytes are not trusted: what is not printable ASCII is shown as
    /// `\xNN`, and a byte that is not there as `?`.
    pub fn page(&mut self, view: View<'_>, rows: usize, columns: usize, out: &mut impl Write) -> Result<bool, fmt::Error> {
        let columns = columns.max(1);
        let (mut row, mut column) = (0, 0);
        let mut piece = Piece { out, held: [0; 128], len: 0 };
        while self.at < self.end && (row < rows.max(1) || column != 0) {
            // What the kernel has logged since may have taken the place of
            // what comes next.
            if self.at < view.oldest() {
                self.at = view.oldest();
                self.lost = true;
                if column != 0 {
                    piece.put(b'\n')?;
                    column = 0;
                    row += 1;
                }
                continue;
            }
            if self.lost {
                self.lost = false;
                // The first line that is left may have lost its start: whether
                // it did cannot be told, the byte before it being gone, so it
                // is passed over even where it is whole.
                self.skip_line(view);
                for &byte in LOST.as_bytes() {
                    piece.put(byte)?;
                }
                piece.put(b'\n')?;
                row += 1;
                continue;
            }
            let byte = view.get(self.at);
            self.at += 1;
            let mut shown = [0; 4];
            let shown: &[u8] = match byte {
                Some(b'\n') => b"\n",
                Some(b'\r') => b"",
                Some(b'\t') => b" ",
                Some(byte @ b' '..=b'~') => {
                    shown[0] = byte;
                    &shown[..1]
                }
                Some(byte) => {
                    let hex = b"0123456789abcdef";
                    shown = [b'\\', b'x', hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]];
                    &shown
                }
                None => b"?",
            };
            for &byte in shown {
                piece.put(byte)?;
                if byte == b'\n' {
                    column = 0;
                    row += 1;
                } else {
                    column += 1;
                    if column == columns {
                        column = 0;
                        row += 1;
                    }
                }
            }
        }
        let more = self.at < self.end;
        if !more && column != 0 {
            piece.put(b'\n')?;
        }
        // The ring passed the end of the reading: nothing that is left is to be
        // shown, and that it is gone is still said.
        if !more && self.lost {
            self.lost = false;
            for &byte in LOST.as_bytes().iter().chain(b"\n") {
                piece.put(byte)?;
            }
        }
        piece.flush()?;
        Ok(more)
    }
}
