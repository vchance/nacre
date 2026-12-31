//! Text to the console the shell lent (docs/terminal.md): a file program holds no print capability, so what it says goes as
//! Write requests of the console protocol, 24 bytes to a message, to the endpoint in slot 0. This is the encoder of
//! `console::protocol` for that one request, written here because the console crate is not one the outside-code workspaces may use.

use nacre_rt::{Message, NEVER, call};

/// The endpoint the shell lends (`user::link::shell::LENT_CONSOLE`).
const LENT_CONSOLE: u64 = 0;
/// `PROTOCOL << 16 | operation`: the protocol of the console and its Write.
const WRITE: u32 = 0x434f_0001;
/// The same, as a reply that is no error.
const WRITTEN: u32 = 0x434f_0081;
/// `PROTOCOL << 16 | operation` for a Read, and its reply.
const READ: u32 = 0x434f_0002;
const READ_REPLY: u32 = 0x434f_0082;
/// Bytes in one Write or Read.
const DATA: usize = 24;

/// Says `bytes`. False if the console is gone or answered what it should not.
pub fn sink(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while !rest.is_empty() {
        let n = rest.len().min(DATA);
        let mut words = [0u64; 4];
        words[0] = n as u64;
        for (word, part) in words[1..].iter_mut().zip(rest[..n].chunks(8)) {
            let mut b = [0u8; 8];
            b[..part.len()].copy_from_slice(part);
            *word = u64::from_le_bytes(b);
        }
        match call(LENT_CONSOLE, &Message::new(WRITE, words), 0, NEVER) {
            // Fewer taken than sent: its buffer is full, send the rest again.
            Ok(reply) if reply.label == WRITTEN => rest = &rest[(reply.words[0] as usize).min(n)..],
            _ => return false,
        }
    }
    true
}

/// Reads up to `buf.len()` bytes (at most 24 a time) of what the person types: in line mode the console gives a line, or part
/// of one, when the person presses Enter. Waits for it, and so does everything else of this program. `Some(0)` is the end of the
/// input (the person's Ctrl-D), `None` is a failure, or the interrupt key, which ends a program anyway.
pub fn read(buf: &mut [u8]) -> Option<usize> {
    let max = buf.len().min(DATA);
    if max == 0 {
        return Some(0);
    }
    loop {
        let reply = call(LENT_CONSOLE, &Message::new(READ, [max as u64, 0, 0, 0]), 0, NEVER).ok()?;
        if reply.label != READ_REPLY {
            return None;
        }
        let len = (reply.words[0] & 0xffff_ffff) as usize;
        match reply.words[0] >> 32 {
            0 => {}
            // The end of the input.
            1 => return Some(0),
            _ => return None,
        }
        if len > max {
            return None;
        }
        if len == 0 {
            continue;
        }
        let mut bytes = [0u8; DATA];
        for (part, word) in bytes.chunks_exact_mut(8).zip(&reply.words[1..]) {
            part.copy_from_slice(&word.to_le_bytes());
        }
        buf[..len].copy_from_slice(&bytes[..len]);
        return Some(len);
    }
}
