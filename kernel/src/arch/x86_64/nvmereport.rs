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
use super::reporttext::{SHORT_MOST, Text, shorten};
#[cfg(feature = "usb-report")]
use super::{progress, reporttext};
use super::{screen, timer, usbfile, varstore};
use crate::arch::Console;
use crate::raw_cell::RawCell;

#[cfg(any(feature = "nvme-write", feature = "full-nvme-write", feature = "nvme-zero"))]
compile_error!("the NVMe report stick is the read-only build: not with nvme-write, full-nvme-write or nvme-zero");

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

pub(super) const REV: &str = match if USB { option_env!("NACRE_USB_REPORT_REV") } else { option_env!("NACRE_NVME_REPORT_REV") } {
    Some(rev) => rev,
    None => "unknown",
};

/// The most of the drive's lines kept, the most of the kernel's, and a file.
const DRIVE_MOST: usize = 8 * 1024;
const VERDICT_MOST: usize = 3 * 1024;
/// The USB report's lines about the firmware's switches, apart from the other
/// `pci` lines: they come last, at the claims.
const SWITCHES_MOST: usize = 2 * 1024;
const FILE_MOST: usize = 14 * 1024;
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
    switches: [u8; SWITCHES_MOST],
    switches_length: usize,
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
    switches: [0; SWITCHES_MOST],
    switches_length: 0,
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

/// Whether a line names a stage for the trace (`progress`).
fn is_stage(_line: &[u8]) -> bool {
    #[cfg(feature = "usb-report")]
    return _line.starts_with(reporttext::STAGE.as_bytes());
    #[cfg(not(feature = "usb-report"))]
    false
}

/// Whether a line of the kernel's is of those the USB report keeps apart.
fn is_switches(_line: &[u8]) -> bool {
    #[cfg(feature = "usb-report")]
    return core::str::from_utf8(_line).is_ok_and(reporttext::switches);
    #[cfg(not(feature = "usb-report"))]
    false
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
    // A whole line, for the trace: taken out, so that the firmware is not
    // called with the lines held.
    #[cfg(feature = "usb-report")]
    let mut ended = None;
    match byte {
        b'\r' => {}
        b'\n' => {
            let line = &kept.line[..kept.used];
            #[cfg(feature = "usb-report")]
            {
                ended = Some((kept.line, kept.used));
            }
            // A stage is the trace's and the screen's, not the report's.
            if is_stage(line) {
            } else if let Some(rest) = line.strip_prefix(KIND.line) {
                keep(&mut kept.drive, &mut kept.drive_length, rest, &mut kept.cut);
            } else if is_switches(line) {
                keep(&mut kept.switches, &mut kept.switches_length, line, &mut kept.cut);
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
    #[cfg(feature = "usb-report")]
    if let Some((line, used)) = ended {
        progress::line(&line[..used]);
    }
}

fn text_of(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("(not text)\n")
}

static FILE: RawCell<[u8; FILE_MOST]> = RawCell::new([0; FILE_MOST]);
static BACK: RawCell<[u8; FILE_MOST]> = RawCell::new([0; FILE_MOST]);

/// A test's build: the whole USB report is taken not to fit.
const FORCE_SHORT: bool = option_env!("NACRE_TEST_USB_REPORT_SHORT").is_some();
static SHORT: RawCell<[u8; SHORT_MOST]> = RawCell::new([0; SHORT_MOST]);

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
            "read-only: Identify, queue creation and Read (LBA 0 to 33, the backup GPT, the blocks on each side of a Nacre partition and its first and last 64 KiB, the recovery, EFI system and reserved partitions, and the first 128 MiB of the Nacre partition to time reads) only; no Write, no Flush, no other command was sent to the drive."
        )?;
    }
    writeln!(out, "the one thing written is this file, on the USB stick the kernel was loaded from.\n")?;
    // First, so that the short report begins with them.
    if USB {
        writeln!(out, "== the firmware's switches on the USB controllers, as the claims read them ==")?;
        out.write_str(text_of(&kept.switches[..kept.switches_length]))?;
    }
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
    #[cfg(feature = "usb-report")]
    {
        let _ = writeln!(Console, "{}the look has ended; saving the report", reporttext::STAGE);
        progress::stop();
    }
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
            let short = shorten(text, REV, why, unsafe { &mut *SHORT.get() });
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
    // The report replaces the trace. Where there is none, the trace stays,
    // and says so at the next boot.
    #[cfg(feature = "usb-report")]
    match saved {
        Ok(()) if !lost => progress::forget(),
        _ => progress::not_saved(),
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
                    show(text, format_args!("NOT SAVED ({why}): photograph every page; they repeat. Hold the power button to stop."), &mut spin);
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
    let report = varstore::load(KIND.prefix, KIND.magic, file, 1);
    // A run that left a trace and no report stopped on the way: that is what
    // is written, and nothing is run.
    #[cfg(feature = "usb-report")]
    if report.is_none()
        && let Some(stopped) = progress::left_behind(file)
    {
        // SAFETY: the caller's promise.
        unsafe {
            write(image, services, b"USBSTOPPED-", stopped, || {
                progress::forget_all();
                // And what a save of the report that did not finish left.
                varstore::forget(KIND.prefix, CHUNKS);
            })
        };
    }
    let Some(length) = report else {
        #[cfg(feature = "usb-report")]
        {
            // What a run that was stopped while removing them left, or
            // while saving its report.
            progress::forget_all();
            varstore::forget(KIND.prefix, CHUNKS);
            progress::start();
        }
        return;
    };
    // SAFETY: the caller's promise.
    unsafe {
        write(image, services, KIND.file, &file[..length], || {
            varstore::forget(KIND.prefix, CHUNKS);
            #[cfg(feature = "usb-report")]
            progress::forget_all();
        })
    };
}

/// Writes `bytes` to the stick as `name`, and only once it has read back
/// `remove`s what it was made from. Shows it, and never returns.
///
/// # Safety
/// As [`at_boot`].
unsafe fn write(image: *mut c_void, services: *mut BootServices, name: &[u8], bytes: &[u8], remove: impl FnOnce()) -> ! {
    let text = text_of(bytes);
    screen::clear();
    let _ = writeln!(Console, "{} report of revision {REV} is waiting: writing it to this stick", KIND.name);
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { usbfile::write_file(image, services, name, REV, bytes, &mut path) };
    let mut wait = |ns: u64| {
        // SAFETY: boot services are live.
        unsafe { ((*services).stall)((ns / 1000) as usize) };
    };
    match written {
        Ok(()) => {
            remove();
            loop {
                show(
                    text,
                    format_args!("written: {} ({} bytes). Hold the power button, then take the stick out.", Name(&path), bytes.len()),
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
