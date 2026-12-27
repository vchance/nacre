//! The text of the report sticks (`nvmereport`), and of the trace a USB run
//! leaves behind it (`progress`). Nothing here touches the machine: the host
//! tests include this file (`report/tests/sticktext.rs`).

#![allow(dead_code)]

use core::fmt::{self, Write};

/// A line of the kernel's own about a controller the firmware may still hold:
/// what was read of its switches (`USBLEGSUP`, a refusal), or why a claim
/// failed.
pub fn switches(line: &str) -> bool {
    line.contains("pci usb-switches ") || (line.contains("pci ") && line.contains("claim refused"))
}

/// The file's text, with the line ends a Windows editor expects.
pub struct Text<'a> {
    pub bytes: &'a mut [u8],
    pub length: usize,
    pub cut: bool,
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

/// The most of a USB report that is saved where the whole one does not fit.
pub const SHORT_MOST: usize = 2048;
/// How much a line of the USB report matters, 0 the most; `None`: the short
/// report does without it.
fn rank(line: &str) -> Option<usize> {
    let has = |words: &[&str]| words.iter().any(|w| line.contains(w));
    let starts = |words: &[&str]| words.iter().any(|w| line.starts_with(w));
    // What a line about a stick says, past its port.
    let said = line.strip_prefix("port ").and_then(|r| r.split_once(": ")).map_or(line, |(_, said)| said);
    let about = |words: &[&str]| words.iter().any(|w| said.starts_with(w));
    if switches(line) {
        Some(0)
    } else if has(&["controller", "REFUSED", "stopped", "gave up", "did not start", "done", "CUT SHORT", "variable storage"]) {
        Some(1)
    } else if has(&["could not be opened", "could not be read", "reading failed", "block size", "READ TWICE DIFFER"]) {
        Some(2)
    } else if about(&["FAT32", "partition table", "read ", "the first "]) {
        Some(4)
    } else if starts(&["port ", "no ", "not looked", "still ", "more than"]) {
        Some(3)
    } else {
        None
    }
}

