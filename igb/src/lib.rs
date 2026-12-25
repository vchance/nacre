//! The logic of `igb`, the driver for Intel's I210 and the 82576
//! (`docs/design-laptop-network.md` section 4, stage L2), over a small trait
//! for the machine ([`Hw`]). It drives one receive and one transmit queue with
//! advanced descriptors and one MSI-X vector, and serves the same buffers as
//! `vnet` does: 256 of 2 048 bytes each way, the frame at byte 12.
//!
//! Written from Intel's datasheets: "Intel Ethernet Controller I210
//! Datasheet", revision 3.7 (cited as `I210`), and "Intel 82576 Gigabit
//! Ethernet Controller Datasheet", revision 2.0 (cited as `82576`). FreeBSD's
//! `sys/dev/e1000` (BSD) was read for the order of the stop, and is named
//! where it taught that. No GPL source was read. What QEMU's model does was
//! learned by running it (`tests/qemu.rs`).
//!
//! # What of the device is believed
//!
//! | The device writes | What the driver does |
//! |---|---|
//! | A done bit of a descriptor it holds, at the head of the ring | takes the descriptor |
//! | A done bit of a descriptor behind the head | waits; a receive head skipped for two looks stops the device ([`rings::Violation::Skipped`]), a transmit one is the stall of [`nacre_virtio::net::Stall`] |
//! | A done bit of a descriptor it does not hold | never read: the descriptor is rewritten before it is given again |
//! | A receive descriptor without end-of-packet | stops the device: one buffer holds the largest frame |
//! | A received length over [`rings::MAX_WRITTEN`] | stops the device |
//! | A length from 1 515 to that | dropped and counted: the chip accepts a tagged frame of that size |
//! | A length under 14, 0 included | dropped and counted |
//! | The frame-error bit (RXE) | dropped and counted |
//! | The checksum-error bits (IPE, L4E) | ignored: checksum offload is off and the stack checks |
//! | Registers that read all ones | the device is gone |
//!
//! A done bit set early cannot be told from a real one: the buffer then holds
//! whatever it held, which the stack treats as any frame from the network. One
//! set twice finds the buffer no longer given. What the driver decides depends
//! only on its own record of what it gave; each word the device writes is read
//! once. None of this confines the device: its DMA windows do.
//!
//! # What the program does that `vnet` does not
//!
//! - While the link is down the chip keeps the transmit descriptors it has and
//!   sends their frames when the link comes back, however old. The program
//!   posts nothing while the link is down, stops and restarts the device when
//!   it goes down with frames held, and does not take a link that is down for
//!   a stall.
//! - It asks [`device::link_up`] after every [`device::start`], and after each
//!   [`device::link_changed`]: a link that was up before the mask was opened
//!   sends no message.
//! - [`device::stop`] and [`device::start`] each take up to about half a
//!   second, so it answers nobody for that long.
//! - It makes one [`device::StaleSemaphore`] at its start and keeps it.
//! - It calls [`rings::Rx::look`] about once a second.
//! - A [`rings::Sent::Dropped`] frame is owed its completion at once.
//!
//! Nothing here touches memory or makes a system call. The program supplies
//! the [`Hw`].
//!
//! # What the program takes from `nacre-virtio`
//!
//! The limits and pieces of [`nacre_virtio::net`] that know no virtio
//! register: `Backlog` for completions owed, `Wakes` for an interrupt storm,
//! `Resets` and `Attaches` for how often, `Stall` for a transmit queue that
//! completes nothing, `tx_header` for the stack's 12 bytes. The wait for a
//! stop and for a queue is `RESET_PATIENCE_NS`.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod device;
pub mod regs;
pub mod rings;

#[cfg(test)]
mod fake;

pub use nacre_virtio::net::{BUFFER, HEADER, MAX_FRAME, MIN_FRAME, PER_WAKE};

// `Backlog` and the pools count the same buffers.
const _: () = assert!(rings::BUFFERS == nacre_virtio::net::QUEUE);

/// Which of the two descriptor rings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ring {
    /// Receive: the device reads and writes it.
    Rx,
    /// Transmit: the device reads it and writes the done bits.
    Tx,
}

/// What the driver needs of the machine.
pub trait Hw {
    /// A register of the memory BAR, at `reg` bytes. Below
    /// [`regs::REGISTER_BYTES`], a multiple of 4. One access.
    fn read32(&mut self, reg: usize) -> u32;
    /// Writes a register.
    fn write32(&mut self, reg: usize, value: u32);
    /// Reads four bytes of a ring, [`rings::RING_BYTES`] long, at a multiple
    /// of 4. One access: the device may go on writing.
    fn load(&mut self, ring: Ring, at: usize) -> u32;
    /// Writes four bytes of a ring.
    fn store(&mut self, ring: Ring, at: usize, value: u32);
    /// Writes a tail register: the device's notice that descriptors are ready.
    /// Ordered after every [`Hw::store`] before it.
    fn notify(&mut self, reg: usize, value: u32);
    /// The monotonic clock, nanoseconds.
    fn now(&mut self) -> u64;
    /// Lets time pass, never past `deadline`. `turn` counts the calls of one
    /// wait: sleep longer as it grows.
    fn idle(&mut self, deadline: u64, turn: u32);
}
