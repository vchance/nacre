//! Draws, with the code the console, the screen program and the test program
//! with a window draw with, what the console's part of a screen shows in the
//! picture: the console's line and what is below it. The test matrix compares
//! a screen dump with it, pixel for pixel (`scripts/test-matrix.py`).
//!
//!     cargo run -p console --example desk-picture -- WIDTH HEIGHT OUT.ppm [mark]
//!     cargo run -p console --example desk-picture -- WIDTH HEIGHT OUT.ppm windows FOCUS [WINDOW...]
//!
//! `HEIGHT` is the console's part's, without the kernel's strip. A `WINDOW` is
//! `NUMBER:NAME:WORD:TYPED:PROBE`, in the order the windows came, `PROBE` empty
//! or `MADE/REFUSED`; `FOCUS` is the number of the one with the keys. A PPM
//! picture of the screen QEMU emulates, whose first byte of a pixel is blue.

use std::io::Write;

use console::bar::{self, COLUMNS, Face};
use console::draw::{Canvas, Rect, mark, screen_colour, still};
use console::panes::{self, Panes};
use console::render::{Format, Surface};
use console::scene::{self, Title};
use console::window;
use font::Layout;

struct Memory(Vec<u32>);

impl Surface for Memory {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        self.0[at..at + pixels.len()].copy_from_slice(pixels);
    }
}

struct Window<'a> {
    number: u32,
    name: &'a str,
    word: &'a str,
    typed: &'a str,
    probe: Option<(u8, u8)>,
}

fn parsed(text: &str) -> Window<'_> {
    let mut parts = text.split(':');
    let mut next = || parts.next().expect("NUMBER:NAME:WORD:TYPED:PROBE");
    let (number, name, word, typed, probe) = (next(), next(), next(), next(), next());
    Window {
        number: number.parse().expect("a number"),
        name,
        word,
        typed,
        probe: probe.split_once('/').map(|(made, refused)| (made.parse().unwrap(), refused.parse().unwrap())),
    }
}

/// The picture below the line with `windows` in it.
fn windows_picture(pixels: &mut [u32], width: usize, height: usize, windows: &[Window<'_>]) {
    let scale = font::scale(width);
    // What each program's own picture holds.
    let own: Vec<(usize, Vec<u32>)> = windows
        .iter()
        .enumerate()
        .map(|(index, w)| {
            let inner = window::content(window::outer(width, height, windows.len(), index), scale);
            let mut pixels = vec![0; inner.width * inner.height];
            let mut canvas = Canvas::new(&mut pixels, inner.width, inner.height, Layout::Bgr).expect("a picture");
            panes::draw(&mut canvas, &Panes { word: w.word.as_bytes(), typed: w.typed.as_bytes(), probe: w.probe });
            (inner.width, pixels)
        })
        .collect();
    let titles: Vec<Title<'_>> = windows.iter().map(|w| Title { number: w.number, name: w.name.as_bytes() }).collect();
    let mut canvas = Canvas::new(pixels, width, height, Layout::Bgr).expect("a picture");
    scene::compose(&mut canvas, &titles, Rect::new(0, 0, width, height), &mut |index, x, y, into| {
        let (wide, pixels) = &own[index];
        let from = y * wide + x;
        let Some(line) = pixels.get(from..from + into.len().min(wide - x)) else {
            return 0;
        };
        into[..line.len()].copy_from_slice(line);
        line.len()
    });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [width, height, out, rest @ ..] = &args[..] else {
        eprintln!("desk-picture WIDTH HEIGHT OUT.ppm [mark | windows FOCUS WINDOW...]");
        std::process::exit(2);
    };
    let width: usize = width.parse().expect("a width");
    let height: usize = height.parse().expect("a height");
    let line = bar::height(width);
    let mut memory = Memory(vec![0; width * height]);
    let format = Format { stride: width, scale: font::scale(width), layout: Layout::Bgr };
    let (focus, windows): (u32, Vec<Window<'_>>) = match rest.split_first() {
        Some((word, rest)) if word == "windows" => {
            (rest[0].parse().expect("a window's number"), rest[1..].iter().map(|w| parsed(w)).collect())
        }
        _ => (0, Vec::new()),
    };
    let focused = windows.iter().position(|w| w.number == focus);
    let mut text = [0; COLUMNS];
    let len = match focused {
        Some(at) => {
            let holder = (windows[at].name.as_bytes(), Some(focus));
            bar::compose(Face::Work, Some(holder), "", &mut text)
        }
        // Windows, and nobody has the keys.
        None if !windows.is_empty() => bar::compose(Face::Work, None, "", &mut text),
        None => bar::compose(Face::Space, None, "", &mut text),
    };
    bar::draw(&format, &mut memory, width, &text[..len]);
    let area = height - line;
    let below = &mut memory.0[line * width..];
    if windows.is_empty() {
        let mut canvas = Canvas::new(below, width, area, Layout::Bgr).expect("a picture");
        still(&mut canvas);
        if rest.iter().any(|word| word == "mark") {
            mark(&mut canvas);
        }
    } else {
        windows_picture(below, width, area, &windows);
    }
    // The console draws the frame of the window with the keys over the
    // picture.
    if let Some(at) = focused {
        let colour = screen_colour(Layout::Bgr, scene::FOCUS);
        for side in scene::focus(window::outer(width, area, windows.len(), at), font::scale(width)) {
            for y in side.y..side.y + side.height {
                let from = (line + y) * width + side.x;
                memory.0[from..from + side.width].fill(colour);
            }
        }
    }
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in memory.0 {
        let [blue, green, red, _] = pixel.to_le_bytes();
        ppm.extend([red, green, blue]);
    }
    std::fs::File::create(out).and_then(|mut file| file.write_all(&ppm)).expect("the file is written");
}
