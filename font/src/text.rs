//! Text as the kernel draws it: a run of cells a scan line at a time, and the
//! lines it keeps for its strip, with what of them is on the screen.

use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

use crate::{HEIGHT, WIDTH, row};

/// Pixels gathered before they are written.
const GATHERED: usize = 128;

/// The bytes of a framebuffer the firmware describes: 4 a pixel, `stride`
/// pixels a line, from `base`. `None` if it is none that can be drawn in: a
/// line shorter than the picture is wide, or an end, rounded up to a page,
/// past what an address holds. The size the firmware gives is not asked for.
pub fn framebuffer_bytes(base: usize, width: usize, height: usize, stride: usize) -> Option<usize> {
    let bytes = stride.checked_mul(height)?.checked_mul(4)?;
    base.checked_add(bytes)?.checked_next_multiple_of(4096)?;
    (base != 0 && bytes != 0 && width != 0 && width <= stride).then_some(bytes)
}

/// Whether `bytes` from `base` share any with `start..end`.
pub fn overlaps((base, bytes): (usize, usize), (start, end): (usize, usize)) -> bool {
    start < base.saturating_add(bytes) && base < end && start < end
}

/// Draws `text`'s cells side by side with the first's top left corner at
/// `x`, `y`, each dot `scale` pixels square, in `front` on `back`. `put` is
/// given each scan line from the top, left to right, in pieces: where a piece
/// begins and its pixels. Nothing at or past `width` or `height`.
pub fn cells(
    (x, y): (usize, usize),
    text: &[u8],
    scale: usize,
    (front, back): (u32, u32),
    (width, height): (usize, usize),
    put: &mut dyn FnMut(usize, usize, &[u32]),
) {
    let room = width.saturating_sub(x);
    let wide = text.len().saturating_mul(WIDTH * scale).min(room);
    if wide == 0 {
        return;
    }
    let mut pixels = [back; GATHERED];
    for dot_row in 0..HEIGHT {
        for again in 0..scale {
            let line = y + dot_row * scale + again;
            if line >= height {
                return;
            }
            let (mut held, mut at) = (0, x);
            for n in 0..wide {
                let column = n / scale;
                let dots = row(text[column / WIDTH], dot_row);
                pixels[held] = if dots & (1 << (column % WIDTH)) != 0 { front } else { back };
                held += 1;
                if held == GATHERED || n + 1 == wide {
                    put(at, line, &pixels[..held]);
                    at += held;
                    held = 0;
                }
            }
        }
    }
}

/// The last `R` lines written, the newest last, `C` columns of each, and what
/// of them was last drawn. A byte 0 is a blank.
pub struct Strip<const R: usize, const C: usize> {
    lines: [[AtomicU8; C]; R],
    shown: [[AtomicU8; C]; R],
}

impl<const R: usize, const C: usize> Default for Strip<R, C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const R: usize, const C: usize> Strip<R, C> {
    pub const fn new() -> Self {
        Strip {
            lines: [const { [const { AtomicU8::new(0) }; C] }; R],
            shown: [const { [const { AtomicU8::new(0) }; C] }; R],
        }
    }

    /// Keeps `byte` at `column` of the last line.
    pub fn set(&self, column: usize, byte: u8) {
        if let Some(kept) = self.lines.last().and_then(|line| line.get(column)) {
            kept.store(byte, Relaxed);
        }
    }

    /// Moves the lines up one and empties the last. Draws nothing.
    pub fn scroll(&self) {
        for row in 0..R {
            for column in 0..C {
                let new = self.lines.get(row + 1).map_or(0, |line| line[column].load(Relaxed));
                self.lines[row][column].store(new, Relaxed);
            }
        }
    }

    /// The screen's strip is blank: nothing of the lines is on it.
    pub fn blank(&self) {
        for cell in self.shown.iter().flatten() {
            cell.store(0, Relaxed);
        }
    }

    /// Gives `draw` each run of cells, among the first `columns` of each line,
    /// that differs from what was drawn last: its row, first column and
    /// bytes. They count as drawn after.
    pub fn changes(&self, columns: usize, draw: &mut dyn FnMut(usize, usize, &[u8])) {
        let columns = columns.min(C);
        for (row, (line, shown)) in self.lines.iter().zip(&self.shown).enumerate() {
            let mut run = [b' '; C];
            let mut long = 0;
            for column in 0..=columns {
                let new = (column < columns).then(|| line[column].load(Relaxed).max(b' '));
                let differs = new.filter(|&new| shown[column].swap(new, Relaxed).max(b' ') != new);
                if let Some(byte) = differs {
                    run[long] = byte;
                    long += 1;
                } else if long != 0 {
                    draw(row, column - long, &run[..long]);
                    long = 0;
                }
            }
        }
    }

    /// As [`Strip::changes`], for at most `most` cells; whether more may
    /// differ.
    pub fn some_changes(&self, columns: usize, most: usize, draw: &mut dyn FnMut(usize, usize, &[u8])) -> bool {
        let columns = columns.min(C);
        let mut left = most;
        for (row, (line, shown)) in self.lines.iter().zip(&self.shown).enumerate() {
            let mut run = [b' '; C];
            let mut long = 0;
            for column in 0..=columns {
                let new = (column < columns && left > 0).then(|| line[column].load(Relaxed).max(b' '));
                let differs = new.filter(|&new| shown[column].swap(new, Relaxed).max(b' ') != new);
                if let Some(byte) = differs {
                    run[long] = byte;
                    long += 1;
                    left -= 1;
                } else if long != 0 {
                    draw(row, column - long, &run[..long]);
                    long = 0;
                }
            }
            if left == 0 {
                return true;
            }
        }
        false
    }

    /// Gives `draw` every line's first `columns` cells, whatever is shown.
    pub fn all(&self, columns: usize, draw: &mut dyn FnMut(usize, usize, &[u8])) {
        self.blank();
        let columns = columns.min(C);
        for (row, (line, shown)) in self.lines.iter().zip(&self.shown).enumerate() {
            let mut run = [b' '; C];
            for column in 0..columns {
                run[column] = line[column].load(Relaxed).max(b' ');
                shown[column].store(run[column], Relaxed);
            }
            draw(row, 0, &run[..columns]);
        }
    }
}
