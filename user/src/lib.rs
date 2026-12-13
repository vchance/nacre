//! What a program needs to run on Nacre: its entry point, system calls and
//! printing. The same source builds for every architecture; only `syscall`
//! differs.
#![no_std]

extern crate alloc;

use core::arch::asm;
use core::fmt;

pub mod heap;
pub mod link;
#[cfg(target_arch = "x86_64")]
pub mod simd;

/// Where the producer and consumer map their shared page of ring and buffers.
pub const RING: usize = 0x4000_1000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The slot holds no capability of the right kind.
    NoCapability,
    /// The capability lacks the right for this operation.
    NotPermitted,
    /// An address or buffer the kernel cannot use.
    BadAddress,
    /// The object or capability went away, for example by revocation.
    Gone,
    /// A table is full.
    Full,
    /// Out of memory, or over this program's limit.
    OutOfMemory,
    /// An argument the kernel does not accept.
    Invalid,
    Unknown(u64),
}

/// Rights, for `send_capability`; they must match the kernel's `cap.rs`.
pub mod rights {
    pub const SEND: u64 = 1;
    pub const RECEIVE: u64 = 2;
    pub const SIGNAL: u64 = 4;
    pub const WAIT: u64 = 8;
    pub const READ: u64 = 16;
    pub const WRITE: u64 = 32;
    pub const SPEND: u64 = 64;
}

/// System call numbers; they must match the kernel's `process.rs`.
mod call {
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    pub const SEND: u64 = 2;
    pub const RECEIVE: u64 = 3;
    pub const SIGNAL: u64 = 4;
    pub const WAIT: u64 = 5;
    pub const MAP: u64 = 6;
    pub const REVOKE: u64 = 7;
    pub const ALLOCATE: u64 = 8;
    pub const SPLIT: u64 = 9;
    pub const CREATE: u64 = 10;
    pub const DELETE: u64 = 11;
}

/// No capability.
const NONE: u64 = u64::MAX;

/// Makes system call `number`. Programs use the wrappers below; this is for
/// tests that need arguments no wrapper would pass.
pub fn syscall(number: u64, args: [u64; 4]) -> Result<[u64; 2], Error> {
    let (status, first, second);
    // SAFETY: the kernel changes only the three result registers.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!(
            "svc #0",
            inlateout("x0") args[0] => status,
            inlateout("x1") args[1] => first,
            inlateout("x2") args[2] => second,
            in("x3") args[3],
            in("x8") number,
            options(nostack),
        );
    }
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => status,
            in("rdi") args[0],
            inlateout("rsi") args[1] => second,
            inlateout("rdx") args[2] => first,
            in("r10") args[3],
            // SYSCALL leaves the return address and flags here.
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    match status {
        0 => Ok([first, second]),
        1 => Err(Error::NoCapability),
        2 => Err(Error::NotPermitted),
        3 => Err(Error::BadAddress),
        4 => Err(Error::Gone),
        5 => Err(Error::Full),
        6 => Err(Error::OutOfMemory),
        7 => Err(Error::Invalid),
        other => Err(Error::Unknown(other)),
    }
}

pub fn write(bytes: &[u8]) -> Result<(), Error> {
    syscall(
        call::WRITE,
        [bytes.as_ptr() as u64, bytes.len() as u64, 0, 0],
    )
    .map(drop)
}

pub fn exit() -> ! {
    let _ = syscall(call::EXIT, [0; 4]);
    unreachable!("the kernel does not return from exit")
}

/// Waits until a receiver takes `message`.
pub fn send(endpoint: u64, message: u64) -> Result<(), Error> {
    syscall(call::SEND, [endpoint, message, NONE, 0]).map(drop)
}

/// As `send`, and the receiver also gets a capability derived from the one in
/// `slot`, with only the `rights` listed. The sender can revoke it later.
pub fn send_capability(endpoint: u64, message: u64, slot: u64, rights: u64) -> Result<(), Error> {
    syscall(call::SEND, [endpoint, message, slot, rights]).map(drop)
}

/// Waits for a message. Also returns the slot of a capability that came with
/// it, if one did.
pub fn receive(endpoint: u64) -> Result<(u64, Option<u64>), Error> {
    let [message, slot] = syscall(call::RECEIVE, [endpoint, 0, 0, 0])?;
    Ok((message, (slot != NONE).then_some(slot)))
}

pub fn signal(notification: u64) -> Result<(), Error> {
    syscall(call::SIGNAL, [notification, 0, 0, 0]).map(drop)
}

/// Waits until the notification has been signalled, and clears it.
pub fn wait(notification: u64) -> Result<u64, Error> {
    syscall(call::WAIT, [notification, 0, 0, 0]).map(|[bits, _]| bits)
}

/// Maps a memory object at `address`, writable if the capability allows it.
pub fn map(memory: u64, address: usize) -> Result<(), Error> {
    syscall(call::MAP, [memory, address as u64, 0, 0]).map(drop)
}

/// Deletes every capability derived from the one in `slot`, and returns how
/// many there were.
pub fn revoke(slot: u64) -> Result<u64, Error> {
    syscall(call::REVOKE, [slot, 0, 0, 0]).map(|[count, _]| count)
}

/// The slot of the program's own budget, which pays for its memory.
pub const BUDGET: u64 = 31;

/// A new memory object of `pages` pages, readable and writable, paid for by the
/// program's budget: returns its slot. Programs normally use the heap instead.
pub fn allocate(pages: usize) -> Result<u64, Error> {
    allocate_from(BUDGET, pages)
}

/// As `allocate`, paid for by the budget in `budget`.
pub fn allocate_from(budget: u64, pages: usize) -> Result<u64, Error> {
    syscall(call::ALLOCATE, [budget, pages as u64, 0, 0]).map(|[slot, _]| slot)
}

/// Moves `pages` from the budget in `budget` to a new one, for example to hand
/// to another program: returns its slot. They go back when it is destroyed.
pub fn split(budget: u64, pages: usize) -> Result<u64, Error> {
    syscall(call::SPLIT, [budget, pages as u64, 0, 0]).map(|[slot, _]| slot)
}

/// Drops the capability in `slot`, and unmaps what was mapped through it.
/// The object goes, and its pages go back to its budget, once nothing else
/// refers to it.
pub fn delete(slot: u64) -> Result<(), Error> {
    syscall(call::DELETE, [slot, 0, 0, 0]).map(|_| ())
}

/// A new endpoint, which the program can send and receive on, paid for by the
/// budget in `budget`: returns its slot.
pub fn create_endpoint(budget: u64) -> Result<u64, Error> {
    syscall(call::CREATE, [budget, 0, 0, 0]).map(|[slot, _]| slot)
}

/// A new notification, which the program can signal and wait on, paid for by
/// the budget in `budget`: returns its slot.
pub fn create_notification(budget: u64) -> Result<u64, Error> {
    syscall(call::CREATE, [budget, 1, 0, 0]).map(|[slot, _]| slot)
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

    pub fn as_bytes(&self) -> &[u8] {
        &self.buffer[..self.length]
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
