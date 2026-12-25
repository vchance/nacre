//! The logic of `xhci`, the driver for USB host controllers that follow Intel's
//! "eXtensible Host Controller Interface for Universal Serial Bus", revision
//! 1.2 (cited as `xHCI` with its section), over a small trait for the machine
//! ([`Hw`]). `docs/design-usb.md` is the plan; this is its stage U2: taking the
//! controller over, the command and event rings, and the root ports. Contexts,
//! enumeration and transfers are not here yet.
//!
//! No GPL source was read. What QEMU's two models do was learned by running
//! them (`tests/qemu.rs`).
//!
//! # The order of a bring-up
//!
//! 1. [`probe`] reads where everything is, and checks it against the BAR.
//! 2. [`hand_off`] takes the controller from the firmware.
//! 3. [`halt`], then [`reset`]. Steps 1 to 3 need no memory, so the program
//!    does them with bus mastering off.
//! 4. The program gives the controller [`MEMORY_BYTES`] of its own at a
//!    multiple of 64 KiB, and [`Caps::scratchpads`] pages.
//! 5. [`start`], which returns the [`Controller`].
//! 6. [`Controller::poll`] after each interrupt, and again no later than
//!    [`Controller::next_deadline`]. The first one looks at every port: a
//!    device that was there before gives no event on QEMU.
//!
//! After [`Dead`], or to start over, the program calls [`Controller::abandon`]
//! and goes through steps 2 to 5 again: each takes the controller as it is.
//!
//! # What of the controller is believed
//!
//! | The controller writes | What the driver does |
//! |---|---|
//! | An offset or a count in a capability register | refuses the controller unless everything it names lies in the BAR |
//! | A list of extended capabilities | walks at most 64 of them, inside the BAR |
//! | Registers that read all ones | the device is gone |
//! | An event whose cycle bit is not the expected one | stops there |
//! | A completion for a TRB that holds no command of ours | counts it and does nothing |
//! | A slot number for Enable Slot outside those enabled | [`Outcome::Nonsense`] |
//! | A port number that no Supported Protocol capability names | counts it and does nothing |
//! | No answer to a command | aborts it; a second without the ring stopping is [`Dead::AbortFailed`] |
//! | A port that does not finish | [`PortEvent::Failed`] after its time limit |
//!
//! Every word the controller writes into memory is read once. Every loop has a
//! fixed bound and every wait a deadline on [`Hw::now`]. None of this confines
//! the controller: its DMA windows do.
//!
//! # Who owns what, and in what order it changes hands
//!
//! - **Command ring** (`xHCI` 4.9.3). The driver writes a TRB's first three
//!   words, [`Hw::release`], then the fourth with the cycle bit, which gives it
//!   to the controller; `release` again, then the doorbell. A link TRB is given
//!   the same way, after the last TRB before it. The ring is the driver's again
//!   once "command ring stopped" has come and `CRR` reads 0; after an abort it
//!   is laid out anew, `release`, `CRCR`, doorbell.
//! - **Event ring** (`xHCI` 4.9.4). The driver reads the word with the cycle
//!   bit, [`Hw::acquire`], then the other three. When a pass is done it calls
//!   `release` and writes `ERDP`, which gives the places back.
//! - **Everything [`start`] lays out** (the context array, the scratchpads, the
//!   rings, the segment table) is written, then `release`, then the registers
//!   that point the controller at it, and `Run/Stop` last.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod caps;
mod controller;
mod ports;
mod start;

pub mod regs;
pub mod ring;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use caps::{Caps, Protocol, Refuse, Usb, probe};
pub use controller::{
    Command, Controller, Counts, Dead, Event, Outcome, SubmitError, Ticket, code,
};
pub use ports::{PortEvent, PortFault, PortStatus, Speed};
pub use start::{Failed, Halted, HandOff, Reset, halt, hand_off, reset, start};

/// The memory the controller and the driver share: one piece, at a device
/// address that is a multiple of [`MEMORY_ALIGN`]. [`ring`] has the layout.
pub const MEMORY_BYTES: usize = 0x8000;
/// What the memory's device address must be a multiple of: no ring may cross a
/// 64 KiB line (`xHCI` 6, table 6-1).
pub const MEMORY_ALIGN: u64 = 0x1_0000;
/// The size of a scratchpad page. A controller that cannot use it is refused.
pub const PAGE_BYTES: u64 = 4096;

/// What the driver needs of the machine.
pub trait Hw {
    /// A register of the memory BAR, at `offset` bytes: a multiple of 4,
    /// inside the BAR whose length [`probe`] was given. One access.
    fn read32(&mut self, offset: usize) -> u32;
    /// Writes a register.
    fn write32(&mut self, offset: usize, value: u32);
    /// Writes one byte of a register: the two ownership semaphores are written
    /// so (`xHCI` 7.1.1).
    fn write8(&mut self, offset: usize, value: u8);
    /// Reads four bytes of the shared memory, below [`MEMORY_BYTES`], at a
    /// multiple of 4. One access: the controller may go on writing.
    fn load(&mut self, at: usize) -> u32;
    /// Writes four bytes of the shared memory.
    fn store(&mut self, at: usize, value: u32);
    /// Zeroes scratchpad page `page`, below [`Caps::scratchpads`], and says
    /// where the controller sees it: a multiple of [`PAGE_BYTES`]. The driver
    /// never touches it again while the controller runs (`xHCI` 4.20).
    fn scratchpad(&mut self, page: u16) -> u64;
    /// Every load and store of the shared memory before this is done before
    /// any store, to memory or to a register, after it.
    fn release(&mut self);
    /// Every load of the shared memory before this is done before any load
    /// after it.
    fn acquire(&mut self);
    /// The monotonic clock, nanoseconds. It must advance.
    fn now(&mut self) -> u64;
    /// Lets time pass, never past `deadline`. `turn` counts the calls of one
    /// wait: sleep longer as it grows.
    fn idle(&mut self, deadline: u64, turn: u32);
}

/// Writes a 64-bit register, the low half first (`xHCI` 5.1).
fn write64(hw: &mut impl Hw, offset: usize, value: u64) {
    hw.write32(offset, value as u32);
    hw.write32(offset + 4, (value >> 32) as u32);
}

/// Waits for `done`, no longer than until `deadline`.
fn wait<H: Hw>(hw: &mut H, deadline: u64, mut done: impl FnMut(&mut H) -> bool) -> bool {
    let mut turn = 0;
    loop {
        if done(hw) {
            return true;
        }
        if hw.now() >= deadline {
            return false;
        }
        hw.idle(deadline, turn);
        turn = turn.saturating_add(1);
    }
}

/// Lets `ns` pass.
fn pause(hw: &mut impl Hw, ns: u64) {
    let until = hw.now().saturating_add(ns);
    wait(hw, until, |hw| hw.now() >= until);
}
