//! The NVMe report stick, the kernel's part (`docs/design-nvme.md` N5,
//! `docs/laptop-measurements.md`).
//!
//! The kernel runs the `nvme` driver in its report mode and nothing else. The
//! driver prints lines that start with `nvr:`; the kernel keeps those, and the
//! kernel's own lines about PCI functions and the IOMMU (its verdict on the
//! drive), as they pass the console. When the programs have ended, the report
//! is put in the firmware's variables (`varstore`) and the machine restarts;
//! at the next boot, while the firmware still runs the machine, the firmware's
//! own file system writes it as one file on the stick the kernel was loaded
//! from (`usbfile`), and only if that is a USB device.
//!
//! **What it never does.** It writes nothing to any disk but that file. A
//! kernel that was not loaded from USB stops at the entry point, before the
//! drive is looked at. A report of a run that never touched the drive (it was
//! not handed out) is shown on the screen and not saved. Whether it runs in
//! the read-only driver build is `scripts/laptop-stick.py`'s to check, and the
//! kernel refuses to be built with the write build.
//!
//! **The kernel `usb-report`** (`docs/design-usb.md` 10.5) keeps its report
//! the same way, with the lines that start with `usbr:` and the constants of
//! [`Kind`]. It differs in two things: there is no drive that may be untouched,
//! so every report is saved (a controller that was not handed out is what the
//! report is for), and a kernel that was not loaded from USB runs all the same
//! and only shows its report.

use core::ffi::c_void;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};

use super::efi::BootServices;
use super::{screen, timer, usbfile, varstore};
use crate::arch::Console;
use crate::raw_cell::RawCell;

#[cfg(any(feature = "nvme-write", feature = "nvme-zero"))]
compile_error!("the NVMe report stick is the read-only build: not with nvme-write or nvme-zero");

/// What differs between the two reports.
struct Kind {
    /// How a program's line that belongs to the report begins.
    line: &'static [u8],
    /// The variables' name and the mark in them.
    prefix: &'static [u8],
    magic: u32,
    /// The file's name before the revision.
    file: &'static [u8],
    name: &'static str,
}

#[cfg(not(feature = "usb-report"))]
const KIND: Kind =
    Kind { line: b"nvr: ", prefix: b"NacreNvme", magic: 0x5256_4e4e, file: b"NVMEREPORT-", name: "nvme" };
#[cfg(feature = "usb-report")]
const KIND: Kind =
    Kind { line: b"usbr: ", prefix: b"NacreUsb", magic: 0x5242_5355, file: b"USBREPORT-", name: "usb" };

const USB: bool = cfg!(feature = "usb-report");

const REV: &str = match if USB { option_env!("NACRE_USB_REPORT_REV") } else { option_env!("NACRE_NVME_REPORT_REV") } {
    Some(rev) => rev,
    None => "unknown",
};

/// The most of the drive's lines kept, the most of the kernel's, and a file.
const DRIVE_MOST: usize = 8 * 1024;
const VERDICT_MOST: usize = 3 * 1024;
const FILE_MOST: usize = 12 * 1024;
const CHUNKS: usize = FILE_MOST.div_ceil(varstore::CHUNK);
const LINE_MOST: usize = 240;
/// How long a page of the report stays on the screen.
const PAGE_NS: u64 = 12_000_000_000;

/// The lines kept as they pass the console.
struct Kept {
    line: [u8; LINE_MOST],
    used: usize,
    /// The rest of the current line is dropped.
    long: bool,
    drive: [u8; DRIVE_MOST],
    drive_length: usize,
    verdict: [u8; VERDICT_MOST],
    verdict_length: usize,
    cut: bool,
}

static KEPT: RawCell<Kept> = RawCell::new(Kept {
    line: [0; LINE_MOST],
    used: 0,
    long: false,
    drive: [0; DRIVE_MOST],
    drive_length: 0,
    verdict: [0; VERDICT_MOST],
    verdict_length: 0,
    cut: false,
});
static BUSY: AtomicBool = AtomicBool::new(false);
/// The kernel was loaded from a USB device, so the report may be written.
static FROM_USB: AtomicBool = AtomicBool::new(false);

