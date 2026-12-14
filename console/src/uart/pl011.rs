//! The Arm PrimeCell PL011 (QEMU `virt`, Raspberry Pi).

use super::{Cause, Config, Errors, InitError, Registers, Uart};

const DR: usize = 0x00;
const RSR: usize = 0x04;
const FR: usize = 0x18;
const IBRD: usize = 0x24;
const FBRD: usize = 0x28;
const LCR_H: usize = 0x2c;
const CR: usize = 0x30;
const IFLS: usize = 0x34;
const IMSC: usize = 0x38;
const MIS: usize = 0x40;
const ICR: usize = 0x44;

const DR_DAMAGED: u32 = 0x700;
const DR_OVERRUN: u32 = 0x800;
const FR_BUSY: u32 = 1 << 3;
const FR_RX_EMPTY: u32 = 1 << 4;
const FR_TX_FULL: u32 = 1 << 5;
const LCR_FIFO: u32 = 1 << 4;
const LCR_8BITS: u32 = 3 << 5;
/// UART, transmitter and receiver on.
const CR_ON: u32 = 0x301;
const INT_RECEIVE: u32 = 1 << 4;
const INT_TRANSMIT: u32 = 1 << 5;
const INT_TIMEOUT: u32 = 1 << 6;
/// Framing, parity, break and overrun.
const INT_ERRORS: u32 = 0xf << 7;
const INT_ALL: u32 = 0x7ff;

/// How often `init` looks for the transmitter to finish: 16 bytes at any
/// usual rate take far less.
const BUSY_LOOKS: u32 = 1_000_000;

pub struct Pl011<R> {
    registers: R,
    errors: Errors,
}

impl<R: Registers> Pl011<R> {
    pub fn new(registers: R) -> Self {
        Pl011 {
            registers,
            errors: Errors::default(),
        }
    }

    pub fn registers(&mut self) -> &mut R {
        &mut self.registers
    }
}

impl<R: Registers> Uart for Pl011<R> {
    fn init(&mut self, config: Config) -> Result<(), InitError> {
        if config.baud == 0 {
            return Err(InitError::Baud);
        }
        // The divisor is clock / (16 * baud), in 64ths.
        let baud = u64::from(config.baud);
        let divisor = (u64::from(config.clock) * 4 + baud / 2) / baud;
        if !(64..=0xffff * 64).contains(&divisor) {
            return Err(InitError::Baud);
        }
        let r = &mut self.registers;
        r.write(IMSC, 0);
        r.write(CR, 0);
        if !(0..BUSY_LOOKS).any(|_| r.read(FR) & FR_BUSY == 0) {
            return Err(InitError::Busy);
        }
        // Turning the FIFOs off empties them.
        r.write(LCR_H, 0);
        r.write(ICR, INT_ALL);
        r.write(IBRD, (divisor >> 6) as u32);
        r.write(FBRD, (divisor & 63) as u32);
        // The divisors take effect when LCR_H is written.
        r.write(LCR_H, LCR_8BITS | LCR_FIFO);
        // Interrupt at an eighth full (receive) and an eighth left (send).
        r.write(IFLS, 0);
        r.write(CR, CR_ON);
        Ok(())
    }

    fn receive(&mut self) -> Option<u8> {
        for _ in 0..32 {
            if self.registers.read(FR) & FR_RX_EMPTY != 0 {
                return None;
            }
            let data = self.registers.read(DR);
            if data & DR_OVERRUN != 0 {
                self.errors.overrun = self.errors.overrun.saturating_add(1);
                self.registers.write(RSR, 0);
            }
            if data & DR_DAMAGED == 0 {
                return Some(data as u8);
            }
            self.errors.damaged = self.errors.damaged.saturating_add(1);
        }
        None
    }

    fn send(&mut self, byte: u8) -> bool {
        if self.registers.read(FR) & FR_TX_FULL != 0 {
            return false;
        }
        self.registers.write(DR, u32::from(byte));
        true
    }

    fn enable_interrupts(&mut self, receive: bool, transmit: bool) {
        let mut mask = 0;
        if receive {
            mask |= INT_RECEIVE | INT_TIMEOUT | INT_ERRORS;
        }
        if transmit {
            mask |= INT_TRANSMIT;
        }
        self.registers.write(IMSC, mask);
    }

    fn interrupt(&mut self) -> Option<Cause> {
        let pending = self.registers.read(MIS) & INT_ALL;
        if pending == 0 {
            None
        } else if pending & INT_ERRORS != 0 {
            // Counted when the byte is read from DR, which carries the flags.
            self.registers.write(ICR, pending & INT_ERRORS);
            Some(Cause::Error)
        } else if pending & (INT_RECEIVE | INT_TIMEOUT) != 0 {
            // Cleared by emptying the FIFO.
            Some(Cause::Receive)
        } else if pending & INT_TRANSMIT != 0 {
            self.registers.write(ICR, INT_TRANSMIT);
            Some(Cause::Transmit)
        } else {
            self.registers.write(ICR, pending);
            Some(Cause::Other)
        }
    }

    fn errors(&self) -> Errors {
        self.errors
    }
}
