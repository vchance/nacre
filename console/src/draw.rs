//! The still picture the screen program makes (docs/design-ui.md, stage 1), in
//! ordinary memory, and the same on the host, which draws what the tests
//! compare the screen with. The beginnings of the drawing library: filled
//! rectangles and text, clipped, in whole numbers.

use font::Layout;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Rect {
    pub const fn new(x: usize, y: usize, width: usize, height: usize) -> Rect {
        Rect { x, y, width, height }
    }

    /// The part of it inside `width` by `height` pixels.
    pub fn clip(self, width: usize, height: usize) -> Rect {
        let (x, y) = (self.x.min(width), self.y.min(height));
        Rect {
            x,
            y,
            width: self.width.min(width - x),
            height: self.height.min(height - y),
        }
    }

    /// The part that is in both; `None` if nothing is.
    pub fn intersection(self, other: Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let right = self.x.saturating_add(self.width).min(other.x.saturating_add(other.width));
        let bottom = self.y.saturating_add(self.height).min(other.y.saturating_add(other.height));
        (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
    }

    /// The smallest rectangle that holds both.
    pub fn union(self, other: Rect) -> Rect {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let right = self.x.saturating_add(self.width).max(other.x.saturating_add(other.width));
        let bottom = self.y.saturating_add(self.height).max(other.y.saturating_add(other.height));
        Rect::new(x, y, right - x, bottom - y)
    }
}

/// Lays `over` on `under` with `alpha` of 256 parts of it: each of the three
/// colours of a pixel by itself, in whole numbers, two of them at once. The
/// order of the colours does not matter.
pub fn blend(under: &mut [u32], over: &[u32], alpha: u32) {
    let (alpha, rest) = (alpha.min(256), 256 - alpha.min(256));
    for (under, &over) in under.iter_mut().zip(over) {
        let outer = (over & 0x00ff_00ff) * alpha + (*under & 0x00ff_00ff) * rest;
        let middle = (over & 0x0000_ff00) * alpha + (*under & 0x0000_ff00) * rest;
        *under = (outer >> 8 & 0x00ff_00ff) | (middle >> 8 & 0x0000_ff00);
    }
}

/// `0xRRGGBB` as a screen of `layout` keeps it.
pub fn screen_colour(layout: Layout, rgb: u32) -> u32 {
    match layout {
        Layout::Bgr => rgb,
        Layout::Rgb => rgb.swap_bytes() >> 8,
        // Light or dark, by the sum of the three.
        Layout::Mono => {
            if (rgb >> 16 & 0xff) + (rgb >> 8 & 0xff) + (rgb & 0xff) > 3 * 0x50 {
                0x00ff_ffff
            } else {
                0
            }
        }
    }
}

/// A picture of `width` by `height` pixels, a line `width` pixels after the
/// one before.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    layout: Layout,
    /// What is drawn is cut to this.
    clip: Rect,
    /// The pixels that [`Canvas::glaze`] has blended.
    blended: usize,
}

