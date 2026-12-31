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
//!
//! The kernel's view is write-combining, as the console program's is
//! (`paging`): what is written is gathered in the processor, and `fence` ends
//! everything that draws, so that it is on the screen whatever comes next. The
//! strip is drawn once for all of a message, at its end (`flush`); a crash
//! draws every kept line again.
//!
//! **Drawing later.** Once the cores run programs (`defer`), `feed` only puts
//! the byte in `QUEUE`; it is drawn a piece at a time (`draw_piece`) by a core
//! that holds no lock, at the top of its loop, so that no core waits for a lock
//! while another draws. One core draws at a time (`DRAWING`), so the screen has
//! the lines in the order they were put in. A core whose queue is not empty
//! sets its timer to come back, so the last byte is drawn though nothing else
//! enters the kernel.
//!
//! **Lock order.** `DRAWING` is a leaf: whoever holds it takes no other lock,
//! so it may be taken while holding any (a full queue under the console's lock,
//! `hand_over` under what gives the screen away) with no circle. It is held for
//! one piece, or for `hand_over`'s pass over the queue, which draws nothing.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release, Ordering::SeqCst};

use font::text::{Strip, cells as draw_cells, framebuffer_bytes, overlaps};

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
static LINES: Strip<STRIP_ROWS, COLUMNS> = Strip::new();
/// Pictures of the strip drawn, and the longest, in cycles.
static PICTURES: AtomicU64 = AtomicU64::new(0);
static LONGEST: AtomicU64 = AtomicU64::new(0);

/// Bytes not yet drawn, each with `FULL` set; a slot without it is not written.
const QUEUED: usize = 16 * 1024;
const FULL: u16 = 0x8000;
/// In the queue: the row is ended if something is on it.
const END_ROW: u16 = 0x100;
static QUEUE: [AtomicU16; QUEUED] = [const { AtomicU16::new(0) }; QUEUED];
/// Bytes taken out of the queue, and bytes given a slot in it.
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
static DRAWING: AtomicBool = AtomicBool::new(false);
static DEFERRED: AtomicBool = AtomicBool::new(false);
/// How long one piece draws before it stops, and how long until the next.
const PIECE_NS: u64 = 1_000_000;
const GAP_NS: u64 = 1_000_000;
static PIECES: AtomicU64 = AtomicU64::new(0);
static LONGEST_PIECE: AtomicU64 = AtomicU64::new(0);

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
    if framebuffer_bytes(base as usize, width, height, stride).is_none() {
        return;
    }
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

