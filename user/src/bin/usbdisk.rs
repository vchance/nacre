//! A USB stick as a block device (`docs/design-usb.md`, stage U5): the crate
//! `nacre-usbstor` over a pipe session to `xhci`, served with the block
//! session's copying way in (`blockserve::serve_copying`).
//!
//! It holds no device and no DMA space: a ring of its own, lent to `xhci`
//! with `ATTACH`, two pools that `xhci` lends back, the endpoint of its service
//! and a doorbell
//! (`user::link::usb::disk`). **It reads only**, unless it is of the write
//! build (the feature `stick-writes`): without it the crate is built without its
//! `write` feature, so no write command exists in it, and the service refuses
//! every write.
//!
//! In the write build one client may write, the one whose badge is
//! `nacre_blk::WRITER_BADGE` (`docs/design-usb.md` 7.6); every other has a
//! read-only disk. A write goes to the stick in pieces that were first copied
//! whole out of the client's buffer, each command once. `FLUSH` is answered
//! `OK` only after the stick's `SYNCHRONIZE CACHE` passed. Writes that may be
//! lost end this driver, after the call that found it has been answered.
//!
//! The pool the controller writes is read only after `xhci` has said a transfer
//! is done, and copied before anything in it is judged.
#![no_std]
#![no_main]

use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use nacre_blk::{Info, Mark, ID_BYTES};
use nacre_usb::request::Setup;
use nacre_blk::MAX_TRANSFER;
#[cfg(feature = "stick-writes")]
use nacre_usbstor::{Flushed, FromError, Protect};
use nacre_usbstor::{
    Dir, Disk, Error as DiskError, Pipe, PipeError, CALL_BUDGET_NS, COMMAND_PATIENCE_NS, OVERRUN_NS,
    RECOVERY_RESERVE_NS,
};
use ring::{Bell, Client, Descriptor, Region, Word};
use user::blockserve::{serve_copying, Batch, ClientBuffer, CopyDevice, Ended, Extent, Outcome, Root, Roots};
use user::link::usb::{
    self as link, disk::{ALIVE, BLOCK, DOORBELL, HANG_LATER, REPORT, XHCI}, status, ATTACH, CLEAR, COMPLETE, CONTROL, DONE, GONE_NOW, IN,
    OUT, CLEAR_LEAST_NS, POOL_BYTES, POOL_PAGES, RING_PAGES, SUBMIT,
};
use user::rights::SIGNAL;
use user::{
    allocate, call, clock, create_notification, derive, map, println, range_create, range_info, signal, slots,
    wait_until, Message, BUDGET,
};

user::program!(main);

/// A line for the report of the kernel `usb-report`, which keeps those that
/// begin with `usbr: `; nothing in any other kernel.
macro_rules! report {
    ($($text:tt)*) => {
        if cfg!(feature = "usb-report") {
            println!("usbr: {}", format_args!($($text)*));
        }
    };
}

const PAGE: usize = 4096;
/// Where the ring, the two pools, the bounce buffer and the clients' buffers
/// are mapped.
const RING_AT: Spot = user::spot!(0x5000_0000, 16 << 20);
const IN_AT: Spot = user::spot!(0x5100_0000, 16 << 20);
const OUT_AT: Spot = user::spot!(0x5200_0000, 16 << 20);
const BOUNCE_AT: Spot = user::spot!(0x5300_0000, 16 << 20);
const CLIENT_AT: Spot = user::spot!(0xc000_0000, nacre_blk::MAX_SESSIONS * 2 * nacre_blk::STRIDE);
/// The longest bulk transfer. A client's request may be far longer
/// (`MAX_TRANSFER`, which is what the service says it takes: not every client
/// asks): it is read in pieces of this.
const MOST: usize = 64 * 1024;
/// Where in each pool a control request's data is, past the bulk data.
const CONTROL_AT: usize = MOST;
const _: () = assert!(CONTROL_AT + 4096 <= POOL_BYTES);
/// How long past a request's limit its answer is waited for: `xhci` stops the
/// transfer at the limit. Within what `usbstor` allows a pipe to be late.
const WAIT_MORE_NS: u64 = 900_000_000;
const _: () = assert!(WAIT_MORE_NS < OVERRUN_NS);
/// The longest wait without a word that this program is alive.
const BEAT_NS: u64 = 1_000_000_000;
/// Reads a driver that is to hang (`usb-restart-test`) serves first.
#[cfg(feature = "usb-crash-test")]
const HANG_AFTER: u32 = 20;

