//! The 16550 and compatibles (PC serial ports, many boards).

use super::{Cause, Config, Errors, InitError, Registers, Uart};

/// Receive buffer (read) and transmit holding (write); divisor low with DLAB.
const DATA: usize = 0;
/// Interrupt enable; divisor high with DLAB.
const IER: usize = 1;
/// Interrupt identification (read), FIFO control (write).
const IIR: usize = 2;
const FCR: usize = 2;
const LCR: usize = 3;
const MCR: usize = 4;
const LSR: usize = 5;
const MSR: usize = 6;
const SCRATCH: usize = 7;

const LCR_8N1: u32 = 0x03;
const LCR_DLAB: u32 = 0x80;
/// FIFOs on and cleared, receive interrupt at 14 bytes.
const FCR_SETUP: u32 = 0xc7;
/// DTR, RTS, and OUT2, which gates the interrupt on a PC.
const MCR_SETUP: u32 = 0x0b;
const IER_RECEIVE: u32 = 0x01;
const IER_TRANSMIT: u32 = 0x02;
const IER_LINE: u32 = 0x04;
const IIR_NONE: u32 = 0x01;
const IIR_FIFOS: u32 = 0xc0;
const LSR_DATA: u32 = 0x01;
const LSR_OVERRUN: u32 = 0x02;
/// Parity, framing and break.
const LSR_DAMAGED: u32 = 0x1c;
const LSR_THR_EMPTY: u32 = 0x20;

const FIFO: u8 = 16;

pub struct Ns16550<R> {
    registers: R,
    errors: Errors,
    /// Reading LSR clears its error bits, so they are held here until the
    /// byte they belong to is read.
    damaged: bool,
    /// 16 with working FIFOs, else 1.
    depth: u8,
    /// Bytes the transmitter will still take without another look.
    room: u8,
}

impl<R: Registers> Ns16550<R> {
    pub fn new(registers: R) -> Self {
        Ns16550 {
            registers,
            errors: Errors::default(),
            damaged: false,
            depth: 1,
            room: 0,
        }
    }

    pub fn registers(&mut self) -> &mut R {
        &mut self.registers
    }

    /// Whether there is a UART at all: the ports of an absent one read all
    /// ones, which would look like a byte always waiting.
    pub fn present(&mut self) -> bool {
        self.registers.read(LSR) & 0xff != 0xff
            && [0x5a, 0xa5].into_iter().all(|value| {
                self.registers.write(SCRATCH, value);
                self.registers.read(SCRATCH) & 0xff == value
            })
    }

    fn status(&mut self) -> u32 {
        let lsr = self.registers.read(LSR);
        if lsr & LSR_OVERRUN != 0 {
            self.errors.overrun = self.errors.overrun.saturating_add(1);
        }
        if lsr & LSR_DAMAGED != 0 {
            self.damaged = true;
        }
        if lsr & LSR_THR_EMPTY != 0 {
            self.room = self.depth;
        }
        lsr
    }
}

impl<R: Registers> Uart for Ns16550<R> {
    fn init(&mut self, config: Config) -> Result<(), InitError> {
        let step = u64::from(config.baud) * 16;
        if step == 0 {
            return Err(InitError::Baud);
        }
        let divisor = (u64::from(config.clock) + step / 2) / step;
        if !(1..=0xffff).contains(&divisor) {
            return Err(InitError::Baud);
        }
        let r = &mut self.registers;
        r.write(IER, 0);
        r.write(LCR, LCR_DLAB);
        r.write(DATA, divisor as u32 & 0xff);
        r.write(IER, divisor as u32 >> 8);
        r.write(LCR, LCR_8N1);
        r.write(FCR, FCR_SETUP);
        r.write(MCR, MCR_SETUP);
        self.depth = if r.read(IIR) & IIR_FIFOS == IIR_FIFOS {
            FIFO
        } else {
            1
        };
        self.room = 0;
        self.damaged = false;
        Ok(())
    }

    fn receive(&mut self) -> Option<u8> {
        // A FIFO of damaged bytes is discarded, but no more than it holds in
        // one call.
        for _ in 0..FIFO {
            if self.status() & LSR_DATA == 0 {
                return None;
            }
            let byte = self.registers.read(DATA) as u8;
            if !core::mem::replace(&mut self.damaged, false) {
                return Some(byte);
            }
            self.errors.damaged = self.errors.damaged.saturating_add(1);
        }
        None
    }

    fn send(&mut self, byte: u8) -> bool {
        if self.room == 0 {
            self.status();
        }
        if self.room == 0 {
            return false;
        }
        self.room -= 1;
        self.registers.write(DATA, u32::from(byte));
        true
    }

    fn enable_interrupts(&mut self, receive: bool, transmit: bool) {
        let mut ier = 0;
        if receive {
            ier |= IER_RECEIVE | IER_LINE;
        }
        if transmit {
            ier |= IER_TRANSMIT;
        }
        self.registers.write(IER, ier);
    }

    fn interrupt(&mut self) -> Option<Cause> {
        let iir = self.registers.read(IIR);
        if iir & IIR_NONE != 0 {
            return None;
        }
        Some(match iir & 0x0e {
            // Data available, and data left below the trigger level.
            0x04 | 0x0c => Cause::Receive,
            // Reading IIR cleared it.
            0x02 => Cause::Transmit,
            0x06 => {
                self.status();
                Cause::Error
            }
            0x00 => {
                self.registers.read(MSR);
                Cause::Other
            }
            _ => Cause::Other,
        })
    }

    fn errors(&self) -> Errors {
        self.errors
    }
}
