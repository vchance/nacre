//! The logic of `xhci`, the driver for USB host controllers that follow Intel's
//! "eXtensible Host Controller Interface for Universal Serial Bus", revision
//! 1.2 (cited as `xHCI` with its section), over a small trait for the machine
//! ([`Hw`]). `docs/design-usb.md` is the plan; this is its stages U2 and U3:
//! taking the controller over, the command and event rings and the root ports;
//! then, in [`Bus`], device slots, enumeration and transfers, and the hubs
//! between a port and a device (U9).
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
//! 6. [`Bus::new`] with [`BUS_MEMORY_BYTES`] of memory in place of step 4's
//!    [`MEMORY_BYTES`]; then [`Bus::poll`] after each interrupt, and again no
//!    later than [`Bus::next_deadline`]. A program that only looks at ports
//!    calls [`Controller::poll`] instead. The first poll looks at every port:
//!    a device that was there before gives no event on QEMU.
//!
//! From [`start`] on, the memory and the scratchpads are the controller's until
//! a later [`halt`] succeeds: also after a `start` that failed and after a
//! [`Controller::stop`] that returned an error.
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
//! | A slot number for Enable Slot outside those enabled, or one already held | [`Outcome::Nonsense`] |
//! | A port number that no Supported Protocol capability names | counts it and does nothing |
//! | No answer to a command | aborts it; 5 s without the ring stopping is [`Dead::AbortFailed`] |
//! | A port that does not finish | [`PortEvent::Failed`] after its time limit |
//! | A transfer event's slot, endpoint, TRB pointer and length | acted on only if they name a transfer that is on a ring; the length is never more than was asked |
//! | A Stop, Reset or Set TR Dequeue that is refused | goes by the endpoint's state in the output context, at most 3 times, then Disable Slot |
//! | A transfer error that does not halt, with the endpoint not halted | Disable Slot before anything of the endpoint is answered or given back |
//! | A port register that reads all ones, or a change bit that stays set | looks again after 10 ms, then [`PortFault::Stuck`] |
//!
//! # Slots nobody was told of
//!
//! An Enable Slot that timed out, or whose answer made no sense, may have
//! enabled a slot. [`Controller::slots_in_doubt`] then says so, and the caller
//! calls [`Controller::disable_unknown_slots`] (which disables every enabled
//! slot it was not given) or resets the controller.
//!
//! # Links that are in error
//!
//! A USB 3 port in the Error state or in Compliance, or one with "cold attach
//! status", reads "not connected" and gets a warm reset, a few times, then
//! [`PortFault::NotEnabled`]. Entering Compliance sets no change bit and so
//! gives no event (`xHCI` 4.19.4): the port is seen at the next look for
//! another reason, or at [`Controller::reset_port`].
//!
//! # For the program (U4 to U6)
//!
//! - Every address given to the controller is to lie below 4 GiB, whatever
//!   `AC64` says: the NEC uPD720200, the Renesas uPD720201 and others need it.
//!   [`Bus::new`] and [`Region::new`] check the memory and the regions; the
//!   scratchpads are the program's to allocate so.
//! - The controller's DMA window must cover the memory and every open region,
//!   and nothing that a region was taken back from.
//! - [`BusEvent::Released`] is the only leave to reuse a region.
//! - A class driver's data is copied into and out of its region by the program:
//!   a byte of a region is the device's to write, and no length is read there.
//! - A device can have hundreds of descriptor faults: [`DeviceInfo::faults`] is
//!   their count, for one line of a log.
//! - Renesas parts without a firmware ROM, which need it loaded at every
//!   power-on, are not supported.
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
//! - **Transfer rings** (4.9.2). As the command ring; the first TRB of what is
//!   pushed gets its cycle bit last. A ring is zeroed only while its endpoint
//!   is stopped or not configured.
//! - **Everything [`start`] lays out** (the context array, the scratchpads, the
//!   rings, the segment table) is written, then `release`, then the registers
//!   that point the controller at it, and `Run/Stop` last.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bus;
mod caps;
mod context;
mod controller;
mod ports;
mod start;
mod transfer;

pub mod regs;
pub mod ring;

#[cfg(test)]
mod bus_tests;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use bus::{
    BEHIND_HUBS, BUS_MEMORY_BYTES, Bus, BusEvent, DeviceId, DeviceInfo, EMPTY_NS, Failure, HubFault, HubNote, LISTINGS,
    LISTINGS_NS, MAX_DEVICES, MAX_SESSIONS, REOPENS, REOPEN_NS, Refused, Region, Request, SESSION_REQUESTS, SessionId, Status,
    Stopped, Store,
};
pub use caps::{Caps, Protocol, Refuse, Usb, probe};
pub use controller::{
    Command, Controller, Counts, Dead, Event, MAX_SLOTS, Outcome, SubmitError, Ticket, code,
};
pub use ports::{MAX_PORTS, PortEvent, PortFault, PortStatus, Speed};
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
    /// Writes a 64-bit register in one access, at a multiple of 8. Only used
    /// for a controller that takes 64-bit addresses (`xHCI` 5.1).
    fn write64(&mut self, offset: usize, value: u64);
    /// Writes one byte of a register: the two ownership semaphores are written
    /// so (`xHCI` 7.1.1).
    fn write8(&mut self, offset: usize, value: u8);
    /// Reads four bytes of the shared memory, at a multiple of 4, below
    /// [`MEMORY_BYTES`], or below [`BUS_MEMORY_BYTES`] under a [`Bus`]. One
    /// access: the controller may go on writing.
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

/// Zeroes `bytes` of the shared memory, a multiple of 4.
fn zero(hw: &mut impl Hw, at: usize, bytes: usize) {
    for offset in (0..bytes).step_by(4) {
        hw.store(at + offset, 0);
    }
}

/// Writes a register that holds a 64-bit address: at once if the controller
/// takes such and the register is at a multiple of 8 (`CAPLENGTH` need not be
/// one), else as two halves, the low one first (`xHCI` 5.1).
fn write_address(hw: &mut impl Hw, caps: &Caps, offset: usize, value: u64) {
    if caps.addresses_64 && offset.is_multiple_of(8) {
        hw.write64(offset, value);
    } else {
        hw.write32(offset, value as u32);
        hw.write32(offset + 4, (value >> 32) as u32);
    }
}

/// Waits for `done`, no longer than until `deadline`. There is always one look
/// after the deadline: a program that was not scheduled for a while does not
/// give up on what has happened meanwhile.
fn wait<H: Hw>(hw: &mut H, deadline: u64, mut done: impl FnMut(&mut H) -> bool) -> bool {
    let mut turn = 0;
    loop {
        let late = hw.now() >= deadline;
        if done(hw) {
            return true;
        }
        if late {
            return false;
        }
        if hw.now() < deadline {
            hw.idle(deadline, turn);
            turn = turn.saturating_add(1);
        }
    }
}

/// Lets `ns` pass.
fn pause(hw: &mut impl Hw, ns: u64) {
    let until = hw.now().saturating_add(ns);
    wait(hw, until, |hw| hw.now() >= until);
}
