//! What waits for the serial port and the screen (`docs/design-log-ring.md`):
//! the kernel's lines, which stay in the log's ring and are read from there
//! with a cursor, and what programs print, in a queue of its own, each entry
//! with the place the ring had when it was appended. One writer puts both out
//! in that order, a piece at a time.
//!
//! All of it is under the console lock: it is part of [`SerialLine`].

use core::fmt::{self, Write};

use crate::serial::{Break, SerialLine};
use crate::sync::atomic::AtomicBool;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};

/// Bytes of the queue of what programs print, headers included.
pub const QUEUE: usize = 4096;
/// The most of it one badge holds.
pub const SHARE: usize = QUEUE / 2;
/// The most of it that goes to the port in one piece.
pub const PIECE: usize = 16;
/// Badge, place in the log, length.
const HEADER: usize = 8 + 8 + 2;
/// Badges whose lost bytes are counted at once. A badge is a program, of which
/// there are at most [`crate::scheduler::MAX_DOMAINS`].
const COUNTED: usize = 16;
/// The longest thing made ready at once: an end of the line before, a tag and
/// the longest text.
const STAGE: usize = 8 + abi::print::TAG_MAX + 3 + 2 * abi::print::MAX_UNBADGED;

/// The kernel's log, as the writer reads it.
pub trait Log {
    /// Bytes ever logged.
    fn head(&self) -> u64;
    /// The place of the oldest byte still there.
    fn oldest(&self) -> u64;
    /// The byte at `place`, if it is there.
    fn byte(&self, place: u64) -> Option<u8>;
    /// Whether the port wants a CR before each LF.
    fn crlf(&self) -> bool {
        false
    }
}

/// What became of a program's text.
#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// A badge's, which does not wait: counted as lost.
    Dropped,
    /// No room, and nothing is lost: the call is to be made again.
    Full,
}

/// Whose turn it is to write, and whether there is anything to.
///
/// All of it changes only under the console lock, so that there is one order
/// of appends and turns: nothing appended is left with nobody to look. What
/// [`Turn::waits`] says without the lock is a hint, good enough to decide
/// whether to take it.
pub struct Turn {
    /// Something waits to be written.
    unwritten: AtomicBool,
    /// A core was woken to write and has not looked yet.
    woken: AtomicBool,
    /// A core is writing.
    writing: AtomicBool,
}

impl Turn {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Turn { unwritten: AtomicBool::new(false), woken: AtomicBool::new(false), writing: AtomicBool::new(false) }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Turn { unwritten: AtomicBool::new(false), woken: AtomicBool::new(false), writing: AtomicBool::new(false) }
    }

    pub fn waits(&self) -> bool {
        self.unwritten.load(Acquire)
    }

    /// With the console lock, at an append: whether to wake a core once it is
    /// let go. One is woken for however many lines come before it looks.
    pub fn appended(&self) -> bool {
        self.unwritten.store(true, Release);
        let wake = !self.woken.load(Relaxed);
        self.woken.store(true, Relaxed);
        wake
    }

    /// With the console lock: takes the turn, if there is something to write
    /// and nobody is at it.
    pub fn take(&self) -> bool {
        if !self.unwritten.load(Relaxed) || self.writing.load(Relaxed) {
            return false;
        }
        self.writing.store(true, Relaxed);
        // From here an append wakes again.
        self.woken.store(false, Relaxed);
        true
    }

    /// With the console lock: nothing is left.
    pub fn drained(&self) {
        self.unwritten.store(false, Release);
    }

    /// With the console lock: something is left that is not in the queues,
    /// the screen's.
    pub fn more(&self) {
        self.unwritten.store(true, Release);
    }

    /// With the console lock: gives the turn up; whether something waits.
    pub fn give_up(&self) -> bool {
        self.writing.store(false, Relaxed);
        self.unwritten.load(Relaxed)
    }
}

impl Default for Turn {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Outbox {
    queue: [u8; QUEUE],
    first: usize,
    used: usize,
    /// The next byte of the log for the port.
    cursor: u64,
    /// The log's line at `cursor` is part way out.
    in_log_line: bool,
    stage: [u8; STAGE],
    at: usize,
    end: usize,
    lost: [(u64, u32); COUNTED],
}

struct Stage<'a> {
    bytes: &'a mut [u8],
    length: usize,
}

