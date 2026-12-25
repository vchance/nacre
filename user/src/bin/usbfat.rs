//! Writes reports to a stick (`docs/design-usb.md` stage U8). Only in a write
//! build (the feature `usb-write`).
//!
//! Slot 0 is the disk driver's endpoint, over which this program holds one
//! block session. Slot 1 receives `REPORT` (`nacre_report`): root and programs
//! send a report, and it becomes a new file on the one FAT32 volume that has
//! `NACRE.RPT` in its root. It holds no device and no DMA space.

#![no_std]
#![no_main]

extern crate alloc;

use core::sync::atomic::{fence, Ordering};

use nacre_blk::{answer, info_flag, op};
use nacre_fat::{Device, Fault, MAX_TRANSFER};
use nacre_report::{Disk, Server};
use user::{allocate, call, clock, create_reply, map, println, receive, reply, Message, BUDGET, NEVER};

const DRIVER: u64 = 0;
const SENDERS: u64 = 1;
const AT: usize = 0x4000_b000_0000;
const PAGE: usize = 4096;
/// The session's buffer: one transfer of the FAT code.
const PAGES: usize = MAX_TRANSFER / PAGE;
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(DRIVER);
    user::slots::reserve(SENDERS);
    if let Err(what) = run() {
        println!("usbfat: WRONG, {what}");
    }
}

/// The block session on the disk.
struct Session {
    blocks: u64,
    block: usize,
    /// The driver answers every write with "read only".
    read_only: bool,
    /// The buffer's capability, kept to open the session again.
    buffer: u16,
}

impl Session {
    /// Opens the session, or opens it again, which widens it to the whole disk.
    fn open(&self) -> Result<(), Fault> {
        let open = Message::new(op::OPEN, [PAGES as u64, 0, 0, 0]).with_capabilities(&[self.buffer], false);
        ask(&open).map(drop)
    }
}

impl Device for Session {
    fn block_bytes(&self) -> usize {
        self.block
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let mut at = block;
        for part in into.chunks_mut(MAX_TRANSFER) {
            let count = (part.len() / self.block) as u64;
            ask(&Message::new(op::READ, [at, count, 0, 0]))?;
            fence(Ordering::Acquire);
            // SAFETY: the buffer is `MAX_TRANSFER` bytes mapped at `AT`, which
            // `part` is no longer than; the driver answered, so the device
            // writes it no more.
            unsafe { core::ptr::copy_nonoverlapping(AT as *const u8, part.as_mut_ptr(), part.len()) };
            at += count;
        }
        Ok(())
    }

    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        let mut at = block;
        for part in from.chunks(MAX_TRANSFER) {
            let count = (part.len() / self.block) as u64;
            // SAFETY: as in `read`; no request of this session is in flight.
            unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), AT as *mut u8, part.len()) };
            fence(Ordering::Release);
            ask(&Message::new(op::WRITE, [at, count, 0, 0]))?;
            at += count;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Fault> {
        ask(&Message::new(op::FLUSH, [0; 4])).map(drop)
    }
}

impl Disk for Session {
    fn narrow(&mut self, start: u64, blocks: u64) -> Result<(), Fault> {
        ask(&Message::new(op::DERIVE, [start, blocks, 1, 0])).map(drop)
    }

    fn widen(&mut self) -> Result<(), Fault> {
        self.open()
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

fn ask(message: &Message) -> Result<Message, Fault> {
    match call(DRIVER, message, 0, clock().saturating_add(PATIENCE_NS)) {
        Ok(answered) if answered.label == answer::OK => Ok(answered),
        _ => Err(Fault),
    }
}

fn run() -> Result<(), &'static str> {
    let info = ask(&Message::new(op::INFO, [0; 4])).map_err(|_| "the disk did not answer")?;
    // `nacre_blk::info_words`: the block sizes, the blocks, the largest
    // transfer and the flags.
    let block = (info.words[0] & u64::from(u32::MAX)) as usize;
    let blocks = info.words[1];
    let read_only = info.words[3] & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0;
    if !matches!(block, 512 | 1024 | 2048 | 4096) {
        return Err("the disk's blocks are not ones this program takes");
    }
    let buffer = allocate(PAGES).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT).map_err(|_| "could not map the buffer")?;
    let buffer = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    let mut session = Session { blocks, block, read_only, buffer };
    session.open().map_err(|_| "the disk session did not open")?;
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    println!("usbfat: ready");
    let mut server = Server::new();
    loop {
        // No capability is accepted from a sender.
        let incoming = receive(SENDERS, answer_slot, 0, NEVER).map_err(|_| "the report endpoint is gone")?;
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
    }
}
