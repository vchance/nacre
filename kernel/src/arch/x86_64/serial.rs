//! The first serial port (COM1), a 16550 UART.

use core::arch::asm;

const PORT: u16 = 0x3f8;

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

/// 115200 baud, 8 data bits, no parity, no interrupts.
pub fn init() {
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
}

pub fn put(byte: u8) {
    if byte == b'\n' {
        put(b'\r');
    }
    // Bounded, so a missing or stuck port cannot hang the kernel.
    for _ in 0..100_000 {
        if read(5) & 0x20 != 0 {
            break;
        }
    }
    write(0, byte);
}