/// The lines of `text`'s USB part that matter most, in their order, as many as
/// fit in [`SHORT_MOST`] bytes, and how many were left out. A kind of line
/// ends at its first that does not fit.
pub fn shorten<'a>(text: &str, rev: &str, why: &str, into: &'a mut [u8]) -> &'a [u8] {
    const END: &str = "report: end\n";
    // Of the kernel's part, only what says why a controller may not be had,
    // or what its firmware has set; of the USB part, every line.
    let part = || {
        let kernel = text.lines().take_while(|l| *l != "== USB ==").filter(|l| switches(l));
        let usb = text.lines().skip_while(|l| *l != "== USB ==").skip(1);
        kernel.chain(usb.filter(|l| !l.is_empty() && *l != "report: end"))
    };
    let lines = || part().take(256);
    let mut out = Text { bytes: into, length: 0, cut: false };
    let _ = writeln!(out, "nacre USB report, revision {rev}, SHORTENED: the whole one could not be saved ({why}).");
    let mut kept = [false; 256];
    // With the line ends, which are two bytes in the file.
    let mut used = out.length + END.len() + 1 + "99999 lines left out\r\n".len();
    for class in 0..5 {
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

/// The mark of a line that says which stage is about to begin.
pub const STAGE: &str = "usbr: stage: ";
/// The most of one stored record, of a run's records together, and how many
/// there are.
pub const RECORD_MOST: usize = 640;
pub const TRACE_MOST: usize = 3072;
pub const RECORDS: usize = 24;
/// What is stored in place of the stages there is no room for.
pub const NO_MORE: &str = "later stages are not stored\r\n";
/// What the firmware needs beside a record's data: its header and name.
pub const RECORD_OVERHEAD: u64 = 96;
/// Kept for [`NO_MORE`].
const NO_MORE_ROOM: u64 = 128;
/// Left, beyond what the firmware must keep free, for the report itself.
pub const REPORT_ROOM: u64 = 2 * SHORT_MOST as u64 + 1024;

/// Whether a record of `length` bytes may be stored, with `free` bytes of
/// variable storage of which `spare` are never touched, after `count` records
/// of `used` bytes in all.
pub fn may_store(free: u64, spare: u64, length: usize, used: usize, count: usize) -> bool {
    // The last of the records is [`NO_MORE`]'s.
    count < RECORDS - 1
        && used + length <= TRACE_MOST
        && free >= spare + REPORT_ROOM + length as u64 + RECORD_OVERHEAD + NO_MORE_ROOM
}

/// Where the kernel stands as it panics, for [`may_store_panic`].
#[derive(Clone, Copy)]
pub struct Panicking {
    /// On a core's ordinary stack, not one of an exception's or a trap's.
    pub core_stack: bool,
    pub core: usize,
    /// Every other core that was told to stop has said that it halted.
    pub others_halted: bool,
    /// A call into the firmware is under way, on this core or on one that was
    /// stopped in it.
    pub in_firmware: bool,
}

/// Whether a panic may be stored: whether the firmware may be called for it.
/// Its variable services are not to be entered while a call of them is under
/// way anywhere (UEFI 8.1, reentry), and they are not tied to one processor.
/// A core other than 0 also waits for proof that the others are stopped:
/// without it, nothing says what they are doing.
pub fn may_store_panic(at: Panicking) -> bool {
    at.core_stack && !at.in_firmware && (at.core == 0 || at.others_halted)
}

/// What is known and not yet stored.
pub struct Trace {
    known: [u8; RECORD_MOST],
    length: usize,
}

impl Trace {
    pub const fn new() -> Self {
        Trace { known: [0; RECORD_MOST], length: 0 }
    }

    /// Takes a line of the console's. A record to store now, written into
    /// `into`, if the line calls for one: its length. The stage is first, so
    /// that a record that is cut keeps it.
    pub fn line(&mut self, line: &str, rev: &str, first: bool, into: &mut [u8; RECORD_MOST]) -> Option<usize> {
        let stage = match line.strip_prefix(STAGE) {
            Some(stage) => stage,
            None => {
                let kernel = switches(line);
                let driver = ["usbr: firmware: ", "usbr: capability: Legacy", "usbr: capability: no Legacy"];
                if kernel || driver.iter().any(|start| line.starts_with(start)) {
                    let known = line.strip_prefix("usbr: ").unwrap_or(line);
                    self.keep(known);
                }
                // One record a claim, at its last line before it writes to
                // the machine; the switches read before it go with it.
                let writing = [": switching off the other functions", ": setting up its path"];
                if !(line.contains("pci ") && writing.iter().any(|said| line.contains(said))) {
                    return None;
                }
                if line.contains(writing[0]) {
                    "the claim: the other functions of its group are about to be switched off"
                } else {
                    "the claim: its switches are read, and its path is about to be set up"
                }
            }
        };
        let mut out = Text { bytes: into, length: 0, cut: false };
        if first {
            let _ = writeln!(out, "revision {rev}");
        }
        let _ = writeln!(out, "stage: {stage}");
        let _ = out.write_str(core::str::from_utf8(&self.known[..self.length]).unwrap_or(""));
        self.length = 0;
        Some(out.length)
    }

    /// The record that says a run ended without its report: it takes what is
    /// known and not yet stored, a last refusal among it.
    pub fn not_saved(&mut self, rev: &str, first: bool, into: &mut [u8; RECORD_MOST]) -> Option<usize> {
        self.line("usbr: stage: the run ENDED, but its report could not be saved", rev, first, into)
    }

    /// Keeps a line for the next record; the newest ones where not all fit.
    fn keep(&mut self, line: &str) {
        let line = line.as_bytes();
        let line = &line[..line.len().min(RECORD_MOST - 1)];
        while self.length + line.len() + 1 > RECORD_MOST {
            let cut = self.known[..self.length].iter().position(|&b| b == b'\n').map_or(self.length, |at| at + 1);
            self.known.copy_within(cut..self.length, 0);
            self.length -= cut;
        }
        self.known[self.length..self.length + line.len()].copy_from_slice(line);
        self.known[self.length + line.len()] = b'\n';
        self.length += line.len() + 1;
    }
}

/// How a stored panic of the kernel's begins.
pub const PANIC: &str = "the kernel panicked: ";

/// A record of a kernel panic, `said` as the console had it: on one line, as
/// much as fits.
pub fn panicked(said: &str, into: &mut [u8; RECORD_MOST]) -> usize {
    let mut out = Text { bytes: into, length: 0, cut: false };
    let _ = out.write_str(PANIC);
    for c in said.chars().take(200) {
        let _ = out.write_char(if c == '\n' { ' ' } else { c });
    }
    let _ = out.write_str("\n");
    out.length
}

/// The file written for a run that left a trace and no report: `records` are
/// the trace's, `count` of them, each as [`Trace::line`] made it (with the
/// line ends of the file).
pub fn stopped<'a>(records: &str, into: &'a mut [u8]) -> &'a [u8] {
    let last = records.lines().filter_map(|l| l.strip_prefix("stage: ")).next_back().unwrap_or("(not said)");
    let mut out = Text { bytes: into, length: 0, cut: false };
    let _ = writeln!(out, "nacre USB report: THE LAST RUN DID NOT FINISH.");
    let _ = writeln!(out, "a freeze, a panic, or the power button: this file cannot tell which.");
    let _ = writeln!(out, "the last stage that was STORED: {last}");
    let _ = writeln!(out, "later ones may be missing.");
    if let Some(panic) = records.lines().find(|l| l.starts_with(PANIC)) {
        let _ = writeln!(out, "{panic}");
    }
    let _ = writeln!(
        out,
        "(or while the next stage was being stored, which is itself a call into the firmware.)\n\n\
         nothing was run this time. To run again, start the stick once more.\n\n\
         == every stage it began, with what was known =="
    );
    for line in records.lines() {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out, "report: end");
    let length = out.length;
    &into[..length]
}
