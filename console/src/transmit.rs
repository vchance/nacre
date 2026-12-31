//! Output on its way to the serial port of the kernel's log, in pieces that
//! cut no escape sequence or character, with the line it is on kept to be
//! written again after the kernel wrote into it (`docs/terminal.md`).

use abi::serial::{WRITE_MAX, Within};

use crate::ring::Ring;

/// Bytes of the open line that are kept; a longer one is kept from a later
/// piece on.
const KEPT: usize = 512;
/// Times one line is written again with nothing new in between while output
/// waits behind it: more would let a busy log hold that back.
const AGAIN: u8 = 3;

/// What the port did with a piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// It took this many bytes, from the first.
    Took(usize),
    /// The kernel ended the open line, and nothing of the piece was written.
    Cut,
}

pub struct Transmit {
    /// What was sent since the last line's end.
    line: [u8; KEPT],
    length: usize,
    /// Where in it the writing again has got to.
    again: Option<usize>,
    cuts: u8,
    /// Whether a line cut by the kernel is to wait (`hold`) rather than be
    /// written again at once, and whether one waits now.
    holding: bool,
    held: bool,
    /// How many cuts were noticed in all.
    noticed: u32,
}

impl Default for Transmit {
    fn default() -> Self {
        Self::new()
    }
}

/// How much of `bytes`, the start of a piece at a boundary, to write at once:
/// up to the last place where it may be cut. 0 if it ends inside its first
/// sequence and more of it may come.
fn whole(bytes: &[u8]) -> usize {
    let mut within = Within::Nothing;
    let mut at = 0;
    for (i, &byte) in bytes.iter().take(WRITE_MAX).enumerate() {
        within = within.after(byte);
        if within == Within::Nothing {
            at = i + 1;
        }
    }
    // A sequence longer than a piece goes in parts.
    if at == 0 && bytes.len() >= WRITE_MAX { WRITE_MAX } else { at }
}

/// Bytes up to and with the line's end that `pending` begins with, if only
/// sequences and a carriage return are before it.
fn ends_at<const N: usize>(pending: &Ring<u8, N>) -> Option<usize> {
    let mut within = Within::Nothing;
    for i in 0..pending.len() {
        let byte = pending.get(i)?;
        match (within, byte) {
            (Within::Nothing, b'\n') => return Some(i + 1),
            (Within::Nothing, b'\r' | 0x1b) => {}
            (Within::Nothing, _) => return None,
            _ => {}
        }
        within = within.after(byte);
    }
    None
}

impl Transmit {
    pub const fn new() -> Self {
        Transmit { line: [0; KEPT], length: 0, again: None, cuts: 0, holding: false, held: false, noticed: 0 }
    }

    /// Makes a line cut by the kernel wait to be written again until
    /// `release` (`Settle` says when), so that it does not come in the middle
    /// of a driver's next piece. Off by default.
    pub fn hold(&mut self) {
        self.holding = true;
    }

    /// Whether a line waits to be written again.
    pub fn is_held(&self) -> bool {
        self.held && self.again.is_some()
    }

    /// How many cuts were noticed in all (wrapping).
    pub fn noticed(&self) -> u32 {
        self.noticed
    }

    /// Lets a line that waits be written.
    pub fn release(&mut self) {
        self.held = false;
    }

    /// Asks `send`, with nothing, whether the open line was cut, and if so
    /// readies it to be written again: what the kernel's signal is for, when
    /// there is no output whose sending would tell.
    pub fn ask<const N: usize>(
        &mut self,
        pending: &mut Ring<u8, N>,
        send: &mut dyn FnMut(&[u8]) -> Sent,
    ) {
        if self.again.is_none() && self.length != 0 && send(&[]) == Sent::Cut {
            self.cut(pending);
        }
    }

    /// Gives `send` pieces of the line being written again and then of
    /// `pending`, until there are none or the port takes no more: true then,
    /// and the port's transmit interrupt is to be asked for.
    pub fn run<const N: usize>(&mut self, pending: &mut Ring<u8, N>, send: &mut dyn FnMut(&[u8]) -> Sent) -> bool {
        loop {
            // A line cut by the kernel waits for its time; what is behind it
            // waits too, as it did when the line went first.
            if self.held && self.again.is_some() {
                return false;
            }
            let mut piece = [0; WRITE_MAX];
            let length = match self.again {
                Some(at) => {
                    let rest = &self.line[at..self.length];
                    let n = match whole(rest) {
                        // The rest of its last sequence is still in `pending`.
                        0 => rest.len().min(WRITE_MAX),
                        n => n,
                    };
                    piece[..n].copy_from_slice(&rest[..n]);
                    n
                }
                None => {
                    let mut n = 0;
                    while n < WRITE_MAX && let Some(byte) = pending.get(n) {
                        piece[n] = byte;
                        n += 1;
                    }
                    whole(&piece[..n])
                }
            };
            if length == 0 {
                return false;
            }
            match send(&piece[..length]) {
                Sent::Took(0) => return true,
                Sent::Took(taken) => {
                    let taken = taken.min(length);
                    match &mut self.again {
                        Some(at) => {
                            *at += taken;
                            if *at >= self.length {
                                self.again = None;
                            }
                        }
                        None => {
                            (0..taken).for_each(|_| {
                                pending.pop();
                            });
                            self.keep(&piece[..taken]);
                            self.cuts = 0;
                        }
                    }
                }
                Sent::Cut => self.cut(pending),
            }
        }
    }

