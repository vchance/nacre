//! USB network adapters (`docs/design-usb.md`, stage U10): the two CDC
//! classes that carry Ethernet, the Ethernet Control Model ([`ecm`]) and the
//! Network Control Model ([`ncm`]), the notifications both send ([`notify`]),
//! and an adapter's start, stop and recovery ([`Adapter`]) over a small trait
//! for the pipe to one adapter ([`Pipe`]). [`engine`] is what the program `usbnet` does with them
//! (design section 7.4).
//!
//! Recognising a function and choosing the configuration are not done again
//! here: `nacre_usb::bind` does both, and `xhci` has used it before a class
//! driver starts.
//!
//! Written from the documents of the USB Implementers Forum: "Class
//! Definitions for Communications Devices", 1.2 with its errata 1 (cited as
//! `CDC`), "Subclass Specification for Ethernet Control Model Devices", 1.2
//! (`ECM`), and "Subclass Specification for Network Control Model Devices",
//! 1.0 with its errata 1 (`NCM`). No GPL source was read.
//!
//! # What of the device is believed
//!
//! A hostile adapter writes every byte and chooses every length. So:
//!
//! | The device says | What is done |
//! |---|---|
//! | A block length, an index, a datagram length | used only after it was checked against the bytes that arrived; no sum can wrap |
//! | A chain of datagram pointer tables | their lengths together are at most the block's, so a chain that loops ends |
//! | Datagrams that overlap | at most [`ncm::DATAGRAMS_MAX`] of them, whose lengths together are at most the block's |
//! | A frame of the wrong length | dropped and counted; it is never cut short |
//! | NTB parameters | alignments the document allows are honoured, others replaced by the plainest; if no full frame fits so, the adapter is refused |
//! | A largest segment under 1514 | the adapter is refused |
//! | A MAC address | twelve hex digits, not all zero, not a group address |
//! | A notification | read only at its stated length, which is 0 or 8 |
//!
//! Every loop has a fixed bound, every wait a time limit, and nothing
//! allocates. The bytes given to a parser must be the driver's own copy: the
//! controller can write a pool after it said the transfer was done (design
//! section 5.4).
//!
//! # Sizes
//!
//! The MTU is [`MTU`], the frames at most [`FRAME_MAX`] bytes, as for the
//! other network drivers. A larger segment an adapter offers is not asked
//! for, and a larger frame it sends is dropped. NCM blocks are of 16 bits
//! only, which every NCM function has (`NCM` 3.5), and at most
//! [`ncm::BLOCK_MAX`] bytes each way. Datagrams carry no CRC (`NCM` 7.2).
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod adapter;
pub mod ecm;
pub mod engine;
pub mod ncm;
pub mod notify;
pub mod strings;

#[cfg(test)]
mod ax_tests;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
extern crate std;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use adapter::{
    Adapter, CONTROL_PATIENCE_NS, Error, Inbound, Info, Pipe, PipeError, Target, Transfer,
    RECOVERIES_MAX, RECOVERY_NS, RECOVERY_WINDOW_NS,
};

/// The largest payload of a frame.
pub const MTU: usize = 1500;
/// The largest frame, without its CRC (`NCM` 3.6).
pub const FRAME_MAX: usize = MTU + 14;
/// The smallest frame: the Ethernet header (`NCM` Table 3-3).
pub const FRAME_MIN: usize = 14;
