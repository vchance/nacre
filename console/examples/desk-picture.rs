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
//! or `MADE/REFUSED`; or a text program's, `NUMBER:NAME:@FILE[:PAGES]`, whose
//! terminal is fed the bytes of `FILE` and scrolled back `PAGES`. `FOCUS` is
//! the number of the one with the keys, `shell` for the shell's pane or `0`
//! for nobody, with `+copied` while copied text is held. A PPM picture of the
//! screen QEMU emulates, whose first byte of a pixel is blue. **The shell's
//! pane is not drawn**: what is below the strip over it is not compared.

use std::io::Write;

use console::bar::{self, COLUMNS, Face};
use console::draw::{Canvas, Rect, mark, screen_colour, still};
use console::panes::{self, Panes};
use console::render::{Format, Surface};
use console::scene::{self, Title};
use console::terminal::{Scroll, Terminal};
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
    holds: Holds<'a>,
}

enum Holds<'a> {
    Panes(Panes<'a>),
    /// A text program's output, and the pages scrolled back.
    Text(Vec<u8>, usize),
}

fn parsed(text: &str) -> Window<'_> {
    let mut parts = text.split(':');
    let mut next = || parts.next();
    let number = next().expect("a number").parse().expect("a number");
    let name = next().expect("a name");
    let word = next().expect("a word or a file");
    let holds = match word.strip_prefix('@') {
        Some(file) => {
            let pages = next().map_or(0, |n| n.parse().expect("pages"));
            Holds::Text(std::fs::read(file).expect("the text"), pages)
        }
        None => {
            let (typed, probe) = (next().expect("what was typed"), next().expect("the probe"));
            let probe = probe.split_once('/').map(|(made, refused)| (made.parse().unwrap(), refused.parse().unwrap()));
            Holds::Panes(Panes { word: word.as_bytes(), typed: typed.as_bytes(), probe })
        }
    };
    Window { number, name, holds }
}

/// A text window's own picture, as `term` draws it.
fn text_picture(pixels: &mut [u32], width: usize, height: usize, scale: usize, text: &[u8], pages: usize) {
    let mut terminal = Box::new(Terminal::<8192, 49152>::new());
    terminal.resize(width / (font::WIDTH * scale), height / (font::HEIGHT * scale));
    text.iter().for_each(|&b| terminal.feed(b));
    (0..pages).for_each(|_| terminal.scroll(Scroll::Up));
    let format = Format { stride: width, scale, layout: Layout::Bgr };
    let mut surface = Memory(std::mem::take(&mut pixels.to_vec()));
    for row in 0..terminal.size().1 {
        if let Some((column, cells)) = terminal.flush_line(row) {
            format.line(&mut surface, column, row, cells);
        }
    }
    pixels.copy_from_slice(&surface.0);
}

/// The picture below the line with `windows` in it.
fn windows_picture(pixels: &mut [u32], width: usize, height: usize, windows: &[Window<'_>]) {
    let scale = font::scale(width);
    let tiles = window::tiles_height(width, height, bar::height(width));
    // What each program's own picture holds.
    let own: Vec<(usize, Vec<u32>)> = windows
        .iter()
        .enumerate()
        .map(|(index, w)| {
            let inner = window::content(window::outer(width, tiles, windows.len(), index), scale);
            let mut pixels = vec![0; inner.width * inner.height];
            match &w.holds {
                Holds::Panes(panes) => {
                    let mut canvas =
                        Canvas::new(&mut pixels, inner.width, inner.height, Layout::Bgr).expect("a picture");
                    panes::draw(&mut canvas, panes);
                }
                Holds::Text(text, pages) => {
                    text_picture(&mut pixels, inner.width, inner.height, scale, text, *pages);
                }
            }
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
    let (focus, windows): (&str, Vec<Window<'_>>) = match rest.split_first() {
        Some((word, rest)) if word == "windows" => (&rest[0], rest[1..].iter().map(|w| parsed(w)).collect()),
        _ => ("0", Vec::new()),
    };
    let (focus, copied) = match focus.strip_suffix("+copied") {
        Some(focus) => (focus, bar::COPIED),
        None => (focus, ""),
    };
    // `shell:NAME`: the shell's pane, and program NAME has the terminal.
    let (focus, lent) = match focus.split_once(':') {
        Some((focus, name)) => (focus, Some((name.as_bytes(), None))),
        None => (focus, None),
    };
    let focused = windows.iter().position(|w| focus.parse() == Ok(w.number));
    let mut text = [0; COLUMNS];
    let len = match focused {
        Some(at) => {
            let holder = (windows[at].name.as_bytes(), Some(windows[at].number));
            bar::compose(Face::Work, Some(holder), copied, &mut text)
        }
        None if windows.is_empty() => bar::compose(Face::Space, None, copied, &mut text),
        None if focus == "shell" => bar::compose(Face::Work, lent, copied, &mut text),
        // Nobody has the keys.
        None => bar::compose(Face::Work, None, bar::NOBODY, &mut text),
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
    // The console draws, over the picture, the strip above the shell's pane
    // and the frame of the window with the keys.
    if !windows.is_empty() {
        let scale = font::scale(width);
        let tiles = window::tiles_height(width, area, line);
        let mut fill = |side: Rect, rgb| {
            for y in side.y..side.y + side.height {
                let from = (line + y) * width + side.x;
                memory.0[from..from + side.width].fill(screen_colour(Layout::Bgr, rgb));
            }
        };
        let strip = if focus == "shell" { scene::FOCUS } else { scene::FRAME };
        fill(Rect::new(0, tiles, width, window::edge(scale)), strip);
        if let Some(at) = focused {
            let tile = window::outer(width, tiles, windows.len(), at);
            scene::focus(tile, scale).into_iter().for_each(|side| fill(side, scene::FOCUS));
        }
    }
    // The shell's pane is not drawn here: the picture ends above it.
    let height = match windows.is_empty() {
        true => height,
        false => line + window::tiles_height(width, area, line) + window::edge(font::scale(width)),
    };
    memory.0.truncate(width * height);
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in memory.0 {
        let [blue, green, red, _] = pixel.to_le_bytes();
        ppm.extend([red, green, blue]);
    }
    std::fs::File::create(out).and_then(|mut file| file.write_all(&ppm)).expect("the file is written");
}