impl Write for Stage<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &byte in s.as_bytes() {
            *self.bytes.get_mut(self.length).ok_or(fmt::Error)? = byte;
            self.length += 1;
        }
        Ok(())
    }
}

/// The bytes of a badge as they are shown.
fn name(badge: u64) -> impl Iterator<Item = u8> {
    badge
        .to_le_bytes()
        .into_iter()
        .take_while(|&byte| byte != 0)
        .map(|byte| if (0x20..0x7f).contains(&byte) { byte } else { b'?' })
}

impl Outbox {
    pub const fn new() -> Self {
        Outbox {
            queue: [0; QUEUE],
            first: 0,
            used: 0,
            cursor: 0,
            in_log_line: false,
            stage: [0; STAGE],
            at: 0,
            end: 0,
            lost: [(0, 0); COUNTED],
        }
    }

    fn byte_at(&self, offset: usize) -> u8 {
        self.queue[(self.first + offset) % QUEUE]
    }

    fn word_at(&self, offset: usize) -> u64 {
        u64::from_le_bytes(core::array::from_fn(|i| self.byte_at(offset + i)))
    }

    /// The entry at `offset`: badge, place, length of its text.
    fn header_at(&self, offset: usize) -> (u64, u64, usize) {
        let length = u16::from_le_bytes([self.byte_at(offset + 16), self.byte_at(offset + 17)]);
        (self.word_at(offset), self.word_at(offset + 8), usize::from(length))
    }

    /// Bytes of the queue that `badge` holds.
    fn held_by(&self, badge: u64) -> usize {
        let (mut offset, mut held) = (0, 0);
        while offset < self.used {
            let (of, _, length) = self.header_at(offset);
            if of == badge {
                held += HEADER + length;
            }
            offset += HEADER + length;
        }
        held
    }

    fn append(&mut self, badge: u64, place: u64, text: &[u8]) {
        let mut header = [0; HEADER];
        header[..8].copy_from_slice(&badge.to_le_bytes());
        header[8..16].copy_from_slice(&place.to_le_bytes());
        header[16..].copy_from_slice(&(text.len() as u16).to_le_bytes());
        for &byte in header.iter().chain(text) {
            self.queue[(self.first + self.used) % QUEUE] = byte;
            self.used += 1;
        }
    }

    /// The log up to `place` has been written already.
    pub fn skip_to(&mut self, place: u64) {
        self.cursor = place;
    }

    /// Appends `text`, printed with `badge` when the log held `place` bytes.
    pub fn push(&mut self, badge: u64, place: u64, text: &[u8]) -> Pushed {
        let counted = self.lost.iter().position(|&(of, n)| n != 0 && of == badge);
        // What was lost is said before the next line that fits.
        let mut notice = [0; 48];
        let mut said = Stage { bytes: &mut notice, length: 0 };
        if let Some(i) = counted {
            let _ = said.write_str("[");
            for byte in name(badge) {
                let _ = said.write_char(char::from(byte));
            }
            let _ = writeln!(said, "] {} bytes lost", self.lost[i].1);
        }
        let notice_length = said.length;
        let need = HEADER + text.len() + if notice_length == 0 { 0 } else { HEADER + notice_length };
        if self.held_by(badge) + need > SHARE || self.used + need > QUEUE {
            if badge == 0 {
                return Pushed::Full;
            }
            let free = self.lost.iter().position(|&(_, n)| n == 0);
            if let Some(i) = counted.or(free) {
                self.lost[i] = (badge, self.lost[i].1.saturating_add(text.len() as u32));
            }
            return Pushed::Dropped;
        }
        if let Some(i) = counted {
            self.lost[i] = (0, 0);
            // Under no badge: it is written as it is.
            self.append(0, place, &notice[..notice_length]);
        }
        self.append(badge, place, text);
        Pushed::Queued
    }
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new()
    }
}

impl SerialLine {
    fn stage(&mut self, before: &[u8]) {
        let out = &mut self.out;
        out.stage[out.end..out.end + before.len()].copy_from_slice(before);
        out.end += before.len();
    }

