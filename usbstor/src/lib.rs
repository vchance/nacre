//! USB mass storage (`docs/design-usb.md`, stage U5): the bulk-only transport
//! ([`bot`]) and the SCSI commands a stick needs ([`scsi`]), as a disk
//! ([`Disk`]) over a small trait for the pipe to one interface ([`Pipe`]).
//! The program `usbdisk` will supply the pipe.
//!
//! Written from "Universal Serial Bus Mass Storage Class Bulk-Only Transport",
//! revision 1.0 (cited as `BOT`). The SCSI command layouts and what real
//! sticks do wrong were taken from FreeBSD's `umass.c` and `scsi_da.c` and
//! OpenBSD's `umass.c` (all BSD licensed; no code copied). No GPL source was
//! read.
//!
//! # What of the device is believed
//!
//! A hostile stick writes every byte and chooses every length. So:
//!
//! | The device says | What is done |
//! |---|---|
//! | A status block | taken only if it is 13 bytes with the right signature and tag (BOT 6.3.1), a status of 0 or 1 and a residue no longer than the transfer (6.3.2); anything else ends in reset recovery |
//! | A residue | only ever makes the data shorter: what counts is the less of what arrived and what the residue leaves |
//! | Less data than asked | a read fails; nothing of it is left in the caller's buffer |
//! | More data than asked | the pipe reports babble; reset recovery |
//! | A count of units | above 15 it is taken as one unit |
//! | A capacity | 512 or 4096 bytes a block, and a byte count that fits 64 bits |
//! | A name | printable ASCII only; decides nothing |
//! | Sense data | decides only which error is reported and whether to try again |
//!
//! Every loop has a fixed count, every wait a time limit, and nothing
//! allocates. One call on a [`Disk`] takes at most [`CALL_BUDGET_NS`],
//! recovery included, if the pipe keeps the time limits it is given.
//!
//! # Units
//!
//! The first unit, from 0, that is a disk, is ready and has a capacity this
//! crate takes is the disk. The others are sent nothing more: those before it
//! are named in [`Disk::units`] with what was wrong, those after it stay
//! [`Unit::NotTried`]. A card reader with two cards shows the first.
//!
//! # Removal
//!
//! After a removal, a changed or missing medium, or a failed recovery, every
//! request fails with the same [`Error`] until [`Disk::start`] is called again.
//!
//! # Writing
//!
//! Without the feature `write` there is no write, no `SYNCHRONIZE CACHE` and
//! no way to send data to the stick. With it, a `WRITE` is sent once: its
//! failure says whether the blocks are [`Outcome::NotDone`] or
//! [`Outcome::Unknown`], and nothing is repeated.
//!
//! # What common sticks do wrong
//!
//! | Fault | What is done | Seen in |
//! |---|---|---|
//! | `GET_MAX_LUN` stalls | one unit | `BOT` 3.2 allows it; FreeBSD `umass.c` `NO_GETMAXLUN` |
//! | `INQUIRY` longer than 36 bytes upsets them | only 36 are ever asked for | FreeBSD `umass.c` `FORCE_SHORT_INQUIRY` |
//! | The capacity is one block too large | the last block is read at the start; if it cannot be and the one before can, it is dropped | FreeBSD `umass.c` `READ_CAPACITY_OFFBY1` |
//! | No `MODE SENSE` | write protection is [`Protect::Unknown`]; the stick still refuses a write itself | habit |
//! | No `SYNCHRONIZE CACHE` | [`Flushed::Unsupported`], never "done" | FreeBSD `umass.c` `NO_SYNCHRONIZE_CACHE`, `scsi_da.c` `DA_Q_NO_SYNC_CACHE` |
//! | No `READ CAPACITY (16)` | it is only asked of a disk too large for `READ CAPACITY (10)` | FreeBSD `scsi_da.c` `DA_Q_NO_RC16` |
//! | A packet of no bytes before the status | one is passed over | the short-packet rule of USB; no source |
//!
//! Not tolerated: a wrong status signature or tag, and a residue on a transfer
//! that was whole (FreeBSD's `WRONG_CSWSIG`, `WRONG_CSWTAG` and
//! `IGNORE_RESIDUE`, which it keeps for named devices).
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod bot;
mod disk;
mod pipe;
pub mod scsi;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

pub use disk::{Disk, Error, Info, Notes, Protect, Unit};
#[cfg(feature = "write")]
pub use disk::{Flushed, Outcome, WriteError};
pub use pipe::{Dir, Pipe, PipeError};
pub use scsi::Sense;

/// Bytes one command moves, at most (design section 6.2). Less if the pipe
/// takes less.
pub const COMMAND_MAX: usize = 64 * 1024;
/// Units of a device, at most (`BOT` 3.2: the highest number is 15).
pub const UNITS_MAX: usize = 16;
/// Times a command that changes nothing is sent before its failure is the
/// answer.
pub const TRIES: u32 = 3;

const SECOND: u64 = 1_000_000_000;

/// The longest one call on a [`Disk`] takes, recovery included. Less than the
/// 45 seconds a block client waits (`nacre_blk::call::DRIVER_CALL_WAIT_NS`).
pub const CALL_BUDGET_NS: u64 = 40 * SECOND;
/// A control request's time limit during recovery and at the start.
pub const CONTROL_PATIENCE_NS: u64 = 3 * SECOND;
/// The part of [`CALL_BUDGET_NS`] kept for a last reset recovery: its three
/// requests.
pub const RECOVERY_RESERVE_NS: u64 = 3 * CONTROL_PATIENCE_NS;
/// A command's transfers (design section 6.3).
pub const COMMAND_PATIENCE_NS: u64 = 10 * SECOND;
/// `SYNCHRONIZE CACHE` (design section 6.3).
pub const FLUSH_PATIENCE_NS: u64 = 30 * SECOND;
/// How long one unit may take to become ready at the start.
pub const READY_PATIENCE_NS: u64 = 10 * SECOND;
/// The pause between two looks at a unit that is not ready yet.
pub const READY_PAUSE_NS: u64 = SECOND / 10;

const _: () = assert!(FLUSH_PATIENCE_NS + RECOVERY_RESERVE_NS <= CALL_BUDGET_NS);
const _: () = assert!(CALL_BUDGET_NS < 45 * SECOND);
