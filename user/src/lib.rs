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
    /// The deadline came before what the call waited for.
    TimedOut,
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
    pub const DERIVE: u64 = 12;
    pub const CLOCK: u64 = 13;
}

/// No capability.
const NONE: u64 = u64::MAX;

/// Makes system call `number` with eight argument words, and returns the eight
/// result words, the status first. Registers: on AArch64 the words go in and
/// come out in x0 to x7 and the number is in x8. On x86-64 the arguments are
/// in rdi, rsi, rdx, r10, r8, r9, r12 and r13, the number in rax, and the
/// results in rax, rdi, rsi, rdx, r10, r8, r9 and r12. A call ignores the
/// words it does not take and returns zero in the results it does not give.
pub fn syscall8(number: u64, args: [u64; 8]) -> [u64; 8] {
    let mut results = [0u64; 8];
    // SAFETY: the kernel changes only the eight result registers.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!(
            "svc #0",
            inlateout("x0") args[0] => results[0],
            inlateout("x1") args[1] => results[1],
            inlateout("x2") args[2] => results[2],
            inlateout("x3") args[3] => results[3],
            inlateout("x4") args[4] => results[4],
            inlateout("x5") args[5] => results[5],
            inlateout("x6") args[6] => results[6],
            inlateout("x7") args[7] => results[7],
            in("x8") number,
            options(nostack),
        );
    }
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => results[0],
            inlateout("rdi") args[0] => results[1],
            inlateout("rsi") args[1] => results[2],
            inlateout("rdx") args[2] => results[3],
            inlateout("r10") args[3] => results[4],
            inlateout("r8") args[4] => results[5],
            inlateout("r9") args[5] => results[6],
            inlateout("r12") args[6] => results[7],
            in("r13") args[7],
            // SYSCALL leaves the return address and flags here.
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    results
}

/// Makes system call `number` with the first four argument words, and returns
/// the first two results beyond the status. Programs use the wrappers below;
/// this is for tests that need arguments no wrapper would pass.
pub fn syscall(number: u64, args: [u64; 4]) -> Result<[u64; 2], Error> {
    let [a, b, c, d] = args;
    let [status, first, second, ..] = syscall8(number, [a, b, c, d, 0, 0, 0, 0]);
    check(status).map(|()| [first, second])
}

/// Turns a status word into a result.
pub fn check(status: u64) -> Result<(), Error> {
    match status {
        0 => Ok(()),
        1 => Err(Error::NoCapability),
        2 => Err(Error::NotPermitted),
        3 => Err(Error::BadAddress),
        4 => Err(Error::Gone),
        5 => Err(Error::Full),
        6 => Err(Error::OutOfMemory),
        7 => Err(Error::Invalid),
        8 => Err(Error::TimedOut),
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

/// The deadline that never comes.
pub const NEVER: u64 = u64::MAX;

/// Waits until the notification has been signalled, and clears it.
pub fn wait(notification: u64) -> Result<u64, Error> {
    wait_until(notification, 0, NEVER)
}

/// Waits until a bit in `mask` (any bit, if it is zero) of the notification
/// is set, and clears and returns the bits of the mask that were. Gives up
/// with `TimedOut` at `deadline`, a time on the clock `clock` reads: with a
/// deadline that has passed, as 0 has, it does not wait, but still takes bits
/// that are there.
pub fn wait_until(notification: u64, mask: u64, deadline: u64) -> Result<u64, Error> {
    syscall(call::WAIT, [notification, mask, 0, deadline]).map(|[bits, _]| bits)
}

/// The kernel's monotonic clock, in nanoseconds.
pub fn clock() -> u64 {
    syscall(call::CLOCK, [0; 4]).map_or(0, |[now, _]| now)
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

/// A new capability for the object of the one in `slot`, with only the rights
/// in `keep` that it has: returns its slot. A `badge` that is not zero is set
/// on it, if the source has none; a receiver then sees it with every message
/// sent through the new capability, and a signal through it sets the badge's
/// bits in the notification. Revoking the source revokes the new one.
pub fn derive(slot: u64, keep: u64, badge: u64) -> Result<u64, Error> {
    syscall(call::DERIVE, [slot, keep, badge, 0]).map(|[slot, _]| slot)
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