fn contains(line: &[u8], word: &[u8]) -> bool {
    line.windows(word.len()).any(|w| w == word)
}

fn keep(to: &mut [u8], length: &mut usize, line: &[u8], cut: &mut bool) {
    let end = *length + line.len() + 1;
    match to.get_mut(*length..end) {
        Some(room) => {
            room[..line.len()].copy_from_slice(line);
            room[line.len()] = b'\n';
            *length = end;
        }
        None => *cut = true,
    }
}

/// Every byte the console writes, from any core. A byte that arrives while
/// another core is in here is dropped, which can cost a line of the log and
/// never blocks a core that is printing a fault.
pub fn tee(byte: u8) {
    if BUSY.swap(true, Acquire) {
        return;
    }
    // SAFETY: `BUSY` is held.
    let kept = unsafe { &mut *KEPT.get() };
    match byte {
        b'\r' => {}
        b'\n' => {
            let line = &kept.line[..kept.used];
            if let Some(rest) = line.strip_prefix(KIND.line) {
                keep(&mut kept.drive, &mut kept.drive_length, rest, &mut kept.cut);
            } else if contains(line, b"pci ") || contains(line, b"iommu") {
                keep(&mut kept.verdict, &mut kept.verdict_length, line, &mut kept.cut);
            }
            kept.used = 0;
            kept.long = false;
        }
        _ if kept.used < LINE_MOST => {
            kept.line[kept.used] = byte;
            kept.used += 1;
        }
        _ => kept.long = true,
    }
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

/// The most of a USB report that is saved where the whole one does not fit.
const SHORT_MOST: usize = 2048;
/// A test's build: the whole USB report is taken not to fit.
const FORCE_SHORT: bool = option_env!("NACRE_TEST_USB_REPORT_SHORT").is_some();
static SHORT: RawCell<[u8; SHORT_MOST]> = RawCell::new([0; SHORT_MOST]);

/// How much a line of the USB report matters, 0 the most; `None`: the short
/// report does without it.
fn rank(line: &str) -> Option<usize> {
    let has = |words: &[&str]| words.iter().any(|w| line.contains(w));
    let starts = |words: &[&str]| words.iter().any(|w| line.starts_with(w));
    // What a line about a stick says, past its port.
    let said = line.strip_prefix("port ").and_then(|r| r.split_once(": ")).map_or(line, |(_, said)| said);
    let about = |words: &[&str]| words.iter().any(|w| said.starts_with(w));
    if has(&["controller", "REFUSED", "stopped", "gave up", "did not start", "done", "CUT SHORT", "variable storage"]) {
        Some(0)
    } else if has(&["could not be opened", "could not be read", "reading failed", "block size", "READ TWICE DIFFER"]) {
        Some(1)
    } else if about(&["FAT32", "partition table", "read ", "the first "]) {
        Some(3)
    } else if starts(&["port ", "no ", "not looked", "still ", "more than"]) {
        Some(2)
    } else {
        None
    }
}

/// The lines of `text`'s USB part that matter most, in their order, as many as
/// fit in [`SHORT_MOST`] bytes, and how many were left out. A kind of line
/// ends at its first that does not fit.
fn shorten<'a>(text: &str, why: &str, into: &'a mut [u8]) -> &'a [u8] {
    const END: &str = "report: end\n";
    let part = || {
        let lines = text.lines().skip_while(|l| *l != "== USB ==").skip(1);
        lines.filter(|l| !l.is_empty() && *l != "report: end")
    };
    let lines = || part().take(256);
    let mut out = Text { bytes: into, length: 0, cut: false };
    let _ = writeln!(out, "nacre USB report, revision {REV}, SHORTENED: the whole one could not be saved ({why}).");
    let mut kept = [false; 256];
    // With the line ends, which are two bytes in the file.
    let mut used = out.length + END.len() + 1 + "99999 lines left out\r\n".len();
    for class in 0..4 {
        for (n, line) in lines().enumerate().filter(|(_, line)| rank(line) == Some(class)) {
            if used + line.len() + 2 > SHORT_MOST {
                break;
            }
            used += line.len() + 2;
            kept[n] = true;
        }
    }
    for (n, line) in lines().enumerate() {
        if kept[n] {
            let _ = writeln!(out, "{line}");
        }
    }
    let left = part().count() - kept.iter().filter(|&&k| k).count();
    if left != 0 {
        let _ = writeln!(out, "{left} lines left out");
    }
    let _ = out.write_str(END);
    let length = out.length;
    &into[..length]
}