/// Says that this program is alive (`link::disk::ALIVE`).
fn alive() {
    let _ = signal(ALIVE);
}

/// How often an idle driver looks whether the stick is there.
const POLL_NS: u64 = 200_000_000;
// All the waits for one client's call share one budget, however many pieces it
// is read in, and that is less than the client waits.
// A clear begun at the budget's end has `CLEAR_LEAST_NS` more.
const _: () = assert!(CALL_BUDGET_NS + CLEAR_LEAST_NS + OVERRUN_NS < nacre_blk::DRIVER_CALL_WAIT_NS);
/// A further extent of a vectored call is begun only with this much of the
/// budget left, so that it has a command's time.
const EXTENT_LEAST_NS: u64 = RECOVERY_RESERVE_NS + COMMAND_PATIENCE_NS;
/// How often a drive with no medium is asked again.
const EMPTY_NS: u64 = 2_000_000_000;
const ATTACH_NS: u64 = 10_000_000_000;
const REPORT_NS: u64 = 10_000_000_000;

struct Doorbell;

impl Bell for Doorbell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        // Only the calls that do not block are used.
        Err(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        signal(DOORBELL).map_err(drop)
    }
}

/// The session: `usbstor`'s pipe.
struct Session {
    client: Client<Doorbell>,
    ring: Region,
    note: u64,
    never: u64,
    bulk_in: u8,
    bulk_out: u8,
    tag: u64,
    /// The session has ended, or a transfer could not be cancelled.
    gone: bool,
}

impl Session {
    /// Takes what `xhci` has posted, without waiting: the answer to `tag`.
    fn taken(&mut self, tag: u64) -> Option<Descriptor> {
        while !self.gone {
            match self.client.try_complete() {
                Ok(Some(d)) if d.opcode == DONE && d.tag == tag => return Some(d),
                Ok(Some(d)) if d.opcode == GONE_NOW => self.gone = true,
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(_) => self.gone = true,
            }
        }
        None
    }

    /// Whether the session has ended, as far as the ring says now.
    fn departed(&mut self) -> bool {
        // No request is out: tag 0 is none.
        let _ = self.taken(0);
        self.gone
    }

    /// Submits `d` and waits for its answer: the bytes moved, or why not.
    fn run(&mut self, mut d: Descriptor, limit: u64) -> Result<usize, PipeError> {
        if self.departed() {
            return Err(PipeError::Gone);
        }
        self.tag += 1;
        d.tag = self.tag;
        let deadline = clock().saturating_add(limit).saturating_add(WAIT_MORE_NS);
        if !matches!(self.client.try_submit(&d), Ok(true)) {
            self.gone = true;
            return Err(PipeError::Gone);
        }
        let done = loop {
            if let Some(done) = self.taken(d.tag) {
                break done;
            }
            // Say that a signal is wanted, look once more, then sleep.
            let _ = self.ring.store_at(Word::ClientWake.offset(), 1, Relaxed);
            fence(SeqCst);
            if let Some(done) = self.taken(d.tag) {
                break done;
            }
            if self.gone || clock() >= deadline {
                self.gone = true;
                return Err(PipeError::Gone);
            }
            alive();
            let _ = wait_until(self.note, u64::MAX, deadline.min(clock().saturating_add(BEAT_NS)));
        };
        let moved = (done.length as usize).min(d.length as usize);
        match done.flags {
            status::OK => Ok(moved),
            status::STALL => Err(PipeError::Stall { moved }),
            status::HALTED => Err(PipeError::Stall { moved: 0 }),
            status::BABBLE => Err(PipeError::Babble),
            status::TIMEOUT => Err(PipeError::Timeout),
            status::TRANSACTION | status::FAILED | status::CANCELLED | status::BUSY => Err(PipeError::Transaction),
            _ => {
                self.gone = true;
                Err(PipeError::Gone)
            }
        }
    }
}

