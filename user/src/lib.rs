//! What a program needs to run on newos: its entry point, system calls and
//! printing. The same source builds for every architecture; only `syscall`
//! differs.
#![no_std]

use core::arch::asm;
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The slot holds no capability of the right kind.
    NoCapability,
    /// The capability lacks the right for this operation.
    NotPermitted,
    /// A buffer is not readable program memory.
    BadAddress,
    Unknown(u64),
}

/// System call numbers; they must match the kernel's `process.rs`.
mod call {
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    pub const SEND: u64 = 2;
    pub const RECEIVE: u64 = 3;
}

fn syscall(number: u64, args: [u64; 3]) -> (u64, u64) {
    let (status, value);
    // SAFETY: the kernel changes only the two result registers.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!(
            "svc #0",
            inlateout("x0") args[0] => status,
            inlateout("x1") args[1] => value,
            in("x2") args[2],
            in("x8") number,
            options(nostack),
        );
    }
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => status,
            in("rdi") args[0],
            in("rsi") args[1],
            inlateout("rdx") args[2] => value,
            options(nostack),
        );
    }
    (status, value)
}

fn result(status: u64, value: u64) -> Result<u64, Error> {
    match status {
        0 => Ok(value),
        1 => Err(Error::NoCapability),
        2 => Err(Error::NotPermitted),
        3 => Err(Error::BadAddress),
        other => Err(Error::Unknown(other)),
    }
}

pub fn write(bytes: &[u8]) -> Result<(), Error> {
    let (status, value) = syscall(call::WRITE, [bytes.as_ptr() as u64, bytes.len() as u64, 0]);
    result(status, value).map(drop)
}

pub fn exit() -> ! {
    syscall(call::EXIT, [0; 3]);
    unreachable!("the kernel does not return from exit")
}

/// Waits until a receiver takes `message`.
pub fn send(slot: u64, message: u64) -> Result<(), Error> {
    let (status, value) = syscall(call::SEND, [slot, message, 0]);
    result(status, value).map(drop)
}

/// Waits until a sender offers a message.
pub fn receive(slot: u64) -> Result<u64, Error> {
    let (status, value) = syscall(call::RECEIVE, [slot, 0, 0]);
    result(status, value)
}

/// One line of output, sent in a single system call so lines from different
/// programs never mix. Longer text is cut off.
pub struct Line {
    buffer: [u8; 256],
    length: usize,
}

impl Line {
    pub const fn new() -> Self {
        Line {
            buffer: [0; 256],
            length: 0,
        }
    }

    pub fn flush(&mut self) {
        // Output that fails has nowhere else to go.
        let _ = write(&self.buffer[..self.length]);
        self.length = 0;
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buffer.len() - self.length;
        let take = s.len().min(room);
        self.buffer[self.length..self.length + take].copy_from_slice(&s.as_bytes()[..take]);
        self.length += take;
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        let mut line = $crate::Line::new();
        let _ = core::fmt::Write::write_fmt(&mut line, format_args!($($arg)*));
        let _ = core::fmt::Write::write_str(&mut line, "\n");
        line.flush();
    }};
}

/// Defines the entry point: `main` gets the argument the kernel passes in, and
/// the program exits when it returns.
#[macro_export]
macro_rules! program {
    ($main:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn _start(argument: usize) -> ! {
            $main(argument);
            $crate::exit()
        }
    };
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("panic: {}", info.message());
    exit()
}
