//! Text on the framebuffer the firmware set up: grey on black while the
//! kernel has it all, bright cyan in its strip, and white on red for a crash,
//! written in the pixel layout the firmware gave.
//!
//! Until a program is given the screen, the kernel has all of it and wraps to
//! the top instead of scrolling. After that (`hand_over`) it keeps a strip of
//! `STRIP_ROWS` lines at the bottom for its messages and programs' `WRITE`,
//! which scrolls, and the console program has the rest (docs/terminal.md).
//! A crash takes the whole screen back (`take_back`). The framebuffer is never
//! read: the strip's text is kept in `LINES`.

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering::Relaxed};

use super::efi;

const PAGE: usize = 4096;
/// Lines the kernel keeps.
const STRIP_ROWS: usize = 5;
/// Pixels above the strip's first line, for the line that parts it from the
/// console.
const RULE: usize = 4;
/// Columns of the strip's text kept; a wider screen leaves the rest empty.
const COLUMNS: usize = 256;

static BASE: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
/// The framebuffer's physical address, which `BASE` stops being at `move_up`.
static PHYSICAL: AtomicUsize = AtomicUsize::new(0);
static WIDTH: AtomicUsize = AtomicUsize::new(0);
static HEIGHT: AtomicUsize = AtomicUsize::new(0);
static STRIDE: AtomicUsize = AtomicUsize::new(0);
static COLUMN: AtomicUsize = AtomicUsize::new(0);
/// The row of the screen the next byte goes to, while the kernel has it all.
static ROW: AtomicUsize = AtomicUsize::new(0);
static CONFINED: AtomicBool = AtomicBool::new(false);
static CRASHED: AtomicBool = AtomicBool::new(false);
/// `font::Layout::code`.
static LAYOUT: AtomicU8 = AtomicU8::new(0);
/// The last lines written, the newest last, whoever has the screen.
static LINES: [[AtomicU8; COLUMNS]; STRIP_ROWS] =
    [const { [const { AtomicU8::new(0) }; COLUMNS] }; STRIP_ROWS];

