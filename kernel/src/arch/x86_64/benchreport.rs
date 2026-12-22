//! The storage bench's report file (`docs/storage-bench.md`), the kernel's part.
//!
//! The bench prints its figures as the programs run. The kernel keeps the
//! lines that are figures and the driver's lines about its gate as they pass
//! the console (`files/src/report.rs`, host-tested), and when every program has
//! ended it puts the report in the firmware's variables (`varstore`) and
//! restarts. At the next boot, while the firmware still runs the machine, the
//! firmware's own file system writes it as one file on the stick the kernel
//! was loaded from (`usbfile`), and stops there: the second boot does not start
//! the driver and so never touches the drive. This is the mechanism of the
//! NVMe report stick (`nvmereport`), and none of its code is in the driver.
//!
//! **What it never does.** It writes nothing to the drive: it has no part in
//! the driver's write gate or its checks, and the file goes only to the FAT
//! volume of the USB device the kernel was loaded from. A kernel not loaded from
//! USB runs the bench and saves and writes nothing. There is no file for a
//! run that hangs: the variables can only be written while the kernel runs on
//! one core, which it does only after every program has ended.

use core::ffi::c_void;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};

// The file service crate's `report` module, which is no_std with no
// allocation and has the host tests; the crate itself wants an allocator, which
// the kernel has none of.
#[path = "../../../../files/src/report.rs"]
mod report;
use report::Kept;

use super::efi::BootServices;
use super::{screen, timer, usbfile, varstore};
use crate::arch::Console;
use crate::raw_cell::RawCell;

const REV: &str = match option_env!("NACRE_STORAGE_BENCH_REV") {
    Some(rev) => rev,
    None => "unknown",
};

const PREFIX: &[u8] = b"NacreBnch";
const MAGIC: u32 = 0x4e42_5253;
const FILE_MOST: usize = 10 * 1024;
const CHUNKS: usize = FILE_MOST.div_ceil(varstore::CHUNK);
/// How long a page of the report stays on the screen.
const PAGE_NS: u64 = 12_000_000_000;

static KEPT: RawCell<Kept> = RawCell::new(Kept::new());
static BUSY: AtomicBool = AtomicBool::new(false);
/// The report is composed: nothing more is kept (the report itself passes the
/// console on its way out).
static FROZEN: AtomicBool = AtomicBool::new(false);
/// The kernel was loaded from a USB device, so the report may be saved.
static USB: AtomicBool = AtomicBool::new(false);

/// Every byte the console writes, from any core. A byte that arrives while
/// another core is in here is dropped, which can cost a line of the log and
/// never blocks a core that is printing a fault.
pub fn tee(byte: u8) {
    if FROZEN.load(Acquire) || BUSY.swap(true, Acquire) {
        return;
    }
    // SAFETY: `BUSY` is held.
    unsafe { &mut *KEPT.get() }.feed(byte);
    BUSY.store(false, Release);
}

/// The file's text, with the line ends a Windows editor expects.
struct Text<'a> {
    bytes: &'a mut [u8],
    length: usize,
    cut: bool,
}

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            let pair = [b'\r', b];
            let part = if b == b'\n' { &pair[..] } else { &pair[1..] };
            match self.bytes.get_mut(self.length..self.length + part.len()) {
                Some(to) if !self.cut => {
                    to.copy_from_slice(part);
                    self.length += part.len();
                }
                _ => self.cut = true,
            }
        }
        Ok(())
    }
}

fn text_of(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("(not text)\n")
}

static FILE: RawCell<[u8; FILE_MOST]> = RawCell::new([0; FILE_MOST]);
static BACK: RawCell<[u8; FILE_MOST]> = RawCell::new([0; FILE_MOST]);

/// Shows `text` a screenful at a time, each page for `PAGE_NS` through `wait`.
fn show(text: &str, banner: fmt::Arguments<'_>, wait: &mut dyn FnMut(u64)) {
    let (_, rows) = screen::cells();
    let each = rows.saturating_sub(5).max(10);
    let mut lines = text.lines().peekable();
    while lines.peek().is_some() {
        screen::clear();
        for line in lines.by_ref().take(each) {
            let _ = writeln!(Console, "{line}");
        }
        let _ = writeln!(Console, "\n{banner}");
        wait(PAGE_NS);
    }
}

