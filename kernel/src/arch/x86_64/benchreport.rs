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
//! **A restart that stays on the stick.** A cold reset goes to `BootOrder`,
//! which on a laptop starts Windows. So before it the kernel sets `BootNext` to
//! `BootCurrent` (the firmware uses it once), and if it cannot, it does not
//! reset: it says to power off and boot the stick again.
//!
//! **No endless bench.** Before the run starts, a marker file `BENCH-RUN.MRK`
//! is made on the stick. A boot that finds the marker and no report (the
//! variables were lost, or the run never ended) does not run the bench again: it
//! says so, removes the marker, and stops. A stick that cannot take the marker
//! does not run the bench at all. The second boot removes the marker once the
//! file is written.
//!
//! **What it never does.** It writes nothing to the drive: it has no part in
//! the driver's write gate or its checks, and the file goes only to the FAT
//! volume of the USB device the kernel was loaded from. A kernel not loaded from
//! USB runs the bench and saves and writes nothing. There is no file for a
//! run that hangs: the variables can only be written while the kernel runs on
//! one core, which it does only after every program has ended.

use core::ffi::c_void;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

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

/// The first line of the report: `report::HEADER` and the revision, in one
/// piece of the image, which `scripts/laptop-stick.py` looks for.
struct Tag {
    bytes: [u8; 96],
    length: usize,
}

const fn tag() -> Tag {
    let (header, rev) = (report::HEADER.as_bytes(), REV.as_bytes());
    assert!(header.len() + rev.len() <= 96, "the revision is too long");
    let mut tag = Tag { bytes: [0; 96], length: header.len() + rev.len() };
    let mut n = 0;
    while n < header.len() {
        tag.bytes[n] = header[n];
        n += 1;
    }
    let mut m = 0;
    while m < rev.len() {
        tag.bytes[n + m] = rev[m];
        m += 1;
    }
    tag
}

static TAG: Tag = tag();

fn header() -> &'static str {
    text_of(&TAG.bytes[..TAG.length])
}

const PREFIX: &[u8] = b"NacreBnch";
const MAGIC: u32 = 0x4e42_5253;
const FILE_MOST: usize = 10 * 1024;
const CHUNKS: usize = FILE_MOST.div_ceil(varstore::CHUNK);
/// How long a page of the report stays on the screen.
const PAGE_NS: u64 = 12_000_000_000;
/// The file that says a run started on this stick and has not been reported.
const MARKER: &[u8] = b"BENCH-RUN.MRK";

static KEPT: RawCell<Kept> = RawCell::new(Kept::new());
static BUSY: AtomicBool = AtomicBool::new(false);
/// Bytes of the console dropped because another core held `BUSY`.
static LOST: AtomicUsize = AtomicUsize::new(0);
/// The report is composed: nothing more is kept (the report itself passes the
/// console on its way out).
static FROZEN: AtomicBool = AtomicBool::new(false);
/// The kernel was loaded from a USB device, so the report may be saved.
static USB: AtomicBool = AtomicBool::new(false);