/// Copies `length` bytes of the pool the controller writes to `to`, after the
/// transfer's `DONE`.
fn from_pool(at: usize, to: &mut [u8]) {
    assert!(at + to.len() <= POOL_BYTES);
    // SAFETY: the pool is mapped at `IN_AT` for this program's whole life,
    // `POOL_BYTES` long, and `to` is its own memory, apart from it. The
    // controller does not write this range once `xhci` has answered; a
    // controller that does anyway changes only what is copied.
    unsafe { core::ptr::copy_nonoverlapping((IN_AT.here() + at) as *const u8, to.as_mut_ptr(), to.len()) }
}

fn to_pool(at: usize, from: &[u8]) {
    assert!(at + from.len() <= POOL_BYTES);
    // SAFETY: as in `from_pool`, the pool at `OUT_AT`, which no one writes but
    // this program.
    unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), (OUT_AT.here() + at) as *mut u8, from.len()) }
}

impl Pipe for Session {
    fn control(&mut self, setup: [u8; 8], data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let asked = Setup::from_bytes(setup);
        let length = usize::from(asked.length);
        if length > data.len() || length > POOL_BYTES - CONTROL_AT {
            return Err(PipeError::Transaction);
        }
        if !asked.is_in() {
            to_pool(CONTROL_AT, &data[..length]);
        }
        let moved = self.run(
            Descriptor {
                opcode: CONTROL,
                pool: u32::from(!asked.is_in()),
                offset: CONTROL_AT as u64,
                length: length as u32,
                inline: [u64::from_le_bytes(setup), timeout_ns, 0, 0],
                ..Descriptor::default()
            },
            timeout_ns,
        )?;
        if asked.is_in() {
            from_pool(CONTROL_AT, &mut data[..moved]);
        }
        Ok(moved)
    }

    fn bulk_in(&mut self, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let d = Descriptor {
            opcode: IN,
            length: data.len().min(MOST) as u32,
            // Never 0, which would be no limit.
            inline: [u64::from(self.bulk_in), timeout_ns.max(1), 0, 0],
            ..Descriptor::default()
        };
        let result = self.run(d, timeout_ns);
        if let Ok(moved) | Err(PipeError::Stall { moved }) = result {
            from_pool(0, &mut data[..moved]);
        }
        result
    }

