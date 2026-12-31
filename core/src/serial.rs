//! The serial port as the kernel's log and the console program share it
//! (`docs/terminal.md`): what of the program's line is open, so that a line
//! of the kernel's starts on one of its own.

use core::ops::{Deref, DerefMut};

use abi::serial::Within;

use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use crate::sync::atomic::{AtomicBool, fence};
use crate::outbox::Outbox;
use crate::sync::{Guard, SpinLock, rank};

/// The console lock, and what is owed to the console program: a signal on its
/// serial interrupt, when a call of its was refused because the lock was held
/// and it is free again, and when the kernel ended its unfinished line. The
/// signal is not made here, where other locks may be held: whoever lets the
/// lock go notes that one is owed, and takes it up once it holds nothing
/// (`Scheduler::console_signal`).
pub struct Console {
    line: SpinLock<SerialLine>,
    /// A call was refused and no holder has seen so yet.
    wanted: AtomicBool,
    owed: Owed,
}

/// Whether a signal is owed. Every core reads it each turn of its loop, so it
/// has a cache line of its own, away from the lock and the line's state, which
/// every write changes.
#[repr(align(64))]
struct Owed(AtomicBool);

impl Console {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Console {
            line: SpinLock::new(SerialLine::new()),
            wanted: AtomicBool::new(false),
            owed: Owed(AtomicBool::new(false)),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Console {
            line: SpinLock::new(SerialLine::new()),
            wanted: AtomicBool::new(false),
            owed: Owed(AtomicBool::new(false)),
        }
    }

    /// Waits for the lock: the kernel's own lines.
    pub fn lock(&self) -> Held<'_> {
        self.held(self.line.lock_rank(rank::CONSOLE))
    }

    /// The lock for a core that is stopping, if it is free: unranked, since it
    /// may hold any other.
    pub fn seize(&self) -> Option<Held<'_>> {
        self.line.try_lock_rank(0).map(|line| self.held(line))
    }

    /// The lock if it is free, never waiting. If not, a signal is owed once
    /// it is.
    ///
    /// No wake-up is lost: `wanted` is set and then the lock is tried again,
    /// and a holder lets go and then reads `wanted`, with a sequentially
    /// consistent fence between each pair. Either the holder's fence comes
    /// first, and the second try sees the lock let go, or the caller's does,
    /// and the holder sees `wanted`. A second try that finds another holder
    /// is the same case again with that one.
    pub fn try_lock(&self) -> Option<Held<'_>> {
        if let Some(line) = self.line.try_lock_rank(rank::CONSOLE) {
            return Some(self.held(line));
        }
        self.wanted.store(true, SeqCst);
        fence(SeqCst);
        self.line
            .try_lock_rank(rank::CONSOLE)
            .map(|line| self.held(line))
    }

    /// Holds the lock as another core would: unranked, so that the test that
    /// holds it may go on to make calls.
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> Held<'_> {
        self.held(self.line.lock())
    }

    /// Whether a signal is owed, which is the caller's to make from here on.
    #[inline]
    pub fn take_owed(&self) -> bool {
        self.owed.0.load(Relaxed) && self.owed.0.swap(false, Acquire)
    }

    fn held<'a>(&'a self, line: Guard<'a, SerialLine>) -> Held<'a> {
        Held {
            cut: line.cut,
            line: Some(line),
            console: self,
        }
    }
}

impl Default for Console {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Held<'a> {
    line: Option<Guard<'a, SerialLine>>,
    console: &'a Console,
    /// Whether the line was cut already, which has been signalled.
    cut: bool,
}

impl Held<'_> {
    /// Takes nothing from the caller now: it is signalled once the line that
    /// is part way out has ended.
    pub fn refuse(&self) {
        self.console.wanted.store(true, SeqCst);
    }
}

impl Deref for Held<'_> {
    type Target = SerialLine;

    fn deref(&self) -> &SerialLine {
        self.line.as_ref().expect("held until dropped")
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut SerialLine {
        self.line.as_mut().expect("held until dropped")
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        // One signal for the first line that cuts, not one for each after it.
        let newly_cut = !self.cut && self.line.as_ref().is_some_and(|line| line.cut);
        let busy = self.line.as_ref().is_some_and(|line| line.busy());
        self.line = None;
        fence(SeqCst);
        let console = self.console;
        let refused = !busy && console.wanted.load(Relaxed) && console.wanted.swap(false, SeqCst);
        if newly_cut || refused {
            console.owed.0.store(true, Release);
        }
    }
}

/// Under the console lock.
#[derive(Default)]
pub struct SerialLine {
    within: Within,
    /// Something shows on the line the program has not ended.
    open: bool,
    /// A colour, or concealing, was set and not reset. It outlives the line.
    coloured: bool,
    /// It was set on the line the program has not ended.
    painted: bool,
    /// How much of `ESC [ 0 m` or `ESC [ m`, the reset, has gone by.
    reset: u8,
    /// The kernel ended a line of the program's, which has not been told.
    cut: bool,
    /// The badge of the print capability whose line is open: its piece did not
    /// end in a newline, and the next from the same badge goes on from there.
    program: Option<u64>,
    /// How many bytes that open line has: one of 256 is ended, and the next
    /// call begins a line with its name.
    program_bytes: usize,
    /// How many bytes of the `\r\n` that ends a driver's open line have gone to
    /// the port (the console program's write ends it, a byte at a time if the
    /// port takes that). Once one has, the line is ended for the badge as well.
    ending: u8,
    /// What waits to be written (`docs/design-log-ring.md`).
    pub(crate) out: Outbox,
}