/// Every byte the console writes, from any core. A byte that arrives while
/// another core is in here is dropped and counted, which can cost a line of the
/// log and never blocks a core that is printing a fault.
pub fn tee(byte: u8) {
    if FROZEN.load(Acquire) {
        return;
    }
    if BUSY.swap(true, Acquire) {
        LOST.fetch_add(1, Relaxed);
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
/// How long the composed report is, for `after`.
static LENGTH: AtomicUsize = AtomicUsize::new(0);

/// What `after` does.
#[derive(Clone, Copy)]
enum Next {
    /// Nothing was saved: the kernel goes on.
    Nothing,
    /// Saved, and `BootNext` is the stick: restart.
    Restart,
    /// Saved, but a restart would not come back to the stick (or could not be
    /// made to): the report is shown and the machine stays.
    Hold,
    /// Not saved: the report is shown and the machine stays.
    Paged,
}

static NEXT: RawCell<Next> = RawCell::new(Next::Nothing);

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

fn composed() -> &'static str {
    // SAFETY: written once, by `finish`, before `after`; one core by then.
    let file = unsafe { &*FILE.get() };
    text_of(&file[..LENGTH.load(Acquire)])
}

/// Once every program has ended, every other core has halted and the kernel's
/// own checks have passed: composes the report, prints it on the serial port and
/// saves it for the next boot. What follows is `after`.
pub fn finish() {
    // Nothing more is kept from here, so that no core is in `KEPT` as it is read.
    FROZEN.store(true, Release);
    // SAFETY: one core; no other reference is kept past the statement.
    let file = unsafe { &mut *FILE.get() };
    let mut out = Text { bytes: file, length: 0, cut: false };
    // SAFETY: frozen, and the other cores have stopped.
    let made = unsafe { &*KEPT.get() }.compose(header(), LOST.load(Relaxed), &mut out);
    let (length, cut) = (out.length, out.cut || made.is_err());
    LENGTH.store(length, Release);
    let file: &[u8] = &file[..length];
    let text = text_of(file);
    // The whole report once on the serial port, for a machine that has one.
    let _ = writeln!(Console, "\n==== bench report begins ====");
    for line in text.lines() {
        let _ = writeln!(Console, "{line}");
    }
    let _ = writeln!(Console, "==== bench report ends ====");
    // SAFETY: one core, only here and in `after`.
    let next = unsafe { &mut *NEXT.get() };
    if !USB.load(Acquire) {
        let _ = writeln!(Console, "bench report: NOT SAVED (this was not loaded from a USB device, so no file is written)");
        return;
    }
    // SAFETY: one core; only here.
    let back = unsafe { &mut *BACK.get() };
    match varstore::save(PREFIX, MAGIC, file, CHUNKS, back) {
        Ok(()) if !cut => match varstore::boot_next_is_current() {
            Ok(()) => {
                let _ = writeln!(Console, "bench report: SAVED in firmware memory; BootNext is this stick; restarting in a moment");
                *next = Next::Restart;
            }
            Err(why) => {
                let _ = writeln!(Console, "bench report: SAVED in firmware memory; NOT restarting ({why})");
                *next = Next::Hold;
            }
        },
        saved => {
            varstore::forget(PREFIX, CHUNKS);
            let why = saved.err().unwrap_or("the report was cut short");
            let _ = writeln!(Console, "bench report: NOT SAVED ({why})");
            *next = Next::Paged;
        }
    }
}

/// After the kernel has said "all programs done": restarts if the report was
/// saved and the restart comes back to this stick; stays, showing the report,
/// if not; returns if nothing was saved.
pub fn after() {
    // SAFETY: one core; `finish` has been.
    let next = unsafe { *NEXT.get() };
    let text = composed();
    match next {
        Next::Nothing => {}
        Next::Restart => {
            let _ = writeln!(
                Console,
                "\nSAVED in firmware memory. The machine restarts by itself, once, and boots this stick again: it then writes BENCH-NVME-{REV}.TXT to the stick. The drive is not touched on that boot."
            );
            spin(PAGE_NS);
            varstore::restart()
        }
        Next::Hold => loop {
            show(
                text,
                format_args!("SAVED in firmware memory, but this will not restart by itself: hold the power button, then boot this stick again. It writes BENCH-NVME-{REV}.TXT to the stick. Photograph every page; they repeat."),
                &mut spin,
            );
        },
        Next::Paged => loop {
            show(text, format_args!("NOT SAVED: photograph every page; they repeat. Hold the power button to stop."), &mut spin);
        },
    }
}

/// Stops with `why` on the screen, for ever.
fn stop(why: fmt::Arguments<'_>, services: *mut BootServices) -> ! {
    loop {
        screen::clear();
        let _ = writeln!(Console, "{why}");
        // SAFETY: boot services are live.
        unsafe { ((*services).stall)(5_000_000) };
    }
}

/// From the entry point, before boot services end. Notes whether the kernel
/// was loaded from a USB device. If the last run left a report, writes it to
/// the stick, and stops, before anything looks at the drive. If it left a
/// marker and no report, says so and stops. Otherwise makes the marker and
/// returns, and the kernel goes on to run the bench.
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
    // BootNext is used once by the firmware: it is gone by now, and if not it
    // is removed, so that no later restart is told where to go by this.
    let next = varstore::boot_next_present();
    let _ = writeln!(Console, "bench report: boot: BootNext {}", if next { "present (removed)" } else { "absent" });
    if next {
        varstore::clear_boot_next();
    }
    // SAFETY: one core, and only here.
    let file = unsafe { &mut *FILE.get() };
    let Some(length) = varstore::load(PREFIX, MAGIC, file, 1) else {
        // SAFETY: the caller's promise.
        return unsafe { start_run(image, services, false) };
    };
    let text = text_of(&file[..length]);
    // A report of another revision is not written under this one's name.
    let stale = !text.starts_with(header()) || text.as_bytes().get(header().len()).is_some_and(|b| !matches!(b, b'\r' | b'\n'));
    let rev = if stale { report::stored_revision(text).unwrap_or("stale") } else { REV };
    screen::clear();
    let _ = writeln!(Console, "storage bench report of revision {rev} is waiting: writing it to this stick");
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { usbfile::write_file(image, services, b"BENCH-NVME-", rev, &file[..length], &mut path) };
    let mut wait = |ns: u64| {
        // SAFETY: boot services are live.
        unsafe { ((*services).stall)((ns / 1000) as usize) };
    };
    match written {
        Ok(()) => {
            varstore::forget(PREFIX, CHUNKS);
            // SAFETY: one core; only here.
            let back = unsafe { &mut *BACK.get() };
            let cleared = varstore::load(PREFIX, MAGIC, back, 1).is_none();
            if stale {
                let _ = writeln!(Console, "bench report: STALE: the variable held the report of revision {rev}, not {REV}: written: {}; running this revision's bench now", Name(&path));
                spin_boot(services, 8_000_000);
                if cleared {
                    // SAFETY: the caller's promise.
                    return unsafe { start_run(image, services, true) };
                }
                let _ = writeln!(Console, "bench report: variables NOT cleared");
                stop(format_args!("variables NOT cleared: the stored report of revision {rev} was written as {}, but the firmware keeps it: not running the bench.", Name(&path)), services);
            }
            // SAFETY: the caller's promise.
            let removed = unsafe { usbfile::marker(image, services, MARKER, usbfile::Marker::Remove) };
            let marker = match removed {
                Ok(_) => "",
                Err(_) => " The run's marker file BENCH-RUN.MRK could not be removed: delete it from the stick.",
            };
            if !cleared {
                let _ = writeln!(Console, "bench report: variables NOT cleared (file {} was written)", Name(&path));
                loop {
                    show(
                        text,
                        format_args!("variables NOT cleared: {} was written ({length} bytes) but the firmware keeps the report, so the next boot writes it again.{marker} Hold the power button, then take the stick out.", Name(&path)),
                        &mut wait,
                    );
                }
            }
            let _ = writeln!(Console, "bench report: written: {}", Name(&path));
            loop {
                show(
                    text,
                    format_args!("written: {} ({length} bytes).{marker} Hold the power button, then take the stick out.", Name(&path)),
                    &mut wait,
                );
            }
        }
        Err(why) => loop {
            let _ = writeln!(Console, "bench report: NOT written: {why}.");
            show(text, format_args!("NOT written: the stick could not take the file ({why}). The report stays in the firmware's variables: boot this stick again with a writable stick. Photograph every page; they repeat."), &mut wait);
        },
    }
}

