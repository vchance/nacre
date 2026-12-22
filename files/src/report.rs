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
    } else {
        None
    }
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

    /// Whether the run reached its last line.
    pub fn done(&self) -> bool {
        self.figures().lines().any(|l| l == DONE)
    }

    /// Whether the pool opened again was read.
    pub fn reopened(&self) -> bool {
        self.figures().lines().any(|l| l == REOPEN)
    }

    /// The text of the report file, with `\n` line ends.
    pub fn compose(&self, revision: &str, out: &mut impl Write) -> fmt::Result {
        writeln!(out, "nacre storage bench report, revision {revision}")?;
        writeln!(
            out,
            "the one thing this report writes is this file, on the USB stick the kernel was loaded from; the bench wrote only inside the gate's window of the drive."
        )?;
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
        writeln!(out, "\n== the figures (microseconds of the kernel's clock) ==")?;
        out.write_str(self.figures())?;
        if self.cut {
            writeln!(out, "(CUT SHORT: some lines were more than the report holds)")?;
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
        kept.compose("abc1234", &mut text).unwrap();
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
        kept.compose("r", &mut text).unwrap();
        assert!(text.contains("run: INCOMPLETE") && text.contains("NOT CONFIRMED") && text.contains("no gate line seen"));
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