    /// A byte of a line: an LF is given its CR where the port wants one.
    fn stage_text(&mut self, byte: u8, crlf: bool) {
        if byte == b'\n' && crlf {
            self.stage(b"\r");
        }
        self.stage(&[byte]);
    }

    fn stage_break(&mut self) {
        let before: Break = self.kernel();
        self.stage(before.bytes());
    }

    /// Makes the first queued entry ready.
    fn stage_entry(&mut self, crlf: bool) {
        let (badge, _, length) = self.out.header_at(0);
        let length = length.min(abi::print::MAX_UNBADGED);
        let mut tagged = false;
        if badge == 0 {
            self.stage_break();
        } else {
            // An open line has no room for all of it: it is ended first, so that
            // none is longer than 256 bytes of text.
            if length > self.room(badge) {
                self.end_open_line();
            }
            let (before, due) = self.tagged_start(badge);
            self.stage(before.bytes());
            tagged = due;
        }
        if tagged {
            self.stage(b"[");
            for byte in name(badge) {
                self.stage(&[byte]);
            }
            self.stage(b"] ");
        }
        let mut last = b'\n';
        for i in 0..length {
            let byte = self.out.byte_at(HEADER + i);
            // Unbadged text goes as it is, as it always has.
            last = if badge == 0 || (0x20..0x7f).contains(&byte) || byte == b'\t' || byte == b'\n' { byte } else { b'?' };
            self.stage_text(last, crlf);
        }
        if badge != 0 {
            self.tagged_wrote(badge, last != b'\n', length);
        }
        self.out.first = (self.out.first + HEADER + length) % QUEUE;
        self.out.used -= HEADER + length;
    }

    /// Makes the next bytes of the log ready, to at most `limit`.
    fn stage_log(&mut self, log: &impl Log, limit: u64) {
        let oldest = log.oldest();
        if self.out.cursor < oldest {
            // On at the next whole line.
            let mut to = oldest;
            while to < limit && log.byte(to) != Some(b'\n') {
                to += 1;
            }
            to = (to + 1).min(limit);
            let gone = to - self.out.cursor;
            self.out.cursor = to;
            self.out.in_log_line = false;
            self.stage_break();
            let mut said = Stage { bytes: &mut self.out.stage, length: self.out.end };
            let _ = write!(said, "[kernel] {gone} bytes of the log were lost");
            self.out.end = said.length;
            self.stage_text(b'\n', log.crlf());
            return;
        }
        if !self.out.in_log_line {
            self.stage_break();
        }
        let mut taken = 0;
        while self.out.cursor < limit && taken < PIECE {
            let byte = log.byte(self.out.cursor).unwrap_or(b'?');
            self.out.cursor += 1;
            self.stage_text(byte, log.crlf());
            taken += 1;
            self.out.in_log_line = byte != b'\n';
            if byte == b'\n' {
                break;
            }
        }
    }

    /// The bytes to give the port now, at most [`PIECE`]; `None` if nothing
    /// waits. What it takes of them is told with [`SerialLine::wrote`].
    pub fn next_piece(&mut self, log: &impl Log) -> Option<&[u8]> {
        if self.out.at == self.out.end {
            (self.out.at, self.out.end) = (0, 0);
            let head = log.head();
            let due = (self.out.used != 0).then(|| self.out.header_at(0).1);
            match due {
                // Everything logged before it is out, and no line of the
                // log's is part way.
                Some(place) if place <= self.out.cursor && (!self.out.in_log_line || self.out.cursor >= head) => {
                    self.out.in_log_line = false;
                    self.stage_entry(log.crlf());
                }
                _ if self.out.cursor < head => {
                    let limit = match due {
                        Some(place) if place > self.out.cursor => place.min(head),
                        _ => head,
                    };
                    self.stage_log(log, limit);
                }
                _ => return None,
            }
        }
        let end = self.out.end.min(self.out.at + PIECE);
        Some(&self.out.stage[self.out.at..end])
    }

    /// The port took `count` bytes of the piece.
    pub fn wrote(&mut self, count: usize) {
        self.out.at = (self.out.at + count).min(self.out.end);
    }

