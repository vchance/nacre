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
//! | A status block | taken only if it is 13 bytes with the right signature and tag (BOT 6.3.1) and a status of 0 or 1; anything else ends in reset recovery |
//! | A residue | only ever makes data shorter. On reads and writes it must be no longer than the transfer (6.3.2), and what counts is the less of what arrived and what it leaves; see the faults below for what is passed over |
//! | Less data than asked | a read fails; nothing of it is left in the caller's buffer |
//! | More data than asked | the pipe reports babble; reset recovery |
//! | A count of units | above 15 it is taken as one unit |
//! | A capacity | 512 or 4096 bytes a block, and a byte count that fits 64 bits |
//! | A name | printable ASCII only; decides nothing |
//! | Sense data | decides which error is reported and whether to try again; a unit attention, a missing medium or no sense at all ends the disk, a deferred error marks waiting writes lost |
//!
//! Every loop has a fixed count, every wait a time limit, and nothing
//! allocates. One call on a [`Disk`] takes at most [`CALL_BUDGET_NS`],
//! recovery included, and the [`OVERRUN_NS`] of its last wait, if the pipe
//! keeps the time limits it is given. If the clock jumps further than that
//! while a command is waited for, the reset recovery that follows still gets
//! [`RECOVERY_RESERVE_NS`], so that a good stick is not given up for it; that
//! call is then late by the jump and up to the reserve.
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
//! # Lost writes
//!
//! A stick holds writes in a cache until `SYNCHRONIZE CACHE`. They are marked
//! lost when, with writes waiting, the disk ends, the transport breaks or
//! hangs, a flush fails, a deferred error arrives or the disk is started
//! again; and when a write ends unknown in a transport fault. From then on no
//! flush says [`Flushed::Done`] until the mark has been taken
//! ([`Disk::take_lost_writes`]) and, if it was made since the last start, the
//! disk started again. No start clears it.
//!
//! What a caller does after [`Error::WritesLost`] or an ended disk: takes the
//! mark and starts the disk, in either order, then writes again everything
//! that no [`Flushed::Done`] has covered. A stick without flush has no `Done`,
//! so every [`Disk::start`] after a write makes the mark itself: there it is
//! taken after the start.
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
//! | `GET_MAX_LUN` stalls or fails otherwise | one unit | `BOT` 3.2 allows the stall; FreeBSD `umass.c` `NO_GETMAXLUN` |
//! | `INQUIRY` longer than 36 bytes upsets them | only 36 are ever asked for | FreeBSD `umass.c` `FORCE_SHORT_INQUIRY` |
//! | The capacity is one block too large | the last block is read at the start; if it is out of range, or cannot be read at any of [`TRIES`] tries, and the one before can, it is dropped, unless it was a medium error | FreeBSD `umass.c` `READ_CAPACITY_OFFBY1` |
//! | A residue that is wrong | not looked at for transfers of no bytes, `INQUIRY`, sense, capacity and mode. If all of `READ CAPACITY (10)` arrives with one, reads whose bytes all arrive are whole. A short read and every write stay strict | FreeBSD `umass.c` `IGNORE_RESIDUE` |
//! | The class reset is stalled | the halts are cleared all the same, and the next command decides | habit |
//! | Asleep at a write (2/04/01) | if none of the data was taken, nothing was written: waited for and sent | habit |
//! | The unit has to be started (2/04/02) | `START STOP UNIT`, at the start only | habit |
//! | No `MODE SENSE` | write protection is [`Protect::Unknown`]; the stick still refuses a write itself | habit |
//! | No `SYNCHRONIZE CACHE` | asked before the first write, and a stick that does not answer has none; [`Flushed::Unsupported`], never "done" | FreeBSD `umass.c` `NO_SYNCHRONIZE_CACHE`, `scsi_da.c` `DA_Q_NO_SYNC_CACHE` |
//! | No `READ CAPACITY (16)` | it is only asked of a disk too large for `READ CAPACITY (10)` | FreeBSD `scsi_da.c` `DA_Q_NO_RC16` |
//! | A packet of no bytes before the status | one is passed over | the short-packet rule of USB; no source |
//!
//! Not tolerated: a wrong status signature or tag (FreeBSD's `WRONG_CSWSIG`
//! and `WRONG_CSWTAG`, which it keeps for named devices).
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
pub use disk::{Flushed, FromError, Outcome, WriteError};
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
/// A read of the last blocks at the start, which some sticks never answer.
pub const PROBE_PATIENCE_NS: u64 = 3 * SECOND;
/// How far past its limit a wait of the [`Pipe`] may end.
pub const OVERRUN_NS: u64 = SECOND;
/// A command's transfers (design section 6.3).
pub const COMMAND_PATIENCE_NS: u64 = 10 * SECOND;
/// `SYNCHRONIZE CACHE` (design section 6.3).
pub const FLUSH_PATIENCE_NS: u64 = 30 * SECOND;
/// Unit attentions in a row that are passed over at the start before they
/// count as failures.
pub const ATTENTIONS: u32 = 8;
/// How long a unit may take to become ready, at the start (shared between the
/// units) and on a running disk.
pub const READY_PATIENCE_NS: u64 = 10 * SECOND;
/// The pause between two looks at a unit that is not ready yet.
pub const READY_PAUSE_NS: u64 = SECOND / 10;

const _: () = assert!(FLUSH_PATIENCE_NS + RECOVERY_RESERVE_NS <= CALL_BUDGET_NS);
const _: () = assert!(CALL_BUDGET_NS + OVERRUN_NS < 45 * SECOND);
