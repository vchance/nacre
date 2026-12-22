//! The storage bench's report file (`docs/storage-bench.md`): which of the
//! console's lines are kept as they pass, and the text of the file that is
//! written to the stick the kernel was loaded from. No allocation and no
//! system calls, so that `cargo test` pins the text; the kernel does the
//! keeping, the saving across a restart and the writing.

use core::fmt::{self, Write};

/// The longest line kept; the rest of a longer one is dropped.
pub const LINE_MOST: usize = 240;
/// What the figures take: the client's `bench:` lines and the service's
/// `files: timing:` lines, in the order they were printed.
pub const FIGURES_MOST: usize = 6 * 1024;
/// What the driver says of its gate and partition table check.
pub const GATE_MOST: usize = 1024;
/// Lines that say the run went wrong or how the drive was left.
pub const NOTES_MOST: usize = 1024;
/// How a report's first line begins; the revision follows.
pub const HEADER: &str = "nacre storage bench report, revision ";
/// The most characters of a revision a report is written under.
pub const REVISION_MOST: usize = 24;

/// The revision a stored report's first line names, if it is a report's first
/// line and the revision is fit to be part of a file name (letters, digits, `.`,
/// `_` and `-`).
pub fn stored_revision(text: &str) -> Option<&str> {
    let first = text.lines().next()?.strip_prefix(HEADER)?;
    let fit = !first.is_empty() && first.len() <= REVISION_MOST && first.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    fit.then_some(first)
}

/// The pool-reopen line of the client: the verdict that the pool the bench wrote
/// reads when opened a second time.
pub const REOPEN: &str = "bench: the pool opened again holds what the bench wrote";
/// The client's last line.
pub const DONE: &str = "bench: done";

/// Where a kept line is put, or that it is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A `bench:` or `files: timing:` line.
    Figure,
    /// The driver's line of its gate (`nacre-gate: ...;`), its partition table
    /// check, or the withdrawal of the gate.
    Gate,
    /// A line that says the run went wrong (`WRONG`, a panic or fault, a
    /// status line) or how the driver left the drive (`nvme: shut down`,
    /// `nvme: READ-ONLY`).
    Note,
}

/// The driver's line of its gate. The text is not written out whole: the stick
/// builder (`scripts/laptop-stick.py`) refuses an image that holds the gate's own
/// text more than once, and this is not the gate.
fn is_gate_line(line: &[u8]) -> bool {
    line.strip_prefix(b"nvme: nacre-").is_some_and(|rest| rest.starts_with(b"gate: "))
}

/// The class of one console line, if it is kept.
pub fn classify(line: &[u8]) -> Option<Class> {
    if line.starts_with(b"bench: ") || line.starts_with(b"files: timing: ") {
        Some(Class::Figure)
    } else if is_gate_line(line)
        || line.starts_with(b"nvme: partition table: ")
        || line.starts_with(b"nvme: WRITE GATE WITHDRAWN")
    {
        Some(Class::Gate)
    } else if is_note(line) {
        Some(Class::Note)
    } else {
        None
    }
}

fn has(line: &[u8], word: &[u8]) -> bool {
    line.windows(word.len()).any(|w| w == word)
}

fn is_note(line: &[u8]) -> bool {
    line.starts_with(b"nvme: shut down")
        || line.starts_with(b"nvme: READ-ONLY")
        || [&b"WRONG"[..], b"panic", b"fault", b"status:", b"STOPPED", b"FAILED"].iter().any(|w| has(line, w))
}

/// The lines kept as they pass the console, byte by byte.
pub struct Kept {
    line: [u8; LINE_MOST],
    used: usize,
    long: bool,
    figures: [u8; FIGURES_MOST],
    figures_length: usize,
    gate: [u8; GATE_MOST],
    gate_length: usize,
    notes: [u8; NOTES_MOST],
    notes_length: usize,
    /// A line was dropped for want of room.
    pub cut: bool,
}

impl Default for Kept {
    fn default() -> Self {
        Self::new()
    }
}

fn keep(to: &mut [u8], length: &mut usize, line: &[u8]) -> bool {
    let end = *length + line.len() + 1;
    match to.get_mut(*length..end) {
        Some(room) => {
            room[..line.len()].copy_from_slice(line);
            room[line.len()] = b'\n';
            *length = end;
            true
        }
        None => false,
    }
}

