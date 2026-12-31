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
/// Bytes in one Write.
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