impl<'a> Canvas<'a> {
    /// `pixels` must hold `width * height`; `None` if it does not.
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize, layout: Layout) -> Option<Canvas<'a>> {
        if width.checked_mul(height)? > pixels.len() {
            return None;
        }
        Some(Canvas { pixels, width, height, layout, clip: Rect::new(0, 0, width, height), blended: 0 })
    }

    /// How many pixels were blended so far: what glass costs.
    pub fn blended(&self) -> usize {
        self.blended
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Draws nothing outside `rect` until [`Canvas::unclip`].
    pub fn clip(&mut self, rect: Rect) {
        self.clip = rect.clip(self.width, self.height);
    }

    pub fn unclip(&mut self) {
        self.clip = Rect::new(0, 0, self.width, self.height);
    }

    /// Whether any of `rect` would be drawn.
    pub fn sees(&self, rect: Rect) -> bool {
        rect.intersection(self.clip).is_some()
    }

    /// Writes pixels that are already as the screen keeps them, along a line
    /// from `x`, `y`.
    pub fn blit(&mut self, x: usize, y: usize, pixels: &[u32]) {
        let Some(part) = Rect::new(x, y, pixels.len(), 1).intersection(self.clip) else {
            return;
        };
        let at = part.y * self.width + part.x;
        self.pixels[at..at + part.width].copy_from_slice(&pixels[part.x - x..part.x - x + part.width]);
    }

    pub fn fill(&mut self, rect: Rect, rgb: u32) {
        let colour = screen_colour(self.layout, rgb);
        let Some(rect) = rect.intersection(self.clip) else {
            return;
        };
        for y in rect.y..rect.y + rect.height {
            let at = y * self.width + rect.x;
            self.pixels[at..at + rect.width].fill(colour);
        }
    }

    /// Lays glass of the colour `rgb` over `rect`: [`blend`] of it, `alpha` of
    /// 256 parts.
    pub fn glaze(&mut self, rect: Rect, rgb: u32, alpha: u32) {
        let Some(rect) = rect.intersection(self.clip) else {
            return;
        };
        self.blended += rect.width * rect.height;
        let over = [screen_colour(self.layout, rgb); 64];
        for y in rect.y..rect.y + rect.height {
            let at = y * self.width + rect.x;
            for under in self.pixels[at..at + rect.width].chunks_mut(over.len()) {
                blend(under, &over, alpha);
            }
        }
    }

    /// `text` with its top left at `x`, `y`, each dot of the font `scale`
    /// pixels square, on whatever is there.
    pub fn text(&mut self, x: usize, y: usize, text: &str, scale: usize, rgb: u32) {
        for (n, byte) in text.bytes().enumerate() {
            let left = x + n * font::WIDTH * scale;
            if !self.sees(Rect::new(left, y, font::WIDTH * scale, font::HEIGHT * scale)) {
                continue;
            }
            for dot_row in 0..font::HEIGHT {
                let dots = font::row(byte, dot_row);
                for dot in 0..font::WIDTH {
                    if dots & (1 << dot) != 0 {
                        self.fill(Rect::new(left + dot * scale, y + dot_row * scale, scale, scale), rgb);
                    }
                }
            }
        }
    }
}

const GROUND: u32 = 0x0e_2a30;
const SLAB: u32 = 0x1f_4d57;
const PANE: u32 = 0x35_7a85;
const EDGE: u32 = 0x9f_d8d0;
const WORDS: u32 = 0xe8_f4f2;

/// Flat folders as slabs with panes lying on them, and what the picture is.
pub fn still(canvas: &mut Canvas<'_>) {
    let (width, height) = (canvas.width, canvas.height);
    let scale = font::scale(width);
    canvas.fill(Rect::new(0, 0, width, height), GROUND);
    canvas.text(16 * scale, 16 * scale, "The space: a still picture (stage 1)", 2 * scale, WORDS);
    canvas.text(16 * scale, 56 * scale, "Ctrl-\\ goes back to the text prompt.", scale, WORDS);
    let (slab_width, slab_height) = (width / 4, height / 3);
    for (n, name) in ["/notes", "/src", "/out"].iter().enumerate() {
        let x = width / 16 + n * (slab_width + width / 24);
        let y = height / 2;
        canvas.fill(Rect::new(x, y, slab_width, slab_height), SLAB);
        canvas.fill(Rect::new(x, y, slab_width, 2 * scale), EDGE);
        canvas.text(x + 8 * scale, y + (slab_height.saturating_sub(24 * scale)), name, scale, WORDS);
        // Panes lie on the slab, each offset a little up and left of the one
        // under it (flat mode).
        for pane in 0..=n {
            let offset = (pane + 1) * 8 * scale;
            let r = Rect::new(
                x + 32 * scale - offset,
                y.saturating_sub(offset * 2),
                slab_width * 2 / 3,
                slab_height / 3,
            );
            canvas.fill(r, PANE);
            canvas.fill(Rect::new(r.x, r.y, r.width, scale), EDGE);
            canvas.fill(Rect::new(r.x, r.y, scale, r.height), EDGE);
        }
    }
}

/// A small square the test build of the screen program draws over the still
/// picture, and the rectangle it names as changed: at its top right corner.
pub fn mark(canvas: &mut Canvas<'_>) -> Rect {
    let side = (canvas.width / 16).min(canvas.height);
    let rect = Rect::new(canvas.width - side, 0, side, side);
    canvas.fill(rect, 0xff_c040);
    rect
}
