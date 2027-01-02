//! The console's own line at the top of the screen, two lines of text high,
//! where the desktop exists (docs/design-ui.md 2.2). No program writes it but
//! the console: it says which face is shown and which program gets the keys,
//! and at its right end which keys are Nacre's own there.
//! Pure, and the same on the host, which draws what the tests compare with.

use crate::render::{Format, Surface};

/// The lines of text the console's line takes.
pub const LINES: usize = 2;
/// The colours of the line: white on blue.
pub const COLOURS: u8 = 15 | 4 << 4;
/// The most columns of the line that are written.
pub const COLUMNS: usize = 240;
/// The most bytes of a program's name that the line writes: one less than a
/// request carries, so that a name that was cut there shows "...".
const NAME: usize = 23;

/// What it says among the windows while nobody has the keys.
pub const NOBODY: &str = "typing is dropped";
/// And while copied text is held.
pub const COPIED: &str = "copied";
/// What the line says when the screen program has stopped answering.
pub const NO_ANSWER: &str = "the screen program does not answer";
/// The shell's picture of the space stopped, or never came.
pub const NO_SPACE: &str = "the space does not answer";
/// The shell has no memory for a picture of the space.
pub const NO_MEMORY: &str = "no memory for the space";
/// A command of the shell's own has worked for a while, and how to stop it.
pub const BUSY: &str = "working: Ctrl-C stops it";
/// The same, of one that does not watch for Ctrl-C.
pub const WORKING: &str = "working";

/// The pixels the line takes from the top, on a screen `width` wide.
pub const fn height(width: usize) -> usize {
    LINES * font::HEIGHT * font::scale(width)
}

/// The columns of the line on a screen `width` wide.
pub const fn columns(width: usize) -> usize {
    let columns = width / (font::WIDTH * font::scale(width));
    if columns < COLUMNS { columns } else { COLUMNS }
}

/// What the screen shows below the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Text,
    Space,
    Work,
}

/// The keys the line names on `face`. `windows`: there are some; `space`:
/// the shell can show the space; `lent`: a program has the terminal, and the
/// keys typed on this face are its own.
pub const fn keys(face: Face, windows: bool, space: bool, lent: bool) -> &'static str {
    match (face, windows, space, lent) {
        (Face::Text, _, _, true) => "Ctrl-] takes the keys back",
        (Face::Text, true, _, _) => "Ctrl-] windows",
        (Face::Text, false, true, _) => "Ctrl-] space",
        (Face::Text, false, false, _) => "",
        (Face::Work, false, ..) => "Ctrl-\\ text",
        (Face::Work, _, _, true) => "Alt-Tab next   Ctrl-] takes the keys back   Ctrl-\\ text",
        (Face::Work, _, true, _) => "Alt-Tab next   Ctrl-] space   Ctrl-\\ text",
        (Face::Work, _, false, _) => "Alt-Tab next   Ctrl-\\ text",
        (Face::Space, true, ..) => "arrows move   Enter lifts   Ctrl-] windows   Ctrl-\\ text",
        // Not Ctrl-\, which also stops a command of the shell that works.
        (Face::Space, false, ..) => "arrows move   Enter lifts   Ctrl-] text",
    }
}

/// The line being put together: no more than `most` bytes of it are written.
struct Put<'a> {
    out: &'a mut [u8; COLUMNS],
    at: usize,
    most: usize,
}

impl Put<'_> {
    fn put(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.at < self.most {
                self.out[self.at] = byte;
                self.at += 1;
            }
        }
    }
}

/// Writes the line's text into `out` and returns its length: the face, then
/// who gets the keys, then `words`, and `keys` at the right end of `columns`.
/// `program` is the name of the program that has the keys, with the number of
/// its window if it has them through one; `None` while Nacre has them.
///
/// Where it is too long the name is cut, with `...`, and then `words`; the
/// keys are left out only where they alone do not fit.
///
/// A name is written between quotes after the word `program`, and a quote, a
/// backslash and every byte that is not printable ASCII is written as `\xNN`:
/// the only quotes are the line's own, so no name can end them and write
/// `keys: Nacre` after.
pub fn compose(
    face: Face,
    program: Option<(&[u8], Option<u32>)>,
    words: &str,
    keys: &str,
    columns: usize,
    out: &mut [u8; COLUMNS],
) -> usize {
    const GAP: &[u8] = b"   ";
    let columns = columns.min(COLUMNS);
    // The keys, a column after them and the gap before.
    let aside = if keys.is_empty() { 0 } else { keys.len() + 1 + GAP.len() };
    let keys = if aside > columns { "" } else { keys };
    let most = if keys.is_empty() { columns } else { columns - aside };
    let mut line = Put { out, at: 0, most };
    line.put(match face {
        Face::Text => b" text   keys: ",
        Face::Space => b" space  keys: ",
        Face::Work => b" work   keys: ",
    });
    match program {
        None => line.put(b"Nacre"),
        Some((name, number)) => {
            // The number of its window, outside the quotes: it is Nacre's.
            let mut digits = [b' '; 11];
            let mut first = digits.len();
            if let Some(mut number) = number {
                loop {
                    first -= 1;
                    digits[first] = b'0' + (number % 10) as u8;
                    number /= 10;
                    if number == 0 {
                        break;
                    }
                }
                first -= 1;
            }
            let after = &digits[first..];
            line.put(b"program \"");
            let mut cut = name.len() > NAME;
            for &byte in name.iter().take(NAME) {
                let hex = |n: u8| b"0123456789abcdef"[usize::from(n)];
                let escaped = [b'\\', b'x', hex(byte >> 4), hex(byte & 15)];
                let plain = [byte];
                let written: &[u8] = match byte {
                    b'"' | b'\\' => &escaped,
                    b' '..=b'~' => &plain,
                    _ => &escaped,
                };
                // With room for the dots, the quote and the number after it.
                if line.at + written.len() + 4 + after.len() > line.most {
                    cut = true;
                    break;
                }
                line.put(written);
            }
            if cut {
                line.put(b"...");
            }
            line.put(b"\"");
            line.put(after);
        }
    }
    if !words.is_empty() {
        line.put(GAP);
        line.put(words.as_bytes());
    }
    if !keys.is_empty() {
        line.most = columns;
        while line.at < columns - 1 - keys.len() {
            line.put(b" ");
        }
        line.put(keys.as_bytes());
    }
    line.at
}

/// Draws the line with `text` across a screen `width` wide, from the
/// surface's top left: the text on its first line of cells, its second blank,
/// and what is past the last whole cell filled with the same colour.
pub fn draw(format: &Format, surface: &mut impl Surface, width: usize, text: &[u8]) {
    let wide = font::WIDTH * format.scale;
    let columns = (width / wide).min(COLUMNS);
    let mut cells = [(b' ', COLOURS); COLUMNS];
    for (cell, &byte) in cells.iter_mut().zip(text) {
        cell.0 = byte & 0x7f;
    }
    format.line(surface, 0, 0, &cells[..columns]);
    let blank = [(b' ', COLOURS); COLUMNS];
    format.line(surface, 0, 1, &blank[..columns]);
    let (_, back) = format.layout.pair(COLOURS & 15, COLOURS >> 4);
    let fill = [back; 64];
    for y in 0..LINES * font::HEIGHT * format.scale {
        for x in (columns * wide..width).step_by(fill.len()) {
            surface.write(y * format.stride + x, &fill[..fill.len().min(width - x)]);
        }
    }
}