    fn bulk_out(&mut self, data: &[u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let length = data.len().min(MOST);
        to_pool(0, &data[..length]);
        let d = Descriptor {
            opcode: OUT,
            pool: 1,
            length: length as u32,
            inline: [u64::from(self.bulk_out), timeout_ns, 0, 0],
            ..Descriptor::default()
        };
        self.run(d, timeout_ns)
    }

    fn clear_halt(&mut self, dir: Dir, timeout_ns: u64) -> Result<(), PipeError> {
        let endpoint = match dir {
            Dir::In => self.bulk_in,
            Dir::Out => self.bulk_out,
        };
        // As long as `xhci` gives it.
        let limit = timeout_ns.max(CLEAR_LEAST_NS);
        let d = Descriptor { opcode: CLEAR, inline: [u64::from(endpoint), limit, 0, 0], ..Descriptor::default() };
        self.run(d, limit).map(drop)
    }

    fn max_transfer(&self) -> usize {
        MOST
    }

    fn now_ns(&mut self) -> u64 {
        clock()
    }

    fn sleep_ns(&mut self, ns: u64) {
        let until = clock().saturating_add(ns);
        while clock() < until {
            alive();
            let _ = wait_until(self.never, u64::MAX, until.min(clock().saturating_add(BEAT_NS)));
        }
    }
}

/// The block service's device.
struct Stick {
    disk: Disk<Session>,
    block_size: u32,
    /// A call used up its time and the disk was given up: this program ends,
    /// so that another starts from a reset.
    given_up: bool,
    /// The stick was given a write or a flush that it did not report as done, or
    /// may have lost writes that it did (`CopyDevice::doubts`): how often.
    #[cfg(feature = "stick-writes")]
    doubts: u64,
    /// Reads until this driver hangs, for the test; `None`: never.
    #[cfg(feature = "usb-crash-test")]
    hang_in: Option<u32>,
}

fn outcome(error: DiskError) -> Outcome {
    match error {
        DiskError::Removed | DiskError::Changed | DiskError::NoMedium | DiskError::Failed | DiskError::NotStarted => {
            Outcome::Gone
        }
        DiskError::WriteProtected => Outcome::ReadOnly,
        DiskError::BadBuffer | DiskError::Pipe => Outcome::Invalid,
        // `OutOfRange` too: the request was admitted inside the capacity the
        // stick gave, so it is the stick that fails it.
        _ => Outcome::Medium,
    }
}

impl Stick {
    /// Blocks `block` on into the client's buffer at `offset`, for a call that
    /// must be answered by `deadline`.
    fn copy(&mut self, buffer: &mut ClientBuffer, offset: u64, mut block: u64, bytes: u32, deadline: u64) -> Outcome {
        #[cfg(feature = "usb-crash-test")]
        if let Some(left) = &mut self.hang_in {
            if *left == 0 {
                println!("usbdisk: hanging, as the test asks");
                loop {
                    let _ = wait_until(self.disk.pipe().never, u64::MAX, u64::MAX);
                }
            }
            *left -= 1;
        }
        let mut done = 0;
        while done < bytes as usize {
            alive();
            let length = (bytes as usize - done).min(MOST);
            // SAFETY: `BOUNCE_AT` is `MOST` bytes of this program's own memory,
            // mapped for its whole life and borrowed only here.
            let bounce = unsafe { core::slice::from_raw_parts_mut(BOUNCE_AT.here() as *mut u8, length) };
            let left = deadline.saturating_sub(clock());
            let read = self.disk.read_within(block, bounce, left);
            // A reset that a read needed can lose writes that no flush has
            // confirmed. What the read brought may then be the old data.
            #[cfg(feature = "stick-writes")]
            if self.note_lost() {
                return Outcome::Gone;
            }
            if let Err(error) = read {
                // The call's budget is used up: `TIMEOUT`, after which, as the
                // block session has it, the disk is gone.
                if error == DiskError::TimedOut && deadline.saturating_sub(clock()) <= RECOVERY_RESERVE_NS {
                    println!("usbdisk: a client's call used up its time; the disk is given up");
                    self.given_up = true;
                    return Outcome::Dead;
                }
                // Passing trouble is not told as a block that does not read.
                return match outcome(error) {
                    Outcome::Medium if !error.unread() => Outcome::Failed,
                    other => other,
                };
            }
            // SAFETY: the bytes just read, this program's own.
            if unsafe { buffer.copy_out(offset + done as u64, bounce.as_ptr(), length) }.is_err() {
                // The loop answers `GONE` for a lost buffer whatever is said.
                return Outcome::Invalid;
            }
            done += length;
            block += (length / self.block_size as usize) as u64;
        }
        Outcome::Ok
    }
}

#[cfg(feature = "stick-writes")]
impl Stick {
    /// `bytes` of the client's buffer at `offset` to blocks `block` on, for a
    /// call that must be answered by `deadline`. No piece is sent twice.
    fn put(&mut self, buffer: &mut ClientBuffer, offset: u64, block: u64, bytes: u32, deadline: u64) -> Outcome {
        // SAFETY: as in `copy`.
        let bounce = unsafe { core::slice::from_raw_parts_mut(BOUNCE_AT.here() as *mut u8, MOST) };
        let wrote = self.disk.write_from(block, bytes as usize, bounce, deadline, |at, piece| {
            alive();
            // SAFETY: `piece` is of the bounce buffer, this program's own.
            unsafe { buffer.copy_in(offset + at as u64, piece.as_mut_ptr(), piece.len()) }.is_ok()
        });
        // Some of these errors come before anything was sent: they count too.
        self.doubts += u64::from(matches!(wrote, Err(FromError::Write(_))));
        self.note_lost();
        match wrote {
            Ok(()) => Outcome::Ok,
            // The loop answers `GONE` for a lost buffer whatever is said.
            Err(FromError::Source { .. }) => Outcome::Invalid,
            // The call's time ran out before the write was whole: as a read
            // that used it up.
            Err(FromError::Write(e))
                if e.error == DiskError::TimedOut && deadline.saturating_sub(clock()) < EXTENT_LEAST_NS =>
            {
                println!("usbdisk: a client's call used up its time; the disk is given up");
                self.given_up = true;
                Outcome::Dead
            }
            Err(FromError::Write(e)) => outcome(e.error),
        }
    }