impl Kept {
    /// Nothing kept yet.
    pub const fn new() -> Self {
        Kept {
            line: [0; LINE_MOST],
            used: 0,
            long: false,
            figures: [0; FIGURES_MOST],
            figures_length: 0,
            gate: [0; GATE_MOST],
            gate_length: 0,
            notes: [0; NOTES_MOST],
            notes_length: 0,
            cut: false,
        }
    }

    /// One byte of the console. Carriage returns are dropped.
    pub fn feed(&mut self, byte: u8) {
        match byte {
            b'\r' => {}
            b'\n' => {
                let line = &self.line[..self.used];
                let kept = match classify(line) {
                    Some(Class::Figure) if !self.long => keep(&mut self.figures, &mut self.figures_length, line),
                    Some(Class::Gate) if !self.long => keep(&mut self.gate, &mut self.gate_length, line),
                    Some(Class::Note) if !self.long => keep(&mut self.notes, &mut self.notes_length, line),
                    Some(_) => false,
                    None => true,
                };
                self.cut |= !kept;
                self.used = 0;
                self.long = false;
            }
            _ if self.used < LINE_MOST => {
                self.line[self.used] = byte;
                self.used += 1;
            }
            _ => self.long = true,
        }
    }

    /// The kept figure lines.
    pub fn figures(&self) -> &str {
        text_of(&self.figures[..self.figures_length])
    }

    /// The kept lines about the gate.
    pub fn gate(&self) -> &str {
        text_of(&self.gate[..self.gate_length])
    }

    /// The kept lines that say the run went wrong or how the drive was left.
    pub fn notes(&self) -> &str {
        text_of(&self.notes[..self.notes_length])
    }

    /// Whether the run reached its last line.
    pub fn done(&self) -> bool {
        self.figures().lines().any(|l| l == DONE)
    }

    /// Whether the pool opened again was read.
    pub fn reopened(&self) -> bool {
        self.figures().lines().any(|l| l == REOPEN)
    }

    /// The text of the report file, with `\n` line ends. `header` is its first
    /// line (`HEADER` and the revision), and `lost` the bytes of the console
    /// that were dropped because another core was keeping a line.
    pub fn compose(&self, header: &str, lost: usize, out: &mut impl Write) -> fmt::Result {
        writeln!(out, "{header}")?;
        if self.gate_length == 0 {
            writeln!(
                out,
                "no gate line was seen: nothing here says the bench's writes stayed inside a window. The one file this report is written to is on the USB stick the kernel was loaded from."
            )?;
        } else {
            writeln!(
                out,
                "the bench wrote to the drive only inside the gate's window below; this report is written to the USB stick the kernel was loaded from, and nowhere else."
            )?;
        }
        writeln!(out, "\n== the gate ==")?;
        if self.gate_length == 0 {
            writeln!(out, "(no gate line seen: the driver said nothing of it)")?;
        }
        out.write_str(self.gate())?;
        writeln!(out, "\n== the verdicts ==")?;
        writeln!(out, "run: {}", if self.done() { "complete (the client reached 'bench: done')" } else { "INCOMPLETE (no 'bench: done')" })?;
        writeln!(
            out,
            "pool opened again: {}",
            if self.reopened() { "holds what the bench wrote" } else { "NOT CONFIRMED (no such line)" }
        )?;
        if self.notes_length != 0 {
            writeln!(out, "\n== lines that say something went wrong, or how the drive was left ==")?;
            out.write_str(self.notes())?;
        }
        writeln!(out, "\n== the figures (microseconds of the kernel's clock) ==")?;
        out.write_str(self.figures())?;
        if self.cut {
            writeln!(out, "(CUT SHORT: some lines were more than the report holds)")?;
        }
        if lost != 0 {
            writeln!(out, "({lost} bytes lost: the console was busy on another core, so some lines may be missing)")?;
        }
        writeln!(out, "\nreport: end")
    }
}

