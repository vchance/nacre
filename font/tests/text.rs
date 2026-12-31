//! The drawing by scan lines against the drawing it replaced, which wrote each
//! dot as a square of its own, cell by cell: pixel for pixel.

use font::text::{Strip, cells, framebuffer_bytes, overlaps};
use font::{HEIGHT, Layout, WIDTH, row};

const ROWS: usize = 5;
const COLUMNS: usize = 256;

#[derive(Clone, PartialEq)]
struct Frame {
    width: usize,
    height: usize,
    stride: usize,
    pixels: Vec<u32>,
    writes: usize,
}

impl Frame {
    fn new(width: usize, height: usize) -> Frame {
        let stride = width + 3;
        Frame { width, height, stride, pixels: vec![0x1234; stride * height], writes: 0 }
    }

    /// As the kernel's `fill` did.
    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u32) {
        for line in y..y.saturating_add(height).min(self.height) {
            for column in x..x.saturating_add(width).min(self.width) {
                self.pixels[line * self.stride + column] = colour;
                self.writes += 1;
            }
        }
    }

    /// As the kernel's `draw` did.
    fn old(&mut self, x: usize, y: usize, byte: u8, scale: usize, (front, back): (u32, u32)) {
        for dot_row in 0..HEIGHT {
            let dots = row(byte, dot_row);
            for column in 0..WIDTH {
                let colour = if dots & (1 << column) != 0 { front } else { back };
                self.fill(x + column * scale, y + dot_row * scale, scale, scale, colour);
            }
        }
    }

    fn new_run(&mut self, at: (usize, usize), text: &[u8], scale: usize, colours: (u32, u32)) {
        let size = (self.width, self.height);
        cells(at, text, scale, colours, size, &mut |x, y, piece| {
            assert!(x + piece.len() <= self.width && y < self.height, "outside the screen");
            self.pixels[y * self.stride + x..][..piece.len()].copy_from_slice(piece);
            self.writes += piece.len();
        });
    }
}

fn layouts() -> impl Iterator<Item = (u32, u32)> {
    [Layout::Bgr, Layout::Rgb, Layout::Mono]
        .into_iter()
        .flat_map(|layout| [(7, 0), (14, 0), (15, 1)].map(|(fg, bg)| layout.pair(fg, bg)))
}

#[test]
fn a_run_of_cells_is_what_dot_by_dot_drew_for_every_layout_and_scale() {
    let text: Vec<u8> = (0..=255).collect();
    for scale in 1..=4 {
        for colours in layouts() {
            // Whole, then cut at the right and at the bottom, mid-dot.
            let whole = 256 * WIDTH * scale + 5;
            for (width, height) in [(whole, 16 * scale + 9), (whole / 3 + 1, 16 * scale + 9), (333, 7 * scale + 1)] {
                let (mut old, mut new) = (Frame::new(width, height), Frame::new(width, height));
                for (column, &byte) in text.iter().enumerate() {
                    old.old(column * WIDTH * scale + 2, 3, byte, scale, colours);
                }
                new.new_run((2, 3), &text, scale, colours);
                assert!(old.pixels == new.pixels, "scale {scale}, {width} by {height}");
                assert_eq!(old.writes, new.writes, "as many pixels are written");
            }
        }
    }
}

/// The old strip: every byte drawn as it comes, and at each new line every
/// cell that is then different.
struct Old {
    lines: [[u8; COLUMNS]; ROWS],
    column: usize,
    columns: usize,
    scale: usize,
    colours: (u32, u32),
}

impl Old {
    fn put(&mut self, frame: &mut Frame, byte: u8) {
        let (wide, high) = (WIDTH * self.scale, HEIGHT * self.scale);
        if byte == b'\n' || self.column == self.columns {
            for r in 0..ROWS {
                for c in 0..COLUMNS {
                    let new = self.lines.get(r + 1).map_or(0, |line| line[c]);
                    let old = std::mem::replace(&mut self.lines[r][c], new);
                    if c < self.columns && new.max(b' ') != old.max(b' ') {
                        frame.old(c * wide, r * high, new.max(b' '), self.scale, self.colours);
                    }
                }
            }
            self.column = 0;
            if byte == b'\n' {
                return;
            }
        }
        self.lines[ROWS - 1][self.column] = byte;
        frame.old(self.column * wide, (ROWS - 1) * high, byte, self.scale, self.colours);
        self.column += 1;
    }
}

