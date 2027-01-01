//! Output to the console the program was handed (the console protocol's
//! write, `console/src/protocol.rs`), and input as a C program reads it: the file
//! `run --input FILE` handed over, and if there is none, the console's lines
//! (docs/plan-rust-std.md, section 10.3). A program that was handed no console
//! says nothing, as one whose standard output is closed.

use crate::io::{self, BorrowedCursor};
use crate::sync::atomic::AtomicUsize;
use crate::sync::atomic::Ordering::Relaxed;
use crate::sys::pal::posix::errno::EIO;
use crate::sys::pal::session::{note_errno, with};
use crate::sys::pal::sys::{started, syscall};
use crate::sys::pal::{abi, start};

pub struct Stdin;
pub struct Stdout;
pub type Stderr = Stdout;

impl Stdin {
    pub const fn new() -> Stdin {
        Stdin
    }
}

/// The descriptor of the file layer that the input file was opened as: none yet, or `NO_INPUT`: none was handed over.
static INPUT: AtomicUsize = AtomicUsize::new(NOT_LOOKED);
const NOT_LOOKED: usize = usize::MAX;
const NO_INPUT: usize = usize::MAX - 1;

/// `O_RDONLY`, which the file layer has no name for: no bits.
const O_RDONLY: i32 = 0;

/// An `io::Error` for C's `errno`, remembered for `last_os_error`.
fn os(code: i32) -> io::Error {
    note_errno(code);
    io::Error::from_raw_os_error(code)
}

/// The file `run --input FILE` handed over (a `FILE` handle named `input`, beside which the shell takes no `--read` of that name),
/// opened once through the file layer, as C's `open("input")`: its place in the file is the descriptor's. `None`: none was handed over.
/// An open that fails is said, and tried again by the next read. A `--read` that is handed over under the name `input` too (a file typed
/// `--read /input`, say) is refused by the shell beside `--input`, but without `--input` it is taken for the input: the handle says no more
/// than its name and kind.
fn input() -> io::Result<Option<usize>> {
    match INPUT.load(Relaxed) {
        NO_INPUT => return Ok(None),
        NOT_LOOKED => {}
        fd => return Ok(Some(fd)),
    }
    let handed = started().is_some_and(|block| block.handles().any(|h| h.kind == start::kind::FILE && h.name == "input"));
    if !handed {
        INPUT.store(NO_INPUT, Relaxed);
        return Ok(None);
    }
    let fd = with(|files| files.open(b"input", O_RDONLY)).map_err(os)?;
    INPUT.store(fd, Relaxed);
    Ok(Some(fd))
}

/// "CO" in the top half of the label; operation 2 is read.
const READ: u64 = 0x434f << 16 | 2;

/// One read of the console: at most `into.len()` bytes (and 24) of the line being typed, waiting for one to be typed. As C's `read(0)`:
/// 0 is the user's end of input (Ctrl-D on an empty line), the interrupt key ends the program with 130, and a console that was taken back or
/// answers what it should not is `EIO`. A program with no console has none to read: `EIO` too.
fn read_console(into: &mut [u8]) -> io::Result<usize> {
    let Some(endpoint) = console() else { return Err(os(EIO)) };
    let max = into.len().clamp(1, DATA);
    // No capability is sent and none accepted; the reply's words are in the result registers from the fifth.
    let args = [endpoint, READ, abi::NO_SLOTS, abi::NEVER, max as u64, 0, 0, 0];
    // SAFETY: a call that carries words only.
    let [status, info, _, _, flags, a, b, c] = unsafe { syscall(abi::call::CALL, args) };
    if status != abi::status::OK || info & 0xffff_ffff != READ | REPLY {
        return Err(os(EIO));
    }
    let (length, flags) = ((flags & 0xffff_ffff) as usize, flags >> 32);
    match flags {
        // Bytes, at least one and at most as many as were asked for: a reply of none that is not the end is not one to believe.
        0 if (1..=max).contains(&length) => {
            let mut bytes = [0u8; DATA];
            for (to, word) in bytes.chunks_exact_mut(8).zip([a, b, c]) {
                to.copy_from_slice(&word.to_le_bytes());
            }
            into[..length].copy_from_slice(&bytes[..length]);
            Ok(length)
        }
        // The user's end of input.
        1 if length == 0 => Ok(0),
        // The interrupt key (Ctrl-C) while the program waits for a line ends it with 130, as the WebAssembly runner does: std's `read_line`,
        // `lines` and `read_to_end` all retry an `Interrupted`, so an error would do nothing.
        2 if length == 0 => crate::process::exit(130),
        _ => Err(os(EIO)),
    }
}

impl io::Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A read of no bytes is 0, and does not wait for a line.
        if buf.is_empty() {
            return Ok(0);
        }
        match input()? {
            Some(fd) => with(|files| files.read(fd, buf)).map_err(os),
            None => read_console(buf),
        }
    }

    fn read_buf(&mut self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        crate::io::default_read_buf(|b| self.read(b), cursor)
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

pub const STDIN_BUF_SIZE: usize = crate::sys::io::DEFAULT_BUF_SIZE;

/// What `std` drops in silence: there is no console to write to.
pub fn is_ebadf(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotConnected
}

pub fn panic_output() -> Option<Stderr> {
    Some(Stderr::new())
}
