//! Serial port drivers over a register-access trait, which the program
//! implements with its mapped registers or its I/O ports.
//!
//! Nothing here waits without bound. An interrupt handler calls
//! [`Uart::interrupt`] until it gives `None`, and acts on each cause, before
//! it acknowledges the interrupt to the kernel.

mod ns16550;
mod pl011;

pub use ns16550::Ns16550;
pub use pl011::Pl011;

/// Access to one device's registers.
///
/// `register` is the number the device's documentation gives: for the 16550
/// the index 0 to 7 (the implementation adds the port base, or applies the
/// stride of a memory-mapped part), for the PL011 the byte offset. A byte
/// register uses the low 8 bits.
pub trait Registers {
    fn read(&mut self, register: usize) -> u32;
    fn write(&mut self, register: usize, value: u32);
}

/// The line settings; always 8 data bits, no parity, 1 stop bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// The UART's input clock in hertz.
    pub clock: u32,
    pub baud: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// The clock cannot make this baud rate.
    Baud,
    /// The device stayed busy.
    Busy,
}

/// Why the device interrupts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Take bytes with [`Uart::receive`] until it gives `None`.
    Receive,
    /// There is room to send.
    Transmit,
    /// A receive error, already cleared; [`Uart::errors`] counted it.
    Error,
    /// Something not asked for, already cleared.
    Other,
}

/// Received bytes lost or damaged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Errors {
    /// The device's buffer overflowed.
    pub overrun: u64,
    /// Parity, framing and break: the byte is discarded.
    pub damaged: u64,
}

pub trait Uart {
    /// Sets the line up with every interrupt disabled.
    fn init(&mut self, config: Config) -> Result<(), InitError>;
    /// The next received byte, if there is one.
    fn receive(&mut self) -> Option<u8>;
    /// Sends the byte if there is room.
    fn send(&mut self, byte: u8) -> bool;
    /// Which interrupts are wanted. Enable `transmit` only after `send` has
    /// returned false, and disable it when there is nothing left to send: the
    /// PL011 raises it only as its buffer drains, the 16550 whenever it is
    /// empty.
    fn enable_interrupts(&mut self, receive: bool, transmit: bool);
    /// The next pending cause, clearing what the driver itself can clear.
    fn interrupt(&mut self) -> Option<Cause>;
    fn errors(&self) -> Errors;
}