/// The most bytes one open line of a print capability has before it is ended.
const MAX_OPEN: usize = 256;

/// What goes before the kernel's own line.
pub struct Break {
    bytes: [u8; 8],
    length: usize,
}

impl Break {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

impl SerialLine {
    pub const fn new() -> Self {
        SerialLine { within: Within::Nothing, open: false, coloured: false, painted: false, reset: 0, cut: false, program: None, program_bytes: 0, ending: 0, out: Outbox::new() }
    }

    /// The program's `bytes`, given to `write`, which takes what the port does
    /// now: how many it took, and whether the line was cut since the last
    /// call, in which case nothing is written.
    pub fn program(&mut self, bytes: &[u8], mut write: impl FnMut(&[u8]) -> usize) -> (usize, bool) {
        if core::mem::take(&mut self.cut) {
            return (0, true);
        }
        // Asking whether the line was cut writes nothing, and ends nothing.
        if bytes.is_empty() {
            return (0, false);
        }
        // A line of a driver's, through a print capability, is open: it is
        // ended first, and does not go on after this text without its name.
        // Only once both bytes of the line's end went does the text go: the
        // bytes that did are remembered, and only the rest is sent the next
        // time. Until then nothing of the text is taken.
        if self.program.is_some() {
            let rest = &b"\r\n"[usize::from(self.ending)..];
            let sent = write(rest).min(rest.len());
            self.ending += sent as u8;
            if self.ending < 2 {
                return (0, false);
            }
            (self.program, self.program_bytes, self.ending) = (None, 0, 0);
        }
        let taken = write(bytes).min(bytes.len());
        for &byte in &bytes[..taken] {
            let within = self.within;
            self.within = within.after(byte);
            if byte == b'\n' {
                (self.open, self.painted) = (false, false);
            } else if within == Within::Nothing && byte >= 0x20 && byte != 0x7f && byte != 0xc2 {
                self.open = true;
            } else if within == Within::C1 && self.within == Within::Nothing {
                self.open = true;
            }
            // A control sequence that ends in `m` sets how text looks.
            if within == Within::Control && byte == b'm' {
                self.coloured = !matches!(self.reset, 2 | 3);
                self.painted = self.coloured;
            }
            self.reset = match (self.reset, byte) {
                (_, 0x1b) => 1,
                (1, b'[') => 2,
                (2, b'0') => 3,
                _ => 0,
            };
        }
        (taken, false)
    }

    /// Before a piece through a print capability with `badge`: nothing if that
    /// badge's own line is open, and its piece goes on from there with no tag.
    /// Otherwise what `kernel` writes, which ends any other line, and the tag
    /// is due.
    pub fn tagged_start(&mut self, badge: u64) -> (Break, bool) {
        if self.program == Some(badge) && self.ending == 0 && self.program_bytes < MAX_OPEN {
            return (Break { bytes: [0; 8], length: 0 }, false);
        }
        (self.kernel(), true)
    }

    /// Whether a line of a print capability's is open (a driver's).
    pub fn driver_line_open(&self) -> bool {
        self.program.is_some()
    }

    /// How many bytes of text a piece through a print capability with `badge`
    /// may have: what is left of the open line of that badge up to 256, or 256
    /// for a line that starts. So a line is never longer than 256 bytes of text.
    pub fn room(&self, badge: u64) -> usize {
        if self.program == Some(badge) && self.ending == 0 && self.program_bytes < MAX_OPEN {
            MAX_OPEN - self.program_bytes
        } else {
            MAX_OPEN
        }
    }

    /// The open line of a print capability takes no more: the next piece starts
    /// a line of its own.
    pub(crate) fn end_open_line(&mut self) {
        self.program_bytes = MAX_OPEN;
    }

    /// After the piece: whether it left the line open.
    pub fn tagged_wrote(&mut self, badge: u64, open: bool, written: usize) {
        self.program = open.then_some(badge);
        self.ending = 0;
        self.program_bytes = if open { self.program_bytes + written } else { 0 };
    }

    /// Before the kernel writes: CAN if a sequence is open, so that it takes
    /// nothing of the kernel's, the plain colours if the line had any, and a
    /// line's end if something shows on it.
    pub fn kernel(&mut self) -> Break {
        let mut out = Break { bytes: [0; 8], length: 0 };
        let mut add = |bytes: &[u8]| {
            out.bytes[out.length..out.length + bytes.len()].copy_from_slice(bytes);
            out.length += bytes.len();
        };
        let escaped = self.within.escaped();
        if escaped {
            add(b"\x18");
        }
        if self.coloured {
            add(b"\x1b[0m");
        }
        if self.open {
            add(b"\r\n");
        } else if self.program.is_some() {
            // What of the end of a driver's line has not gone.
            add(&b"\r\n"[usize::from(self.ending)..]);
        }
        (self.program, self.program_bytes, self.ending) = (None, 0, 0);
        // A colour alone too: writing the line again brings it back.
        self.cut |= self.open || self.painted || escaped;
        (self.within, self.open) = (Within::Nothing, false);
        (self.coloured, self.painted, self.reset) = (false, false, 0);
        out
    }
}
