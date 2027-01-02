//! The console's own line at the top of the screen, two lines of text high,
//! where the desktop exists (docs/design-ui.md 2.2). No program writes it but
//! the console: it says which face is shown and which program gets the keys.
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
pub const NOBODY: &str = "typing is dropped: Alt-Tab chooses";
/// And while copied text is held.
pub const COPIED: &str = "copied";
/// What the line says when the screen program has stopped answering.
pub const NO_ANSWER: &str = "the screen program does not answer";

/// The pixels the line takes from the top, on a screen `width` wide.
pub const fn height(width: usize) -> usize {
    LINES * font::HEIGHT * font::scale(width)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Text,
    Space,
    Work,
}

/// Writes the line's text into `out` and returns its length: the face, then
/// who gets the keys, then `words`. `program` is the name of the program that
/// has the keys, with the number of its window if it has them through one;
/// `None` while Nacre has them.
///
/// A name is written between quotes after the word `program`, and a quote, a
/// backslash and every byte that is not printable ASCII is written as `\xNN`:
/// the only quotes are the line's own, so no name can end them and write
/// `keys: Nacre` after.
pub fn compose(face: Face, program: Option<(&[u8], Option<u32>)>, words: &str, out: &mut [u8; COLUMNS]) -> usize {
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        for &byte in bytes {
            if let Some(into) = out.get_mut(at) {
                *into = byte;
                at += 1;
            }
        }
    };
    put(match face {
        Face::Text => b" text   keys: ",
        Face::Space => b" space  keys: ",
        Face::Work => b" work   keys: ",
    });
    match program {
        None => put(b"Nacre"),
        Some((name, number)) => {
            put(b"program \"");
            for &byte in name.iter().take(NAME) {
                if matches!(byte, b' '..=b'~') && byte != b'"' && byte != b'\\' {
                    put(&[byte]);
                } else {
                    let hex = |n: u8| b"0123456789abcdef"[usize::from(n)];
                    put(&[b'\\', b'x', hex(byte >> 4), hex(byte & 15)]);
                }
            }
            if name.len() > NAME {
                put(b"...");
            }
            put(b"\"");
            // The number of its window, outside the quotes: it is Nacre's.
            if let Some(mut number) = number {
                let mut digits = [b' '; 11];
                let mut first = digits.len();
                loop {
                    first -= 1;
                    digits[first] = b'0' + (number % 10) as u8;
                    number /= 10;
                    if number == 0 {
                        break;
                    }
                }
                put(&digits[first - 1..]);
            }
        }
    }
    if !words.is_empty() {
        put(b"   ");
        put(words.as_bytes());
    }
    at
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