/// Shows `text` a screenful at a time, each page for `PAGE_NS` through `wait`,
/// once. The last page stays up until `wait` returns for it too.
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

/// The report text from what was kept, and whether the drive was touched.
fn compose(out: &mut Text<'_>) -> Result<bool, fmt::Error> {
    // SAFETY: the programs have ended and the other cores have stopped; the
    // console is this core's alone, and `tee` is only busy while it prints.
    let kept = unsafe { &*KEPT.get() };
    let drive = text_of(&kept.drive[..kept.drive_length]);
    let verdict = text_of(&kept.verdict[..kept.verdict_length]);
    let touched = USB || drive.contains("controller reset:");
    if USB {
        writeln!(out, "nacre USB report, revision {REV}")?;
        writeln!(out, "no USB device was written to: the sticks are only read, and no serial number, label or file name is here.")?;
    } else {
        writeln!(out, "nacre NVMe read-only report, revision {REV}")?;
        writeln!(
            out,
            "read-only: Identify, queue creation and Read (LBA 0 to 33, the backup GPT, the blocks on each side of a Nacre partition and its first and last 64 KiB, a recovery partition, and the first 128 MiB of the Nacre partition to time reads) only; no Write, no Flush, no other command was sent to the drive."
        )?;
    }
    writeln!(out, "the one thing written is this file, on the USB stick the kernel was loaded from.\n")?;
    writeln!(out, "== the kernel's lines about PCI functions and the IOMMU ==")?;
    out.write_str(verdict)?;
    writeln!(out, "\n== {} ==", if USB { "USB" } else { "the drive" })?;
    // Each run may use some of it up: the number to look at before another.
    if USB {
        match varstore::space() {
            Some((free, _)) => writeln!(out, "firmware variable storage: {free} bytes free before this report was saved")?,
            None => writeln!(out, "firmware variable storage: the firmware does not say how much is free")?,
        }
    }
    out.write_str(drive)?;
    if kept.cut {
        writeln!(out, "(CUT SHORT: some lines were more than the report holds)")?;
    }
    writeln!(out, "\nreport: end")?;
    Ok(touched)
}

/// The last `status:` line of the drive's.
fn status_of(text: &str) -> &str {
    text.lines().rev().find(|l| l.contains("status:")).unwrap_or("no status line: the driver said nothing")
}

