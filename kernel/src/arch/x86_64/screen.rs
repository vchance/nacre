//! Text on the framebuffer the firmware set up. White on black, so the pixel's
//! colour order does not matter. Wraps to the top instead of scrolling.

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};

use super::font::FONT;

const SCALE: usize = 2;
const CELL_WIDTH: usize = 6 * SCALE;
const CELL_HEIGHT: usize = 9 * SCALE;

static BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
static WIDTH: AtomicUsize = AtomicUsize::new(0);
static HEIGHT: AtomicUsize = AtomicUsize::new(0);
static STRIDE: AtomicUsize = AtomicUsize::new(0);
static COLUMN: AtomicUsize = AtomicUsize::new(0);
static ROW: AtomicUsize = AtomicUsize::new(0);

/// # Safety
/// `base` must be a mapped framebuffer of `height` lines of `stride` 32-bit
/// pixels, with `width <= stride`, that stays valid for ever.
pub unsafe fn init(base: *mut u32, width: usize, height: usize, stride: usize) {
    WIDTH.store(width, Relaxed);
    HEIGHT.store(height, Relaxed);
    STRIDE.store(stride, Relaxed);
    BASE.store(base, Relaxed);
}

/// The kernel has moved up by `offset`: so has its view of the framebuffer.
pub fn move_up(offset: usize) {
    let base = BASE.load(Relaxed);
    if !base.is_null() {
        BASE.store(base.wrapping_byte_add(offset), Relaxed);
    }
}

/// The framebuffer's physical address and size in bytes, if there is one.
/// Only before `move_up`.
pub fn extent() -> Option<(usize, usize)> {
    let base = BASE.load(Relaxed) as usize;
    let size = STRIDE.load(Relaxed) * HEIGHT.load(Relaxed) * 4;
    (base != 0).then_some((base, size))
}

fn fill(x: usize, y: usize, width: usize, height: usize, colour: u32) {
    let base = BASE.load(Relaxed);
    if base.is_null() {
        return;
    }
    for line in y..(y + height).min(HEIGHT.load(Relaxed)) {
        for column in x..(x + width).min(WIDTH.load(Relaxed)) {
            // SAFETY: both coordinates are inside the framebuffer given to `init`.
            unsafe {
                base.add(line * STRIDE.load(Relaxed) + column)
                    .write_volatile(colour)
            };
        }
    }
}

pub fn clear() {
    fill(0, 0, usize::MAX / 2, usize::MAX / 2, 0);
    COLUMN.store(0, Relaxed);
    ROW.store(0, Relaxed);
}

fn new_line() {
    COLUMN.store(0, Relaxed);
    let mut row = ROW.load(Relaxed) + 1;
    if (row + 1) * CELL_HEIGHT > HEIGHT.load(Relaxed) {
        row = 0;
    }
    ROW.store(row, Relaxed);
    fill(0, row * CELL_HEIGHT, WIDTH.load(Relaxed), CELL_HEIGHT, 0);
}

pub fn put(byte: u8) {
    if byte == b'\n' {
        return new_line();
    }
    if (COLUMN.load(Relaxed) + 1) * CELL_WIDTH > WIDTH.load(Relaxed) {
        new_line();
    }
    let x = COLUMN.load(Relaxed) * CELL_WIDTH;
    let y = ROW.load(Relaxed) * CELL_HEIGHT;
    let glyph = FONT
        .get(usize::from(byte.wrapping_sub(b' ')))
        .unwrap_or(&FONT[usize::from(b'?' - b' ')]);
    for (dx, bits) in glyph.iter().enumerate() {
        for dy in 0..8 {
            if bits & (1 << dy) != 0 {
                fill(x + dx * SCALE, y + dy * SCALE, SCALE, SCALE, 0x00ff_ffff);
            }
        }
    }
    COLUMN.store(COLUMN.load(Relaxed) + 1, Relaxed);
}