fn spin_boot(services: *mut BootServices, us: usize) {
    // SAFETY: boot services are live.
    unsafe { ((*services).stall)(us) };
}

/// No report is waiting (or a stale one was just written and the new run goes
/// on: `after_stale`). A marker on the stick means a run started and did not
/// come back with one: it is not run again. Without one, the marker is made
/// and the bench runs.
///
/// # Safety
/// As `at_boot`.
unsafe fn start_run(image: *mut c_void, services: *mut BootServices, after_stale: bool) {
    // SAFETY: the caller's promise.
    match unsafe { usbfile::marker(image, services, MARKER, usbfile::Marker::Look) } {
        Ok(true) if after_stale => {}
        Ok(true) => {
            // SAFETY: as above.
            let _ = unsafe { usbfile::marker(image, services, MARKER, usbfile::Marker::Remove) };
            let _ = writeln!(Console, "bench report: NOT RUN: a run started on this stick and left no report");
            stop(
                format_args!("NOT RUN: an earlier run of this stick started and left no report (the firmware's variables were lost, or the run never ended). Not running the bench again by itself: BENCH-RUN.MRK is removed from the stick. Hold the power button, then boot this stick again to run it."),
                services,
            );
        }
        Ok(false) => {
            // SAFETY: as above.
            let made = unsafe { usbfile::marker(image, services, MARKER, usbfile::Marker::Make) };
            // SAFETY: as above.
            if made.is_err() || !matches!(unsafe { usbfile::marker(image, services, MARKER, usbfile::Marker::Look) }, Ok(true)) {
                let _ = writeln!(Console, "bench report: NOT RUN: the stick cannot take a marker file");
                stop(
                    format_args!("NOT RUN: this stick cannot take a file, so a report could not be written and a restart could not be told from a first run. Nothing was run and the drive was not looked at."),
                    services,
                );
            }
        }
        Err(why) => {
            let _ = writeln!(Console, "bench report: NOT RUN: {why}");
            stop(format_args!("NOT RUN: {why}. The drive was not looked at."), services);
        }
    }
}

/// The name the file was given, as the firmware has it.
struct Name<'a>(&'a [u16; 40]);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().take_while(|&&u| u != 0).try_for_each(|&u| f.write_char(u as u8 as char))
    }
}
