//! Draws, with the code the console and the screen program draw with, what the
//! console's part of a screen shows in the space: the console's line and the
//! still picture below it. The test matrix compares a screen dump with it,
//! pixel for pixel (`scripts/test-matrix.py`).
//!
//!     cargo run -p console --example desk-picture -- WIDTH HEIGHT OUT.ppm [mark]
//!
//! `HEIGHT` is the console's part's, without the kernel's strip. A PPM picture
//! of the screen QEMU emulates, whose first byte of a pixel is blue.

use std::io::Write;

use console::bar::{self, COLUMNS, Face};
use console::draw::{Canvas, mark, still};
use console::render::{Format, Surface};
use font::Layout;

struct Memory(Vec<u32>);

impl Surface for Memory {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        self.0[at..at + pixels.len()].copy_from_slice(pixels);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [width, height, out, rest @ ..] = &args[..] else {
        eprintln!("desk-picture WIDTH HEIGHT OUT.ppm [mark]");
        std::process::exit(2);
    };
    let width: usize = width.parse().expect("a width");
    let height: usize = height.parse().expect("a height");
    let line = bar::height(width);
    let mut memory = Memory(vec![0; width * height]);
    let format = Format { stride: width, scale: font::scale(width), layout: Layout::Bgr };
    let mut text = [0; COLUMNS];
    let len = bar::compose(Face::Space, None, "", &mut text);
    bar::draw(&format, &mut memory, width, &text[..len]);
    let mut canvas = Canvas::new(&mut memory.0[line * width..], width, height - line, Layout::Bgr).expect("a picture");
    still(&mut canvas);
    if rest.iter().any(|word| word == "mark") {
        mark(&mut canvas);
    }
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in memory.0 {
        let [blue, green, red, _] = pixel.to_le_bytes();
        ppm.extend([red, green, blue]);
    }
    std::fs::File::create(out).and_then(|mut file| file.write_all(&ppm)).expect("the file is written");
}