fn text_of(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("(not text)\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate std;
    use std::string::String;

    fn feed(kept: &mut Kept, text: &str) {
        text.bytes().for_each(|b| kept.feed(b));
    }

    const RUN: &str = "hello from nacre\r\nnvme: nacre-gate: serial=S1 nsid=1 block=512 first=2048 count=65536;\r\n\
nvme: partition table: both GPTs agree, and the one Nacre partition is the window\r\n\
pci 0000:00:1f.2: irrelevant\r\n\
files: timing: open: opened an existing pool in 100 us (no format)\r\n\
bench: storage bench: x\r\nbench: write 4096 B per request: 2048 KiB in 5 us, 512 requests, 9 KiB/s\r\n\
files: timing: window: reads 1 (2 blocks, 3 us), writes 4 (5 blocks, 6 us), flushes 1 (7 us)\r\n\
bench: the pool opened again holds what the bench wrote\r\nbench: done\r\nroot exited\r\n";

    #[test]
    fn keeps_figures_gate_and_nothing_else() {
        let mut kept = Kept::new();
        feed(&mut kept, RUN);
        assert_eq!(kept.figures().lines().count(), 6);
        assert!(kept.figures().starts_with("files: timing: open:"));
        assert_eq!(kept.gate().lines().count(), 2);
        assert!(kept.done() && kept.reopened() && !kept.cut);
        let mut text = String::new();
        kept.compose(&std::format!("{HEADER}abc1234"), 0, &mut text).unwrap();
        assert!(text.starts_with("nacre storage bench report, revision abc1234\n"));
        for want in [
            "nvme: nacre-gate: serial=S1 nsid=1 block=512 first=2048 count=65536;",
            "run: complete",
            "pool opened again: holds what the bench wrote",
            "bench: write 4096 B per request: 2048 KiB in 5 us, 512 requests, 9 KiB/s",
            "files: timing: window: reads 1 (2 blocks, 3 us), writes 4 (5 blocks, 6 us), flushes 1 (7 us)",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert!(!text.contains("pci 0000") && !text.contains("\r") && text.ends_with("report: end\n"));
    }

    #[test]
    fn a_run_that_stopped_says_so() {
        let mut kept = Kept::new();
        feed(&mut kept, "bench: write 4096 B per request: 1 KiB in 1 us, 1 requests, 1 KiB/s\n");
        let mut text = String::new();
        kept.compose("h", 17, &mut text).unwrap();
        assert!(text.contains("run: INCOMPLETE") && text.contains("NOT CONFIRMED") && text.contains("no gate line seen") && text.contains("nothing here says") && text.contains("17 bytes lost"));
    }

    #[test]
    fn failure_lines_are_kept_and_a_gate_line_is_what_the_window_sentence_rests_on() {
        let mut kept = Kept::new();
        feed(&mut kept, "nvme: nacre-gate: serial=S1 nsid=1 block=512 first=2048 count=65536;\nWRONG: a hash\nkernel panic: x\nfault: y\nnvme: shut down: flushed\nnvme: READ-ONLY: the write gate was withdrawn\nnvr: status: complete\nhello\n");
        assert_eq!(kept.notes().lines().count(), 6);
        let mut text = String::new();
        kept.compose("h", 0, &mut text).unwrap();
        assert!(text.contains("only inside the gate's window") && text.contains("WRONG: a hash") && text.contains("nvme: shut down"));
        assert!(!text.contains("bytes lost") && !text.contains("hello"));
    }

    #[test]
    fn the_stored_revision_is_read_from_the_first_line() {
        assert_eq!(stored_revision("nacre storage bench report, revision abc1234\r\nrest"), Some("abc1234"));
        assert_eq!(stored_revision("nacre storage bench report, revision abc1234"), Some("abc1234"));
        for bad in ["", "other\nx", "nacre storage bench report, revision \n", "nacre storage bench report, revision a/b\n",
                    "nacre storage bench report, revision a b\n", "nacre storage bench report, revision aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"] {
            assert_eq!(stored_revision(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_long_line_is_dropped_and_too_much_is_cut() {
        let mut kept = Kept::new();
        feed(&mut kept, "bench: ");
        (0..LINE_MOST + 10).for_each(|_| kept.feed(b'x'));
        feed(&mut kept, "\nbench: after\n");
        assert_eq!(kept.figures(), "bench: after\n");
        assert!(kept.cut);
        let mut kept = Kept::new();
        for _ in 0..100 {
            feed(&mut kept, "bench: write 4096 B per request: 2048 KiB in 5 us, 512 requests, 9 KiB/s\n");
        }
        assert!(kept.cut && kept.figures().len() <= FIGURES_MOST);
    }
}