/// Drops a screen that lies in RAM the kernel or programs will be given,
/// whatever the firmware says: called once the memory map is known, before
/// anything more is drawn or mapped.
pub fn keep_off_ram() {
    let Some(screen) = extent() else { return };
    // RAM of any kind the map lists (loader, boot and runtime services, ACPI as
    // well as free), not only what is free; a range listed as reserved or as
    // memory-mapped I/O, where a real frame buffer is, is not RAM here.
    let in_ram = efi::ram_spans(false).any(|(start, bytes)| overlaps(screen, (start as usize, start.saturating_add(bytes) as usize)));
    if in_ram {
        BASE.store(core::ptr::null_mut(), Relaxed);
        PHYSICAL.store(0, Relaxed);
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

/// Writes `pixels` from `x` on scan line `y`, which are inside the screen.
fn line(base: *mut u32, x: usize, y: usize, pixels: &[u32]) {
    // SAFETY: inside the framebuffer given to `init`, as the caller says.
    let at = unsafe { base.add(y * STRIDE.load(Relaxed) + x) };
    for (n, &pixel) in pixels.iter().enumerate() {
        // SAFETY: as above.
        unsafe { at.add(n).write_volatile(pixel) };
    }
}

fn fill(x: usize, y: usize, width: usize, height: usize, colour: u32) {
    let base = BASE.load(Relaxed);
    if base.is_null() {
        return;
    }
    let end = x.saturating_add(width).min(WIDTH.load(Relaxed));
    let pixels = [colour; 64];
    for row in y..y.saturating_add(height).min(HEIGHT.load(Relaxed)) {
        for from in (x..end).step_by(pixels.len()) {
            line(base, from, row, &pixels[..pixels.len().min(end - from)]);
        }
    }
}

/// All that was written is on its way to the screen, whatever the processor
/// does next: write-combining holds it back until something tells it to.
fn fence() {
    // SAFETY: orders stores, nothing else.
    unsafe { core::arch::asm!("sfence", options(nostack, preserves_flags)) };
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

/// Draws `text` with its first cell's top left corner at `x`, `y`.
fn draw(x: usize, y: usize, text: &[u8]) {
    let base = BASE.load(Relaxed);
    if base.is_null() {
        return;
    }
    let (fg, bg) = colours();
    let size = (WIDTH.load(Relaxed), HEIGHT.load(Relaxed));
    draw_cells((x, y), text, scale(), layout().pair(fg, bg), size, &mut |x, y, pixels| line(base, x, y, pixels));
}

pub fn clear() {
    if DEFERRED.load(Relaxed) {
        lock();
        while take_one() {}
        unlock();
    }
    fill(0, 0, usize::MAX, usize::MAX, background());
    LINES.blank();
    COLUMN.store(0, Relaxed);
    ROW.store(0, Relaxed);
    fence();
}

fn columns() -> usize {
    (WIDTH.load(Relaxed) / cell_width()).min(COLUMNS)
}

/// Draws the kept lines, the first with its top at `top`.
fn draw_kept(top: usize) {
    LINES.all(columns(), &mut |row, column, text| draw(column * cell_width(), top + row * cell_height(), text));
}

/// A program has been given the console's part of the screen: from now the
/// kernel draws only in its strip, which starts with the last lines written.
pub fn hand_over() {
    if BASE.load(Relaxed).is_null() {
        return;
    }
    // The queue is emptied first, and nothing of it is drawn: what is put in
    // the kept lines is drawn in the strip below, and no byte written before
    // lands on the program's part of the screen afterwards.
    lock();
    if CONFINED.swap(true, Relaxed) {
        unlock();
        return;
    }
    while take_one() {}
    fill(0, strip_top(), usize::MAX, usize::MAX, 0);
    let rule = layout().pixel(font::DARK_GREY);
    fill(0, strip_top() + 1, usize::MAX, 1, rule);
    draw_kept(strip_top() + RULE);
    fence();
    unlock();
}

/// For a crash: the whole screen is the kernel's again, and white on red. It
/// starts over at the top with the last lines written, so that what the kernel
/// says now is in one piece below them; the serial port has the rest.
pub fn take_back() {
    // From now every byte is drawn at once. What waits goes to the kept lines,
    // which are drawn below, waiting for no lock: who held it is stopped.
    DEFERRED.store(false, SeqCst);
    CONFINED.store(true, Relaxed);
    while take_one() {}
    CRASHED.store(true, Relaxed);
    CONFINED.store(false, Relaxed);
    let partial = COLUMN.load(Relaxed) != 0;
    clear();
    draw_kept(0);
    ROW.store(STRIP_ROWS - 1, Relaxed);
    if partial {
        new_line();
    }
    fence();
}

fn new_line() {
    COLUMN.store(0, Relaxed);
    LINES.scroll();
    // The strip is drawn at the end of the message.
    if CONFINED.load(Relaxed) {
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

/// The end of a message: draws what of the strip it changed, and sees that all
/// that was drawn gets to the screen.
pub fn flush() {
    if !DEFERRED.load(Relaxed) {
        flush_now();
    }
}

fn flush_now() {
    if BASE.load(Relaxed).is_null() {
        return;
    }
    if CONFINED.load(Relaxed) {
        let top = strip_top() + RULE;
        let (from, mut drawn) = (timestamp(), false);
        LINES.changes(columns(), &mut |row, column, text| {
            draw(column * cell_width(), top + row * cell_height(), text);
            drawn = true;
        });
        fence();
        if drawn {
            took(timestamp() - from);
        }
    }
    fence();
}

fn timestamp() -> u64 {
    // SAFETY: reads the time stamp counter.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Keeps in the log how long a picture of the strip took: each new longest, by
/// a quarter or more, and the last at every power of two of them. In the log
/// alone, which `log` shows: written to the screen, it would be a picture.
fn took(cycles: u64) {
    let pictures = PICTURES.fetch_add(1, Relaxed) + 1;
    let longest = LONGEST.load(Relaxed);
    let new = cycles > longest + longest / 4;
    if new {
        LONGEST.store(cycles, Relaxed);
    }
    if !new && !(pictures >= 16 && pictures.is_power_of_two()) || !crate::klog::between_lines() {
        return;
    }
    let micros = |cycles| super::timer::ns_of_cycles(cycles) / 1000;
    let mut said = Line { bytes: [0; 96], length: 0 };
    let _ = writeln!(
        said,
        "screen: the kernel's strip drawn {pictures} times, last {} us, longest {} us",
        micros(cycles),
        micros(LONGEST.load(Relaxed))
    );
    crate::klog::keep(core::str::from_utf8(&said.bytes[..said.length]).unwrap_or(""));
}

struct Line {
    bytes: [u8; 96],
    length: usize,
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.length + s.len();
        self.bytes.get_mut(self.length..end).ok_or(core::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.length = end;
        Ok(())
    }
}

/// The screen's size in characters.
#[cfg(any(feature = "bench", feature = "hw-report", feature = "nvme-report", feature = "storage-bench", feature = "usb-report"))]
pub fn cells() -> (usize, usize) {
    (
        WIDTH.load(Relaxed) / cell_width(),
        HEIGHT.load(Relaxed) / cell_height(),
    )
}

/// One byte, drawn now.
#[cfg(feature = "bench")]
pub fn put(byte: u8) {
    feed(byte);
    flush();
}

/// Ends the row if something is on it; an empty row is left as it is.
pub fn end_row() {
    if DEFERRED.load(Relaxed) {
        push(END_ROW);
    } else if COLUMN.load(Relaxed) != 0 {
        feed(b'\n');
        flush();
    }
}


/// One byte of a message: what is in the strip is drawn by `flush`.
pub fn feed(byte: u8) {
    if BASE.load(Relaxed).is_null() {
        return;
    }
    if DEFERRED.load(Relaxed) {
        push(u16::from(byte));
    } else {
        put_now(byte);
    }
}

/// From now bytes are queued, or, with `false`, drawn at once again, what
/// waits first. For when the cores start to run programs, and when they have
/// all stopped.
pub fn defer(on: bool) {
    if on {
        DEFERRED.store(true, SeqCst);
        return;
    }
    DEFERRED.store(false, SeqCst);
    lock();
    while take_one() {}
    flush_now();
    unlock();
}

fn lock() {
    while DRAWING.compare_exchange(false, true, Acquire, Relaxed).is_err() {
        core::hint::spin_loop();
    }
}

fn unlock() {
    DRAWING.store(false, Release);
}

fn push(value: u16) {
    loop {
        let tail = TAIL.load(SeqCst);
        if tail.wrapping_sub(HEAD.load(SeqCst)) >= QUEUED {
            // Full: the writer draws, as it did before there was a queue.
            lock();
            take_one();
            flush_now();
            unlock();
            continue;
        }
        if TAIL.compare_exchange(tail, tail.wrapping_add(1), SeqCst, SeqCst).is_ok() {
            QUEUE[tail % QUEUED].store(value | FULL, Release);
            return;
        }
    }
}

/// Takes the oldest byte out of the queue and does what it says; false if none
/// is there. The caller holds `DRAWING`, or the machine has crashed.
fn take_one() -> bool {
    let head = HEAD.load(SeqCst);
    let value = QUEUE[head % QUEUED].swap(0, Acquire);
    if value == 0 {
        return false;
    }
    match value & !FULL {
        END_ROW if COLUMN.load(Relaxed) != 0 => new_line(),
        END_ROW => {}
        byte => put_now(byte as u8),
    }
    HEAD.store(head.wrapping_add(1), SeqCst);
    true
}

fn waiting() -> bool {
    HEAD.load(SeqCst) != TAIL.load(SeqCst)
}

/// Draws a piece of what waits, if it is time and no other core is drawing.
/// `next` is the caller's: when to draw again, zero for at once. Answers what
/// the caller's timer must be set for at the latest, `u64::MAX` if nothing
/// waits. The caller holds no lock.
pub fn draw_piece(next: &mut u64, now: u64) -> u64 {
    if !waiting() {
        *next = 0;
        return u64::MAX;
    }
    if now < *next {
        return *next;
    }
    let mut after = now;
    if DRAWING.compare_exchange(false, true, Acquire, Relaxed).is_ok() {
        let from = timestamp();
        let spent = |from| super::timer::ns_of_cycles(timestamp() - from);
        while take_one() && spent(from) < PIECE_NS {}
        flush_now();
        unlock();
        let took = spent(from);
        after = now + took;
        PIECES.fetch_add(1, Relaxed);
        LONGEST_PIECE.fetch_max(took, Relaxed);
    }
    if !waiting() {
        *next = 0;
        return u64::MAX;
    }
    *next = after + GAP_NS;
    *next
}

/// The pieces drawn, and the longest in nanoseconds.
pub fn pieces() -> (u64, u64) {
    (PIECES.load(Relaxed), LONGEST_PIECE.load(Relaxed))
}

fn put_now(byte: u8) {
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
    LINES.set(column, byte);
    if !CONFINED.load(Relaxed) {
        draw(column * cell_width(), ROW.load(Relaxed) * cell_height(), &[byte]);
    }
}