    /// Something is part way out, so that a console program's bytes would cut
    /// it apart.
    pub fn busy(&self) -> bool {
        self.out.at != self.out.end || self.out.in_log_line
    }

    /// Whether anything waits.
    pub fn pending(&self, log: &impl Log) -> bool {
        self.out.at != self.out.end || self.out.used != 0 || self.out.cursor < log.head()
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    #[derive(Default)]
    struct Kept(Vec<u8>, u64);

    impl Log for Kept {
        fn head(&self) -> u64 {
            self.0.len() as u64
        }
        fn oldest(&self) -> u64 {
            self.1
        }
        fn byte(&self, place: u64) -> Option<u8> {
            self.0.get(place as usize).copied()
        }
    }

    const NET: u64 = u64::from_le_bytes(*b"net\0\0\0\0\0");
    const USB: u64 = u64::from_le_bytes(*b"usb\0\0\0\0\0");

    fn drain(line: &mut SerialLine, log: &Kept, takes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(piece) = line.next_piece(log) {
            assert!(piece.len() <= PIECE);
            let n = piece.len().min(takes);
            out.extend_from_slice(&piece[..n]);
            line.wrote(n);
        }
        assert!(!line.pending(log));
        out
    }

    #[test]
    fn both_go_out_in_the_order_they_were_appended() {
        let (mut line, mut log) = (SerialLine::new(), Kept::default());
        log.0.extend_from_slice(b"[kernel] one, which is longer than a piece\n");
        assert_eq!(line.out.push(NET, log.head(), b"hello\n"), Pushed::Queued);
        log.0.extend_from_slice(b"[kernel] two\n");
        assert_eq!(line.out.push(0, log.head(), b"root: ok\n"), Pushed::Queued);
        assert_eq!(
            drain(&mut line, &log, 5),
            b"[kernel] one, which is longer than a piece\n[net] hello\n[kernel] two\nroot: ok\n"
        );
    }

    #[test]
    fn an_open_line_is_ended_before_another_writes() {
        let (mut line, mut log) = (SerialLine::new(), Kept::default());
        line.out.push(NET, 0, b"half");
        line.out.push(NET, 0, b" and half\nnext");
        line.out.push(USB, 0, b"mine\n");
        line.out.push(NET, 0, b"open");
        assert_eq!(drain(&mut line, &log, PIECE), b"[net] half and half\nnext\r\n[usb] mine\n[net] open");
        log.0.extend_from_slice(b"[kernel] x\n");
        assert_eq!(drain(&mut line, &log, PIECE), b"\r\n[kernel] x\n");
    }

    #[test]
    fn a_badge_is_held_to_its_share_and_told_what_it_lost() {
        let (mut line, log) = (SerialLine::new(), Kept::default());
        let text = [b'a'; 120];
        let mut queued = 0;
        while line.out.push(NET, 0, &text) == Pushed::Queued {
            queued += 1;
        }
        assert_eq!(queued, SHARE / (HEADER + text.len()));
        // Another's line still finds room.
        assert_eq!(line.out.push(USB, 0, b"here\n"), Pushed::Queued);
        assert!(drain(&mut line, &log, PIECE).ends_with(b"[usb] here\n"));
        assert_eq!(line.out.push(NET, 0, b"after\n"), Pushed::Queued);
        assert_eq!(drain(&mut line, &log, PIECE), b"[net] 120 bytes lost\n[net] after\n");
    }

    #[test]
    fn unbadged_text_is_never_dropped() {
        let (mut line, log) = (SerialLine::new(), Kept::default());
        let text = [b'b'; 256];
        let mut queued = 0;
        while line.out.push(0, 0, &text) == Pushed::Queued {
            queued += 1;
        }
        assert_eq!(line.out.push(0, 0, &text), Pushed::Full);
        assert_eq!(drain(&mut line, &log, PIECE).len(), queued * text.len());
    }

    #[test]
    fn lines_written_over_are_said_to_be_lost() {
        let (mut line, mut log) = (SerialLine::new(), Kept::default());
        log.0.extend_from_slice(b"one\ntwo\nthree\n");
        log.1 = 5;
        assert_eq!(drain(&mut line, &log, PIECE), b"[kernel] 8 bytes of the log were lost\nthree\n");
    }
}