    fn cut<const N: usize>(&mut self, pending: &mut Ring<u8, N>) {
        self.noticed = self.noticed.wrapping_add(1);
        self.cut_line(pending);
        // Only a line alone is held: with output waiting behind it, it goes
        // at once, as the prompt always did, and a busy driver cannot slow a
        // long listing.
        self.held = self.holding && self.again.is_some() && pending.is_empty();
    }

    fn cut_line<const N: usize>(&mut self, pending: &mut Ring<u8, N>) {
        // The kernel's line's end does for one that was about to end. What
        // sequences are before it are still to be sent: showing the cursor, say.
        if let Some(end) = ends_at(pending) {
            self.length = 0;
            for byte in (0..end).filter_map(|_| pending.pop()) {
                if !matches!(byte, b'\r' | b'\n') && self.length < KEPT {
                    self.line[self.length] = byte;
                    self.length += 1;
                }
            }
            self.again = (self.length != 0).then_some(0);
            return;
        }
        self.cuts = self.cuts.saturating_add(1);
        // After a few tries what waits goes first; the line is kept, and with
        // nothing behind it, a prompt, say, it is written however often.
        if self.cuts > AGAIN && !pending.is_empty() {
            self.again = None;
        } else if self.length != 0 {
            self.again = Some(0);
        }
    }

