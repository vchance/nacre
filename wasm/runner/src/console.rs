//! Text to the console the shell lent (docs/terminal.md): a file program holds no print capability, so what it says goes as
//! Write requests of the console protocol, 24 bytes to a message, to the endpoint in slot 0. This is the encoder of
//! `console::protocol` for that one request, written here because the console crate is not one the outside-code workspaces may use.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use nacre_rt::{BUDGET, Message, NEVER, call, create_notification, delete, wait_until};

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

/// `PROTOCOL << 16 | operation` for a Watch (of the interrupt key), and its reply.
const WATCH: u32 = 0x434f_0005;
const WATCHING: u32 = 0x434f_0085;

/// The exit code of a program that the person interrupted: 128 and the signal's number, as a shell has it.
pub const INTERRUPTED: u32 = 130;

/// The notification the console signals for the interrupt key, plus one; 0 if there is none (the watch was refused).
static WATCHED: AtomicU64 = AtomicU64::new(0);
/// Whether the test program `w2` asked for the heap to be said after a line that begins `cli: heap ` (the leak test of part 3).
static PROBE: AtomicBool = AtomicBool::new(false);
/// Whether the last byte said was a newline (or none was said yet).
static LAST_NEWLINE: AtomicBool = AtomicBool::new(true);

/// Asks the console to signal a notification when the person presses the interrupt key, which the runner looks at while it waits
/// and between two messages of output (docs/terminal.md: a program that neither reads nor watches is not ended by the key). A
/// console that refuses leaves the runner as it was: only Ctrl-] and `end` end it, when it does not read.
pub fn watch() {
    let Ok(note) = create_notification(BUDGET) else { return };
    let ask = Message::new(WATCH, [1, 0, 0, 0]).with_capabilities(&[note as u16], false);
    match call(LENT_CONSOLE, &ask, 0, NEVER) {
        Ok(reply) if reply.label == WATCHING => WATCHED.store(note + 1, Relaxed),
        _ => {
            let _ = delete(note);
        }
    }
}

/// The notification of the watch, if there is one.
pub fn watched() -> Option<u64> {
    WATCHED.load(Relaxed).checked_sub(1)
}

/// Ends the program with [`INTERRUPTED`] if the person pressed the interrupt key since the last look.
pub fn check() {
    if let Some(note) = watched()
        && matches!(wait_until(note, 1, 0), Ok(bits) if bits != 0)
    {
        crate::start::end_now(INTERRUPTED);
    }
}

fn send(bytes: &[u8], looking: bool) -> bool {
    let mut rest = bytes;
    while !rest.is_empty() {
        if looking {
            check();
        }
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
    if let Some(last) = bytes.last() {
        LAST_NEWLINE.store(*last == b'\n', Relaxed);
    }
    true
}

/// Says `bytes`, and looks for the interrupt key before each message. False if the console is gone or answered what it should not.
pub fn sink(bytes: &[u8]) -> bool {
    let said = send(bytes, true);
    // The test component says `cli: heap WHAT COUNT` after a block of calls; the heap is a number the component cannot see.
    if PROBE.load(Relaxed) && bytes.starts_with(b"cli: heap ") {
        nacre_rt::println!("runner: heap mapped {} KiB", nacre_rt::heap::mapped() / 1024);
    }
    said
}

/// Makes the sink say the runner's heap after the lines of the leak test (`w2` only).
pub fn probe() {
    PROBE.store(true, Relaxed);
}

/// What comes before a line of the runner's own: cancels what a component may have left half written (CAN), puts the colours back,
/// and starts a new line unless the last thing said ended one. A component cannot make its output pass for the runner's.
pub fn clean_line() {
    let fresh = LAST_NEWLINE.load(Relaxed);
    send(b"\x18\x1b[0m", false);
    if !fresh {
        send(b"\n", false);
    }
}

/// Reads up to `buf.len()` bytes (at most 24 a time) of what the person types: in line mode the console gives a line, or part
/// of one, when the person presses Enter. Waits for it, and so does everything else of this program. `Some(0)` is the end of the
/// input (the person's Ctrl-D), `None` is a failure. The interrupt key, which ends a read, ends this program with [`INTERRUPTED`].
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
            2 => crate::start::end_now(INTERRUPTED),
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
