//! The picture of the test program with a window, `panes`: a word it was
//! given, what was typed into it and its size. The same on the host, which
//! draws what the tests compare the screen with.

use core::fmt::Write;

use crate::draw::{Canvas, Rect};

/// The most typed characters shown.
pub const TYPED: usize = 24;

#[derive(Clone, Copy, Default)]
pub struct Panes<'a> {
    pub word: &'a [u8],
    /// The last characters typed into the window.
    pub typed: &'a [u8],
    /// Requests this program may not make that it made, and how many were
    /// refused.
    pub probe: Option<(u8, u8)>,
    /// What the window was last told of the pointer, if ever: its place in
    /// the window and the buttons.
    pub pointer: Option<(u16, u16, u8)>,
}

/// A line of text put together without an allocator.
struct Line {
    bytes: [u8; 48],
    len: usize,
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for byte in s.bytes() {
            if let Some(into) = self.bytes.get_mut(self.len) {
                *into = if matches!(byte, b' '..=b'~') { byte } else { b'.' };
                self.len += 1;
            }
        }
        Ok(())
    }
}

fn say(canvas: &mut Canvas<'_>, y: usize, scale: usize, colour: u32, words: core::fmt::Arguments<'_>) {
    let mut line = Line { bytes: [0; 48], len: 0 };
    let _ = line.write_fmt(words);
    if let Ok(text) = core::str::from_utf8(&line.bytes[..line.len]) {
        canvas.text(8, y, text, scale, colour);
    }
}

fn shown(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("?")
}

pub fn draw(canvas: &mut Canvas<'_>, panes: &Panes<'_>) {
    let (width, height) = canvas.size();
    canvas.fill(Rect::new(0, 0, width, height), 0x18_2430);
    say(canvas, 8, 2, 0xe8_f4f2, format_args!("{}", shown(panes.word)));
    say(canvas, 48, 1, 0x9f_d8d0, format_args!("typed: {}", shown(panes.typed)));
    say(canvas, 68, 1, 0x80_8080, format_args!("size {width}x{height}"));
    if let Some((x, y, buttons)) = panes.pointer {
        say(canvas, 108, 1, 0x9f_d8d0, format_args!("pointer {x},{y} buttons {buttons}"));
    }
    if let Some((made, refused)) = panes.probe {
        say(canvas, 88, 1, 0xff_c040, format_args!("probe: {refused} of {made} refused"));
    }
}