/// Spins for `ns` of the kernel's clock.
fn spin(ns: u64) {
    let from = timer::now_ns();
    while timer::now_ns().saturating_sub(from) < ns {
        core::hint::spin_loop();
    }
}

/// Once every program has ended and every other core has halted: saves the
/// report for the next boot and restarts. If it cannot be saved the report is
/// shown, page after page, and the machine stays. A kernel that was not loaded
/// from USB returns, having saved nothing.
pub fn finish() {
    // SAFETY: one core; no other reference is kept past the statement.
    let file = unsafe { &mut *FILE.get() };
    let mut out = Text { bytes: file, length: 0, cut: false };
    // SAFETY: the other cores have stopped; `tee` is only busy while it feeds.
    let composed = unsafe { &*KEPT.get() }.compose(REV, &mut out);
    let (length, cut) = (out.length, out.cut || composed.is_err());
    FROZEN.store(true, Release);
    let file: &[u8] = &file[..length];
    let text = text_of(file);
    // The whole report once on the serial port, for a machine that has one.
    let _ = writeln!(Console, "\n==== bench report begins ====");
    for line in text.lines() {
        let _ = writeln!(Console, "{line}");
    }
    let _ = writeln!(Console, "==== bench report ends ====");
    if !USB.load(Acquire) {
        let _ = writeln!(Console, "bench report: NOT SAVED (this was not loaded from a USB device, so no file is written)");
        return;
    }
    // SAFETY: one core; only here.
    let back = unsafe { &mut *BACK.get() };
    match varstore::save(PREFIX, MAGIC, file, CHUNKS, back) {
        Ok(()) if !cut => {
            let _ = writeln!(Console, "bench report: SAVED in firmware memory; restarting in a moment");
            let _ = writeln!(
                Console,
                "\nSAVED in firmware memory. The machine restarts by itself: boot this stick again, and it writes BENCH-NVME-{REV}.TXT to the stick. The drive is not touched on that boot."
            );
            spin(PAGE_NS);
            varstore::restart()
        }
        saved => {
            let why = saved.err().unwrap_or("the report was cut short");
            let _ = writeln!(Console, "bench report: NOT SAVED ({why})");
            loop {
                show(text, format_args!("NOT SAVED: photograph every page; they repeat. Hold the power button to stop."), &mut spin);
            }
        }
    }
}

/// From the entry point, before boot services end. Notes whether the kernel
/// was loaded from a USB device. If the last run left a report, writes it to
/// the stick and stops, before anything looks at the drive. Otherwise returns,
/// and the kernel goes on to run the bench.
///
/// # Safety
/// `image`, `services` and `table` must be the firmware's, with boot services
/// live.
pub(in crate::arch::x86_64) unsafe fn at_boot<T>(image: *mut c_void, services: *mut BootServices, table: *mut T) {
    // SAFETY: the caller's promise.
    if unsafe { usbfile::usb_device(image, services) }.is_err() {
        return;
    }
    USB.store(true, Release);
    varstore::use_runtime(table as usize);
    // SAFETY: one core, and only here.
    let file = unsafe { &mut *FILE.get() };
    let Some(length) = varstore::load(PREFIX, MAGIC, file, 1) else {
        return;
    };
    let text = text_of(&file[..length]);
    screen::clear();
    let _ = writeln!(Console, "storage bench report of revision {REV} is waiting: writing it to this stick");
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { usbfile::write_file(image, services, b"BENCH-NVME-", REV, &file[..length], &mut path) };
    let mut wait = |ns: u64| {
        // SAFETY: boot services are live.
        unsafe { ((*services).stall)((ns / 1000) as usize) };
    };
    match written {
        Ok(()) => {
            varstore::forget(PREFIX, CHUNKS);
            let _ = writeln!(Console, "bench report: written: {}", Name(&path));
            loop {
                show(
                    text,
                    format_args!("written: {} ({length} bytes). Hold the power button, then take the stick out.", Name(&path)),
                    &mut wait,
                );
            }
        }
        Err(why) => loop {
            let _ = writeln!(Console, "bench report: NOT written: {why}.");
            show(text, format_args!("NOT written: the stick could not take the file. Photograph every page; they repeat."), &mut wait);
        },
    }
}

/// The name the file was given, as the firmware has it.
struct Name<'a>(&'a [u16; 40]);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().take_while(|&&u| u != 0).try_for_each(|&u| f.write_char(u as u8 as char))
    }
}