    fn keep(&mut self, sent: &[u8]) {
        if self.length + sent.len() > KEPT {
            self.length = 0;
        }
        for &byte in sent {
            if byte == b'\n' {
                self.length = 0;
            } else {
                self.line[self.length] = byte;
                self.length += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    /// The port: takes `takes` bytes a call, `calls` times, then none; a cut
    /// before the call numbered in `cuts`.
    fn run(transmit: &mut Transmit, pending: &mut Ring<u8, 256>, takes: usize, cuts: &[usize]) -> (Vec<Vec<u8>>, bool) {
        let mut sent = Vec::new();
        let mut calls = 0;
        let more = transmit.run(pending, &mut |piece| {
            calls += 1;
            if cuts.contains(&calls) {
                sent.push(b"<cut>".to_vec());
                return Sent::Cut;
            }
            let n = piece.len().min(takes);
            sent.push(piece[..n].to_vec());
            Sent::Took(n)
        });
        (sent, more)
    }

    fn ring(bytes: &[u8]) -> Ring<u8, 256> {
        let mut ring = Ring::new_with(0);
        assert!(ring.push_all(bytes));
        ring
    }

    #[test]
    fn pieces_cut_no_sequence_or_character() {
        let mut t = Transmit::new();
        let text = "0123456789abc\x1b[1;32m> \x1b[0mdefghijklmn\u{e9}xy";
        let (sent, more) = run(&mut t, &mut ring(text.as_bytes()), 16, &[]);
        assert!(!more);
        assert_eq!(sent.concat(), text.as_bytes());
        assert_eq!(sent[0], b"0123456789abc");
        assert!(sent.iter().all(|piece| piece.len() <= 16 && core::str::from_utf8(piece).is_ok()), "{sent:?}");
        // A sequence that has not all come waits; one over a piece goes in parts.
        let mut pending = ring(b"a\x1b[3");
        assert_eq!(run(&mut t, &mut pending, 16, &[]).0, [b"a".to_vec()]);
        assert_eq!(pending.len(), 3);
        pending.push(b'm');
        assert_eq!(run(&mut t, &mut pending, 16, &[]).0, [b"\x1b[3m".to_vec()]);
        let long = b"\x1b]0;a title of some length\x07";
        assert_eq!(run(&mut t, &mut ring(long), 16, &[]).0.concat(), long);
    }

    #[test]
    fn a_port_that_takes_no_more_keeps_the_rest() {
        let mut t = Transmit::new();
        let mut pending = ring(b"abc");
        let (_, more) = run(&mut t, &mut pending, 0, &[]);
        assert!(more);
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn a_held_line_is_written_again_only_when_released() {
        let mut t = Transmit::new();
        t.hold();
        let mut pending: Ring<u8, 256> = Ring::new_with(0);
        let mut sent = Vec::new();
        // "> ls" goes, then the kernel cuts it.
        for byte in b"> ls" {
            pending.push(*byte);
        }
        let cut_next = core::cell::Cell::new(false);
        let mut send = |piece: &[u8]| {
            if cut_next.replace(false) {
                return Sent::Cut;
            }
            sent.push(piece.to_vec());
            Sent::Took(piece.len())
        };
        assert!(!t.run(&mut pending, &mut send));
        cut_next.set(true);
        t.ask(&mut pending, &mut send);
        assert!(t.is_held());
        // Nothing goes while it is held, and no interrupt is wanted for it.
        assert!(!t.run(&mut pending, &mut send));
        assert_eq!(t.noticed(), 1);
        t.release();
        assert!(!t.is_held());
        assert!(!t.run(&mut pending, &mut send));
        assert_eq!(sent, [b"> ls".to_vec(), b"> ls".to_vec()]);
    }

    #[test]
    fn a_cut_line_is_written_again() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"old\r\n> ls"), 16, &[]);
        // The prompt and what was typed, then what is new.
        let (sent, _) = run(&mut t, &mut ring(b" -l"), 16, &[1]);
        assert_eq!(sent, [b"<cut>".to_vec(), b"> ls".to_vec(), b" -l".to_vec()]);
        // Cut again while it is written again: from its start.
        let (sent, _) = run(&mut t, &mut ring(b"!"), 3, &[1, 3]);
        assert_eq!(sent.concat(), b"<cut>> l<cut>> ls -l!");
    }

    #[test]
    fn a_line_about_to_end_is_not_written_again() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"done"), 16, &[]);
        let (sent, _) = run(&mut t, &mut ring(b"\x1b[?25h\r\nnext"), 16, &[1]);
        assert_eq!(sent, [b"<cut>".to_vec(), b"\x1b[?25h".to_vec(), b"next".to_vec()]);
        let (sent, _) = run(&mut t, &mut ring(b"\r\nlast"), 16, &[1]);
        assert_eq!(sent, [b"<cut>".to_vec(), b"last".to_vec()]);
    }

    #[test]
    fn output_goes_first_after_three_cuts_and_a_line_alone_is_never_dropped() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"> "), 16, &[]);
        // With nothing behind it, a prompt is written however often it is cut.
        let mut pending = ring(b"");
        for _ in 0..6 {
            t.ask(&mut pending, &mut |piece| {
                assert!(piece.is_empty());
                Sent::Cut
            });
            assert_eq!(t.again, Some(0));
            assert_eq!(run(&mut t, &mut pending, 16, &[]).0, [b"> ".to_vec()]);
        }
        // With output waiting, three times; then that goes, and the line is kept.
        let mut pending = ring(b"!");
        for cut in 7..=9 {
            run(&mut t, &mut pending, 0, &[1]);
            assert_eq!(t.again, None, "cut {cut}: given up, output waits");
        }
        assert_eq!(run(&mut t, &mut pending, 16, &[]).0, [b"!".to_vec()]);
        t.ask(&mut pending, &mut |_| Sent::Cut);
        assert_eq!(run(&mut t, &mut pending, 16, &[]).0.concat(), b"> !");
    }

    #[test]
    fn three_rewrites_while_output_waits() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"open"), 16, &[]);
        let mut pending = ring(b"!");
        for cut in 1..=4 {
            run(&mut t, &mut pending, 0, &[1]);
            assert_eq!(t.again, (cut <= 3).then_some(0), "cut {cut}");
        }
    }

    #[test]
    fn asking_learns_of_a_cut_only_where_there_is_a_line() {
        let mut t = Transmit::new();
        let mut pending = ring(b"");
        t.ask(&mut pending, &mut |_| panic!("no line to ask about"));
        run(&mut t, &mut ring(b"> "), 16, &[]);
        t.ask(&mut pending, &mut |_| Sent::Took(0));
        assert_eq!(t.again, None);
    }

    #[test]
    fn a_busy_log_does_not_hold_output_back() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"a line that is open"), 16, &[]);
        // Cut before every second piece: after a few tries what is new goes.
        let mut pending = ring(b" and more");
        let (sent, _) = run(&mut t, &mut pending, 16, &[1, 3, 5, 7, 9, 11]);
        assert!(pending.is_empty(), "{sent:?}");
    }

    #[test]
    fn a_line_longer_than_is_kept_is_kept_from_later_on() {
        let mut t = Transmit::new();
        for _ in 0..5 {
            run(&mut t, &mut ring(&[b'x'; 128]), 16, &[]);
        }
        let (sent, _) = run(&mut t, &mut ring(b"y"), 16, &[1]);
        assert!(sent.concat().len() <= b"<cut>".len() + KEPT + 1);
        assert!(sent.concat().ends_with(b"xy"));
    }
}