/// # Safety
/// `base` must be a mapped framebuffer of `height` lines of `stride` 32-bit
/// pixels, with `width <= stride`, that stays valid for ever.
pub unsafe fn init(
    base: *mut u32,
    width: usize,
    height: usize,
    stride: usize,
    layout: font::Layout,
) {
    LAYOUT.store(layout.code() as u8, Relaxed);
    WIDTH.store(width, Relaxed);
    HEIGHT.store(height, Relaxed);
    STRIDE.store(stride, Relaxed);
    PHYSICAL.store(base as usize, Relaxed);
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
pub fn extent() -> Option<(usize, usize)> {
    let base = PHYSICAL.load(Relaxed);
    let size = STRIDE.load(Relaxed) * HEIGHT.load(Relaxed) * 4;
    (base != 0).then_some((base, size))
}

/// The part of the screen a console program may have: its physical address,
/// width, height and pixels per line (with the colour layout in the upper
/// half), and the pages of it. Whole pages above
/// the kernel's strip, so none of the strip can be mapped with them.
pub fn console_region() -> Option<([u64; 4], usize)> {
    let (base, _) = extent()?;
    let (width, height, stride) = (
        WIDTH.load(Relaxed),
        HEIGHT.load(Relaxed),
        STRIDE.load(Relaxed),
    );
    let line = stride * 4;
    if base % PAGE != 0 || line == 0 || width > 0xffff || stride > 0x3fff {
        return None;
    }
    // Never RAM the kernel hands to programs, whatever the firmware says.
    let mut overlaps = false;
    efi::free_ram(|start, end| overlaps |= start < base + line * height && base < end);
    if overlaps {
        return None;
    }
    let strip = strip_height();
    let above = height.checked_sub(strip)? * line / PAGE * PAGE;
    let lines = above / line;
    // Too small to be worth a console.
    if lines < 8 * cell_height() || lines > 0xffff {
        return None;
    }
    let pages = (lines * line).div_ceil(PAGE);
    let line_word = stride as u64 | u64::from(LAYOUT.load(Relaxed)) << 32;
    Some(([base as u64, width as u64, lines as u64, line_word], pages))
}

fn scale() -> usize {
    font::scale(WIDTH.load(Relaxed))
}

fn cell_width() -> usize {
    font::WIDTH * scale()
}

fn cell_height() -> usize {
    font::HEIGHT * scale()
}

fn strip_height() -> usize {
    RULE + STRIP_ROWS * cell_height()
}

fn strip_top() -> usize {
    HEIGHT.load(Relaxed).saturating_sub(strip_height())
}

fn fill(x: usize, y: usize, width: usize, height: usize, colour: u32) {
    let base = BASE.load(Relaxed);
    if base.is_null() {
        return;
    }
    for line in y..y.saturating_add(height).min(HEIGHT.load(Relaxed)) {
        for column in x..x.saturating_add(width).min(WIDTH.load(Relaxed)) {
            // SAFETY: both coordinates are inside the framebuffer given to `init`.
            unsafe {
                base.add(line * STRIDE.load(Relaxed) + column)
                    .write_volatile(colour)
            };
        }
    }
}

fn layout() -> font::Layout {
    font::Layout::from_code(u64::from(LAYOUT.load(Relaxed)))
}

/// The colours text is drawn in now: foreground and background.
fn colours() -> (u8, u8) {
    if CRASHED.load(Relaxed) {
        (font::WHITE, font::RED)
    } else if CONFINED.load(Relaxed) {
        (font::BRIGHT_CYAN, font::BLACK)
    } else {
        (font::GREY, font::BLACK)
    }
}

fn background() -> u32 {
    layout().pixel(colours().1)
}

/// Draws `byte` with its cell's top left corner at `x`, `y`.
fn draw(x: usize, y: usize, byte: u8) {
    let scale = scale();
    let (fg, bg) = colours();
    let (front, back) = layout().pair(fg, bg);
    for row in 0..font::HEIGHT {
        let dots = font::row(byte, row);
        for column in 0..font::WIDTH {
            let colour = if dots & (1 << column) != 0 {
                front
            } else {
                back
            };
            fill(x + column * scale, y + row * scale, scale, scale, colour);
        }
    }
}

pub fn clear() {
    fill(0, 0, usize::MAX, usize::MAX, background());
    COLUMN.store(0, Relaxed);
    ROW.store(0, Relaxed);
}

/// Draws the kept lines, the first with its top at `top`.
fn draw_kept(top: usize) {
    let columns = (WIDTH.load(Relaxed) / cell_width()).min(COLUMNS);
    for (row, line) in LINES.iter().enumerate() {
        for (column, byte) in line.iter().take(columns).enumerate() {
            let byte = byte.load(Relaxed).max(b' ');
            draw(column * cell_width(), top + row * cell_height(), byte);
        }
    }
}

/// A program has been given the console's part of the screen: from now the
/// kernel draws only in its strip, which starts with the last lines written.
pub fn hand_over() {
    if BASE.load(Relaxed).is_null() || CONFINED.swap(true, Relaxed) {
        return;
    }
    fill(0, strip_top(), usize::MAX, usize::MAX, 0);
    let rule = layout().pixel(font::DARK_GREY);
    fill(0, strip_top() + 1, usize::MAX, 1, rule);
    draw_kept(strip_top() + RULE);
}

/// For a crash: the whole screen is the kernel's again, and white on red. It
/// starts over at the top with the last lines written, so that what the kernel
/// says now is in one piece below them; the serial port has the rest.
pub fn take_back() {
    CRASHED.store(true, Relaxed);
    CONFINED.store(false, Relaxed);
    let partial = COLUMN.load(Relaxed) != 0;
    clear();
    draw_kept(0);
    ROW.store(STRIP_ROWS - 1, Relaxed);
    if partial {
        new_line();
    }
}

/// Moves the kept lines up one and empties the last. With `draw`, draws the
/// cells of the strip that are now different.
fn scroll_kept(draw_them: bool) {
    let top = strip_top() + RULE;
    let columns = (WIDTH.load(Relaxed) / cell_width()).min(COLUMNS);
    for row in 0..STRIP_ROWS {
        for column in 0..COLUMNS {
            let new = LINES
                .get(row + 1)
                .map_or(0, |line| line[column].load(Relaxed));
            let old = LINES[row][column].swap(new, Relaxed);
            if draw_them && column < columns && new.max(b' ') != old.max(b' ') {
                let y = top + row * cell_height();
                draw(column * cell_width(), y, new.max(b' '));
            }
        }
    }
}

fn new_line() {
    COLUMN.store(0, Relaxed);
    let confined = CONFINED.load(Relaxed);
    scroll_kept(confined);
    if confined {
        return;
    }
    let mut row = ROW.load(Relaxed) + 1;
    if (row + 1) * cell_height() > HEIGHT.load(Relaxed) {
        row = 0;
    }
    ROW.store(row, Relaxed);
    fill(
        0,
        row * cell_height(),
        usize::MAX,
        cell_height(),
        background(),
    );
}

/// The screen's size in characters.
#[cfg(any(feature = "bench", feature = "hw-report", feature = "nvme-report", feature = "storage-bench", feature = "usb-report"))]
pub fn cells() -> (usize, usize) {
    (
        WIDTH.load(Relaxed) / cell_width(),
        HEIGHT.load(Relaxed) / cell_height(),
    )
}

pub fn put(byte: u8) {
    if BASE.load(Relaxed).is_null() {
        return;
    }
    match byte {
        b'\n' => return new_line(),
        b'\r' => return COLUMN.store(0, Relaxed),
        // `nvme-save`: each repeated page of the report starts a clear screen.
        0x0c if cfg!(feature = "nvme-save") => return clear(),
        _ => {}
    }
    if (COLUMN.load(Relaxed) + 1) * cell_width() > WIDTH.load(Relaxed) {
        new_line();
    }
    let column = COLUMN.load(Relaxed);
    COLUMN.store(column + 1, Relaxed);
    if let Some(kept) = LINES[STRIP_ROWS - 1].get(column) {
        kept.store(byte, Relaxed);
    }
    let y = if CONFINED.load(Relaxed) {
        strip_top() + RULE + (STRIP_ROWS - 1) * cell_height()
    } else {
        ROW.load(Relaxed) * cell_height()
    };
    draw(column * cell_width(), y, byte);
}
