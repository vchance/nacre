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
//! or `MADE/REFUSED`, then `:X,Y,BUTTONS` if it was told of the pointer; or a
//! text program's, `NUMBER:NAME:@FILE[:PAGES[:C,R,C,R]]`, whose terminal is
//! fed the bytes of `FILE`, scrolled back `PAGES` and marked between two cells.
//! `FOCUS`, which may end in `@X,Y` for the mouse's arrow there, is
//! the number of the one with the keys, `shell` for the shell's pane or `0`
//! for nobody, with `+copied` while copied text is held (or `+bare` where there
//! was no memory for the space) and then `+mark` for
//! the test's square. A PPM picture of the
//! screen QEMU emulates, whose first byte of a pixel is blue. **The shell's
//! pane is not drawn**: what is below the strip over it is not compared.

use std::io::Write;

use console::bar::{self, COLUMNS, Face};
use console::draw::{Canvas, Rect, mark, screen_colour, still};
use console::panes::{self, Panes};
use console::pointer::Arrow;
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
    /// A text program's output, the pages scrolled back and what is marked.
    Text(Vec<u8>, usize, Option<Marked>),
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
            let marked = next().map(|marked| {
                let mut marked = marked.split(',').map(|n| n.parse::<usize>().expect("a number"));
                let mut next = || marked.next().expect("column,line,column,line");
                ((next(), next()), (next(), next()))
            });
            Holds::Text(std::fs::read(file).expect("the text"), pages, marked)
        }
        None => {
            let (typed, probe) = (next().expect("what was typed"), next().expect("the probe"));
            let probe = probe.split_once('/').map(|(made, refused)| (made.parse().unwrap(), refused.parse().unwrap()));
            let pointer = next().map(|told| {
                let mut told = told.split(',').map(|n| n.parse::<u16>().expect("a number"));
                let mut next = || told.next().expect("x,y,buttons");
                (next(), next(), next() as u8)
            });
            Holds::Panes(Panes { word: word.as_bytes(), typed: typed.as_bytes(), probe, pointer })
        }
    };
    Window { number, name, holds }
}

/// The first and last marked cell, each a column and a line.
type Marked = ((usize, usize), (usize, usize));

/// A text window's own picture, as `term` draws it.
fn text_picture(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    scale: usize,
    text: &[u8],
    pages: usize,
    marked: Option<Marked>,
) {
    let mut terminal = Box::new(Terminal::<8192, 49152>::new());
    terminal.resize(width / (font::WIDTH * scale), height / (font::HEIGHT * scale));
    text.iter().for_each(|&b| terminal.feed(b));
    (0..pages).for_each(|_| terminal.scroll(Scroll::Up));
    if let Some((from, to)) = marked {
        terminal.select(from, to);
    }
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
                Holds::Text(text, pages, marked) => {
                    text_picture(&mut pixels, inner.width, inner.height, scale, text, *pages, *marked);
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
    // `@X,Y`: the mouse's arrow, its tip there in the console's part.
    let (focus, arrow) = match focus.split_once('@') {
        Some((focus, at)) => {
            let (x, y) = at.split_once(',').expect("x,y");
            let scale = font::scale(width);
            (focus, Some(Arrow { x: x.parse().expect("x"), y: y.parse().expect("y"), scale }))
        }
        None => (focus, None),
    };
    // `+mark`, last: with the test's square over the picture.
    let (focus, marked) = match focus.strip_suffix("+mark") {
        Some(focus) => (focus, true),
        None => (focus, rest.iter().any(|word| word == "mark")),
    };
    let (focus, copied) = match (focus.strip_suffix("+copied"), focus.strip_suffix("+bare")) {
        (Some(focus), _) => (focus, bar::COPIED),
        (_, Some(focus)) => (focus, bar::NO_MEMORY),
        _ => (focus, ""),
    };
    // `shell:NAME`: the shell's pane, and program NAME has the terminal.
    let (focus, lent) = match focus.split_once(':') {
        Some((focus, name)) => (focus, Some((name.as_bytes(), None))),
        None => (focus, None),
    };
    let focused = windows.iter().position(|w| focus.parse() == Ok(w.number));
    let mut text = [0; COLUMNS];
    let (holder, words) = match focused {
        Some(at) => (Some((windows[at].name.as_bytes(), Some(windows[at].number))), copied),
        None if windows.is_empty() => (None, copied),
        None if focus == "shell" => (lent, copied),
        // Nobody has the keys.
        None => (None, bar::NOBODY),
    };
    let keys = bar::keys(Face::Work, !windows.is_empty(), true, focused.is_none() && lent.is_some());
    let len = bar::compose(Face::Work, holder, words, keys, bar::columns(width), &mut text);
    bar::draw(&format, &mut memory, width, &text[..len]);
    let area = height - line;
    let below = &mut memory.0[line * width..];
    if windows.is_empty() {
        let mut canvas = Canvas::new(below, width, area, Layout::Bgr).expect("a picture");
        still(&mut canvas);
    } else {
        windows_picture(below, width, area, &windows);
    }
    if marked {
        mark(&mut Canvas::new(below, width, area, Layout::Bgr).expect("a picture"));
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
    // The arrow is over everything.
    if let Some(arrow) = arrow {
        for y in 0..height {
            for x in 0..width {
                if let Some(colour) = arrow.at(x, y) {
                    memory.0[y * width + x] = colour;
                }
            }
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
