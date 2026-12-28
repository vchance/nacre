//! Writes reports to a stick (`docs/design-usb.md` stage U8). Only in a write
//! build (the feature `usb-write`).
//!
//! Slot 0 is the disk driver's endpoint, over which this program holds one
//! block session. Slot 1 receives `REPORT` (`nacre_report`): root and programs
//! send a report, and it becomes a new file on the one FAT32 volume that has
//! `NACRE.RPT` in its root. It holds no device and no DMA space. On a stick,
//! slot 2 is where it says between requests that it is alive.
//!
//! On a USB stick the root task starts one of this program for each `usbdisk`,
//! with the one badge that may write, and ends both together. After a call
//! that timed out the buffer is not touched until a new `OPEN` succeeded, for
//! the driver may still be copying (`nacre_report::Session`). The 45 s a call
//! is waited for cover the calls queued before it, so this program is the only
//! client of a stick that may be written.

#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering};

use nacre_blk::{answer, op};
use nacre_fat::MAX_TRANSFER;
use nacre_report::{Server, Session, Wire};
use user::{allocate, call, clock, create_reply, map, println, receive, reply, signal, Message, BUDGET};

const DRIVER: u64 = 0;
const SENDERS: u64 = 1;
const AT: Spot = user::spot!(0xb000_0000, PAGES * PAGE);
const PAGE: usize = 4096;
/// The session's buffer: one transfer of the FAT code.
const PAGES: usize = MAX_TRANSFER / PAGE;
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;
/// Where the root task listens for this program (on a stick; nothing is there
/// on the test's virtio disk), and the longest wait without a word to it.
const ALIVE: u64 = 2;
const BEAT_NS: u64 = 1_000_000_000;

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(DRIVER);
    user::slots::reserve(SENDERS);
    user::slots::reserve(ALIVE);
    if let Err(what) = run() {
        println!("usbfat: WRONG, {what}");
    }
}

/// The calls of the session, and its buffer at `AT`.
struct Driver {
    /// The buffer's capability, kept to open the session again.
    buffer: u16,
    /// A call since [`Wire::unanswered`] last said so got no answer in time.
    late: bool,
    /// The last call was answered `UNSUPPORTED`.
    unsupported: bool,
}

impl Wire for Driver {
    fn open(&mut self) -> bool {
        let open = Message::new(op::OPEN, [PAGES as u64, 0, 0, 0]).with_capabilities(&[self.buffer], false);
        self.ask(&open).is_some()
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        self.ask(&Message::new(label, words)).map(|answered| answered.words)
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        fence(Ordering::Acquire);
        let len = into.len().min(MAX_TRANSFER);
        // SAFETY: the buffer is `MAX_TRANSFER` bytes mapped at `AT`, which
        // `len` is no more than; the driver answered, so the device writes it
        // no more.
        unsafe { core::ptr::copy_nonoverlapping(AT.here() as *const u8, into.as_mut_ptr(), len) };
    }

    fn copy_out(&mut self, from: &[u8]) {
        let len = from.len().min(MAX_TRANSFER);
        // SAFETY: as in `copy_in`; no request of this session is in flight.
        unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), AT.here() as *mut u8, len) };
        fence(Ordering::Release);
    }

    fn unanswered(&mut self) -> bool {
        core::mem::take(&mut self.late)
    }

    fn unsupported(&self) -> bool {
        self.unsupported
    }
}

impl Driver {
    fn ask(&mut self, message: &Message) -> Option<Message> {
        self.unsupported = false;
        match call(DRIVER, message, 0, clock().saturating_add(PATIENCE_NS)) {
            Ok(answered) => {
                self.unsupported = answered.label == answer::UNSUPPORTED;
                (answered.label == answer::OK).then_some(answered)
            }
            Err(error) => {
                self.late |= error == user::Error::TimedOut;
                None
            }
        }
    }
}

fn run() -> Result<(), &'static str> {
    let buffer = allocate(PAGES).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT.at(PAGES * PAGE)).map_err(|_| "could not map the buffer")?;
    let buffer = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    let mut session = Session::new(Driver { buffer, late: false, unsupported: false })?;
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    println!("usbfat: ready");
    let mut server = Server::new();
    loop {
        // Between requests only: one that does not end is silence, and the
        // root task ends the program for it.
        let _ = signal(ALIVE);
        // No capability is accepted from a sender.
        let incoming = match receive(SENDERS, answer_slot, 0, clock().saturating_add(BEAT_NS)) {
            Ok(incoming) => incoming,
            Err(user::Error::TimedOut) => continue,
            Err(_) => return Err("the report endpoint is gone"),
        };
        if !incoming.message.called() {
            continue;
        }
        let (status, words) = server.handle(
            &mut session,
            incoming.badge,
            incoming.message.label,
            incoming.message.words,
            clock(),
            &mut |line| println!("usbfat: {line}"),
        );
        // A sender that has ended is not there to hear it.
        let _ = reply(answer_slot, &Message::new(status as u32, words));
        if session.changed() {
            return Err("the disk is not the one the session began on");
        }
    }
}

const _: () = assert!(user::mapping::apart(&[&[AT]]));
