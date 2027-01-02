//! The terminal's cells as pixels (docs/terminal.md): a stretch of one line of
//! text, put together a scan line at a time in ordinary memory and given to
//! the surface in long ascending runs. A framebuffer mapped write-combining
//! takes those fastest, and is never read.

use font::Layout;

/// Pixels put together before they are given to the surface.
const RUN: usize = 512;

/// What is drawn on: pixels of 32 bits, numbered along the lines from the top
/// left, a line `stride` pixels after the one before.
pub trait Surface {
    /// Writes `pixels` from number `at` on.
    fn write(&mut self, at: usize, pixels: &[u32]);
}

/// How a screen keeps its picture.
#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub stride: usize,
    /// Pixels to a dot of the font, 1 to 4 ([`font::scale`]).
    pub scale: usize,
    pub layout: Layout,
}

impl Format {
    /// Draws the cells of text line `row` from `column` on, as
    /// [`Terminal::flush_line`](crate::terminal::Terminal::flush_line) gives
    /// them. The caller keeps them on the screen.
    pub fn line(&self, surface: &mut impl Surface, column: usize, row: usize, cells: &[(u8, u8)]) {
        let scale = self.scale.clamp(1, 4);
        let wide = font::WIDTH * scale;
        let mut run = [0; RUN];
        let top = row * font::HEIGHT * scale;
        for dot_row in 0..font::HEIGHT {
            for (n, cells) in cells.chunks(RUN / wide).enumerate() {
                let mut filled = 0;
                for &(byte, colours) in cells {
                    let (front, back) = self.layout.pair(colours & 15, colours >> 4);
                    // The top bit is the cursor's, whose colours are swapped
                    // already.
                    let dots = font::row(byte & 0x7f, dot_row);
                    for dot in 0..font::WIDTH {
                        let pixel = if dots & (1 << dot) != 0 { front } else { back };
                        run[filled..filled + scale].fill(pixel);
                        filled += scale;
                    }
                }
                let left = column * wide + n * (RUN / wide) * wide;
                for line in 0..scale {
                    surface.write((top + dot_row * scale + line) * self.stride + left, &run[..filled]);
                }
            }
        }
    }

    /// Blanks `width` by `height` pixels from the top left.
    pub fn blank(&self, surface: &mut impl Surface, width: usize, height: usize) {
        self.tile(surface, &[0; RUN], width, height);
    }

    /// Fills `width` by `height` pixels from the top left with the pixels of
    /// `run`, which each line starts again and repeats.
    pub fn tile(&self, surface: &mut impl Surface, run: &[u32], width: usize, height: usize) {
        if run.is_empty() {
            return;
        }
        for y in 0..height {
            for x in (0..width).step_by(run.len()) {
                surface.write(y * self.stride + x, &run[..run.len().min(width - x)]);
            }
        }
    }
}
