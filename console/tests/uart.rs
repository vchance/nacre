//! Both drivers against fake registers.

use std::collections::VecDeque;

use console::uart::{Cause, Config, InitError, Ns16550, Pl011, Registers, Uart};

const CONFIG: Config = Config {
    clock: 1_843_200,
    baud: 115_200,
};

/// Enough of a 16550: DLAB, a receive queue with per-byte status, and a
/// scripted IIR.
#[derive(Default)]
struct Fake16550 {
    lcr: u32,
    ier: u32,
    mcr: u32,
    fcr: u32,
    divisor: [u32; 2],
    fifo: bool,
    rx: VecDeque<(u8, u32)>,
    tx: Vec<u8>,
    tx_busy: bool,
    iir: VecDeque<u32>,
    msr_reads: u32,
}

impl Registers for Fake16550 {
    fn read(&mut self, register: usize) -> u32 {
        match register {
            0 => self.rx.pop_front().map_or(0, |(b, _)| u32::from(b)),
            1 => self.ier,
            2 => {
                let fifo = if self.fifo { 0xc0 } else { 0 };
                fifo | self.iir.pop_front().unwrap_or(1)
            }
            3 => self.lcr,
            5 => {
                let thre = if self.tx_busy { 0 } else { 0x20 };
                match self.rx.front_mut() {
                    // Error bits clear when read.
                    Some((_, status)) => thre | 1 | core::mem::take(status),
                    None => thre,
                }
            }
            6 => {
                self.msr_reads += 1;
                0
            }
            _ => 0,
        }
    }

    fn write(&mut self, register: usize, value: u32) {
        let dlab = self.lcr & 0x80 != 0;
        match register {
            0 if dlab => self.divisor[0] = value,
            0 => self.tx.push(value as u8),
            1 if dlab => self.divisor[1] = value,
            1 => self.ier = value,
            2 => self.fcr = value,
            3 => self.lcr = value,
            4 => self.mcr = value,
            _ => {}
        }
    }
}

fn ns16550(fifo: bool) -> Ns16550<Fake16550> {
    let mut uart = Ns16550::new(Fake16550 {
        fifo,
        ier: 0xf,
        ..Fake16550::default()
    });
    uart.init(CONFIG).unwrap();
    uart
}

#[test]
fn ns16550_init() {
    let mut uart = ns16550(true);
    let r = uart.registers();
    assert_eq!(r.divisor, [1, 0]);
    assert_eq!((r.lcr, r.fcr, r.mcr, r.ier), (3, 0xc7, 0x0b, 0));
    assert!(r.tx.is_empty());
}

#[test]
fn ns16550_bad_baud() {
    let mut uart = Ns16550::new(Fake16550::default());
    for baud in [0, 1, 4_000_000] {
        let config = Config { baud, ..CONFIG };
        assert_eq!(uart.init(config), Err(InitError::Baud));
    }
}

#[test]
fn ns16550_sends_a_fifo_at_a_time() {
    for (fifo, depth) in [(true, 16), (false, 1)] {
        let mut uart = ns16550(fifo);
        assert!(uart.send(b'a'));
        // The transmitter is now busy: only what the FIFO had room for goes.
        uart.registers().tx_busy = true;
        let more = (0..40).filter(|_| uart.send(b'b')).count();
        assert_eq!(more, depth - 1);
    }
}

#[test]
fn ns16550_receive_discards_damaged_bytes_and_counts() {
    let mut uart = ns16550(true);
    uart.registers()
        .rx
        .extend([(1, 0), (2, 0x04), (3, 0x02), (4, 0)]);
    let got: Vec<_> = core::iter::from_fn(|| uart.receive()).collect();
    assert_eq!(got, [1, 3, 4]);
    assert_eq!((uart.errors().damaged, uart.errors().overrun), (1, 1));
}

#[test]
fn ns16550_an_error_seen_while_sending_is_not_lost() {
    let mut uart = ns16550(true);
    uart.registers().rx.push_back((9, 0x08));
    assert!(uart.send(b'x'));
    assert_eq!(uart.receive(), None);
    assert_eq!(uart.errors().damaged, 1);
}