    /// Whether this is when the disk is given up for its writes: ones that
    /// were answered `OK`, or whose end is not known, may not be on the
    /// stick, or the transport failed under a `WRITE`. This driver serves the
    /// stick no further: the call in hand is answered, and then every session
    /// ends.
    fn note_lost(&mut self) -> bool {
        if self.given_up {
            return false;
        }
        if self.disk.lost_writes() {
            println!("usbdisk: writes may be lost; the disk is given up");
        } else if self.disk.write_broke() {
            println!("usbdisk: the transport failed under a write; the disk is given up");
        } else {
            return false;
        }
        self.given_up = true;
        self.doubts += 1;
        true
    }
}

impl CopyDevice for Stick {
    fn read(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        self.copy(buffer, 0, block, bytes, clock().saturating_add(CALL_BUDGET_NS))
    }

    #[cfg(not(feature = "stick-writes"))]
    fn write(&mut self, _buffer: &mut ClientBuffer, _block: u64, _bytes: u32) -> Outcome {
        Outcome::ReadOnly
    }

    #[cfg(not(feature = "stick-writes"))]
    fn flush(&mut self) -> Outcome {
        Outcome::Unsupported
    }

    #[cfg(feature = "stick-writes")]
    fn write(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        self.put(buffer, 0, block, bytes, clock().saturating_add(CALL_BUDGET_NS))
    }

    /// `OK` only for a `SYNCHRONIZE CACHE` that passed: a stick without it,
    /// or one that failed it, gets an error.
    #[cfg(feature = "stick-writes")]
    fn flush(&mut self) -> Outcome {
        let done = match self.disk.flush() {
            Ok(Flushed::Done) => Outcome::Ok,
            Ok(Flushed::Unsupported) => Outcome::Unsupported,
            Err(error) => outcome(error),
        };
        self.doubts += u64::from(done != Outcome::Ok);
        self.note_lost();
        done
    }

    #[cfg(all(feature = "stick-writes", not(feature = "pearl-writes")))]
    fn may_write(&self, badge: u64) -> bool {
        badge == nacre_blk::WRITER_BADGE
    }

    /// In the build of the Pearl stick's own writes (`docs/design-pearl-sticks.md` 7.1): the stick's file service, inside its pin and where the
    /// pin says so; the whole-disk writer does not exist here.
    #[cfg(feature = "pearl-writes")]
    fn may_write(&self, badge: u64) -> bool {
        nacre_blk::pearl_may_write(badge)
    }

    fn many(&mut self, buffer: &mut ClientBuffer, write: bool, extents: &[Extent]) -> Batch {
        let deadline = clock().saturating_add(CALL_BUDGET_NS);
        for (index, e) in extents.iter().enumerate() {
            #[cfg(not(feature = "stick-writes"))]
            if write {
                return Batch::Failed(index, Outcome::ReadOnly);
            }
            if index > 0 && deadline.saturating_sub(clock()) < EXTENT_LEAST_NS {
                return Batch::Stopped(index);
            }
            #[cfg(feature = "stick-writes")]
            let outcome = if write {
                self.put(buffer, e.offset, e.block, e.bytes, deadline)
            } else {
                self.copy(buffer, e.offset, e.block, e.bytes, deadline)
            };
            #[cfg(not(feature = "stick-writes"))]
            let outcome = self.copy(buffer, e.offset, e.block, e.bytes, deadline);
            if outcome != Outcome::Ok {
                return Batch::Failed(index, outcome);
            }
        }
        Batch::Done
    }