#[test]
fn the_strip_shows_what_the_old_one_showed_however_often_it_is_drawn() {
    let mut random = 0x1234_5678_u64;
    let mut next = move |of: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % of
    };
    for scale in 1..=4 {
        for colours in layouts() {
            let columns = 40;
            let (width, height) = (columns * WIDTH * scale + 3, ROWS * HEIGHT * scale);
            let (mut old, mut new) = (Frame::new(width, height), Frame::new(width, height));
            let mut was = Old { lines: [[0; COLUMNS]; ROWS], column: 0, columns, scale, colours };
            let strip: Strip<ROWS, COLUMNS> = Strip::new();
            let mut column = 0;
            let blank = |frame: &mut Frame| frame.fill(0, 0, width, height, colours.1);
            blank(&mut old);
            blank(&mut new);
            strip.blank();
            for message in 0..40 {
                for _ in 0..next(120) {
                    let byte = if next(9) == 0 { b'\n' } else { b' ' + next(95) as u8 };
                    was.put(&mut old, byte);
                    if byte == b'\n' || column == columns {
                        strip.scroll();
                        column = 0;
                    }
                    if byte != b'\n' {
                        strip.set(column, byte);
                        column += 1;
                    }
                }
                strip.changes(width / (WIDTH * scale), &mut |r, c, text| {
                    new.new_run((c * WIDTH * scale, r * HEIGHT * scale), text, scale, colours);
                });
                assert!(old.pixels == new.pixels, "scale {scale}, after message {message}");
            }
            // All of it again draws the same.
            let mut again = Frame::new(width, height);
            blank(&mut again);
            strip.all(columns, &mut |r, c, text| {
                again.new_run((c * WIDTH * scale, r * HEIGHT * scale), text, scale, colours);
            });
            assert!(again.pixels == new.pixels, "scale {scale}, drawn whole");
            assert!(new.writes <= old.writes, "{} then, {} now", old.writes, new.writes);
        }
    }
}

#[test]
fn only_a_framebuffer_that_can_be_drawn_in_is_one() {
    let at = 0x8000_0000;
    assert_eq!(framebuffer_bytes(at, 1280, 800, 1280), Some(1280 * 800 * 4));
    assert_eq!(framebuffer_bytes(at, 1366, 768, 1376), Some(1376 * 768 * 4));
    assert_eq!(framebuffer_bytes(at, 1281, 800, 1280), None, "wider than a line");
    assert_eq!(framebuffer_bytes(0, 1280, 800, 1280), None);
    assert_eq!(framebuffer_bytes(at, 0, 800, 1280), None);
    assert_eq!(framebuffer_bytes(at, 1280, 0, 1280), None);
    assert_eq!(framebuffer_bytes(at, 1, usize::MAX / 2, 3), None, "the size overflows");
    assert_eq!(framebuffer_bytes(at, 1, usize::MAX / 4, 1), None, "the end overflows");
    assert_eq!(framebuffer_bytes(usize::MAX - 8191, 1, 1024, 1), Some(4096), "the last page but one");
    assert_eq!(framebuffer_bytes(usize::MAX - 4095, 1, 1023, 1), None, "no end of a page");
}

#[test]
fn a_framebuffer_in_ram_is_seen() {
    let screen = (0x10_0000, 0x2000);
    for ram in [(0x10_1000, 0x10_2000), (0xf_f000, 0x10_1000), (0x10_1000, 0x20_0000), (0, usize::MAX)] {
        assert!(overlaps(screen, ram), "{ram:x?}");
    }
    for ram in [(0xf_f000, 0x10_0000), (0x10_2000, 0x10_3000), (0x10_1000, 0x10_1000)] {
        assert!(!overlaps(screen, ram), "{ram:x?}");
    }
}