#[test]
fn ns16550_interrupts() {
    let mut uart = ns16550(true);
    uart.enable_interrupts(true, false);
    assert_eq!(uart.registers().ier, 0x05);
    uart.enable_interrupts(true, true);
    assert_eq!(uart.registers().ier, 0x07);
    uart.registers().iir.extend([4, 0x0c, 2, 6, 0]);
    let causes: Vec<_> = core::iter::from_fn(|| uart.interrupt()).collect();
    use Cause::*;
    assert_eq!(causes, [Receive, Receive, Transmit, Error, Other]);
    assert_eq!(uart.registers().msr_reads, 1);
}

/// Enough of a PL011: a receive queue of DR words, a bounded transmit FIFO
/// and the masked interrupt status.
#[derive(Default)]
struct FakePl011 {
    rx: VecDeque<u32>,
    tx: Vec<u8>,
    busy: bool,
    raw: u32,
    imsc: u32,
    cr: u32,
    lcr_h: u32,
    divisor: [u32; 2],
}

impl Registers for FakePl011 {
    fn read(&mut self, register: usize) -> u32 {
        match register {
            0x00 => self.rx.pop_front().unwrap_or(0),
            0x18 => {
                u32::from(self.busy) << 3
                    | u32::from(self.rx.is_empty()) << 4
                    | u32::from(self.tx.len() >= 16) << 5
            }
            0x40 => self.raw & self.imsc,
            _ => 0,
        }
    }

    fn write(&mut self, register: usize, value: u32) {
        match register {
            0x00 => self.tx.push(value as u8),
            0x24 => self.divisor[0] = value,
            0x28 => self.divisor[1] = value,
            0x2c => self.lcr_h = value,
            0x30 => self.cr = value,
            0x38 => self.imsc = value,
            0x44 => self.raw &= !value,
            _ => {}
        }
    }
}

#[test]
fn pl011_init() {
    let mut uart = Pl011::new(FakePl011::default());
    let config = Config {
        clock: 24_000_000,
        baud: 115_200,
    };
    uart.init(config).unwrap();
    let r = uart.registers();
    // 24 MHz / (16 * 115200) = 13 and 1/64.
    assert_eq!(r.divisor, [13, 1]);
    assert_eq!((r.lcr_h, r.cr, r.imsc), (0x70, 0x301, 0));
    r.busy = true;
    assert_eq!(uart.init(config), Err(InitError::Busy));
    for baud in [0, 3_000_000] {
        let config = Config { baud, ..config };
        assert_eq!(uart.init(config), Err(InitError::Baud));
    }
}

#[test]
fn pl011_moves_bytes() {
    let mut uart = Pl011::new(FakePl011::default());
    uart.registers().rx.extend([1, 0x400 | 2, 0x800 | 3]);
    let got: Vec<_> = core::iter::from_fn(|| uart.receive()).collect();
    assert_eq!(got, [1, 3]);
    assert_eq!((uart.errors().damaged, uart.errors().overrun), (1, 1));
    assert_eq!((0..40).filter(|_| uart.send(b'a')).count(), 16);
}

#[test]
fn pl011_interrupts() {
    let mut uart = Pl011::new(FakePl011::default());
    uart.enable_interrupts(true, false);
    assert_eq!(uart.registers().imsc, 0x7d0);
    uart.enable_interrupts(true, true);
    assert_eq!(uart.registers().imsc, 0x7f0);

    assert_eq!(uart.interrupt(), None);
    uart.registers().raw = 1 << 5;
    assert_eq!(uart.interrupt(), Some(Cause::Transmit));
    assert_eq!(uart.interrupt(), None);

    uart.registers().raw = 1 << 10;
    assert_eq!(uart.interrupt(), Some(Cause::Error));
    assert_eq!(uart.interrupt(), None);

    // The receive interrupt stays until the FIFO is emptied by the caller.
    uart.registers().raw = 1 << 4;
    assert_eq!(uart.interrupt(), Some(Cause::Receive));
    assert_eq!(uart.interrupt(), Some(Cause::Receive));
}

#[test]
fn an_absent_16550_reads_all_ones_and_is_not_there() {
    struct Nothing;
    impl Registers for Nothing {
        fn read(&mut self, _: usize) -> u32 {
            0xff
        }
        fn write(&mut self, _: usize, _: u32) {}
    }
    struct Scratch(u32);
    impl Registers for Scratch {
        fn read(&mut self, register: usize) -> u32 {
            if register == 7 { self.0 } else { 0x60 }
        }
        fn write(&mut self, register: usize, value: u32) {
            if register == 7 {
                self.0 = value;
            }
        }
    }
    assert!(!Ns16550::new(Nothing).present());
    assert!(Ns16550::new(Scratch(0)).present());
}