    #[cfg(feature = "stick-writes")]
    fn doubts(&self) -> u64 {
        self.doubts
    }

    /// This build has no write command, and sends no flush.
    #[cfg(not(feature = "stick-writes"))]
    fn doubts(&self) -> u64 {
        0
    }

    fn poll_ns(&self) -> Option<u64> {
        Some(POLL_NS)
    }

    fn departed(&mut self) -> bool {
        alive();
        self.given_up || self.disk.pipe().departed() || self.disk.info().is_none()
    }
}

fn main(argument: usize) {
    for slot in [BLOCK, XHCI, DOORBELL, REPORT, ALIVE] {
        slots::reserve(slot);
    }
    match run(argument as u8, argument as u64 & HANG_LATER != 0) {
        Ok(Ended::Gone) => println!("usbdisk: the stick is gone"),
        Ok(Ended::ShutDown) => println!("usbdisk: stopped"),
        Err(Stop::Again) => {
            report(link::disk::AGAIN, [0; 4]);
        }
        Err(Stop::Failed(what)) => {
            println!("usbdisk: {what}");
            report!("the stick's driver gave up: {what}");
            report(link::disk::FAILED, [0; 4]);
        }
    }
}

fn report(label: u32, words: [u64; 4]) {
    let _ = call(REPORT, &Message::new(label, words), 0, clock().saturating_add(REPORT_NS));
}

enum Stop {
    Again,
    Failed(&'static str),
}

/// `pages` pages of this program's budget, mapped at `at`: the capability.
fn memory(pages: usize, at: Spot) -> Result<u64, Stop> {
    let memory = allocate(pages).map_err(|_| Stop::Failed("no memory"))?;
    map(memory, at.at(pages * PAGE)).map_err(|_| Stop::Failed("could not map its memory"))?;
    Ok(memory)
}

/// Lays the ring out and attaches it: the session.
fn attach() -> Result<Session, Stop> {
    let ring = memory(RING_PAGES, RING_AT)?;
    let note = create_notification(BUDGET).map_err(|_| Stop::Failed("no notification"))?;
    let never = create_notification(BUDGET).map_err(|_| Stop::Failed("no notification"))?;
    let wake = derive(note, SIGNAL, 1).map_err(|_| Stop::Failed("no signal"))?;
    // SAFETY: the ring's pages, mapped writable above for this program's whole
    // life and shared only with `xhci`, which the ring crate treats as hostile.
    let region = unsafe { Region::new(RING_AT.here() as *mut u8, RING_PAGES * PAGE) }.map_err(|_| Stop::Failed("no ring"))?;
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| Stop::Failed("the ring could not be laid out"))?;
    let message = Message::new(ATTACH, [RING_PAGES as u64, POOL_PAGES as u64, POOL_PAGES as u64, 0])
        .with_capabilities(&[ring as u16, wake as u16], false);
    signal(DOORBELL).map_err(|_| Stop::Failed("could not ring xhci"))?;
    let answer = call(XHCI, &message, 2, clock().saturating_add(ATTACH_NS))
        .map_err(|_| Stop::Failed("xhci does not answer"))?;
    match answer.label {
        link::OK => {}
        // `FULL`: no memory for the pools yet.
        link::AGAIN | link::FULL => return Err(Stop::Again),
        _ => return Err(Stop::Failed("xhci refused the session")),
    }
    // The pools are `xhci`'s memory, lent with the answer.
    for (slot, at) in answer.slots.into_iter().zip([IN_AT.at(POOL_PAGES * PAGE), OUT_AT.at(POOL_PAGES * PAGE)]) {
        map(u64::from(slot), at).map_err(|_| Stop::Failed("could not map a pool"))?;
    }
    let what = answer.words[0];
    let client = Client::attach(region, Doorbell, 0).map_err(|_| Stop::Failed("the ring is not a ring"))?;
    Ok(Session {
        client,
        ring: region,
        note,
        never,
        bulk_in: (what >> 8) as u8,
        bulk_out: (what >> 16) as u8,
        tag: 0,
        gone: false,
    })
}

fn run(interface: u8, hang: bool) -> Result<Ended, Stop> {
    let session = attach()?;
    memory(MOST / PAGE, BOUNCE_AT)?;
    let mut disk = Disk::new(session, interface);
    let mut empty = false;
    let info = loop {
        match disk.start() {
            Ok(info) => break info,
            // An empty drive is not a fault: this driver stays and asks again,
            // so that a card put in is seen.
            Err(DiskError::NoMedium) => {
                if !empty {
                    empty = true;
                    println!("usbdisk: no medium; asking again every {} s", EMPTY_NS / 1_000_000_000);
                    report(link::disk::EMPTY, [0; 4]);
                }
                disk.pipe().sleep_ns(EMPTY_NS);
                if disk.pipe().departed() {
                    return Ok(Ended::Gone);
                }
            }
            Err(error) => {
                println!("usbdisk: the stick did not start: {error:?}");
                report!("the stick did not start: {error:?}");
                return Err(Stop::Failed("no disk"));
            }
        }
    };
    let root = range_create(BUDGET, 0, info.blocks, 0).map_err(|_| Stop::Failed("no range"))?;
    let origin = range_info(root).map_err(|_| Stop::Failed("the range could not be read"))?.origin;
    // What a client that may write is served; in the read-only build, every
    // client.
    #[cfg(not(feature = "stick-writes"))]
    let (read_only, how) = (true, "read only");
    #[cfg(feature = "stick-writes")]
    let (read_only, how) = match info.protect {
        Protect::Yes => (true, "write protected"),
        Protect::No | Protect::Unknown => (false, "one client may write"),
    };
    let served = Info {
        logical: info.block_size,
        physical: info.block_size,
        blocks: info.blocks,
        max_transfer: MAX_TRANSFER,
        depth: 1,
        // `flush`: a `FLUSH` is taken and asked of the stick, which may have
        // none: the answer says.
        volatile_cache: !read_only,
        flush: !read_only,
        fua: false,
        read_only,
        writes_refused: read_only,
        mark: Mark::Confined,
        identity: [0; ID_BYTES],
    };
    #[cfg(feature = "pearl-writes")]
    let roots = {
        // The whole stick's root reads only, and no range derived from it takes writes. A second root over the stick is what a writable
        // range is derived from, and only the root task can ask for one (`RANGE`); a session's pin narrows it to the Pearl partition.
        let mut roots = Roots { read: Root { slot: root, origin, start: 0, blocks: info.blocks }, write: None };
        if !read_only {
            let wroot = range_create(BUDGET, 0, info.blocks, 1).map_err(|_| Stop::Failed("no writable range"))?;
            let worigin = range_info(wroot).map_err(|_| Stop::Failed("the writable range could not be read"))?.origin;
            roots.write = Some(Root { slot: wroot, origin: worigin, start: 0, blocks: info.blocks });
        }
        roots
    };
    #[cfg(not(feature = "pearl-writes"))]
    let roots = Roots { read: Root { slot: root, origin, start: 0, blocks: info.blocks }, write: None };
    println!("usbdisk: {} blocks of {} bytes, {how}", info.blocks, info.block_size);
    #[cfg(feature = "pearl-writes")]
    println!("nacre-pearl: writes inside an existing pool only;");
    report(link::disk::READY, [info.blocks, u64::from(info.block_size), 0, 0]);
    let _ = hang;
    let mut stick = Stick {
        disk,
        block_size: info.block_size,
        given_up: false,
        #[cfg(feature = "stick-writes")]
        doubts: 0,
        #[cfg(feature = "usb-crash-test")]
        hang_in: hang.then_some(HANG_AFTER),
    };
    serve_copying(&mut stick, BLOCK, CLIENT_AT, served, roots).map_err(Stop::Failed)
}

const _: () = assert!(user::mapping::apart(&[
    &[RING_AT, IN_AT, OUT_AT, BOUNCE_AT, CLIENT_AT],
]));