/// Once every program has ended and every other core has halted: saves the
/// report for the next boot and restarts, or, if the drive was never touched,
/// shows why and stops. In fact never returns.
pub fn finish() {
    // SAFETY: one core; no other reference is kept past the statement.
    let file = unsafe { &mut *FILE.get() };
    let mut out = Text { bytes: file, length: 0, cut: false };
    let touched = compose(&mut out).unwrap_or(false);
    let (length, cut) = (out.length, out.cut);
    let file: &[u8] = &file[..length];
    let text = text_of(file);
    // The whole report once on the serial port, for a machine that has one.
    let name = KIND.name;
    let _ = writeln!(Console, "\n==== {name} report begins ====");
    for line in text.lines() {
        let _ = writeln!(Console, "{line}");
    }
    let _ = writeln!(Console, "==== {name} report ends ====");
    if USB && !FROM_USB.load(Acquire) {
        loop {
            show(text, format_args!("NOT WRITTEN: this was not loaded from a USB device, so there is nowhere to write it."), &mut spin);
        }
    }
    if !touched {
        // Nothing is saved and nothing is written.
        let why = status_of(text);
        loop {
            show(
                text,
                format_args!("NOT WRITTEN: the drive was not touched, so there is nothing to write. {why}"),
                &mut spin,
            );
        }
    }
    // SAFETY: one core; only here.
    let back = unsafe { &mut *BACK.get() };
    let mut saved = varstore::save(KIND.prefix, KIND.magic, file, CHUNKS, back);
    let mut lost = cut;
    // The USB report is saved in short rather than not at all.
    if USB {
        if FORCE_SHORT {
            saved = Err("too little free variable storage, a test's");
        }
        if lost || saved.is_err() {
            let why = saved.err().unwrap_or("the report was cut short");
            // A cut report that was saved: the short one takes its variables,
            // so it is saved again where the short one is not.
            let cut_saved = lost && saved.is_ok();
            // SAFETY: one core; only here.
            let short = shorten(text, why, unsafe { &mut *SHORT.get() });
            saved = varstore::save(KIND.prefix, KIND.magic, short, CHUNKS, back);
            if saved.is_ok() {
                lost = false;
                let _ = writeln!(Console, "{name} report: SHORTENED to {} bytes ({why})", short.len());
            } else if cut_saved {
                saved = varstore::save(KIND.prefix, KIND.magic, file, CHUNKS, back);
                if saved.is_ok() {
                    lost = false;
                    let _ = writeln!(Console, "{name} report: the whole one is saved CUT SHORT, the short one is not");
                }
            }
        }
    }
    match saved {
        Ok(()) if !lost => {
            let _ = writeln!(Console, "{name} report: SAVED in firmware memory; restarting after the pages");
            show(
                text,
                format_args!("SAVED in firmware memory. The machine restarts by itself: boot this stick again, and it writes the file."),
                &mut spin,
            );
            varstore::restart()
        }
        saved => {
            let why = saved.err().unwrap_or("the report was cut short");
            let _ = writeln!(Console, "{name} report: NOT SAVED ({why})");
            loop {
                if USB {
                    show(text, format_args!("NOT SAVED ({why}): the report is only on this screen; the pages repeat. Hold the power button to stop."), &mut spin);
                } else {
                    show(text, format_args!("NOT SAVED: photograph every page; they repeat. Hold the power button to stop."), &mut spin);
                }
            }
        }
    }
}

/// From the entry point, before boot services end. A kernel that was not
/// loaded from a USB device stops here, without a word to any disk. If the
/// last boot left a report, writes it to the stick and stops. Otherwise
/// returns, and the kernel goes on to run the driver.
///
/// # Safety
/// `image`, `services` and `table` must be the firmware's, with boot services
/// live.
pub(in crate::arch::x86_64) unsafe fn at_boot<T>(image: *mut c_void, services: *mut BootServices, table: *mut T) {
    // SAFETY: the caller's promise.
    let usb = unsafe { usbfile::usb_device(image, services) };
    FROM_USB.store(usb.is_ok(), Release);
    if USB && usb.is_err() {
        return;
    }
    if let Err(why) = usb {
        screen::clear();
        loop {
            let _ = writeln!(
                Console,
                "nacre NVMe report: NOT RUN: {why}.\nThe drive was not looked at and nothing was written. Hold the power button, then boot the stick from USB."
            );
            // SAFETY: boot services are live.
            unsafe { ((*services).stall)(20_000_000) };
        }
    }
    varstore::use_runtime(table as usize);
    // SAFETY: one core, and only here.
    let file = unsafe { &mut *FILE.get() };
    let Some(length) = varstore::load(KIND.prefix, KIND.magic, file, 1) else {
        return;
    };
    let text = text_of(&file[..length]);
    screen::clear();
    let _ = writeln!(Console, "{} report of revision {REV} is waiting: writing it to this stick", KIND.name);
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { usbfile::write_file(image, services, KIND.file, REV, &file[..length], &mut path) };
    let mut wait = |ns: u64| {
        // SAFETY: boot services are live.
        unsafe { ((*services).stall)((ns / 1000) as usize) };
    };
    match written {
        Ok(()) => {
            varstore::forget(KIND.prefix, CHUNKS);
            loop {
                show(
                    text,
                    format_args!("written: {} ({length} bytes). Hold the power button, then take the stick out.", Name(&path)),
                    &mut wait,
                );
            }
        }
        Err(why) => loop {
            let _ = writeln!(Console, "NOT written: {why}.");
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
