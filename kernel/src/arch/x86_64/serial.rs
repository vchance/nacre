//! The first serial port (COM1), a 16550 UART.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const PORT: u16 = 0x3f8;
/// Bytes the transmitter takes when it is empty: 16 with working FIFOs.
static DEPTH: AtomicUsize = AtomicUsize::new(1);

fn write(register: u16, value: u8) {
    // SAFETY: the COM1 registers; writing them has no effect on memory.
    unsafe {
        asm!("out dx, al", in("dx") PORT + register, in("al") value, options(nomem, nostack))
    };
}

fn read(register: u16) -> u8 {
    let value: u8;
    // SAFETY: as for `write`.
    unsafe {
        asm!("in al, dx", in("dx") PORT + register, out("al") value, options(nomem, nostack))
    };
    value
}

/// Whether there is a port: a machine without one reads all ones.
static PRESENT: AtomicBool = AtomicBool::new(false);

/// Whether the scratch register keeps what is written to it.
fn detect() -> bool {
    [0x5a, 0xa5].into_iter().all(|value| {
        write(7, value);
        read(7) == value
    })
}

/// 115200 baud, 8 data bits, no parity, no interrupts.
pub fn init() {
    let present = detect();
    PRESENT.store(present, Relaxed);
    if !present {
        return;
    }
    for (register, value) in [
        (1, 0),
        (3, 0x80),
        (0, 1),
        (1, 0),
        (3, 0x03),
        (2, 0xc7),
        (4, 0x03),
    ] {
        write(register, value);
    }
    if read(2) & 0xc0 == 0xc0 {
        DEPTH.store(16, Relaxed);
    }
}

/// Writes of `bytes` what the port takes without waiting: all of a FIFO's
/// worth when it is empty, else nothing. A machine without a port takes all.
pub fn try_write(bytes: &[u8]) -> usize {
    if !PRESENT.load(Relaxed) {
        return bytes.len();
    }
    if read(5) & 0x20 == 0 {
        return 0;
    }
    let taken = bytes.len().min(DEPTH.load(Relaxed));
    bytes[..taken].iter().for_each(|&byte| write(0, byte));
    taken
}

pub fn put(byte: u8) {
    if byte == b'\n' {
        put_raw(b'\r');
    }
    put_raw(byte);
}

/// One byte as it is, waiting for room.
pub fn put_raw(byte: u8) {
    if !PRESENT.load(Relaxed) {
        return;
    }
    // Bounded, so a missing or stuck port cannot hang the kernel.
    for _ in 0..100_000 {
        if read(5) & 0x20 != 0 {
            break;
        }
    }
    write(0, byte);
}
