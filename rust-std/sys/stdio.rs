//! Output to the console the program was handed (the console protocol's
//! write, `console/src/protocol.rs`). There is no input, and a program that was
//! handed no console says nothing, as one whose standard output is closed.

use crate::io::{self, BorrowedCursor};
use crate::sys::pal::sys::{started, syscall};
use crate::sys::pal::{abi, start, unsupported};

pub struct Stdin;
pub struct Stdout;
pub type Stderr = Stdout;

impl Stdin {
    pub const fn new() -> Stdin {
        Stdin
    }
}

impl io::Read for Stdin {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    fn read_buf(&mut self, _cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        unsupported()
    }
}

/// "CO" in the top half of the label; operation 1 is write.
const WRITE: u64 = 0x434f << 16 | 1;
const REPLY: u64 = 0x80;
/// The most bytes one write carries: three words.
const DATA: usize = 24;

fn console() -> Option<u64> {
    let start = started()?;
    start.handles().find(|h| h.kind == start::kind::CONSOLE).map(|h| h.slot)
}

/// One write call: how many of `chunk` the console took.
fn put(endpoint: u64, chunk: &[u8]) -> Option<usize> {
    let mut bytes = [0u8; DATA];
    bytes[..chunk.len()].copy_from_slice(chunk);
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]));
    // No capability is sent and none accepted.
    let args = [endpoint, WRITE, abi::NO_SLOTS, abi::NEVER, chunk.len() as u64, word(0), word(8), word(16)];
    // SAFETY: a call that carries words only.
    let [status, info, _, _, taken, ..] = unsafe { syscall(abi::call::CALL, args) };
    let answered = status == abi::status::OK && info & 0xffff_ffff == WRITE | REPLY;
    answered.then(|| (taken as usize).min(chunk.len()))
}

impl Stdout {
    pub const fn new() -> Stdout {
        Stdout
    }
}

impl io::Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(endpoint) = console() else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let mut done = 0;
        while done < buf.len() {
            let chunk = &buf[done..buf.len().min(done + DATA)];
            match put(endpoint, chunk) {
                // Fewer than asked, and 0: the console's buffer is full.
                Some(taken) => done += taken,
                // The console was taken back.
                None => return Err(io::ErrorKind::NotConnected.into()),
            }
        }
        Ok(done)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub const STDIN_BUF_SIZE: usize = 0;

/// What `std` drops in silence: there is no console to write to.
pub fn is_ebadf(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotConnected
}

pub fn panic_output() -> Option<Stderr> {
    Some(Stderr::new())
}
