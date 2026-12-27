//! Output on its way to the serial port of the kernel's log, in pieces that
//! cut no escape sequence or character, with the line it is on kept to be
//! written again after the kernel wrote into it (`docs/terminal.md`).

use abi::serial::{WRITE_MAX, Within};

use crate::ring::Ring;

/// Bytes of the open line that are kept; a longer one is kept from a later
/// piece on.
const KEPT: usize = 512;
/// Times one line is written again with nothing new in between: more would let
/// a busy log hold all output back.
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
        Transmit { line: [0; KEPT], length: 0, again: None, cuts: 0 }
    }

    /// Gives `send` pieces of the line being written again and then of
    /// `pending`, until there are none or the port takes no more: true then,
    /// and the port's transmit interrupt is to be asked for.
    pub fn run<const N: usize>(&mut self, pending: &mut Ring<u8, N>, send: &mut dyn FnMut(&[u8]) -> Sent) -> bool {
        loop {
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
        if self.cuts > AGAIN {
            (self.length, self.again) = (0, None);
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
    fn a_line_is_written_again_three_times_and_no_more() {
        let mut t = Transmit::new();
        run(&mut t, &mut ring(b"open"), 16, &[]);
        // Every try is cut: the line is written again after the first three.
        let mut pending = ring(b"!");
        let (sent, _) = run(&mut t, &mut pending, 0, &[1]);
        assert_eq!(sent, [b"<cut>".to_vec(), Vec::new()]);
        for tries in 2..=4 {
            let (sent, _) = run(&mut t, &mut pending, 0, &[1]);
            assert_eq!(sent, [b"<cut>".to_vec(), Vec::new()], "cut {tries}");
            assert_eq!(t.again, (tries <= 3).then_some(0), "cut {tries}");
        }
        assert_eq!(run(&mut t, &mut pending, 16, &[]).0, [b"!".to_vec()]);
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
