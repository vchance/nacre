//! The file service of stage F3, on a pool in memory, and the programs that
//! test it (`docs/filesystem-service.md`). One image for the three, because
//! every image is a slot of the root task's and it has few to spare
//! (`abi::boot::MAX_IMAGES`); the argument says which:
//!
//! * 0, the service: makes a pool on memory of its own, and answers calls
//!   on the endpoint in slot 0. The logic is the crate `nacre-files`, which
//!   runs under `cargo test`; this is the part that cannot: the calls, the
//!   sessions' buffers and the clock.
//! * 1, the test: every request a client can make, the owner's rules as a
//!   client sees them, and the limits.
//! * 2, a client that is ended in the middle of a transaction.
//! * 3, a client that fills every session and exits between requests.
#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Addr;
use user::mapping::Spot;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nacre_files::attach::{self, Attachment, Caller, Verdict};
use nacre_files::open::{self, Opened};
use nacre_files::proto::{self, BUFFER, SESSIONS, kind, mark, op, status};
use nacre_files::service::group::{self, Replies, Submitted};
use nacre_files::service::{Clock, Config, Interrupted, Joined, Separated, Service, said_of};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::{FormatOptions, Fs, Retention};
use user::files::{Error as Refused, Session, wiring};
use user::rights::{GRANT, READ, SEND, WRITE};
use user::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, create_endpoint, create_notification, create_reply, delete,
    derive, guarded, map, println, receive, reply, revoke, send, slots, time, wait_until,
};

user::program!(main);

/// The service does not group durable commits (`wiring::UNGROUPED`).
static UNGROUPED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The service is on a whole-disk session on purpose (`wiring::WHOLE_DISK`): a test path, never `full`.
static WHOLE_DISK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Test only, in `full-crash`: set by a write of bytes that begin `END.ANS!`, which this program answers and then ends
/// (the client's next copy into the buffer meets memory that the revoke has taken away).
#[cfg(feature = "usb-crash-test")]
static END_AFTER_ANSWER: AtomicBool = AtomicBool::new(false);
/// The same: where this program ends in a `JOIN` (`nacre_supervise::off::Fault`), as the root task said with it.
#[cfg(feature = "usb-crash-test")]
static JOIN_ENDS: AtomicU64 = AtomicU64::new(0);

fn main(argument: usize) {
    // What the root task put in the table, before the library hands the
    // slots to anything else.
    slots::reserve(wiring::SERVICE);
    slots::reserve(wiring::CLOCK);
    let instance = (argument >> wiring::ROLE_BITS) as u32;
    let others = wiring::others(argument);
    UNGROUPED.store(argument as u64 & wiring::UNGROUPED != 0, Ordering::Relaxed);
    WHOLE_DISK.store(argument as u64 & wiring::WHOLE_DISK != 0, Ordering::Relaxed);
    match argument & ((1 << wiring::ROLE_BITS) - 1) {
        wiring::ROLE_SERVICE => {
            let error = serve(instance);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_DISK_SERVICE => {
            reserve_parts(others);
            slots::reserve(wiring::BOOT_ID);
            let error = serve_disk(instance, others);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_DISK_RANGE => {
            reserve_parts(others);
            slots::reserve(wiring::SERVING);
            slots::reserve(wiring::BOOT_ID);
            #[cfg(feature = "usb-crash-test")]
            slots::reserve(wiring::END_DRIVER);
            let error = serve_disk_range(instance, others);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_DISK_STICK => {
            slots::reserve(DISK);
            slots::reserve(RANGE);
            slots::reserve(wiring::ALIVE);
            BEATING.store(true, Ordering::Relaxed);
            let error = serve_stick(instance);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_NOTE => match note(argument) {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the data partition client failed: {error:?}"),
        },
        wiring::ROLE_RESTART => match restart_churn(argument) {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the restart client failed: {error}"),
        },
        wiring::ROLE_STALE => match stale_session(argument) {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the stale-session client failed: {error}"),
        },
        wiring::ROLE_READER => match reader() {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the reader failed: {error}"),
        },
        wiring::ROLE_REREAD => match reread() {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the second start failed: {error:?}"),
        },
        wiring::ROLE_BENCH => match bench() {
            Ok(()) => println!("bench: done"),
            Err(error) => println!("bench: WRONG, {error}"),
        },
        wiring::ROLE_BENCH_REOPEN => match bench_reopen() {
            Ok(()) => {}
            Err(error) => println!("bench: WRONG, the reopened pool: {error}"),
        },
        wiring::ROLE_TEST => match test() {
            Ok(()) => println!("filetest: done"),
            Err(error) => println!("filetest: WRONG, a request failed: {error:?}"),
        },
        wiring::ROLE_GREEDY => match greedy() {
            Ok(()) => {}
            Err(error) => println!("filegreedy: WRONG, {error:?}"),
        },
        wiring::ROLE_BETWEEN => match between() {
            Ok(()) => println!("filetest: filled every session and ended between requests"),
            Err(error) => println!("filetest: WRONG, the client that exits between requests failed: {error:?}"),
        },
        _ => {
            let error = victim();
            println!("filetest: WRONG, the client to be ended went on: {error:?}");
        }
    }
}

// ---- the service ----

/// Blocks of the pool: 4 MiB.
const POOL_BLOCKS: u64 = 1024;
/// Where the pool's memory is mapped, and the sessions' buffers after it,
/// a megabyte of addresses each.
const POOL_AT: Spot = user::spot!(0xd000_0000, 256 << 20);
const BUFFERS_AT: Spot = user::spot!(0xe000_0000, 256 << 20);
const BUFFER_SPAN: usize = 1 << 20;
const PAGE: usize = 4096;
/// What the service's heap is given at the start: the pool's nodes in
/// memory, what is committed and not yet written, and the sessions' state.
const HEAP_BYTES: usize = 12 << 20;
/// A stick's Pearl partition gets less: its budget is 2,048 pages, and the pool is read only.
const STICK_HEAP_BYTES: usize = 4 << 20;
/// Set in the service on a stick: it signals the root task that it is alive ([`beat`]).
static BEATING: AtomicBool = AtomicBool::new(false);
/// When it last did, on the clock.
static BEAT_AT: AtomicU64 = AtomicU64::new(0);
/// How often at most, and the longest a wait goes on without one.
const BEAT_NS: u64 = 1_000_000_000;

/// Tells the root task, in the service on a stick, that it is alive: at most once a second, and from every disk
/// call, so that the opening of a large pool and a long request are not silence.
fn beat() {
    if !BEATING.load(Ordering::Relaxed) {
        return;
    }
    let now = clock();
    if now.saturating_sub(BEAT_AT.load(Ordering::Relaxed)) >= BEAT_NS {
        BEAT_AT.store(now, Ordering::Relaxed);
        let _ = user::signal(wiring::ALIVE);
    }
}

/// The test build's wait before one request: the service hangs for much longer
/// than the 10 s the shell of that build waits.
#[cfg(feature = "desk-test")]
fn stall() {
    if let Ok(never) = user::create_notification(BUDGET) {
        let _ = user::wait_until(never, 0, clock().saturating_add(40_000_000_000));
        let _ = delete(never);
    }
}

static ZEROS: [u8; BUFFER] = [0; BUFFER];

/// The pool's device: memory this program allocated and mapped, which
/// nothing else has a capability to. A copy names the same memory.
#[derive(Clone, Copy)]
struct RamDevice {
    base: usize,
    blocks: u64,
}

impl RamDevice {
    fn at(&self, block: u64, length: usize) -> Result<usize, DeviceError> {
        let whole = length % BLOCK == 0;
        let end = block.checked_add((length / BLOCK) as u64);
        match end {
            Some(end) if whole && end <= self.blocks => Ok(self.base + block as usize * BLOCK),
            _ => Err(DeviceError::Range),
        }
    }
}

impl BlockDevice for RamDevice {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            blocks: self.blocks,
            atomic_bytes: BLOCK as u32,
            volatile_cache: false,
            flush: true,
            fua: true,
            read_only: false,
        }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let from = self.at(block, buffer.len())?;
        // SAFETY: `at` keeps the range inside the pool's memory, which is
        // mapped for as long as the program runs and is reached only here.
        unsafe { core::ptr::copy_nonoverlapping(from as *const u8, buffer.as_mut_ptr(), buffer.len()) };
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        let to = self.at(block, data.len())?;
        // SAFETY: as in `read`.
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), to as *mut u8, data.len()) };
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

/// The data partition. One filesystem block is eight 512-byte sectors.
/// Slot [`DISK`] is the block driver, which every transfer calls and which
/// holds this program's session: the first start's (`docs/design-storage-perf.md`
/// S2) is badged `nacre_blk::FIRST_FILES_BADGE`, a supervised instance's
/// `client_badge`. Slot [`RANGE`] is the partition's kernel range when the root
/// task lent it; in the first start slot [`STORE`] is the storage manager,
/// badged for that partition, which says what the partition is (`INFO`) and
/// hands the range over (`HANDOFF`), and is on no data path. Every transfer
/// presents the range.
const DISK: u64 = 2;
/// The data partition's range, when the root task lent it.
const RANGE: u64 = 3;
/// In the first start, the storage manager's endpoint for the data partition.
const STORE: u64 = 3;
const DISK_AT: Spot = user::spot!(0xb000_0000, 64 << 20);
/// Where the page with the boot identifier is read.
const BOOT_ID_AT: Spot = user::spot!(0xb800_0000, 4096);
/// The pages of the buffer the disk is read and written through: as many
/// filesystem blocks go in one request. One block a request made the check
/// that a partition is blank, which reads all of it, take thousands of calls.
const DISK_PAGES: u64 = nacre_blk::SESSION_PAGES;
/// Longer than the storage manager's own wait on the driver, which is longer
/// than the driver's longest (`nacre_blk::STORE_CALL_WAIT_NS`).
const DISK_WAIT: u64 = nacre_blk::STORE_CALL_WAIT_NS;

/// Something was written since the last flush that was done, or may have been. A
/// flush covers the whole drive, so of the parts of one volume the first that is
/// asked does it for all (`docs/design-strands.md` 7.1). One thread, no races.
static UNFLUSHED: AtomicBool = AtomicBool::new(true);

/// From one part's session buffer to the next. Between them nothing is mapped.
const PART_SPAN: usize = 2 << 20;
const _: () = assert!(DISK_PAGES as usize * PAGE <= PART_SPAN / 2 && nacre_fs::format::PARTS_MOST * PART_SPAN <= 64 << 20);
const _: () = assert!(RANGE == STORE && wiring::PARTS_MOST == nacre_fs::format::PARTS_MOST);

/// Part `part`'s two slots: its own capability for the driver, and its range or,
/// in the first start, its endpoint at the storage manager.
fn part_slots(part: usize) -> (u64, u64) {
    match part {
        0 => (DISK, RANGE),
        n => wiring::part_slots(n),
    }
}

/// Keeps the library off the slots of the first partition and of `others` more.
fn reserve_parts(others: usize) {
    for (driver, range) in (0..=others).map(part_slots) {
        slots::reserve(driver);
        slots::reserve(range);
    }
}

/// One part of the volume: a partition of the drive, with a session of its own at
/// the driver that is bound to it alone.
#[derive(Clone, Copy)]
struct DiskDevice {
    /// The slot of its own capability for the driver.
    driver: u64,
    /// Where its session buffer is mapped.
    at: usize,
    factor: u64,
    fs_blocks: u64,
    /// Copied into each transfer: the driver checks the bounds against it.
    range: Option<u64>,
    /// The storage manager said this is the disk's one partition of the Nacre
    /// pool type. Set in the first start only: the driver never says, and never
    /// formats.
    nacre: bool,
    /// What the driver said of the disk, and the range of the partition.
    volatile_cache: bool,
    flush: bool,
    read_only: bool,
    /// The slot of the session buffer, kept so that a new driver can be given
    /// it again (`docs/restart-w2.md`).
    buffer: u16,
    /// A supervisor may replace the driver under this device: a call that
    /// says the driver instance is gone makes the service wait for a new one
    /// instead of failing the pool.
    rewirable: bool,
    /// The first block of the range in the partition, as the first range had
    /// it: a new range must start where it did (`attach::may_rewire`).
    start: u64,
}

/// The driver instance this program was served by has gone (set by a call
/// that says so, `nacre_blk::instance_lost`, on a rewirable device; cleared
/// when a new driver is joined). One thread, no races.
static DRIVER_LOST: AtomicBool = AtomicBool::new(false);
/// While a `REWIRE` is being served: the moment every call it makes gives up
/// (0: none).
static WORK_UNTIL: AtomicU64 = AtomicU64::new(0);

impl DiskDevice {
    /// The first start: the storage manager says what the partition is
    /// (`INFO`, which is where the Nacre pool type is known: before the
    /// handoff), then hands its range over, and the driver serves the data.
    /// The storage manager is not called again.
    fn open_first(part: usize) -> Result<Self, Error> {
        let (_, store) = part_slots(part);
        let wait = clock().saturating_add(DISK_WAIT);
        let info = match call(store, &Message::new(nacre_blk::op::INFO, [0; 4]), 0, wait) {
            Ok(answer) if answer.label == nacre_blk::answer::OK => answer,
            Ok(_) => return Err(Error::Invalid),
            Err(error) => return Err(error),
        };
        let nacre = info.words[3] & nacre_store::INFO_NACRE != 0;
        let handed = match call(store, &Message::new(nacre_blk::op::HANDOFF, [0; 4]), 1, wait) {
            Ok(answer) if answer.label == nacre_blk::answer::OK && answer.slots[0] != user::NO_SLOT => answer,
            Ok(_) => return Err(Error::Invalid),
            Err(error) => return Err(error),
        };
        let range = u64::from(handed.slots[0]);
        // The flag is about the partition INFO described: it must be the one the
        // range covers before the flag lets this program format it.
        let view = user::range_info(range);
        if !view.is_ok_and(|v| nacre_store::describes(info.words[0], info.words[2], v.blocks, v.start)) {
            println!("files: WRONG, the storage manager's description of the partition is not the range it handed over");
            let _ = delete(range);
            return Err(Error::Invalid);
        }
        let mut device = match Self::open_on(part, range) {
            Ok(device) => device,
            Err(error) => {
                let _ = delete(range);
                return Err(error);
            }
        };
        device.nacre = nacre;
        Ok(device)
    }

    /// The storage manager has ended. The driver serves this partition's range.
    fn open_range(part: usize) -> Result<Self, Error> {
        let mut device = Self::open_on(part, part_slots(part).1)?;
        // Only a supervised instance can be put on a new driver.
        device.rewirable = true;
        Ok(device)
    }

    /// The driver serves the range of part `part`, which is in slot `range`.
    fn open_on(part: usize, range: u64) -> Result<Self, Error> {
        Self::open_at(part, part_slots(part).0, range)
    }

    /// The same through the capability in slot `driver`, with the session buffer
    /// in place `place` of those there are for the parts.
    fn open_at(place: usize, driver: u64, range: u64) -> Result<Self, Error> {
        let view = user::range_info(range)?;
        if view.blocks == 0 {
            return Err(Error::Invalid);
        }
        let info = disk_call(driver, &Message::new(nacre_blk::op::INFO, [0; 4]), None)?;
        let logical = info.words[0] & 0xffff_ffff;
        let mut device = Self::opened(place, driver, logical, view.blocks, Some(range), info.words[3])?;
        device.start = view.start;
        device.read_only |= !view.write;
        if let Err(error) = device.only_its_own(view, info.words[1]) {
            // The buffer, and its mapping with it.
            let _ = delete(u64::from(device.buffer));
            return Err(error);
        }
        Ok(device)
    }

    /// The driver refuses this session all but its partition, `view`. `total` is
    /// the disk's blocks.
    fn only_its_own(&self, view: user::RangeInfo, total: u64) -> Result<(), Error> {
        // The first block the range does not cover. The driver refuses it.
        match disk_call(self.driver, &Message::new(nacre_blk::op::READ, [view.blocks, 1, 0, 0]), self.range) {
            Err(Error::Invalid) => {}
            _ => {
                println!("files: WRONG, a block past the data partition was served");
                return Err(Error::Invalid);
            }
        }
        if !check_bound(self.driver, total, view.start, view.blocks, "") {
            return Err(Error::Invalid);
        }
        println!("files: a block past the data partition was refused");
        Ok(())
    }

    /// `flags` is word 3 of the `INFO` answer (`nacre_blk::info_flag`).
    fn opened(place: usize, driver: u64, logical: u64, blocks: u64, range: Option<u64>, flags: u64) -> Result<Self, Error> {
        if logical == 0 || (BLOCK as u64) % logical != 0 || blocks == 0 || blocks % ((BLOCK as u64) / logical) != 0 {
            return Err(Error::Invalid);
        }
        let factor = (BLOCK as u64) / logical;
        let fs_blocks = blocks / factor;
        let buffer = allocate(DISK_PAGES as usize)?;
        let Ok(slot) = u16::try_from(buffer) else {
            let _ = delete(buffer);
            return Err(Error::Invalid);
        };
        if let Err(error) = map(buffer, DISK_AT.part(place * PART_SPAN, DISK_PAGES as usize * PAGE)) {
            let _ = delete(buffer);
            return Err(error);
        }
        let open = Message::new(nacre_blk::op::OPEN, [DISK_PAGES, 0, 0, 0]).with_capabilities(&[slot], false);
        // The buffer is the one capability. The range rides on the transfers.
        // A refused open gives it back (the driver deletes what it was sent;
        // this deletes what stays here, and a deleted slot is not an error).
        if let Err(error) = disk_call(driver, &open, None) {
            let _ = delete(buffer);
            return Err(error);
        }
        use nacre_blk::info_flag;
        Ok(Self {
            driver,
            at: DISK_AT.here() + place * PART_SPAN,
            factor,
            fs_blocks,
            range,
            nacre: false,
            volatile_cache: flags & info_flag::VOLATILE != 0,
            flush: flags & info_flag::FLUSH != 0,
            read_only: flags & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0,
            buffer: slot,
            rewirable: false,
            start: 0,
        })
    }

    /// How a failed data call is told to the pool, and, on a rewirable device,
    /// whether it says the driver instance is gone.
    fn failed(&self, ended: nacre_blk::Ended) -> DeviceError {
        if self.rewirable && nacre_blk::instance_lost(ended) {
            DRIVER_LOST.store(true, Ordering::Relaxed);
        }
        match ended {
            nacre_blk::Ended::TimedOut | nacre_blk::Ended::Answered(nacre_blk::answer::TIMEOUT) => DeviceError::Timeout,
            _ => DeviceError::Gone,
        }
    }

    /// The same for a read from `block` on. A block that does not read, on a
    /// drive that answers, is told apart: it costs that read and not the pool.
    /// A write or a flush the drive fails is never told so.
    fn unread(&self, ended: nacre_blk::Ended, block: u64) -> DeviceError {
        if nacre_blk::unread(ended) { DeviceError::Medium(block) } else { self.failed(ended) }
    }

    fn exchange(&mut self, relative: u64, count: u64, write: bool) -> Result<(), DeviceError> {
        beat();
        let label = if write { nacre_blk::op::WRITE } else { nacre_blk::op::READ };
        let started = clock();
        if write {
            UNFLUSHED.store(true, Ordering::Relaxed);
        }
        let answer = disk_raw(self.driver, &Message::new(label, [relative, count, 0, 0]), self.range);
        user::storetime::disk(label, count, started, clock());
        answer.map(drop).map_err(|ended| if write { self.failed(ended) } else { self.unread(ended, relative / self.factor) })
    }

    /// The device on the new driver's range, joined and flushed
    /// (`docs/restart-w2.md`): the range must be the same partition, the new
    /// driver gets the session buffer again, and nothing is written before a
    /// `FLUSH`. A pool that was read-only does not become writable. `read_only`
    /// is the supervisor's latch. The old range and the flag stay as they were
    /// until this has succeeded; an `Err` is the status to answer with.
    fn rewired(&self, range: u64, read_only: bool) -> Result<(Self, bool), u32> {
        if !self.rewirable {
            return Err(status::UNSUPPORTED);
        }
        let view = user::range_info(range).map_err(|_| status::INVALID)?;
        self.join(range, view, read_only)
    }

    /// Whether the driver this device was made on is gone, asked of it: a read
    /// of the first block with the old range and the old session. A driver
    /// that is there answers, and then it is not gone. A new instance answers
    /// `INVALID` to the old one's range and session; one that was ended
    /// answers nothing.
    fn driver_state(&self) -> Probe {
        if !self.rewirable {
            return Probe::Answers;
        }
        match disk_raw(self.driver, &Message::new(nacre_blk::op::READ, [0, self.factor, 0, 0]), self.range) {
            Ok(_) => Probe::Answers,
            Err(ended) => {
                let _ = self.failed(ended);
                if DRIVER_LOST.load(Ordering::Relaxed) {
                    Probe::Gone
                } else if matches!(ended, nacre_blk::Ended::TimedOut) {
                    Probe::Silent
                } else {
                    // Answered, with something that is not the instance's loss
                    // (a medium error, a refusal): it is there.
                    Probe::Answers
                }
            }
        }
    }

    /// The new device, and whether it was flushed (or needs none): what the
    /// pool will read from it is then on the platter.
    fn join(&self, range: u64, view: user::RangeInfo, read_only: bool) -> Result<(Self, bool), u32> {
        use nacre_blk::info_flag;
        let info = disk_call(self.driver, &Message::new(nacre_blk::op::INFO, [0; 4]), None).map_err(|_| status::FAILED)?;
        if info.words[0] & 0xffff_ffff != BLOCK as u64 / self.factor {
            return Err(status::INVALID);
        }
        let flags = info.words[3];
        let refused = flags & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0;
        let now_read_only = read_only || !view.write || refused;
        if !attach::may_rewire(self.fs_blocks * self.factor, view.blocks, self.start, view.start, self.read_only, now_read_only) {
            println!("files: the new driver's range is refused (blocks {}, start {} of {}, was read-only {}, now {now_read_only})", view.blocks, view.start, self.start, self.read_only);
            return Err(status::INVALID);
        }
        let new = Self {
            range: Some(range),
            volatile_cache: flags & info_flag::VOLATILE != 0,
            flush: flags & info_flag::FLUSH != 0,
            read_only: now_read_only,
            ..*self
        };
        // The same buffer, offered to the new driver: it holds no session of ours.
        let open = Message::new(nacre_blk::op::OPEN, [DISK_PAGES, 0, 0, 0]).with_capabilities(&[self.buffer], false);
        disk_call(self.driver, &open, None).map_err(|_| status::FAILED)?;
        // The first block the range does not cover is refused, as at the start.
        match disk_call(self.driver, &Message::new(nacre_blk::op::READ, [view.blocks, 1, 0, 0]), Some(range)) {
            Err(Error::Invalid) => {}
            _ => {
                println!("files: WRONG, a block past the data partition was served by the new driver");
                return Err(status::INVALID);
            }
        }
        if !check_bound(self.driver, info.words[1], view.start, view.blocks, " by the new driver") {
            return Err(status::INVALID);
        }
        // Whatever the last driver left in the drive's cache is unknown, in
        // either direction: stable first, as an instance that starts after a
        // crash does (`docs/design-restart.md` 5.4).
        // Once for the drive, whichever partition of the volume is first.
        let mut flushing = new;
        let mut settled = !new.volatile_cache;
        if flushing.flush && !flushing.read_only {
            if UNFLUSHED.load(Ordering::Relaxed) {
                flushing.flush().map_err(|_| status::FAILED)?;
                println!("files: flushed the device before the pool was opened again");
            }
            settled = true;
        }
        if !settled {
            println!("files: the new driver takes no flush: a durable commit it interrupted will not be answered OK");
        }
        Ok((new, settled))
    }
}

/// What asking the old driver found (`DiskDevice::driver_state`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// An answer, whatever it said: the driver is there.
    Answers,
    /// Gone (no such instance, or a new one that does not know the session).
    Gone,
    /// No answer in time: a hung instance, which is not known to be gone.
    Silent,
}

/// The session is bound to the partition (`nacre_blk::op::PIN`): the block before it, the one after it and block 0, read
/// with no range, are refused, where they exist (`total` is the disk's blocks). Reads only. `false`, after a line, if one
/// was served. A service on a whole-disk session on purpose (`wiring::WHOLE_DISK`) is not looked at.
fn check_bound(driver: u64, total: u64, start: u64, blocks: u64, whose: &str) -> bool {
    if WHOLE_DISK.load(Ordering::Relaxed) {
        return true;
    }
    let end = start.saturating_add(blocks);
    let around = [(start > 0).then_some(0), start.checked_sub(1), (end < total).then_some(end)];
    for block in around.into_iter().flatten() {
        match disk_call(driver, &Message::new(nacre_blk::op::READ, [block, 1, 0, 0]), None) {
            Err(Error::Invalid) => {}
            Ok(_) => {
                println!("files: WRONG, block {block} outside the data partition was served{whose}");
                return false;
            }
            Err(_) => {
                println!("files: WRONG, block {block} outside the data partition could not be checked{whose}");
                return false;
            }
        }
    }
    println!("files: the blocks just outside the data partition and block 0 were refused{whose}");
    true
}

/// A call to the disk through `driver`, one part's capability for it, counted and
/// timed (`user::storetime`).
fn disk_call(driver: u64, message: &Message, range: Option<u64>) -> Result<Message, Error> {
    let started = clock();
    let answer = disk_call_untimed(driver, message, range);
    user::storetime::disk(message.label, message.words[1], started, clock());
    answer
}

fn disk_call_untimed(driver: u64, message: &Message, range: Option<u64>) -> Result<Message, Error> {
    use nacre_blk::{Ended, answer};
    match disk_raw(driver, message, range) {
        Ok(answer) => Ok(answer),
        Err(Ended::Answered(label)) if label == answer::TIMEOUT => Err(Error::TimedOut),
        Err(Ended::Answered(_)) => Err(Error::Invalid),
        Err(Ended::Gone) => Err(Error::Gone),
        Err(Ended::TimedOut) => Err(Error::TimedOut),
        Err(Ended::Other) => Err(Error::Invalid),
    }
}

/// A call to the disk and how it ended. During a `REWIRE` it gives up at the
/// moment the supervisor's own wait leaves room for the answer.
fn disk_raw(driver: u64, message: &Message, range: Option<u64>) -> Result<Message, nacre_blk::Ended> {
    use nacre_blk::{Ended, answer};
    match disk_any(driver, message, range) {
        Ok(a) if a.label == answer::OK => Ok(a),
        Ok(a) => Err(Ended::Answered(a.label)),
        Err(ended) => Err(ended),
    }
}

/// As [`disk_raw`], but every answer is `Ok`: the caller reads its label and
/// words (a vectored call's `AGAIN` names the extent to resume at).
fn disk_any(driver: u64, message: &Message, range: Option<u64>) -> Result<Message, nacre_blk::Ended> {
    use nacre_blk::Ended;
    let message = match range {
        Some(range) => message.with_capabilities(&[range as u16], false),
        None => *message,
    };
    let mut until = clock().saturating_add(DISK_WAIT);
    match WORK_UNTIL.load(Ordering::Relaxed) {
        0 => {}
        work => until = until.min(work),
    }
    match call(driver, &message, 0, until) {
        Ok(a) => Ok(a),
        Err(Error::Gone | Error::NoCapability) => Err(Ended::Gone),
        Err(Error::TimedOut) => Err(Ended::TimedOut),
        Err(_) => Err(Ended::Other),
    }
}

impl BlockDevice for DiskDevice {
    fn info(&self) -> DeviceInfo {
        open::partition_info(self.fs_blocks, self.volatile_cache, self.flush, self.read_only)
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.whole(block, buffer.len())?;
        for (n, part) in buffer.chunks_mut(DISK_PAGES as usize * BLOCK).enumerate() {
            let at = block + n as u64 * DISK_PAGES;
            self.exchange(at * self.factor, (part.len() / BLOCK) as u64 * self.factor, false)?;
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: `self.at` holds `DISK_PAGES` pages, and the part just
            // read is no longer. `part` is the caller's.
            unsafe { core::ptr::copy_nonoverlapping(self.at as *const u8, part.as_mut_ptr(), part.len()) };
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        self.whole(block, data.len())?;
        for (n, part) in data.chunks(DISK_PAGES as usize * BLOCK).enumerate() {
            let at = block + n as u64 * DISK_PAGES;
            // SAFETY: `self.at` is the `DISK_PAGES` pages mapped for this
            // device, and `part` is no longer. `part` is the caller's, so the two
            // do not overlap. The fence and the call that follow publish the copy.
            unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), self.at as *mut u8, part.len()) };
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            self.exchange(at * self.factor, (part.len() / BLOCK) as u64 * self.factor, true)?;
        }
        Ok(())
    }

    /// One `WRITEV` for as many extents as the session buffer holds (and 64 at
    /// most): the list is the buffer's first page, the data follows it
    /// (`nacre_blk::gather` makes the calls). A batch the buffer cannot hold goes
    /// as several calls, each whole; the extents are disjoint, so their order is
    /// the driver's to choose. `FUA` is refused: the device reports none
    /// (`partition_info`), and a vectored write has no flag for it.
    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        if fua {
            return Err(DeviceError::Range);
        }
        let at = self.at;
        let mut sizes = [(0u64, 0usize); nacre_blk::MAX_EXTENTS];
        for chunk in extents.chunks(nacre_blk::MAX_EXTENTS) {
            for (size, &(block, data)) in sizes.iter_mut().zip(chunk) {
                self.whole(block, data.len())?;
                *size = (block, data.len());
            }
            nacre_blk::gather(
                &sizes[..chunk.len()],
                self.factor,
                DISK_DATA,
                |index, within, offset, bytes| buffer_put(at, offset, &chunk[index].1[within..within + bytes]),
                |pack| self.send(nacre_blk::op::WRITEV, pack, None),
            )?;
        }
        Ok(())
    }

    fn read_many(&mut self, extents: &mut [(u64, &mut [u8])]) -> Result<(), DeviceError> {
        let at = self.at;
        let mut sizes = [(0u64, 0usize); nacre_blk::MAX_EXTENTS];
        let mut start = 0;
        while start < extents.len() {
            let end = (start + nacre_blk::MAX_EXTENTS).min(extents.len());
            for (size, (block, buffer)) in sizes.iter_mut().zip(extents[start..end].iter()) {
                self.whole(*block, buffer.len())?;
                *size = (*block, buffer.len());
            }
            let chunk = &mut extents[start..end];
            nacre_blk::gather(
                &sizes[..chunk.len()],
                self.factor,
                DISK_DATA,
                |_, _, _, _| {},
                |pack| {
                    let first = pack.parts().first().map_or(0, |part| sizes[part.0].0);
                    self.send(nacre_blk::op::READV, pack, Some(first))?;
                    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
                    for &(index, within, offset, bytes) in pack.parts() {
                        buffer_get(at, offset, &mut chunk[index].1[within..within + bytes]);
                    }
                    Ok(())
                },
            )?;
            start = end;
        }
        Ok(())
    }

    /// One list page and one data area: what a batch holds back before it is sent.
    fn batch_bytes(&self) -> usize {
        DISK_DATA
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        // A device that takes none is not asked: the driver would refuse.
        // Nor is it where another part of the volume was, and nothing was
        // written since.
        if !self.flush || !UNFLUSHED.load(Ordering::Relaxed) {
            return Ok(());
        }
        let started = clock();
        let answer = disk_raw(self.driver, &Message::new(nacre_blk::op::FLUSH, [0; 4]), self.range);
        user::storetime::disk(nacre_blk::op::FLUSH, 0, started, clock());
        answer.map_err(|ended| self.failed(ended))?;
        UNFLUSHED.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn lost(&self) -> bool {
        self.rewirable && DRIVER_LOST.load(Ordering::Relaxed)
    }

    fn place(&self) -> Option<u64> {
        self.start.checked_mul(BLOCK as u64 / self.factor)
    }
}

/// Bytes of data a vectored call holds: the session buffer less its list page.
const DISK_DATA: usize = DISK_PAGES as usize * BLOCK - nacre_blk::LIST_BYTES as usize;
const _: () = assert!(nacre_fs::device::BATCH_EXTENTS == nacre_blk::MAX_EXTENTS);
// A session at the driver for each part that a volume may have.
const _: () = assert!(nacre_fs::format::PARTS_MOST == nacre_blk::PARTS_MOST as usize);
const _: () = assert!(nacre_blk::LIST_BYTES as usize % BLOCK == 0);
const _: () = assert!(BLOCK == 4096);

/// Copies `bytes` into the session buffer of a part, mapped `at`, at `offset`.
fn buffer_put(at: usize, offset: usize, bytes: &[u8]) {
    debug_assert!(offset + bytes.len() <= DISK_PAGES as usize * BLOCK);
    // SAFETY: `at` is a `DiskDevice`'s: the `DISK_PAGES` pages mapped for this device and
    // the callers keep `offset + bytes.len()` inside them (`DISK_DATA` and the
    // list page); `bytes` is the caller's, so the two do not overlap. The
    // fence and the call that follow publish the copy.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), (at + offset) as *mut u8, bytes.len()) };
}

/// Copies from the session buffer mapped `at`, from `offset` on, into `into`.
fn buffer_get(at: usize, offset: usize, into: &mut [u8]) {
    debug_assert!(offset + into.len() <= DISK_PAGES as usize * BLOCK);
    // SAFETY: as `buffer_put`; the driver has answered, so it does not write it.
    unsafe { core::ptr::copy_nonoverlapping((at + offset) as *const u8, into.as_mut_ptr(), into.len()) };
}

impl DiskDevice {
    /// Sends what `pack` holds as a vectored call, and again for the rest after a
    /// budget stop (`nacre_blk::send`); the data of the pack is in the buffer
    /// already. An answer other than `OK` fails the write as a failed `WRITE`.
    /// `reads`: for a read, the first block of the pack's first extent.
    fn send(&mut self, label: u32, pack: &nacre_blk::Pack, reads: Option<u64>) -> Result<(), DeviceError> {
        let (range, driver, at) = (self.range, self.driver, self.at);
        if label == nacre_blk::op::WRITEV {
            UNFLUSHED.store(true, Ordering::Relaxed);
        }
        let started = clock();
        let mut ended = None;
        let sent = nacre_blk::send(pack, |rest| {
            for (i, entry) in rest.iter().enumerate() {
                buffer_put(at, i * nacre_blk::EXTENT_BYTES, entry);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            match disk_any(driver, &Message::new(label, [rest.len() as u64, 0, 0, 0]), range) {
                Ok(answer) => (answer.label, answer.words[1]),
                // The call itself failed (the driver went, or the wait ended):
                // kept as it was, for `failed`.
                Err(why) => {
                    ended = Some(why);
                    (u32::MAX, 0)
                }
            }
        });
        let blocks = pack.parts().iter().map(|p| (p.3 / BLOCK) as u64 * self.factor).sum();
        user::storetime::disk(label, blocks, started, clock());
        match sent {
            Ok(()) => Ok(()),
            Err(_) if ended.is_some() => Err(self.failed(ended.unwrap())),
            Err(nacre_blk::answer::TIMEOUT) => Err(self.failed(nacre_blk::Ended::TimedOut)),
            Err(other) => match reads {
                Some(block) => Err(self.unread(nacre_blk::Ended::Answered(other), block)),
                None => Err(self.failed(nacre_blk::Ended::Answered(other))),
            },
        }
    }

    fn whole(&self, block: u64, length: usize) -> Result<u64, DeviceError> {
        if length % BLOCK != 0 {
            return Err(DeviceError::Range);
        }
        let whole = (length / BLOCK) as u64;
        let end = block.checked_add(whole).ok_or(DeviceError::Range)?;
        if end > self.fs_blocks {
            return Err(DeviceError::Range);
        }
        Ok(whole)
    }
}

/// The time as the engine wants it. The wall clock is **never** confirmed: `TIME_SET` (source `SET`) says that somebody set it, and the
/// shell's `date set` lets whoever types set it to anything, so a year typed wrong would thin the history by age and not give it back
/// (`Clock::from_wall`, docs/filesystem-service.md 5). The stamp is the time as read.
fn now(boot: [u8; 16]) -> Clock {
    let read = time::now(wiring::CLOCK).ok();
    let seconds = read.as_ref().map(|read| read.seconds() as i64);
    let said = read.map(|read| said_of(read.source, read.standing, read.bound)).unwrap_or_default();
    Clock::from_wall(clock(), boot, seconds, said)
}

/// The identifier of this boot, as the root task made it; zero, which says nothing, for a start that was given none (a pool in
/// memory, a test, a page that could not be made).
fn boot_identifier() -> [u8; 16] {
    let at = BOOT_ID_AT.at(PAGE);
    if map(wiring::BOOT_ID, at).is_err() {
        return [0; 16];
    }
    // SAFETY: the page was just mapped, read only, and holds at least these bytes.
    let boot = unsafe { core::ptr::read(at.get() as *const [u8; 16]) };
    // The mapping goes with the capability.
    let _ = delete(wiring::BOOT_ID);
    boot
}

/// An identifier for a pool that is made now and has no boot's to take: the times of this start. No secret, it only has to differ.
fn start_times() -> [u8; 16] {
    let started = now([0; 16]);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&started.monotonic.to_le_bytes());
    out[8..].copy_from_slice(&started.stamp.wall.unwrap_or(0).to_le_bytes());
    out
}

/// A session's buffer as the service holds it, and the client's token.
#[derive(Clone, Copy)]
struct Shared {
    snapshot: Option<u64>,
    /// The capability the memory is mapped through, and that each client's
    /// is derived from.
    memory: u64,
    at: Addr,
    /// The right to send to an endpoint of the client's that nobody
    /// receives on: `GONE` once the client has ended (`user::files`).
    token: Option<u64>,
}

/// Whether the client behind `token` has ended. A client that is there
/// answers `TimedOut`: nothing waits on its token, and nothing is delivered.
fn ended(token: u64) -> bool {
    send(token, &Message::new(0, [0; 4]), 0) != Err(Error::TimedOut)
}

impl Shared {
    fn unmap_version(&mut self) {
        if let Some(memory) = self.snapshot.take() {
            revoke(memory).expect("revoke version");
            delete(memory).expect("release version");
        }
    }

    fn snapshot(&mut self, bytes: &[u8]) -> Result<Message, Error> {
        let pages = bytes.len().div_ceil(PAGE);
        let memory = allocate(pages)?;
        // The session buffer occupies only the first BUFFER bytes of its span.
        let window = BUFFERS_AT.part(self.at.get() - BUFFERS_AT.here() + BUFFER, pages * PAGE);
        let at = window.get();
        let result = map(memory, window).and_then(|()| {
            // SAFETY: fresh zeroed pages mapped exclusively by the service.
            // No capability leaves until the copy is complete.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
            derive(memory, READ, 0)
        });
        match result {
            Ok(child) => {
                self.snapshot = Some(memory);
                Ok(Message::new(status::OK, [bytes.len() as u64, pages as u64, 0, 0])
                    .with_capabilities(&[child as u16], true))
            }
            Err(error) => {
                let _ = delete(memory);
                Err(error)
            }
        }
    }

    /// Takes the buffer back from whoever had it, and clears it.
    fn reclaim(&mut self) {
        self.unmap_version();
        if let Some(token) = self.token.take() {
            let _ = delete(token);
        }
        // Every capability derived from the service's goes, and with each
        // the mapping made through it.
        let _ = revoke(self.memory);
        // SAFETY: the buffer is this program's own memory, mapped writable
        // for as long as it runs. The copy is guarded all the same: it is
        // the one way this program touches memory another may be writing.
        if let Err(lost) = unsafe { guarded::copy_out(&ZEROS, self.at.get() as *mut u8) } {
            panic!("the service lost its own memory at {:#x}", lost.address);
        }
    }
}

// The roles of this program are functions of their own (`inline(never)`): put
// into `main`, their locals are all on its frame, whichever role runs, and a
// client, which has 16 KiB of stack, paid for the pools the service moves by value.

#[inline(never)]
fn serve(instance: u32) -> Error {
    let device = match ram_device() {
        Ok(device) => device,
        Err(error) => return error,
    };
    match run_service(vec![device], POOL_BLOCKS, "in memory", None, instance, false, HEAP_BYTES) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

/// Whether a blank partition of the Nacre type, `nacre`, may be made a pool:
/// never in the laptop's writing build (`never-format`), whose image is told
/// by the line it says.
fn may_format(nacre: bool) -> bool {
    #[cfg(feature = "never-format")]
    {
        let _ = nacre;
        // Opaque to the optimiser, which would else write a short line byte
        // by byte and leave no text in the image to check.
        println!("{}", core::hint::black_box("files: this kernel formats no disk"));
        false
    }
    #[cfg(not(feature = "never-format"))]
    nacre
}

/// The partitions of the volume, each opened by `open`: the first and `others`.
fn parts_of(others: usize, open: fn(usize) -> Result<DiskDevice, Error>) -> Result<Vec<DiskDevice>, Error> {
    (0..=others).map(open).collect()
}

#[inline(never)]
fn serve_disk(instance: u32, others: usize) -> Error {
    let devices = match parts_of(others, DiskDevice::open_first) {
        Ok(devices) => devices,
        Err(error) => {
            println!("files: refusing the data partition: there is none to open: {error:?}");
            refuse_every_call()
        }
    };
    let blocks = devices.iter().map(|device| device.fs_blocks).sum();
    // One that has others is never blank.
    let nacre = others == 0 && devices[0].nacre;
    match run_service(devices, blocks, "on the data partition", Some(may_format(nacre)), instance, false, HEAP_BYTES) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

#[inline(never)]
fn serve_disk_range(instance: u32, others: usize) -> Error {
    let mut devices = match parts_of(others, DiskDevice::open_range) {
        Ok(devices) => devices,
        Err(error) => return error,
    };
    // After a restart, whatever the last instance or the driver left in the
    // drive's cache is unknown, in either direction. The first thing this
    // instance does is a flush, so that whatever did land is stable before the
    // pool is opened on top of it (`docs/design-restart.md` 5.4). The first
    // start of this role (instance 1) does none. No answer rests on either:
    // a flush cannot tell whether an earlier one that failed gave writes up,
    // so the engine makes sure of the root it read before anything is said to
    // be durable (`nacre_fs::Fs::open`). A drive that takes no writes is sent
    // none, and no root either: nothing is answered as durable. One flush is for
    // the whole drive, and so for every partition of the volume.
    if instance >= 2 && devices[0].flush && !devices[0].read_only {
        match devices[0].flush() {
            Ok(()) => println!("files: instance {instance} flushed the device before it opened the pool"),
            Err(error) => {
                println!("files: instance {instance} could not flush the device before it opened the pool: {error:?}");
                return Error::Invalid;
            }
        }
    }
    let blocks = devices.iter().map(|device| device.fs_blocks).sum();
    // The pool is there already, or the first start refused the partition.
    match run_service(devices, blocks, "on the data partition through the driver", Some(false), instance, true, HEAP_BYTES) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

/// The service on a stick's Pearl partition: the range the root task made is read only and covers that partition
/// alone, and the pool is opened on it and never formatted. Its opening is as long as the pool is large, and beats.
#[allow(unused_mut)]
#[inline(never)]
fn serve_stick(instance: u32) -> Error {
    let mut device = match DiskDevice::open_on(0, RANGE) {
        Ok(device) => device,
        Err(error) => return error,
    };
    // Asked for a range that reads, and given one that writes: nothing is served, except in the build of the Pearl stick's writes, where root asks
    // for a writable range on purpose (`docs/design-pearl-sticks.md` 7.1, (a) 1).
    #[cfg(not(feature = "pearl-writes"))]
    if !device.read_only {
        println!("files: WRONG, the range of a stick's partition is not read only");
        return Error::Invalid;
    }
    // The driver binds this session to the partition (`nacre_blk::op::PIN`): a read of block 0, which no partition of a GPT
    // disk holds, with no range presented, must be refused. If it is not, nothing is served.
    match disk_call(DISK, &Message::new(nacre_blk::op::READ, [0, 1, 0, 0]), None) {
        Err(Error::Invalid) => println!("files: a block outside the stick's partition was refused"),
        _ => {
            println!("files: WRONG, a block outside the stick's partition was served");
            return Error::Invalid;
        }
    }
    // One `FLUSH` before the pool is opened for writing, and read only if the stick has none or it fails (7.1, (a) 6): the flag is tested first
    // and is not taken for a flush, and the driver's own answer is read.
    #[cfg(feature = "pearl-writes")]
    if !device.read_only {
        if !device.flush {
            println!("files: the stick has no flush: read only");
            device.read_only = true;
        } else {
            match disk_raw(DISK, &Message::new(nacre_blk::op::FLUSH, [0; 4]), Some(RANGE)) {
                Ok(_) => println!("files: the stick flushed: the pool is opened for writing"),
                // A driver that is gone is not "read only": nothing is served.
                Err(nacre_blk::Ended::Gone) => return Error::Gone,
                Err(nacre_blk::Ended::Answered(nacre_blk::answer::UNSUPPORTED)) => {
                    println!("files: the stick has no flush: read only");
                    device.read_only = true;
                }
                Err(_) => {
                    println!("files: the stick did not flush: read only");
                    device.read_only = true;
                }
            }
        }
    }
    let blocks = device.fs_blocks;
    beat();
    match run_service(vec![device], blocks, "on a stick's Pearl partition", Some(false), instance, true, STICK_HEAP_BYTES) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

fn ram_device() -> Result<RamDevice, Error> {
    let memory = allocate(POOL_BLOCKS as usize)?;
    map(memory, POOL_AT.at(POOL_BLOCKS as usize * PAGE))?;
    Ok(RamDevice { base: POOL_AT.here(), blocks: POOL_BLOCKS })
}

/// A device a supervisor may put a new driver under: the pool in memory and
/// the storage manager's partition cannot, the supervised partition can.
trait Rewirable: BlockDevice + Clone {
    /// The device on the new range (`REWIRE`), joined and flushed; `Err` is
    /// the status to answer with.
    fn rewired(&self, range: u64, read_only: bool) -> Result<(Self, bool), u32>;
    /// Whether the driver under this device is gone (asks it).
    fn driver_state(&self) -> Probe;
    /// The slot of the range this device presents, if any.
    fn range_slot(&self) -> Option<u64>;
    /// A partition more, beside `here`, by the capabilities in the slots `driver`
    /// and `range`; `Err` is the status to answer with.
    fn beside(here: &[Self], driver: u64, range: u64) -> Result<Self, u32>;
    /// Gives back what such a one holds, its two capabilities with it.
    fn give_up(self);
}

impl Rewirable for RamDevice {
    fn rewired(&self, _: u64, _: bool) -> Result<(Self, bool), u32> {
        Err(status::UNSUPPORTED)
    }
    fn driver_state(&self) -> Probe {
        Probe::Answers
    }
    fn range_slot(&self) -> Option<u64> {
        None
    }
    fn beside(_: &[Self], _: u64, _: u64) -> Result<Self, u32> {
        Err(status::UNSUPPORTED)
    }
    fn give_up(self) {}
}

impl Rewirable for DiskDevice {
    fn rewired(&self, range: u64, read_only: bool) -> Result<(Self, bool), u32> {
        DiskDevice::rewired(self, range, read_only)
    }
    fn driver_state(&self) -> Probe {
        DiskDevice::driver_state(self)
    }
    fn range_slot(&self) -> Option<u64> {
        self.range
    }
    fn beside(here: &[Self], driver: u64, range: u64) -> Result<Self, u32> {
        // Only a supervised instance is given another.
        if !here.iter().all(|part| part.rewirable) {
            return Err(status::UNSUPPORTED);
        }
        let used = |place: usize| here.iter().any(|part| part.at == DISK_AT.here() + place * PART_SPAN);
        let place = (0..wiring::PARTS_MOST).find(|&place| !used(place)).ok_or(status::FULL)?;
        let device = Self::open_at(place, driver, range).map_err(|_| status::FAILED)?;
        Ok(Self { rewirable: true, ..device })
    }
    fn give_up(self) {
        for slot in [Some(u64::from(self.buffer)), self.range, Some(self.driver)].into_iter().flatten() {
            let _ = delete(slot);
        }
    }
}

/// A call kept while the driver is gone: its reply object (the caller is
/// bound to it, and waits) and the request.
struct Waiting {
    reply: u64,
    badge: u64,
    label: u32,
    words: [u64; 4],
    /// The request was run and the loss interrupted it: what the service kept
    /// of it, and how many times it has been run again since.
    interrupted: Option<(Interrupted, u8)>,
}

/// What serving one session's request came to.
enum Served {
    /// Answered (or the client was gone).
    Replied,
    /// The driver went under it: nothing was answered, and the service holds
    /// the request ([`Service::take_interrupted`]).
    Lost,
    /// Applied and not answered: it waits for the checkpoint its group
    /// shares, bound to the reply object it came with (group commit).
    Held,
}

/// Everything the service's loop works on besides the pool.
struct Server<D: BlockDevice + Clone> {
    service: Service<D>,
    shared: [Shared; SESSIONS],
    private: alloc::vec::Vec<u8>,
    sleep: u64,
    boot: [u8; 16],
    disk: Option<bool>,
    /// The reply objects not bound to a call: one pool for both kinds of
    /// parked call, those applied and waiting for a checkpoint (`Held`) and
    /// those kept while the driver is gone (`Waiting`).
    replies: Replies,
    /// Requests taken since a checkpoint fell due (`group::DRAIN_MAX`).
    drained: usize,
    /// Who made derived grants: the badge of its grant and a copy of its
    /// token, so that they end when it does. One program makes them, the shell.
    maker: Option<(u64, u64)>,
}

impl<D: BlockDevice + Clone> Server<D> {
    /// A reply object to receive with while a call stays bound to the current
    /// one, if `needed`: from the pool, or, with no pool (commits not grouped),
    /// made for the call that waits for the driver (W2).
    fn fresh(&mut self, needed: bool) -> Option<u64> {
        if !needed {
            return None;
        }
        if self.replies.exhausted() && self.replies.may_make(slots::free()) {
            // Made when wanted, while the slots keep what a full set of
            // sessions needs (`group::MAKE_ABOVE`).
            if let Ok(made) = create_reply(BUDGET) {
                self.replies.add(made);
            }
        }
        self.replies.take()
    }

    /// Whether a call can be kept now: an object is idle or may be made.
    fn can_keep(&self) -> bool {
        self.replies.can_take(slots::free())
    }

    /// A reply object answered: idle again; with no grouping, deleted.
    fn release(&mut self, object: u64) {
        if UNGROUPED.load(Ordering::Relaxed) {
            let _ = delete(object);
            self.replies.forget();
        } else {
            self.replies.give(object);
        }
    }

    /// One request of the session in `slot`, from the copy of its bytes to the
    /// answer. Nothing is answered if the driver went under it.
    fn serve(&mut self, answer: u64, slot: usize, label: u32, words: [u64; 4]) -> Served {
        let place = &mut self.shared[slot];
        let outcome = match proto::input_len(label, words) {
            None => Message::new(status::TOO_LARGE, [0; 4]),
            Some(input) => {
                // The request's bytes are copied out once, and only the copy
                // is looked at: the client can change its buffer at any time.
                // SAFETY: the buffer is the service's own memory, `BUFFER`
                // bytes mapped at `place.at`; `private` is as long.
                let copied = unsafe { guarded::copy_in(place.at.get() as *const u8, &mut self.private[..input]) };
                if let Err(lost) = copied {
                    panic!("the service lost its own memory at {:#x}", lost.address);
                }
                // Test only, in `full-crash`: this program ends at a write of
                // bytes that ask for it, in the middle of whatever they are
                // part of.
                #[cfg(feature = "usb-crash-test")]
                if label & proto::OP_MASK == op::WRITE && self.private[..input].starts_with(b"END.FS!\n") {
                    println!("files: ending, as the test asks");
                    user::exit();
                }
                #[cfg(feature = "usb-crash-test")]
                if label & proto::OP_MASK == op::WRITE && self.private[..input].starts_with(b"END.ANS!\n") {
                    END_AFTER_ANSWER.store(true, Ordering::Relaxed);
                }
                let began = clock();
                // The same, for the storage driver: the root task ends it
                // while this write goes on, so that the write meets the end.
                #[cfg(feature = "usb-crash-test")]
                if label & proto::OP_MASK == op::WRITE && self.private[..input].starts_with(b"END.DRV!\n") {
                    println!("files: asking for the storage driver to be ended, as the test asks");
                    let _ = user::signal(wiring::END_DRIVER);
                }
                // A request that must be durable is applied and waits, bound
                // to `answer`, for the checkpoint its group shares.
                let submitted = if UNGROUPED.load(Ordering::Relaxed) {
                    Submitted::Done(self.service.request(slot, label, words, &mut self.private, &now(self.boot)))
                } else {
                    self.service.request_grouped(slot, answer, label, words, &mut self.private, &now(self.boot))
                };
                if self.service.detached() {
                    return Served::Lost;
                }
                match submitted {
                    Submitted::Done(done) => self.outcome(slot, label, done, began),
                    Submitted::Parked => return Served::Held,
                }
            }
        };
        self.send(answer, slot, label, outcome);
        Served::Replied
    }

    /// What follows a request the service has answered, whoever ran it: the
    /// time of a durable one, the end of a version mapping, the snapshot a
    /// `MAP_VERSION` hands the client, the bytes of the answer into the
    /// session's buffer. A request run again after a rewire
    /// (`Service::resolve`) is answered the same way, or a mapping would
    /// never reach its client.
    fn outcome(&mut self, slot: usize, label: u32, done: nacre_files::service::Reply, began: u64) -> Message {
        // Leave room for every remaining token, OPEN's two outgoing
        // capabilities and the next receive window.
        let spare = self.shared.iter().filter(|entry| entry.token.is_none()).count() + 3;
        let place = &mut self.shared[slot];
        if self.disk.is_some() && (label & proto::DURABLE != 0 || label & proto::OP_MASK == op::SYNC) {
            user::storetime::durable(clock().saturating_sub(began));
        }
        if label == op::UNMAP_VERSION && done.status == status::OK {
            place.unmap_version();
        }
        if label == op::MAP_VERSION && done.status == status::OK {
            if place.snapshot.is_some() || slots::free() <= spare {
                Message::new(status::FULL, [0; 4])
            } else if done.out == 0 {
                Message::new(status::INVALID, [0; 4])
            } else {
                place.snapshot(&self.private[..done.out]).unwrap_or_else(|_| Message::new(status::FULL, [0; 4]))
            }
        } else {
            // SAFETY: the session's buffer is the service's own memory,
            // `BUFFER` bytes mapped at `place.at`; `private` is as long.
            if let Err(lost) = unsafe { guarded::copy_out(&self.private[..done.out], place.at.get() as *mut u8) } {
                panic!("the service lost its own memory at {:#x}", lost.address);
            }
            Message::new(done.status, done.words)
        }
    }

    /// Makes the checkpoint the parked commits share and answers each of them,
    /// after it: the answers are sent only once the service has returned,
    /// which is after the checkpoint's last flush. If the driver went under
    /// the checkpoint nothing is answered: the group waits, whole, for the
    /// rewire ([`Server::answer_group`] after it). Never while detached.
    fn flush_group(&mut self) {
        if self.service.detached() {
            return;
        }
        let began = clock();
        let flushed = self.service.flush(&now(self.boot));
        self.drained = 0;
        if self.disk.is_some() && !flushed.is_empty() {
            user::storetime::durable(clock().saturating_sub(began));
        }
        self.send_group(flushed);
    }

    /// Sends what a flush, or the resolution after a rewire, answered.
    fn send_group(&mut self, flushed: alloc::vec::Vec<nacre_files::service::group::Flushed>) {
        for one in flushed {
            let place = &mut self.shared[one.slot];
            if one.reply.out != 0 {
                // SAFETY: the buffer is the service's own memory, `BUFFER` bytes
                // mapped at `place.at`; `out` is at most `ID_BYTES`.
                if let Err(lost) = unsafe { guarded::copy_out(&one.bytes[..one.reply.out], place.at.get() as *mut u8) } {
                    panic!("the service lost its own memory at {:#x}", lost.address);
                }
            }
            let sent = reply(one.ticket, &Message::new(one.reply.status, one.reply.words));
            if sent == Err(Error::Gone) {
                // The client went while it waited: its session goes with it.
                self.service.close(one.slot);
                self.shared[one.slot].reclaim();
            }
            self.release(one.ticket);
        }
    }

    /// Answers a session's request, and closes the session if its client has
    /// gone or asked to.
    fn send(&mut self, answer: u64, slot: usize, label: u32, outcome: Message) {
        let closed = label & proto::OP_MASK == op::CLOSE;
        if closed {
            self.shared[slot].reclaim();
            if self.disk.is_some() {
                user::storetime::report();
            }
        }
        // A derived grant is its capability: made here, and moved with the
        // answer to whoever asked.
        let mut outcome = outcome;
        let derived = (label == op::DERIVE && outcome.label == status::OK).then_some(outcome.words[0]);
        if let Some(badge) = derived {
            self.note_maker(slot);
            match derive(wiring::SERVICE, SEND | GRANT, badge) {
                Ok(grant) => outcome = outcome.with_capabilities(&[grant as u16], true),
                Err(_) => {
                    self.service.forget_derived(badge);
                    outcome = Message::new(status::FULL, [0; 4]);
                }
            }
        }
        let mut sent = reply(answer, &outcome);
        if sent.is_err() && outcome.slots[0] != user::NO_SLOT {
            let _ = delete(u64::from(outcome.slots[0]));
            if let Some(badge) = derived {
                self.service.forget_derived(badge);
            }
            self.shared[slot].unmap_version();
            if sent != Err(Error::Gone) {
                sent = reply(answer, &Message::new(status::FULL, [0; 4]));
            }
        }
        if sent == Err(Error::Gone) && !closed {
            // The client went while it was being served: its session goes
            // with it, and what it had open is aborted.
            self.service.close(slot);
            self.shared[slot].reclaim();
        }
    }

    /// Keeps a copy of the token of the session in `slot`, which has made a
    /// derived grant. Without a slot for it the grant is kept all the same,
    /// until `UNDERIVE`.
    fn note_maker(&mut self, slot: usize) {
        let (Some(by), Some(token)) = (self.service.grant_of(slot), self.shared[slot].token) else {
            return;
        };
        let Ok(copy) = derive(token, SEND, 0) else { return };
        if let Some((_, before)) = self.maker.replace((by, copy)) {
            let _ = delete(before);
        }
    }

    /// Ends the derived grants of a program that has ended without taking them
    /// away.
    fn end_orphaned_grants(&mut self) {
        let Some((by, token)) = self.maker.filter(|&(_, token)| ended(token)) else { return };
        self.maker = None;
        let _ = delete(token);
        let closed = self.service.end_made_by(by);
        for (slot, place) in self.shared.iter_mut().enumerate() {
            if closed & 1 << slot != 0 {
                place.reclaim();
            }
        }
    }
}

/// Serves a pool on `device`. `disk` is `None` for the pool in memory, which
/// is made each time; on a partition it is whether the partition may be
/// formatted when it is blank (`nacre_files::open`). A partition that is
/// refused is served to nobody, and is not written.
fn run_service<D: Rewirable>(
    devices: Vec<D>,
    blocks: u64,
    place: &str,
    disk: Option<bool>,
    instance: u32,
    announce: bool,
    heap: usize,
) -> Result<core::convert::Infallible, Error> {
    // Before any thread but this one, and nothing else calls `recover`.
    guarded::arm()?;
    // The reply object the next call is received with, and the others: a
    // call kept (parked) keeps its own until it is answered, whether it waits
    // for a checkpoint its group shares or for the driver's replacement
    // (`docs/design-storage-perf.md` 4.13). Made once.
    let mut answer = create_reply(BUDGET)?;
    // Never signalled: waiting on it with a deadline is how the service
    // waits for the checkpoint a group of commits shares.
    let sleep = create_notification(BUDGET)?;
    let mut shared = [Shared { snapshot: None, memory: 0, at: BUFFERS_AT.at(BUFFER), token: None }; SESSIONS];
    for (n, slot) in shared.iter_mut().enumerate() {
        *slot = Shared { snapshot: None, memory: allocate(BUFFER / PAGE)?, at: BUFFERS_AT.part(n * BUFFER_SPAN, BUFFER), token: None };
        map(slot.memory, slot.at)?;
    }
    // The table has `abi::SLOTS` slots (docs/ipc.md): what a full set of
    // sessions needs is kept free (a token each, and the three of an `OPEN`
    // and the next receive: `outcome`'s `spare`), and the reply objects of
    // parked calls are made from the rest. With fewer than one, durable
    // commits are not grouped (each is made durable inside its request).
    // The heap in one object, before the count: it takes a slot, and this
    // program has few, which are the sessions' (`docs/filesystem-service.md`,
    // "Slots").
    if !user::heap::reserve(heap) {
        println!("files: the budget does not pay for a heap of {} KiB in one piece", heap / 1024);
    }
    // Room for a full set of sessions first: the reply objects of parked calls
    // are made later, from what is left, and given up when it runs short.
    if !group::slots_fit(slots::free()) {
        println!("files: WRONG, {} free capability slots do not leave room for {SESSIONS} sessions", slots::free());
        return Err(Error::Full);
    }
    println!("files: {} slots are free for sessions and the reply objects of calls kept", slots::free());
    // A pool in memory is given none.
    let boot = if disk.is_some() { boot_identifier() } else { [0; 16] };
    // The pool's identifier, if one is made now, is the boot's where there is one: no secret either.
    let pool = if boot == [0; 16] { start_times() } else { boot };
    let options = FormatOptions {
        pool,
        name: "ram".into(),
        retention: Retention::DEFAULT,
        stamp: now(boot).stamp,
    };
    let opening = clock();
    let (fs, how) = match disk {
        None => match Fs::format(devices[0].clone(), options) {
            Ok(fs) => (fs, Opened::Formatted),
            Err(error) => {
                println!("files: WRONG, could not make the pool: {error:?}");
                return Err(Error::Invalid);
            }
        },
        Some(may_format) => match open::open_volume(devices.clone(), may_format.then_some(options)) {
            Ok(found) => found,
            Err(why) => {
                println!("files: refusing the data partition: {why}");
                refuse_every_call()
            }
        },
    };
    if disk.is_some() {
        user::storetime::opened(opening, clock(), how == Opened::Formatted);
    }
    if disk.is_some() && how == Opened::Formatted {
        println!("files: formatted a blank partition; the format is EXPERIMENTAL and may change and lose data");
    }
    if how == Opened::OlderRoot {
        println!("files: the newest root does not read; opened READ-ONLY at an older one");
    }
    if how == Opened::BeforeJoining {
        println!("files: a partition that had only just joined the volume is missing; opened READ-ONLY as it was before");
    }
    if devices.len() > 1 {
        let (here, aside) = (fs.parts().len(), fs.aside().len());
        println!("files: the volume has {here} partitions");
        if aside != 0 {
            println!("files: {aside} partitions more have its label and are no part of it");
        }
    }
    if let Some(why) = fs.info().unsure {
        println!("files: the partition does not say for sure which state is the last ({why:?}); opened READ-ONLY at the newest that reads");
    }
    let Some(service) = Service::new(fs, Config::F3).with_instance(instance) else {
        println!("files: WRONG, instance {instance} is past the limit");
        return Err(Error::Invalid);
    };
    // A stick's pool writes nothing by itself until a change is made in this service's time (`docs/design-pearl-sticks.md` 7.1, (a) 5).
    let service = if cfg!(feature = "pearl-writes") && BEATING.load(Ordering::Relaxed) { service.hold_until_change() } else { service };
    let mut server = Server { service, shared, private: vec![0u8; BUFFER], sleep, boot, disk, replies: Replies::default(), drained: 0, maker: None };
    // The devices as the pool has them now: the old ones are what a rewire is
    // checked against.
    let mut current = devices;
    let mut attachment: Attachment<Waiting> = Attachment::new();
    // Whether it was said that there is no pool any more.
    let mut told = false;
    let mut told_room = false;
    let verb = if how == Opened::Formatted { "serving" } else { "opened" };
    println!("files: {verb} a pool of {} KiB {place}, {SESSIONS} sessions at most", blocks * 4);
    if announce {
        // The supervisor, if there is one, learns that this instance serves
        // (`docs/design-restart.md` 7, "Healthy"). Nothing is there if not.
        let _ = user::signal(wiring::SERVING);
    }
    let mut pauses = Pauses::default();
    loop {
        // While detached nothing touches the pool or the device: no tick, no
        // checkpoint. A pool that failed on the periodic work finds itself
        // detached here.
        if !attachment.detached() {
            // Before waiting, and so before a request that is already queued.
            // `request` ticks again with the clock it is given. A client that
            // keeps calling cannot postpone the age, the checkpoint or the
            // retention pass, and a client that has ended is reaped while
            // others are in the queue.
            server.service.tick(&now(boot));
            let kept = server.service.fs().map_or(0, |fs| fs.take_kept_commits());
            if kept > 0 {
                println!("files: {kept} more of the kept commits hold too many pieces of the drive to be given up here");
            }
            if !told_room && server.service.fs().is_some_and(|fs| fs.given_up_for_room() > 0) {
                told_room = true;
                println!("files: the drive is short of room; the oldest history is being given up to make it");
            }
            if server.service.detached() {
                println!("files: the storage driver is gone; waiting for the supervisor to say where the new one is");
                attachment.lost(clock());
            } else if !told && server.service.fs().is_none() {
                // Nothing else says it: the program runs on, and refuses.
                told = true;
                if BEATING.load(Ordering::Relaxed) {
                    // A stick's own service: it is not the built-in drive that failed.
                    println!("files: a Pearl stick was pulled out or failed, and its file service did not open again: every request for it is refused; plug the stick in again to read it");
                } else {
                    println!("files: the pool failed and did not open again: every request is refused until the service is started again");
                }
            }
        } else if attachment.expired(clock()) {
            println!("files: the storage driver did not come back in time: ending, so that the supervisor starts the service afresh");
            return Err(Error::TimedOut);
        }
        reap(&mut server.service, &mut server.shared);
        for ticket in server.service.take_orphans() {
            // A call applied and waiting whose session closed: its outcome is
            // unknown to it.
            let _ = reply(ticket, &Message::new(status::NO_SESSION, [0; 4]));
            server.release(ticket);
        }
        if server.service.parked() == 0 {
            // Nothing waits (a group may have emptied through orphans).
            server.drained = 0;
        }
        // A part that is leaving: one step, between two requests. Then whoever
        // has asked meanwhile, before the next.
        let mut moving = server.service.move_due(clock());
        if moving.is_some_and(|due| due <= clock()) {
            move_on(&mut server, &current, &mut pauses);
            if server.service.detached() {
                continue;
            }
            moving = server.service.move_due(clock());
        }
        // Commits wait for one checkpoint, made at `due`: after the commits
        // already queued are taken (at most `DRAIN_MAX`), or when it is due
        // and nothing is queued. Never while detached: the group waits for
        // the rewire (`Service::due` is `None` then).
        let (deadline, checkpoint_due) = if let Some(deadline) = attachment.deadline() {
            (deadline, false)
        } else {
            match group::step(server.service.due(), clock(), server.service.next_deadline(clock()), server.drained) {
                group::Step::Flush => {
                    flush_and_watch(&mut server, &mut attachment);
                    continue;
                }
                group::Step::Receive { deadline, due } => (deadline, due),
            }
        };
        let deadline = moving.map_or(deadline, |due| deadline.min(due));
        // One capability may come with a call: the token, at `OPEN`, or the
        // new range, at `REWIRE`, where it is one for each partition of the
        // volume. They need slots in a row: where there are not as many, a
        // `REWIRE` is refused, and the supervisor starts the service afresh.
        // With no free slot there is no window for a capability: the call is
        // received without one and an `OPEN` is refused, rather than the
        // service ending (`slots::free` is the library's own count).
        make_room(&mut server, &mut attachment);
        // `JOIN` brings two.
        let accept = (1..=current.len().max(2) as u64).rev().find(|&most| slots::in_a_row(most)).unwrap_or(0);
        beat();
        let deadline = if BEATING.load(Ordering::Relaxed) { deadline.min(clock().saturating_add(BEAT_NS)) } else { deadline };
        let incoming = match receive(wiring::SERVICE, answer, accept, deadline) {
            Ok(incoming) => incoming,
            Err(Error::TimedOut) => {
                if !attachment.detached() && server.service.due().is_some_and(|due| clock() >= due) {
                    flush_and_watch(&mut server, &mut attachment);
                }
                continue;
            }
            Err(error) => {
                println!("files: WRONG, receive failed: {error:?}");
                return Err(error);
            }
        };
        if checkpoint_due {
            server.drained += 1;
        }
        if accept == 0 && incoming.message.label == op::OPEN {
            println!("files: no free capability slot: an OPEN is refused");
            let _ = reply(answer, &Message::new(status::FULL, [0; 4]));
            continue;
        }
        let (label, words) = (incoming.message.label, incoming.message.words);
        let all = incoming.message.slots.map(|slot| Some(u64::from(slot)).filter(|&slot| slot != u64::from(user::NO_SLOT)));
        let came = all[0];
        let supervisor = incoming.badge == proto::REWIRE_BADGE;
        let opening = incoming.badge & proto::SESSION_BADGE == 0 && label == op::OPEN && !supervisor;
        let rewiring = supervisor && matches!(label, op::REWIRE | op::JOIN);
        if !incoming.message.called() || !(opening || rewiring) {
            // Capabilities nobody asked for.
            for slot in all.into_iter().flatten() {
                let _ = delete(slot);
            }
        } else if opening {
            for slot in all[1..].iter().flatten() {
                let _ = delete(*slot);
            }
        }
        if !incoming.message.called() {
            // Nobody waits for an answer: nothing is done.
            continue;
        }
        let plain = |status: u32, words: [u64; 4]| Message::new(status, words);
        if supervisor && label == op::JOIN {
            let brought: Vec<u64> = all.into_iter().flatten().collect();
            #[cfg(feature = "usb-crash-test")]
            JOIN_ENDS.store(words[0], Ordering::Relaxed);
            join(&mut server, &mut current, &mut attachment, answer, &brought);
            continue;
        }
        if supervisor && label == op::SEPARATE {
            separate(&mut server, &mut current, &mut attachment, answer, words);
            continue;
        }
        if supervisor {
            if label == op::QUIESCE {
                let done = if attachment.detached() {
                    plain(status::FAILED, [0; 4])
                } else {
                    // The calls that wait for a group checkpoint are answered first.
                    flush_and_watch(&mut server, &mut attachment);
                    let found = server.service.quiesce(words[0]);
                    match found {
                        _ if server.service.detached() => plain(status::FAILED, [0; 4]),
                        nacre_files::service::Quiesced::Durable => plain(status::OK, [0; 4]),
                        nacre_files::service::Quiesced::Untouched => plain(status::OK, [1, 0, 0, 0]),
                        nacre_files::service::Quiesced::TakesNoWrites => plain(status::OK, [2, 0, 0, 0]),
                        nacre_files::service::Quiesced::Lost => plain(status::LOST, [0; 4]),
                    }
                };
                let _ = reply(answer, &done);
                continue;
            }
            match attachment.call(Caller::Supervisor, rewiring) {
                Verdict::Rewire => {
                    let ranges: Vec<u64> = all.into_iter().flatten().collect();
                    rewire(&mut server, &mut current, &mut attachment, answer, &ranges, accept as usize, words);
                }
                _ => {
                    for slot in all.into_iter().flatten() {
                        let _ = delete(slot);
                    }
                    let _ = reply(answer, &plain(status::UNSUPPORTED, [0; 4]));
                }
            }
            continue;
        }
        // A grant's capability opens a session and does nothing else.
        if incoming.badge & proto::SESSION_BADGE == 0 {
            if label != op::OPEN {
                let _ = reply(answer, &plain(status::NO_SESSION, [0; 4]));
                continue;
            }
            if attachment.call(Caller::Grant, false) == Verdict::Full {
                // Nothing is opened on a pool that is waiting for its driver.
                if let Some(slot) = came {
                    let _ = delete(slot);
                }
                let _ = reply(answer, &plain(status::FULL, [0; 4]));
                continue;
            }
            // A session needs a token, and one that says its client is there.
            let Some(token) = came.filter(|&token| !ended(token)) else {
                if let Some(slot) = came {
                    let _ = delete(slot);
                }
                let _ = reply(answer, &plain(status::INVALID, [0; 4]));
                continue;
            };
            // Before a newcomer is refused, the places of clients that have
            // ended are taken back.
            if server.service.sessions() == SESSIONS {
                reap(&mut server.service, &mut server.shared);
            }
            let opened = match server.service.open(incoming.badge, words[0], clock()) {
                Ok(opened) => opened,
                Err(status) => {
                    let _ = delete(token);
                    let _ = reply(answer, &plain(status, [0; 4]));
                    continue;
                }
            };
            let place = &mut server.shared[opened.slot];
            place.reclaim();
            place.token = Some(token);
            let given = derive(wiring::SERVICE, SEND, opened.badge)
                .and_then(|endpoint| derive(place.memory, READ | WRITE, 0).map(|memory| (endpoint, memory)));
            let sent = match given {
                Ok((endpoint, memory)) => {
                    let message = plain(status::OK, opened.words).with_capabilities(&[endpoint as u16, memory as u16], true);
                    let sent = reply(answer, &message);
                    if sent.is_err() {
                        let _ = delete(endpoint);
                        let _ = delete(memory);
                    }
                    sent
                }
                Err(error) => Err(error),
            };
            if let Err(error) = sent {
                // The caller went, or did not take the capabilities (it then
                // still waits: it is told), or this program ran out of slots.
                server.service.close(opened.slot);
                server.shared[opened.slot].reclaim();
                if error != Error::Gone {
                    let _ = reply(answer, &plain(status::FULL, [0; 4]));
                }
            }
            continue;
        }
        let Some(slot) = server.service.session_of(incoming.badge) else {
            let _ = reply(answer, &plain(status::NO_SESSION, [0; 4]));
            continue;
        };
        match attachment.call(Caller::Session(slot), false) {
            Verdict::Serve => {}
            Verdict::Park => {
                // Keep the caller bound to this reply object and receive with
                // another: the call waits, it is not lost (docs/restart-w2.md).
                match server.fresh(true) {
                    Some(fresh) => {
                        attachment.park(slot, Waiting { reply: answer, badge: incoming.badge, label, words, interrupted: None });
                        answer = fresh;
                    }
                    None => {
                        let _ = reply(answer, &plain(status::FULL, [0; 4]));
                    }
                }
                continue;
            }
            _ => {
                let _ = reply(answer, &plain(status::FULL, [0; 4]));
                continue;
            }
        }
        // A request that waits for a checkpoint needs a reply object to
        // receive the next call with: if every one is bound, the checkpoint
        // is waited for first (attached here: a detached service parks).
        // (Not grouped: nothing waits, and the pool is empty by design.)
        if !UNGROUPED.load(Ordering::Relaxed) && !server.can_keep() {
            wait_gap_and_flush(&mut server, &mut attachment);
            if !server.can_keep() {
                let _ = reply(answer, &Message::new(status::FULL, [0; 4]));
                continue;
            }
        }
        // Before another is made: a shell that is gone holds none of the places.
        if label == op::DERIVE {
            server.end_orphaned_grants();
        }
        // The desktop's test kernel (docs/design-ui.md stage 1): a change of
        // the never-purge mark is answered later than the shell waits. It is
        // made all the same, which the shell cannot know.
        #[cfg(feature = "desk-test")]
        if label & proto::OP_MASK == op::SET_NEVER_PURGE {
            stall();
        }
        match server.serve(answer, slot, label, words) {
            Served::Replied => {
                #[cfg(feature = "usb-crash-test")]
                if END_AFTER_ANSWER.load(Ordering::Relaxed) {
                    println!("files: ending after the answer, as the test asks");
                    user::exit();
                }
            }
            Served::Held => {
                // Not answered: the call stays bound to `answer`.
                let Some(next) = server.fresh(true) else { return Err(Error::Invalid) };
                answer = next;
            }
            Served::Lost => {
                // The driver went under this request. Its caller stays bound to
                // this reply object; the request is answered after the rewire.
                println!("files: the storage driver is gone under a request; waiting for the supervisor to say where the new one is");
                attachment.lost(clock());
                let interrupted = server.service.take_interrupted().map(|i| (i, 0));
                // An object is taken only to keep a request that can be
                // answered after the rewire: taken for none, it would be lost.
                match (server.fresh(interrupted.is_some()), interrupted) {
                    (Some(fresh), Some(_)) => {
                        attachment.park_interrupted(slot, Waiting { reply: answer, badge: incoming.badge, label, words, interrupted });
                        answer = fresh;
                    }
                    _ => {
                        // Nothing to keep it with: it is told its outcome is unknown.
                        let _ = reply(answer, &plain(status::FAILED, [0; 4]));
                    }
                }
            }
        }
    }
}

/// Slots for the next receive and an `OPEN` (`group::SHRINK_BELOW`): idle
/// reply objects are given up, and if that is not enough the group's
/// checkpoint is made, which frees those of the calls it answers.
fn make_room<D: Rewirable>(server: &mut Server<D>, attachment: &mut Attachment<Waiting>) {
    for round in 0..2 {
        while slots::free() < group::SHRINK_BELOW {
            match server.replies.give_up() {
                Some(object) => {
                    let _ = delete(object);
                }
                None => break,
            }
        }
        if slots::free() >= group::SHRINK_BELOW || round == 1 || attachment.detached() || server.service.parked() == 0 {
            return;
        }
        flush_and_watch(server, attachment);
    }
}

/// The checkpoint of the group, and a driver that went under it: the group
/// waits, whole, for the rewire.
fn flush_and_watch<D: Rewirable>(server: &mut Server<D>, attachment: &mut Attachment<Waiting>) {
    server.flush_group();
    if server.service.detached() {
        println!("files: the storage driver is gone under a checkpoint; waiting for the supervisor to say where the new one is");
        attachment.lost(clock());
    }
}

/// Waits out the gap (until it has really passed: an early return of the
/// wait must not make a checkpoint the rate bound forbids) and makes the
/// checkpoint, to free reply objects. Not when detached: the group is held
/// until the reattach.
fn wait_gap_and_flush<D: Rewirable>(server: &mut Server<D>, attachment: &mut Attachment<Waiting>) {
    if attachment.detached() {
        return;
    }
    while let Some(due) = server.service.due() {
        let left = group::remaining(clock(), due);
        if left == 0 {
            break;
        }
        let _ = wait_until(server.sleep, 0, clock().saturating_add(left));
    }
    flush_and_watch(server, attachment);
}

/// `JOIN`: a partition of the drive becomes a part of the volume, by the
/// capabilities `brought`, the driver's and the range. Between two requests, and
/// the sessions see nothing of it but the time it takes. The answer says whether
/// this service holds the partition from here on.
fn join<D: Rewirable>(server: &mut Server<D>, current: &mut Vec<D>, attachment: &mut Attachment<Waiting>, answer: u64, brought: &[u64]) {
    let began = clock();
    let refuse = |status: u32, reason: u64| {
        let _ = reply(answer, &Message::new(status, [0, reason, 0, 0]));
    };
    let give_back = || {
        for &slot in brought {
            let _ = delete(slot);
        }
    };
    // The calls that wait for a group checkpoint are answered first.
    if !attachment.detached() {
        flush_and_watch(server, attachment);
    }
    let &[driver, range] = brought else {
        give_back();
        return refuse(status::FULL, 0);
    };
    if attachment.detached() {
        give_back();
        return refuse(status::FAILED, 0);
    }
    WORK_UNTIL.store(began.saturating_add(attach::JOIN_WORK_NS), Ordering::Relaxed);
    let device = match D::beside(current, driver, range) {
        Ok(device) => device,
        Err(status) => {
            WORK_UNTIL.store(0, Ordering::Relaxed);
            give_back();
            return refuse(status, 0);
        }
    };
    #[cfg(feature = "usb-crash-test")]
    join_ends_at(nacre_supervise::off::Fault::JoinBefore);
    // No secret: it only has to differ from the other parts'.
    let time = clock().to_le_bytes();
    let id = core::array::from_fn(|n| server.boot[n] ^ time.get(n).copied().unwrap_or(0));
    #[cfg(feature = "usb-crash-test")]
    let id = join_mark(id);
    let joined = server.service.join(device.clone(), id);
    WORK_UNTIL.store(0, Ordering::Relaxed);
    let micros = clock().saturating_sub(began) / 1000;
    println!("files: a partition was to join the volume: {joined:?}, after {micros} us");
    #[cfg(feature = "usb-crash-test")]
    join_ends_at(nacre_supervise::off::Fault::JoinAfter);
    match joined {
        Joined::Done | Joined::Unknown => current.push(device),
        _ => device.give_up(),
    }
    match joined {
        Joined::Done => drop(reply(answer, &Message::new(status::OK, [0; 4]))),
        Joined::Unknown => drop(reply(answer, &Message::new(status::FAILED, [1, 0, 0, 0]))),
        Joined::Refused(reason) => refuse(status::FAILED, reason as u64 + 1),
        Joined::ReadOnly => refuse(status::READ_ONLY, 0),
        Joined::Failed => refuse(status::FAILED, 0),
    }
    if joined == Joined::Unknown {
        // The pool may be open again already, and say that it is none.
        tell_let_go(server, current);
    }
}

/// What the steps of a move took, for the log: who reads it sees how long a
/// request may have waited for one.
#[derive(Default)]
struct Pauses {
    steps: u64,
    longest: u64,
    all: u64,
    /// What was said last of why it does not go on.
    told: Option<nacre_fs::Moving>,
}

/// One step of the move of a part that is leaving, and, once it has left, word to
/// the supervisor that it may ask for it.
#[inline(never)]
fn move_on<D: Rewirable>(server: &mut Server<D>, current: &[D], pauses: &mut Pauses) {
    use nacre_fs::Moving;
    let began = clock();
    let moved = server.service.move_on(&now(server.boot));
    let took = clock().saturating_sub(began);
    pauses.steps += 1;
    pauses.longest = pauses.longest.max(took);
    pauses.all = pauses.all.saturating_add(took);
    match moved {
        Some(Moving::More) => pauses.told = None,
        Some(Moving::Done) => {
            println!("files: a partition has left the volume: {} steps, {} ms in all, the longest {} us", pauses.steps, pauses.all / 1_000_000, pauses.longest / 1000);
            *pauses = Pauses::default();
            tell_let_go(server, current);
        }
        stuck if stuck == pauses.told => {}
        Some(stuck) => {
            pauses.told = Some(stuck);
            println!("files: a partition that is leaving waits: {}", if stuck == Moving::NoRoom { "there are no free blocks to move to" } else { "some of its blocks do not read" });
        }
        None => println!("files: a step of a partition that is leaving failed; it is tried again"),
    }
}

/// The supervisor learns that a partition it gave this service is not the
/// volume's, if there is one, and asks for it (`proto::separate::LET_GO`).
fn tell_let_go<D: Rewirable>(server: &mut Server<D>, current: &[D]) {
    if server.service.not_held(current).is_some() {
        let _ = user::signal(wiring::SERVING);
    }
}

/// `SEPARATE`: what the supervisor asks about a part that leaves, between two
/// requests.
#[inline(never)]
fn separate<D: Rewirable>(server: &mut Server<D>, current: &mut Vec<D>, attachment: &mut Attachment<Waiting>, answer: u64, words: [u64; 4]) {
    use proto::separate as ask;
    let [what, place, shown, _] = words;
    let changes = matches!(what, ask::BEGIN | ask::STOP | ask::GIVE_UP);
    if changes && !attachment.detached() {
        // The calls that wait for a group checkpoint are answered first.
        flush_and_watch(server, attachment);
    }
    let said = if attachment.detached() {
        Message::new(status::FAILED, Separated::Failed.words())
    } else if what == ask::ROOM {
        match server.service.room_to_separate(place) {
            Some(room) => Message::new(status::OK, [room.holds, room.free, room.missing, room.for_programs]),
            None => Message::new(status::NOT_FOUND, [0; 4]),
        }
    } else if what == ask::LET_GO {
        match server.service.not_held(current).filter(|_| current.len() > 1) {
            Some(at) => {
                let gone = current.remove(at);
                let place = gone.place().unwrap_or(0);
                gone.give_up();
                println!("files: the partition at {place} is not the volume's and is let go");
                Message::new(status::OK, [1, place, 0, 0])
            }
            None => Message::new(status::OK, [0; 4]),
        }
    } else if changes {
        WORK_UNTIL.store(clock().saturating_add(attach::JOIN_WORK_NS), Ordering::Relaxed);
        let done = match what {
            ask::BEGIN => server.service.separate(place),
            ask::STOP => server.service.stop_separating(),
            _ => server.service.give_up_unread(shown),
        };
        WORK_UNTIL.store(0, Ordering::Relaxed);
        println!("files: a partition was to {}: {done:?}", ["leave", "stay", "leave without what does not read"][(what - ask::BEGIN) as usize]);
        Message::new(if done == Separated::Done { status::OK } else { status::FAILED }, done.words())
    } else {
        Message::new(status::UNSUPPORTED, [0; 4])
    };
    let _ = reply(answer, &said);
}

/// The number of a part that is to join, by which the driver knows its label where
/// the test has it end there.
#[cfg(feature = "usb-crash-test")]
fn join_mark(mut id: [u8; 16]) -> [u8; 16] {
    if JOIN_ENDS.load(Ordering::Relaxed) == nacre_supervise::off::Fault::JoinWriting as u64 {
        id[..8].copy_from_slice(&nacre_supervise::off::JOIN_MARK);
    }
    id
}

/// This program ends here, if the test names this place.
#[cfg(feature = "usb-crash-test")]
fn join_ends_at(place: nacre_supervise::off::Fault) {
    if JOIN_ENDS.load(Ordering::Relaxed) == place as u64 {
        println!("files: ending in a join, as the test asks");
        user::exit();
    }
}

/// `REWIRE`: the driver was replaced; `ranges` are the new one's, for each
/// partition of the volume in the order they were given at the start. Joins them,
/// flushes, opens the pool again in place and answers the supervisor; then the
/// request the loss interrupted and the calls that waited are answered, in
/// order. `room`: how many capabilities could come with the call, which takes
/// free slots in a row.
fn rewire<D: Rewirable>(
    server: &mut Server<D>,
    current: &mut Vec<D>,
    attachment: &mut Attachment<Waiting>,
    answer: u64,
    ranges: &[u64],
    room: usize,
    words: [u64; 4],
) {
    let (read_only, driver) = (words[0] != 0, words[1]);
    // Every call of the work below gives up in time for the supervisor to hear
    // the answer (`attach::REWIRE_WORK_NS` against its `REWIRE_ANSWER_NS`),
    // the reads that open the pool again among them.
    WORK_UNTIL.store(clock().saturating_add(attach::REWIRE_WORK_NS), Ordering::Relaxed);
    let refuse = |status: u32, why: &str| {
        WORK_UNTIL.store(0, Ordering::Relaxed);
        println!("files: the supervisor's new driver is not taken: {why}");
        for &range in ranges {
            let _ = delete(range);
        }
        let _ = reply(answer, &Message::new(status, [0; 4]));
    };
    if room < current.len() {
        refuse(status::FULL, "too few free capability slots in a row for a range of each partition");
        return;
    }
    if ranges.len() != current.len() {
        refuse(status::INVALID, "there is not one range for each partition of the volume");
        return;
    }
    // A service that has not noticed the loss (nobody called, nothing was due)
    // is asked of its old driver; one that answers is not gone, and a rewire
    // would throw away what it has not yet made durable for nothing.
    if !server.service.detached() {
        // One driver serves them all.
        match current[0].driver_state() {
            Probe::Gone => {}
            Probe::Answers => {
                refuse(status::INVALID, "the old driver still answers: nothing was lost, nothing is rewired");
                return;
            }
            Probe::Silent => {
                refuse(status::INVALID, "the old driver did not answer in time: it is not known to be gone, nothing is rewired");
                return;
            }
        }
    }
    // What the last driver was sent is as if it had never been flushed.
    UNFLUSHED.store(true, Ordering::Relaxed);
    let joined: Result<Vec<(D, bool)>, u32> = current.iter().zip(ranges).map(|(part, &range)| part.rewired(range, read_only)).collect();
    let joined = match joined {
        Ok(joined) => joined,
        Err(status) => {
            refuse(status, "the range or the driver did not do as the pool needs");
            return;
        }
    };
    // The old ranges go, the new ones are the pool's. From here the devices are
    // the new driver's; the flag of the loss is cleared before the pool opens.
    for old in current.iter().filter_map(D::range_slot).filter(|old| !ranges.contains(old)) {
        let _ = delete(old);
    }
    DRIVER_LOST.store(false, Ordering::Relaxed);
    // One drive under them all: a flush through any partition is the drive's,
    // and nothing was written since. One that takes no writes cannot ask for it.
    let flushed = joined.iter().any(|(_, flushed)| *flushed);
    *current = joined.into_iter().map(|(part, _)| part).collect();
    let opened = server.service.rewire_parts(current.clone(), flushed);
    WORK_UNTIL.store(0, Ordering::Relaxed);
    match opened {
        Ok(()) => {}
        Err(error) => {
            println!("files: the pool did not open on the new driver: {error:?}");
            if server.service.take_alarm() {
                println!("files: WRONG, the new driver holds another pool, or an older state of this one: not served");
            }
            let _ = reply(answer, &Message::new(status::FAILED, [0; 4]));
            return;
        }
    }
    attachment.rewired();
    println!("files: reattached (driver instance {driver}, generation {:#x})", server.service.generation());
    let _ = reply(answer, &Message::new(status::OK, [0; 4]));
    // Left before the supervisor asked for it, or found not to have joined.
    tell_let_go(server, current);
    // The group that waited for a checkpoint when the driver went: every
    // member is answered by what the pool holds now, once, and none is
    // applied again. Before the calls that waited without being run.
    let resolved = server.service.resolve_parked();
    if server.service.take_alarm() {
        println!("files: WRONG, the pool after the rewire is older than a commit that was waiting for a checkpoint began on: answered FAILED");
    }
    if !resolved.is_empty() {
        println!("files: {} commits that waited for a checkpoint are answered by the pool after the rewire", resolved.len());
    }
    server.send_group(resolved);
    drain(server, attachment);
}

/// Answers what waited, in order, once the pool is open again: the interrupted
/// request first (a read once more, a durable commit by what the pool holds,
/// anything else `FAILED`), then the calls that came after the loss. If the
/// driver goes again meanwhile the rest wait for the next rewire.
fn drain<D: Rewirable>(server: &mut Server<D>, attachment: &mut Attachment<Waiting>) {
    while let Some(parked) = attachment.next() {
        let mut waiting = parked.what;
        // The client may have gone and its place been given to another.
        let Some(slot) = server.service.session_of(waiting.badge) else {
            let _ = reply(waiting.reply, &Message::new(status::NO_SESSION, [0; 4]));
            server.release(waiting.reply);
            continue;
        };
        match waiting.interrupted.take() {
            None => {
                match server.serve(waiting.reply, slot, waiting.label, waiting.words) {
                    Served::Lost => {
                        // Its own run met the loss: it is the interrupted one now.
                        attachment.lost(clock());
                        match server.service.take_interrupted() {
                            Some(i) => {
                                waiting.interrupted = Some((i, 0));
                                attachment.put_back(nacre_files::attach::Parked { slot, what: waiting });
                            }
                            None => {
                                let _ = reply(waiting.reply, &Message::new(status::FAILED, [0; 4]));
                                server.release(waiting.reply);
                            }
                        }
                    }
                    // Applied, and bound to its reply object still, until the checkpoint.
                    Served::Held => {}
                    Served::Replied => server.release(waiting.reply),
                }
            }
            Some((interrupted, reruns)) => {
                let place = &server.shared[slot];
                // The request's bytes again, as for any request: copied out once.
                let input = proto::input_len(waiting.label, waiting.words).unwrap_or(0);
                // SAFETY: as in `Server::serve`.
                let copied = unsafe { guarded::copy_in(place.at.get() as *const u8, &mut server.private[..input]) };
                if let Err(lost) = copied {
                    panic!("the service lost its own memory at {:#x}", lost.address);
                }
                let began = clock();
                let done = server.service.resolve(interrupted, reruns, &mut server.private, &now(server.boot));
                if server.service.take_alarm() {
                    println!("files: WRONG, the pool after the rewire is older than the request that was running began on (label {:#x}): answered FAILED", waiting.label);
                }
                let outcome = if server.service.detached() {
                    // It met the loss again: not run a third time.
                    let _ = server.service.take_interrupted();
                    attachment.lost(clock());
                    Message::new(status::FAILED, [0; 4])
                } else {
                    server.outcome(slot, waiting.label, done, began)
                };
                println!(
                    "files: the request the driver's end interrupted (label {:#x}) is answered {}",
                    waiting.label, outcome.label
                );
                server.send(waiting.reply, slot, waiting.label, outcome);
                server.release(waiting.reply);
            }
        }
    }
}

/// Answers `FAILED` to every call, so that a client of a partition that was
/// refused is told and does not wait. Nothing is touched.
fn refuse_every_call() -> ! {
    let Ok(answer) = create_reply(BUDGET) else { user::thread_exit() };
    loop {
        let Ok(incoming) = receive(wiring::SERVICE, answer, 1, NEVER) else { user::thread_exit() };
        let came = incoming.message.slots[0];
        if came != user::NO_SLOT {
            let _ = delete(u64::from(came));
        }
        if incoming.message.called() {
            let _ = reply(answer, &Message::new(status::FAILED, [0; 4]));
        }
    }
}

/// Closes the sessions of clients that have ended.
fn reap<D: BlockDevice + Clone>(service: &mut Service<D>, shared: &mut [Shared; SESSIONS]) {
    for (slot, place) in shared.iter_mut().enumerate() {
        if service.is_open(slot) && place.token.is_none_or(ended) {
            service.close(slot);
            place.reclaim();
        }
    }
}

// ---- the data partition ----

/// Says how deep the stack of this client has been, and `WRONG`, which fails a
/// boot of the matrix, when an eighth or less of it was left: before a client
/// runs off its end and is missed only by what it did not say.
#[inline(never)]
fn say_stack() {
    let size = user::spawn::STACK_PAGES * PAGE as u64;
    let used = user::stack::used(user::spawn::STACK_PAGES);
    let wrong = if used > size / 8 * 7 { "WRONG, " } else { "" };
    println!("files: {wrong}{used} of {size} bytes of the client's stack used at the deepest so far");
}

/// Counts the boots of this pool in `/boots`, so that one boot can see what an
/// earlier one wrote (`docs/design-files-on-disk.md` section 3).
#[inline(never)]
fn note(argument: usize) -> Result<(), &'static str> {
    let Some(mut session) = served()? else { return Ok(()) };
    let (file, boots) = match session.lookup(proto::ROOT_HANDLE, 0, "boots") {
        Ok(file) => (Some(file), read_boots(&mut session, file)?),
        Err(Refused::Status(status::NOT_FOUND)) => (None, 0),
        Err(_) => return Err("could not look for the boot counter"),
    };
    let txn = session.begin().map_err(|_| "could not begin")?;
    let file = match file {
        Some(file) => file,
        None => session.create(proto::ROOT_HANDLE, txn, "boots", kind::FILE, 0, false).map_err(|_| "could not create")?,
    };
    let now = boots + 1;
    session.write(file, txn, 0, &now.to_le_bytes(), false).map_err(|_| "could not write")?;
    session.commit(txn, true).map_err(|_| "could not commit")?;
    println!("files: boot {now} of this pool");
    // A second client, in a thread with a session of its own, commits at the
    // same time: the service groups their commits (`docs/design-storage-perf.md`
    // 4.13), and a kill may land among a group's checkpoint.
    if argument as u64 & wiring::NOTE_SHORT != 0 {
        SECOND_COUNT.store(CHURN_SECOND_SHORT, core::sync::atomic::Ordering::SeqCst);
    }
    let second = start_second_churn();
    let result = churn(&mut session, "", CHURN);
    if let Some(done) = second {
        let _ = wait_until(done, 0, clock().saturating_add(RESTART_WAIT));
    }
    result
}

/// The notification the second churning client signals when it ends.
static SECOND_DONE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Where its stack is mapped, and how many pages it has.
const SECOND_STACK_AT: Spot = user::spot!(0xa800_0000, SECOND_STACK_PAGES * PAGE);
const SECOND_STACK_PAGES: usize = 16;

extern "C" fn second_churn(_: usize) -> ! {
    match served() {
        Ok(Some(mut session)) => {
            if let Err(error) = churn(&mut session, "2", SECOND_COUNT.load(core::sync::atomic::Ordering::SeqCst)) {
                println!("files: WRONG, the second churning client failed: {error}");
            }
        }
        Ok(None) => {}
        Err(error) => println!("files: WRONG, the second churning client could not open a session: {error}"),
    }
    let _ = user::signal(SECOND_DONE.load(core::sync::atomic::Ordering::SeqCst));
    user::thread_exit()
}

/// Starts the second churning client; its notification, if it started.
fn start_second_churn() -> Option<u64> {
    let started = (|| -> Result<u64, Error> {
        let done = create_notification(BUDGET)?;
        SECOND_DONE.store(done, core::sync::atomic::Ordering::SeqCst);
        let stack = allocate(SECOND_STACK_PAGES)?;
        map(stack, SECOND_STACK_AT.at(SECOND_STACK_PAGES * PAGE))?;
        let thread = user::thread_create(BUDGET)?;
        user::thread_start(thread, second_churn, SECOND_STACK_AT.here() + SECOND_STACK_PAGES * PAGE, 0)?;
        delete(thread)?;
        Ok(done)
    })();
    match started {
        Ok(done) => Some(done),
        Err(error) => {
            println!("files: WRONG, the second churning client did not start: {error:?}");
            None
        }
    }
}

/// Durable commits, one after another, for a machine to be killed among
/// (`docs/design-files-on-disk.md` section 6.1). `/churn` holds a number and
/// its hash; `files: durable k` is printed only once the commit that wrote `k`
/// has been answered. The second client's file is `/churn2` and its lines say
/// `durable2` and `churn2`.
const CHURN: u64 = 200;
/// The second client makes half as many: it is there so that the first
/// one's commits are grouped with another's, and the lines that start
/// the service many times pay for every commit.
const CHURN_SECOND: u64 = 100;
/// The second client's commits in a restart or rewire line: those lines make
/// four boots, and the kills, not the count, are what they test.
const CHURN_SECOND_SHORT: u64 = 20;
/// How many commits the second client makes in this boot.
static SECOND_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(CHURN_SECOND);

fn churn(session: &mut Session, tag: &str, count: u64) -> Result<(), &'static str> {
    let name = if tag.is_empty() { "churn" } else { "churn2" };
    let (mut file, found) = match session.lookup(proto::ROOT_HANDLE, 0, name) {
        Ok(file) => (Some(file), read_churn(session, file)?),
        Err(Refused::Status(status::NOT_FOUND)) => (None, 0),
        Err(_) => return Err("could not look for the churn file"),
    };
    match file {
        Some(_) => println!("files: churn{tag} found {found}"),
        None => println!("files: churn{tag} found none"),
    }
    for k in found + 1..=found + count {
        let txn = session.begin().map_err(|_| "could not begin")?;
        let handle = match file {
            Some(file) => file,
            None => session
                .create(proto::ROOT_HANDLE, txn, name, kind::FILE, 0, false)
                .map_err(|_| "could not create")?,
        };
        session.write(handle, txn, 0, &churn_record(k), false).map_err(|_| "could not write")?;
        session.commit(txn, true).map_err(|_| "could not commit")?;
        println!("files: durable{tag} {k}");
        // The handle a create answers is good after its commit.
        file = Some(handle);
    }
    Ok(())
}

fn churn_record(k: u64) -> [u8; 40] {
    let mut record = [0; 40];
    record[..8].copy_from_slice(&k.to_le_bytes());
    record[8..].copy_from_slice(&nacre_fs::blake3::hash(&k.to_le_bytes()));
    record
}

fn read_churn(session: &mut Session, file: u64) -> Result<u64, &'static str> {
    let mut record = [0u8; 40];
    if !matches!(session.read(file, 0, 0, &mut record), Ok(40)) {
        return Err("could not read the churn file");
    }
    let k = u64::from_le_bytes(record[..8].try_into().map_err(|_| "could not read the churn file")?);
    if record != churn_record(k) {
        return Err("the churn file does not hold its own hash");
    }
    Ok(k)
}

// ---- the restart tests (`restart-test`, docs/restart-r3.md) ----

/// How long a client waits for the supervisor to bring the service back, or
/// for the kill it asked for to take effect.
const RESTART_WAIT: u64 = 60_000_000_000;

/// The most commits between two kills.
const KILL_GAP: u64 = 24;

/// How many non-durable commits' places are kept to ask `SYNC` about.
const KEPT: usize = 8;

/// One commit of `file` holding `value`, durable or not: where it landed, or
/// the error that cost the session, with the step it came at in `stage`.
fn commit_record(
    session: &mut Session,
    file: u64,
    value: u64,
    durable: bool,
    stage: &mut &'static str,
    names: [&'static str; 3],
) -> Result<user::files::Landed, Refused> {
    *stage = names[0];
    let txn = session.begin()?;
    *stage = names[1];
    session.write(file, txn, 0, &churn_record(value), false)?;
    *stage = names[2];
    session.commit(txn, durable)
}

/// Opens a session again after the service was lost, and answers it with the
/// handle and value of `/churn` (a record with its hash: a commit is whole or
/// absent). `lost` is the dead session's generation.
fn come_back(grant: u64, lost: u64) -> Result<(Session, u64, u64), &'static str> {
    let mut session = Session::reopen(grant, lost).map_err(|_| "could not open a session after the restart")?;
    if !session.restarted {
        return Err("the new session has the old generation");
    }
    let churn = session.lookup(proto::ROOT_HANDLE, 0, "churn").map_err(|_| "no churn file after the restart")?;
    let found = read_churn(&mut session, churn)?;
    Ok((session, churn, found))
}

/// What the restart client knows of its own commits.
struct Churn {
    session: Session,
    churn: u64,
    atomic: u64,
    /// The highest `/churn` value a durable commit was answered for.
    answered: u64,
    /// The next one to commit.
    next: u64,
    /// `/atomic` values (non-durable commits) answered, and how many of them a
    /// later answered durable commit covers: those must survive.
    m: u64,
    covered: u64,
    /// Where the last durable commit, and the last few non-durable ones, landed.
    landed: Option<user::files::Landed>,
    kept: [Option<user::files::Landed>; KEPT],
    kept_next: usize,
    /// Restarts seen.
    seen: u32,
}

impl Churn {
    /// A durable commit of `/churn`, then a non-durable one of `/atomic`.
    /// What was answered is recorded before an error is returned.
    fn round(&mut self, stage: &mut &'static str) -> Result<(), Refused> {
        let k = self.next;
        let done = commit_record(&mut self.session, self.churn, k, true, stage, ["begin", "write", "commit"])?;
        self.answered = k;
        self.landed = Some(done);
        // Everything committed before a durable commit is durable with it.
        self.covered = self.m;
        println!("files: durable {k}");
        let landed = commit_record(&mut self.session, self.atomic, self.m + 1, false, stage, ["atomic-begin", "atomic-write", "atomic-commit"])?;
        self.m += 1;
        self.kept[self.kept_next % KEPT] = Some(landed);
        self.kept_next += 1;
        self.next = k + 1;
        Ok(())
    }

    /// The session was lost: reopen it and check what the pool holds. Every
    /// durable commit answered is there; each record is whole; a commit of the
    /// old generation, durable or not, is `LOST` to `SYNC`, never `OK`.
    fn recover(&mut self, stage: &str, error: Refused) -> Result<(), &'static str> {
        self.seen += 1;
        let generation = self.session.generation;
        let attempt = self.next;
        println!("files: restart {}: the session was lost in {stage} of round {attempt} ({error:?}); outcome unknown", self.seen);
        let (mut again, churn, found) = come_back(wiring::SERVICE, generation)?;
        let atomic = again.lookup(proto::ROOT_HANDLE, 0, "atomic").map_err(|_| "no atomic file after the restart")?;
        let value = read_churn(&mut again, atomic)?;
        println!("files: restart {}: reopened, generation {generation:#x} -> {:#x}", self.seen, again.generation);
        if found < self.answered {
            println!("files: WRONG, LOST: the pool holds commit {found} and the client was answered for {}", self.answered);
            return Err("an answered commit is gone");
        }
        if found > attempt {
            println!("files: WRONG, the pool holds commit {found}, more than was ever asked");
            return Err("a commit that was never asked for");
        }
        // The non-durable ones: those a durable commit covers are there; one
        // more may be, whole, unanswered; the rest are gone whole.
        if value < self.covered {
            println!("files: WRONG, LOST: a non-durable commit {value} that a durable one covered ({}) is gone", self.covered);
            return Err("a covered commit is gone");
        }
        if value > self.m + 1 {
            println!("files: WRONG, the atomic file holds {value}, more than was ever asked");
            return Err("a commit that was never asked for");
        }
        let unanswered = found == attempt || value == self.m + 1;
        println!(
            "files: restart {}: in flight: {}; churn found {found} (answered {}), atomic found {value} (covered {}, answered {})",
            self.seen,
            if unanswered { "landed, unanswered" } else { "absent" },
            self.answered,
            self.covered,
            self.m
        );
        self.session = again;
        for place in self.kept.iter().copied().flatten().chain(self.landed) {
            match self.session.sync_to(place) {
                Err(Refused::Status(status::LOST)) => {}
                other => {
                    println!("files: WRONG, SYNC of a commit of the old generation answered {other:?}");
                    return Err("a stale SYNC was not LOST");
                }
            }
        }
        println!("files: restart {}: SYNC of the old generation answered LOST", self.seen);
        self.churn = churn;
        self.atomic = atomic;
        self.answered = found;
        self.next = found + 1;
        self.m = value;
        self.covered = value;
        self.landed = None;
        self.kept = [None; KEPT];
        self.kept_next = 0;
        say_stack();
        Ok(())
    }
}

impl Churn {
    /// The storage driver was replaced under this **kept** session
    /// (`docs/restart-w2.md`): the session, its handles and the service stay;
    /// the pool was opened again, so the generation is another, open
    /// transactions are gone, and the request that was in flight is answered
    /// once, or not at all (`error` is `None` for a client that was answered
    /// `OK` and saw only the generation change). Every durable commit answered
    /// is there; each record is whole; a commit of the old generation, durable
    /// or not, is `LOST` to `SYNC`, never `OK`.
    fn resume(&mut self, stage: &str, error: Option<Refused>) -> Result<(), &'static str> {
        self.seen += 1;
        let generation = self.session.generation;
        let attempt = self.next;
        match error {
            Some(error) => println!("files: rewire {}: the session was kept through {stage} of round {attempt} ({error:?}); outcome unknown", self.seen),
            None => println!("files: rewire {}: the session was kept; every request of round {attempt} so far was answered", self.seen),
        }
        // A fresh answer to learn the generation, if no answer has told it yet.
        if !self.session.reopened {
            self.session.info().map_err(|_| "the kept session did not answer")?;
        }
        if !self.session.reopened {
            println!("files: WRONG, a request failed and the pool was not opened again");
            return Err("a kept session failed without a rewire");
        }
        self.session.reopened = false;
        let found = read_churn(&mut self.session, self.churn)?;
        let value = read_churn(&mut self.session, self.atomic)?;
        println!("files: rewire {}: kept, generation {generation:#x} -> {:#x}", self.seen, self.session.generation);
        if found < self.answered {
            println!("files: WRONG, LOST: the pool holds commit {found} and the client was answered for {}", self.answered);
            return Err("an answered commit is gone");
        }
        if found > attempt {
            println!("files: WRONG, the pool holds commit {found}, more than was ever asked");
            return Err("a commit that was never asked for");
        }
        if value < self.covered {
            println!("files: WRONG, LOST: a non-durable commit {value} that a durable one covered ({}) is gone", self.covered);
            return Err("a covered commit is gone");
        }
        if value > self.m + 1 {
            println!("files: WRONG, the atomic file holds {value}, more than was ever asked");
            return Err("a commit that was never asked for");
        }
        let unanswered = found == attempt || value == self.m + 1;
        println!(
            "files: rewire {}: in flight: {}; churn found {found} (answered {}), atomic found {value} (covered {}, answered {})",
            self.seen,
            if unanswered { "landed, unanswered" } else { "absent" },
            self.answered,
            self.covered,
            self.m
        );
        for place in self.kept.iter().copied().flatten().chain(self.landed) {
            let now = self.session.generation;
            match self.session.sync_to(place) {
                // A commit the rewired service itself answered for (a durable
                // commit the loss interrupted, found in the pool) names the new
                // generation, and is good in it.
                Ok(_) if place.generation == now => {}
                Err(Refused::Status(status::LOST)) if place.generation != now => {}
                other => {
                    println!("files: WRONG, SYNC of a commit of generation {:#x} (now {now:#x}) answered {other:?}", place.generation);
                    return Err("a SYNC across the rewire was wrong");
                }
            }
        }
        println!("files: rewire {}: SYNC of the old generation answered LOST", self.seen);
        self.answered = found;
        self.next = found + 1;
        self.m = value;
        self.covered = value;
        self.landed = None;
        self.kept = [None; KEPT];
        self.kept_next = 0;
        say_stack();
        Ok(())
    }
}

/// Commits among kills of the service itself (`restart-test`): the root task
/// ends the service, after a pause it draws, when this program signals, and
/// starts another. Each round is a durable commit and a non-durable one, so
/// that a kill finds requests of both kinds in flight.
#[inline(never)]
fn restart_churn(argument: usize) -> Result<(), &'static str> {
    use nacre_supervise::kills;
    let kills_wanted = ((argument >> 8) & 0xff) as u32;
    let seed = ((argument >> 16) & 0xffff_ffff) as u64;
    // The service is to keep this session across every end of the driver.
    let keep = argument as u64 & wiring::KEEP_SESSION != 0;
    let mut session = served()?.ok_or("no session")?;
    let churn = session.lookup(proto::ROOT_HANDLE, 0, "churn").map_err(|_| "no churn file")?;
    let found = read_churn(&mut session, churn)?;
    println!("files: restart churn found {found}");
    say_stack();
    // The file of non-durable commits, once.
    let atomic = match session.lookup(proto::ROOT_HANDLE, 0, "atomic") {
        Ok(handle) => handle,
        Err(Refused::Status(status::NOT_FOUND)) => {
            let txn = session.begin().map_err(|_| "could not begin")?;
            session.create(proto::ROOT_HANDLE, txn, "atomic", kind::FILE, 0, false).map_err(|_| "could not create")?;
            session.commit(txn, true).map_err(|_| "could not commit")?;
            let handle = session.lookup(proto::ROOT_HANDLE, 0, "atomic").map_err(|_| "no atomic file")?;
            let txn = session.begin().map_err(|_| "could not begin")?;
            session.write(handle, txn, 0, &churn_record(0), false).map_err(|_| "could not write")?;
            session.commit(txn, true).map_err(|_| "could not commit")?;
            handle
        }
        Err(_) => return Err("could not look for the atomic file"),
    };
    let m = read_churn(&mut session, atomic)?;
    let mut state = Churn {
        session,
        churn,
        atomic,
        answered: found,
        next: found + 1,
        m,
        covered: m,
        landed: None,
        kept: [None; KEPT],
        kept_next: 0,
        seen: 0,
    };
    // About a gap to a kill, and room to spare.
    let last = found + u64::from(kills_wanted) * (KILL_GAP + 8) + 40;
    let (mut asked, mut since) = (0u32, 0u64);
    let give_up = clock() + RESTART_WAIT * 4;
    while state.next <= last || state.seen < asked {
        if clock() > give_up {
            return Err("the kill asked for never took effect");
        }
        let mut stage = "none";
        let outcome = if state.next <= last {
            state.round(&mut stage)
        } else {
            // The churn is done and the last kill is still to be seen: ask
            // something of the service until it is lost.
            state.session.info().map(drop)
        };
        match outcome {
            Ok(()) if keep && state.session.reopened => {
                // Answered, and the pool was opened again in between.
                state.resume(stage, None)?;
                since = 0;
            }
            Ok(()) => {
                since += 1;
                // The next kill only when the last one was seen: a signal the
                // supervisor has not acted on cannot be told from one it has.
                if asked == state.seen && asked < kills_wanted && since >= kills::gap(seed, asked, KILL_GAP) {
                    user::signal(wiring::KILL).map_err(|_| "could not ask for a kill")?;
                    asked += 1;
                    since = 0;
                }
            }
            Err(error) if keep && error.session_lost() => {
                println!("files: WRONG, the session was lost in {stage} ({error:?}) and the service was to keep it");
                return Err("a kept session was lost");
            }
            Err(error) if keep && matches!(error, Refused::Status(_)) => {
                state.resume(stage, Some(error))?;
                since = 0;
            }
            Err(error) if error.session_lost() => {
                state.recover(stage, error)?;
                since = 0;
            }
            Err(_) => return Err("a commit failed"),
        }
    }
    if keep {
        println!("files: rewire churn done: {} rewires, durable up to {}", state.seen, state.answered);
    } else {
        println!("files: restart churn done: {} restarts, durable up to {}", state.seen, state.answered);
    }
    if state.seen != kills_wanted {
        return Err("not every kill was seen");
    }
    Ok(())
}

/// A client that only reads, on one session, for as long as it is allowed to
/// (`docs/restart-w2.md`): while the storage driver is ended and the service is
/// put on a new one, its calls wait and are answered, its session and its
/// handle stay good, and `/churn` is whole and never goes back. It is ended by
/// the root task when the writer is done.
#[inline(never)]
fn reader() -> Result<(), &'static str> {
    let mut session = served()?.ok_or("no session")?;
    let churn = session.lookup(proto::ROOT_HANDLE, 0, "churn").map_err(|_| "no churn file")?;
    let sleep = create_notification(BUDGET).map_err(|_| "no notification")?;
    let (mut reads, mut changes, mut last) = (0u64, 0u32, 0u64);
    // The pool was opened again since the churn last went forward.
    let mut reopened_since = false;
    loop {
        let mut record = [0u8; 40];
        match session.read(churn, 0, 0, &mut record) {
            Ok(40) => {}
            Ok(_) => return Err("a short read of the churn file"),
            Err(error) => {
                println!("files: WRONG, a read of the reader failed: {error:?}");
                return Err("a read failed");
            }
        }
        let k = u64::from_le_bytes(record[..8].try_into().map_err(|_| "short record")?);
        if record != churn_record(k) {
            println!("files: WRONG, the reader read a record that is not whole");
            return Err("a torn record");
        }
        if k < last {
            // A durable commit is read before its checkpoint (group commit,
            // `docs/design-storage-perf.md` 4.13): if the driver goes and the
            // pool is opened again, it is gone, and so is no more than what
            // waited for that checkpoint. Only that, and only across a reopen.
            if session.info().is_ok() && session.reopened {
                reopened_since = true;
            }
            // One writer, and at most one durable commit waits for its checkpoint.
            if !reopened_since || last - k > 1 {
                println!("files: WRONG, the reader read {k} after {last}");
                return Err("the churn went back");
            }
            println!("files: reader: {k} after {last}: a commit that was read before its checkpoint went with the reopen");
            reopened_since = false;
        }
        if k > last {
            reopened_since = false;
        }
        last = k;
        reads += 1;
        if reads % 8 == 0 {
            // The generation, so that a pool opened again under this session shows.
            session.info().map_err(|_| "the reader's session was lost")?;
            if session.reopened {
                session.reopened = false;
                reopened_since = true;
                changes += 1;
                println!("files: reader: the pool was opened again under the session ({changes}), churn {last}, {reads} reads");
            }
        }
        let _ = wait_until(sleep, 0, clock() + 3_000_000);
    }
}

/// A session capability kept across a restart (`restart-test=stale`): it must
/// answer `GONE` or be answered `NO_SESSION`, never what a session of the new
/// instance would, and a session opened after the restart goes on.
#[inline(never)]
fn stale_session(argument: usize) -> Result<(), &'static str> {
    let mut old = served()?.ok_or("no session")?;
    let stale = old.endpoint();
    let lost_generation = old.generation;
    let file = old.lookup(proto::ROOT_HANDLE, 0, "churn").map_err(|_| "no churn file")?;
    let found = read_churn(&mut old, file)?;
    let landed = commit_record(&mut old, file, found + 1, true, &mut "", [""; 3]).map_err(|_| "the first commit failed")?;
    println!("files: stale: durable {} in generation {:#x}", found + 1, landed.generation);
    user::signal(wiring::KILL).map_err(|_| "could not ask for a kill")?;
    let _ = argument;
    // Through the old capability, again and again, until the old instance is
    // gone: first answers, then the end. What it must never do is answer as a
    // session of another instance.
    let give_up = clock() + RESTART_WAIT;
    let info = Message::new(op::INFO, [0; 4]);
    let how = loop {
        match call(stale, &info, 0, clock() + 2_000_000_000) {
            Ok(answer) if answer.label == status::OK && answer.words[0] >> 32 == lost_generation >> 32 => {}
            Ok(answer) if answer.label == status::NO_SESSION => break "NO_SESSION",
            Ok(answer) => {
                println!("files: WRONG, the old session answered {:#x} {:?}", answer.label, answer.words);
                return Err("a stale session got an answer");
            }
            Err(Error::Gone) => break "GONE",
            Err(Error::NoCapability) => break "NO_CAPABILITY",
            Err(Error::TimedOut) => return Err("a call through the old session hung"),
            Err(_) => break "an error",
        }
        if clock() > give_up {
            return Err("the old session was never lost");
        }
    };
    println!("files: stale: a call through the old session capability answered {how}");
    let (mut fresh, handle, now) = come_back(wiring::SERVICE, lost_generation)?;
    if now < found + 1 {
        println!("files: WRONG, LOST: the pool holds commit {now} and the client was answered for {}", found + 1);
        return Err("an answered commit is gone");
    }
    // The old capability once more, with a session of the new instance live.
    match call(stale, &info, 0, clock() + 5_000_000_000) {
        Ok(answer) if answer.label == status::NO_SESSION => {
            println!("files: stale: and again, with a new session open, it answered NO_SESSION")
        }
        Err(Error::Gone | Error::NoCapability) => {
            println!("files: stale: and again, with a new session open, it still did not answer")
        }
        other => {
            println!("files: WRONG, the old session capability answered {other:?} beside a new instance's session");
            return Err("a stale session got an answer");
        }
    }
    // The new session is its own: its answers are its own.
    let written = commit_record(&mut fresh, handle, now + 1, true, &mut "", [""; 3]).map_err(|_| "the new session could not commit")?;
    if written.generation == landed.generation {
        return Err("the new instance has the old generation");
    }
    if read_churn(&mut fresh, handle)? != now + 1 {
        return Err("the new session reads another's churn");
    }
    println!("files: stale: the new session committed {} in generation {:#x}, not {:#x}", now + 1, written.generation, landed.generation);
    println!("files: stale: done");
    Ok(())
}
// ---- the storage bench (docs/storage-bench.md) ----

/// The file the bench leaves, so that the second start of the pool can say it
/// is the same one.
const BENCH_MARKER: &str = "bench-marker";
/// The request that leaves bytes of a transaction in the service's memory
/// until it commits: a transaction of this many bytes at most.
const BENCH_TXN: u64 = 512 << 10;

#[inline(never)]
fn bench() -> Result<(), &'static str> {
    use nacre_files::bench::{COMMITS, IDLE_COMMITS, PHASE_BYTES, SIZES, kib_per_second, pattern, spread};
    if served()?.is_none() {
        return Ok(());
    }
    println!("bench: storage bench: {} KiB written and read back at each request size, {COMMITS} durable commits", PHASE_BYTES >> 10);
    println!("bench: the figures are this machine's; under QEMU they are emulation, not a drive's");
    let mut data = vec![0u8; BUFFER];
    for size in SIZES {
        let size = size.min(BUFFER);
        let mut session = Session::open(wiring::SERVICE).map_err(|_| "could not open a session")?;
        let name = format!("bench-{size}");
        if let Ok(old) = session.lookup(proto::ROOT_HANDLE, 0, &name) {
            let _ = session.release(old);
            session.remove(proto::ROOT_HANDLE, 0, &name, false).map_err(|_| "could not remove the file of an earlier run")?;
        }
        let mut requests = 0u64;
        let began = clock();
        let mut file = None;
        let mut offset = 0u64;
        while offset < PHASE_BYTES {
            let txn = session.begin().map_err(|_| "could not begin")?;
            requests += 1;
            let handle = match file {
                Some(file) => file,
                None => {
                    requests += 1;
                    session.create(proto::ROOT_HANDLE, txn, &name, kind::FILE, 0, false).map_err(|_| "could not create")?
                }
            };
            let end = (offset + BENCH_TXN).min(PHASE_BYTES);
            while offset < end {
                let part = &mut data[..size];
                for (i, byte) in part.iter_mut().enumerate() {
                    *byte = pattern(size, offset + i as u64);
                }
                session.write(handle, txn, offset, part, false).map_err(|_| "could not write")?;
                requests += 1;
                offset += size as u64;
            }
            // The last commit is the durable one: the time includes the data
            // reaching the disk.
            session.commit(txn, offset >= PHASE_BYTES).map_err(|_| "could not commit")?;
            requests += 1;
            file = Some(handle);
        }
        let written = clock().saturating_sub(began);
        let handle = file.ok_or("no file")?;
        let mut requests_read = 0u64;
        let began = clock();
        let mut offset = 0u64;
        while offset < PHASE_BYTES {
            let part = &mut data[..size];
            let got = session.read(handle, 0, offset, part).map_err(|_| "could not read")?;
            requests_read += 1;
            if got != size || part.iter().enumerate().any(|(i, &byte)| byte != pattern(size, offset + i as u64)) {
                return Err("what was read back is not what was written");
            }
            offset += size as u64;
        }
        let read = clock().saturating_sub(began);
        // Before the figures, so that the service's window line comes first.
        session.remove(proto::ROOT_HANDLE, 0, &name, false).map_err(|_| "could not remove")?;
        session.close().map_err(|_| "could not close the session")?;
        println!(
            "bench: write {size} B per request: {} KiB in {} us, {requests} requests, {} KiB/s",
            PHASE_BYTES >> 10, written / 1000, kib_per_second(PHASE_BYTES, written)
        );
        println!(
            "bench: read {size} B per request: {} KiB in {} us, {requests_read} requests, {} KiB/s",
            PHASE_BYTES >> 10, read / 1000, kib_per_second(PHASE_BYTES, read)
        );
    }
    // Durable commits one after another, each with a few bytes, as a database
    // would make them: begin to answer, including the wait the service puts
    // before a checkpoint.
    let mut session = Session::open(wiring::SERVICE).map_err(|_| "could not open a session")?;
    // The two files an earlier run left (create does not replace): the bench
    // removes its own, and only its own, so that it can run again on the pool.
    for name in ["bench-commit", BENCH_MARKER] {
        if let Ok(old) = session.lookup(proto::ROOT_HANDLE, 0, name) {
            let _ = session.release(old);
            session.remove(proto::ROOT_HANDLE, 0, name, false).map_err(|_| "could not remove the file of an earlier run")?;
        }
    }
    let mut times = [0u64; COMMITS];
    let mut file = None;
    for (k, time) in times.iter_mut().enumerate() {
        let began = clock();
        let txn = session.begin().map_err(|_| "could not begin")?;
        let handle = match file {
            Some(file) => file,
            None => session.create(proto::ROOT_HANDLE, txn, "bench-commit", kind::FILE, 0, false).map_err(|_| "could not create")?,
        };
        session.write(handle, txn, 0, &churn_record(k as u64 + 1), false).map_err(|_| "could not write")?;
        session.commit(txn, true).map_err(|_| "could not commit")?;
        *time = clock().saturating_sub(began);
        file = Some(handle);
    }
    // Lone durable commits, each after the service has been idle for two
    // gaps: the first commit after an idle period is not held for the gap
    // (`nacre_files::service::group`).
    let idle = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let mut lone = [0u64; IDLE_COMMITS];
    for (k, time) in lone.iter_mut().enumerate() {
        let _ = wait_until(idle, 0, clock() + 2 * nacre_files::service::group::CHECKPOINT_GAP_NS);
        let began = clock();
        let txn = session.begin().map_err(|_| "could not begin")?;
        let handle = file.ok_or("no file")?;
        session.write(handle, txn, 0, &churn_record((COMMITS + k) as u64 + 1), false).map_err(|_| "could not write")?;
        session.commit(txn, true).map_err(|_| "could not commit")?;
        *time = clock().saturating_sub(began);
    }
    session.create(proto::ROOT_HANDLE, 0, BENCH_MARKER, kind::FILE, 0, true).map_err(|_| "could not leave the marker")?;
    session.close().map_err(|_| "could not close the session")?;
    let lone = spread(&mut lone).ok_or("no lone commits")?;
    let s = spread(&mut times).ok_or("no commits")?;
    println!(
        "bench: durable commit latency over {} commits: median {} us, p90 {} us, max {} us (back to back: includes the service's {} ms gap)",
        s.count, s.median / 1000, s.p90 / 1000, s.max / 1000, nacre_files::service::Config::F3.checkpoint_gap / 1_000_000
    );
    println!(
        "bench: lone durable commit after idle over {} commits: median {} us, p90 {} us, max {} us",
        lone.count, lone.median / 1000, lone.p90 / 1000, lone.max / 1000
    );
    Ok(())
}

/// The pool, opened a second time, still has what the bench left.
#[inline(never)]
fn bench_reopen() -> Result<(), &'static str> {
    let Some(mut session) = served()? else { return Ok(()) };
    let file = session.lookup(proto::ROOT_HANDLE, 0, BENCH_MARKER).map_err(|_| "the marker is not there")?;
    let churn = session.lookup(proto::ROOT_HANDLE, 0, "bench-commit").map_err(|_| "the commit file is not there")?;
    let mut record = [0u8; 40];
    if !matches!(session.read(churn, 0, 0, &mut record), Ok(40)) || record != churn_record(read_churn_k(&record)) {
        return Err("the commit file does not hold its own hash");
    }
    let _ = session.release(file);
    println!("bench: the pool opened again holds what the bench wrote");
    Ok(())
}

fn read_churn_k(record: &[u8; 40]) -> u64 {
    u64::from_le_bytes([record[0], record[1], record[2], record[3], record[4], record[5], record[6], record[7]])
}

#[inline(never)]
fn reread() -> Result<(), &'static str> {
    let Some(mut session) = served()? else { return Ok(()) };
    let file = session.lookup(proto::ROOT_HANDLE, 0, "boots").map_err(|_| "the boot counter is not on the partition")?;
    let boots = read_boots(&mut session, file)?;
    println!("files: read boot {boots} back from the data partition");
    Ok(())
}

fn read_boots(session: &mut Session, file: u64) -> Result<u64, &'static str> {
    let mut bytes = [0u8; 8];
    match session.read(file, 0, 0, &mut bytes) {
        Ok(8) => Ok(u64::from_le_bytes(bytes)),
        _ => Err("could not read the boot counter"),
    }
}

/// A session, or `None` when the service serves nobody because it refused the
/// partition.
fn served() -> Result<Option<Session>, &'static str> {
    match Session::open(wiring::SERVICE) {
        Ok(session) => Ok(Some(session)),
        Err(Refused::Status(status::FAILED)) => {
            println!("files: the service serves nothing from this disk");
            Ok(None)
        }
        Err(_) => Err("could not open a session"),
    }
}

// ---- the test ----

fn expect(what: &str, got: Result<(), Refused>, status: u32) -> bool {
    if got == Err(Refused::Status(status)) {
        return true;
    }
    println!("filetest: WRONG, {what}: {got:?}");
    false
}

fn same(what: &str, got: &[u8], want: &[u8]) -> bool {
    if got == want {
        return true;
    }
    println!("filetest: WRONG, {what}: read {} bytes that are not the {} written", got.len(), want.len());
    false
}

const ROOT: u64 = proto::ROOT_HANDLE;

/// An `OPEN` whose token does not answer `TimedOut` (`docs/filesystem-service.md` section 4).
fn open_refused(what: &str, message: &Message) -> bool {
    match call(wiring::SERVICE, message, 0, NEVER) {
        Ok(answer) if answer.label == status::INVALID => true,
        other => {
            println!("filetest: WRONG, {what}: {other:?}");
            false
        }
    }
}

// A reader takes a real hardware fault. The original thread can still
// make file-service calls while that reader is stopped in the kernel.
extern "C" fn read_version(done: usize) -> ! {
    let address = wiring::REGION_AT.here() as *const u8;
    // SAFETY: the parent reserved one page here. The pager publishes a
    // read-only frame before retrying the load and waits for our signal.
    let valid = unsafe {
        b"version one".iter().enumerate().all(|(i, &byte)| address.add(i).read_volatile() == byte)
            && address.add(PAGE - 1).read_volatile() == 0
    };
    if !valid { println!("filetest: WRONG demand page"); }
    let _ = user::signal(done as u64);
    user::thread_exit()
}

/// The page `demand_version` lends, and the stack of its second thread.
const FRAME: Spot = user::spot!(0xa500_0000, 1 << 20);
const VERSION_STACK: Spot = user::spot!(0xa600_0000, 8 * PAGE);

fn demand_version(session: &mut Session, version: u64) -> Result<(), Refused> {
    const BADGE: u64 = 73;
    let mut file = session.demand_mapping(version, 0, PAGE as u64, false)?;
    let source = allocate(1).map_err(Refused::Call)?;
    map(source, FRAME.at(PAGE)).map_err(Refused::Call)?;
    let endpoint = create_endpoint(BUDGET).map_err(Refused::Call)?;
    let answer = create_reply(BUDGET).map_err(Refused::Call)?;
    let done = create_notification(BUDGET).map_err(Refused::Call)?;
    user::pager::attach(wiring::REGION, [Some(source), None], endpoint, BADGE).map_err(Refused::Call)?;
    let stack = allocate(8).map_err(Refused::Call)?;
    map(stack, VERSION_STACK.at(8 * PAGE)).map_err(Refused::Call)?;
    let thread = user::thread_create(BUDGET).map_err(Refused::Call)?;
    user::thread_start(thread, read_version, VERSION_STACK.here() + 8 * PAGE, done as usize).map_err(Refused::Call)?;
    let deadline = clock() + 10_000_000_000;
    let got = receive(endpoint, answer, 0, deadline).map_err(Refused::Call)?;
    // SAFETY: FRAME maps the sole fresh source page. Only the waiting
    // reader will see it after publication. We never write it again.
    let retry = unsafe {
        file.serve_read(&got.message, BADGE, wiring::REGION, 0, &mut *(FRAME.here() as *mut [u8; PAGE]))?
    };
    reply(answer, &retry).map_err(Refused::Call)?;
    wait_until(done, 0, deadline).map_err(Refused::Call)?;
    file.release()?;
    // The worker can still be returning from SIGNAL. Keep its stack
    // mapped until domain exit.
    for slot in [thread, source, endpoint, answer, done] {
        delete(slot).map_err(Refused::Call)?;
    }
    println!("filetest: faulted in an older version and read its zero tail");
    Ok(())
}

#[inline(never)]
fn test() -> Result<(), Refused> {
    let grant = wiring::SERVICE;
    // Before any session is taken back. A token that is not there is refused
    // on its own, and these calls do not free a place.
    let mut fine = open_refused("an OPEN with no token", &Message::new(op::OPEN, [proto::VERSION, 0, 0, 0]));
    let endpoint = create_endpoint(BUDGET).map_err(Refused::Call)?;
    let token = derive(endpoint, SEND, 0).map_err(Refused::Call)?;
    delete(endpoint).map_err(Refused::Call)?;
    let dead = Message::new(op::OPEN, [proto::VERSION, 0, 0, 0]).with_capabilities(&[token as u16], true);
    fine &= open_refused("an OPEN whose token has no receiver", &dead);
    // Delivered or not, a refusal leaves this program nothing it must keep.
    // A call that did not reach the service still holds the capability.
    let _ = delete(token);
    if fine {
        println!("filetest: an OPEN with no token, or a token that has ended, was refused");
    }
    // Eight places are held by a client that has already ended. This open is
    // the one that must take them back; `FULL` would mean it did not ask the tokens.
    let mut a = Session::open(grant)?;
    let mut buffer = [0u8; 256];

    // Files and folders.
    let docs = a.create(ROOT, 0, "docs", kind::DIR, 0, false)?;
    let note = a.create(docs, 0, "note", kind::FILE, 0, false)?;
    a.write(note, 0, 0, b"first words", true)?;
    let got = a.read(note, 0, 0, &mut buffer)?;
    let mut fine = same("a read", &buffer[..got], b"first words");
    a.rename(docs, "note", ROOT, "moved", 0, false)?;
    let found = a.lookup(ROOT, 0, "moved")?;
    let got = a.read(found, 0, 6, &mut buffer)?;
    fine &= same("a read after a rename", &buffer[..got], b"words");
    fine &= a.stat(found, 0)?.size == 11;
    let (entries, _) = a.list(ROOT, 0, &mut buffer)?;
    a.remove(ROOT, 0, "moved", true)?;
    fine &= expect("a removed name", a.lookup(ROOT, 0, "moved").map(drop), status::NOT_FOUND);
    // The folder, the renamed file, and the two files the earlier clients committed.
    if fine && entries == 4 {
        println!("filetest: created, wrote, read, renamed and removed files");
    } else {
        println!("filetest: WRONG, files and folders ({entries} names)");
    }

    // Transactions, and a checkpoint.
    let ledger = a.create(ROOT, 0, "ledger", kind::FILE, 0, false)?;
    a.write(ledger, 0, 0, b"balance 10", false)?;
    let t = a.begin()?;
    a.write(ledger, t, 8, b"25", false)?;
    a.create(ROOT, t, "audit", kind::FILE, 0, false)?;
    let mut b = Session::open(grant)?;
    let theirs = b.lookup(ROOT, 0, "ledger")?;
    let got = b.read(theirs, 0, 0, &mut buffer)?;
    let mut fine = same("a read beside an open transaction", &buffer[..got], b"balance 10");
    let landed = a.commit(t, false)?;
    let got = b.read(theirs, 0, 0, &mut buffer)?;
    fine &= same("a read after the commit", &buffer[..got], b"balance 25");
    let durable = a.sync_to(landed)?;
    fine &= durable.commit >= landed.commit && durable.generation == landed.generation;
    let t = a.begin()?;
    a.create(ROOT, t, "ghost", kind::FILE, 0, false)?;
    a.abort(t)?;
    fine &= expect("a name made in an aborted transaction", a.lookup(ROOT, 0, "ghost").map(drop), status::NOT_FOUND);
    fine &= expect("a transaction used after its end", a.commit(t, false).map(drop), status::ABORTED);
    if fine {
        println!("filetest: a transaction landed whole, an aborted one left nothing, and a checkpoint made it durable");
    }

    // History: an older version of a file, and a folder as it was.
    let first = a.write(ledger, 0, 0, b"version one", true)?;
    a.write(ledger, 0, 0, b"version two", true)?;
    a.rename(ROOT, "ledger", docs, "ledger", 0, true)?;
    let then = a.open_at(ledger, first.commit)?;
    let got = a.read(then, 0, 0, &mut buffer)?;
    let mut fine = same("an older version", &buffer[..got], b"version one");
    demand_version(&mut a, then)?;
    let free = slots::free();
    let mut snapshot = a.version_mapping(then, 0, 64)?;
    let window = snapshot.mapped_at();
    let at = window.get();
    let mut page = [0u8; 64];
    fine &= slots::free() + 1 == free && snapshot.len() == 11;
    fine &= snapshot.read(&mut page)? == 11 && &page[..11] == b"version one";
    // SAFETY: the successful mapping covers a page. Recovery handles revocation.
    unsafe { guarded::copy_in(at as *const u8, &mut page) }.expect("snapshot present");
    fine &= page[11..].iter().all(|&b| b == 0);
    snapshot.release()?;
    fine &= slots::free() == free;
    // SAFETY: guarded access recovers from the expected revoked mapping.
    fine &= unsafe { guarded::copy_in(at as *const u8, &mut page) }.is_err();
    {
        let mut next = a.version_mapping(then, 8, 3)?;
        fine &= next.read(&mut page)? == 3 && &page[..3] == b"one";
    }
    fine &= slots::free() == free;
    a.version_mapping(then, 0, 1)?.release()?;

    // Exercise the raw protocol too: observe CLOSE revocation before
    // deleting the local slot, which would itself remove the mapping.
    let mut reader = Session::open(grant)?;
    let live = reader.lookup(ROOT, 0, "docs/ledger")?;
    let version = reader.open_at(live, first.commit)?;
    let (second, _) = reader.map_version(version, 0, 1)?;
    fine &= expect("a second eager mapping", reader.map_version(version, 0, 1).map(drop), status::FULL);
    map(second, window).map_err(Refused::Call)?;
    reader.close()?;
    // SAFETY: recovery is armed for this previously mapped page.
    fine &= unsafe { guarded::copy_in(at as *const u8, &mut page) }.is_err();
    let _ = delete(second);
    fine &= slots::free() == free;

    let mut reader = Session::open(grant)?;
    let live = reader.lookup(ROOT, 0, "docs/ledger")?;
    let version = reader.open_at(live, first.commit)?;
    reader.version_mapping(version, 0, 1)?.close()?;
    fine &= slots::free() == free;
    if fine {
        println!("filetest: mapped a read-only version and revoked it");
    } else {
        println!("filetest: WRONG eager version");
    }
    fine &= expect("a write to the past", a.write(then, 0, 0, b"x", false).map(drop), status::DENIED);
    let mut versions = [[0u64; 3]; 8];
    fine &= a.versions(ledger, &mut versions)? >= 2;
    let docs_then = a.open_at(docs, first.commit)?;
    let (before, _) = a.list(docs_then, 0, &mut buffer)?;
    let (after, _) = a.list(docs, 0, &mut buffer)?;
    if fine && (before, after) == (0, 1) {
        println!("filetest: read an older version of a file that had moved, and a folder as it was");
    } else {
        println!("filetest: WRONG, history ({before} names then, {after} now)");
    }

    // A second session sees the original bytes until the private map
    // commits the dirty range. Its historical handle stays fixed.
    let mut private = a.demand_mapping(ledger, 0, PAGE as u64, true)?;
    private.store(8, b"new")?;
    let got = b.read(theirs, 0, 0, &mut buffer)?;
    let mut fine = same("before write-back", &buffer[..got], b"version two");
    fine &= private.counts()?[1] == 1;
    let (written, commit) = private.write_back(8, 3, true)?;
    fine &= written == 3 && commit.is_some() && private.counts()?[1] == 0;
    private.release()?;
    let got = b.read(theirs, 0, 0, &mut buffer)?;
    fine &= same("after write-back", &buffer[..got], b"version new");
    let got = a.read(then, 0, 0, &mut buffer)?;
    fine &= same("history after write-back", &buffer[..got], b"version one");
    if fine {
        println!("filetest: private changes became visible at write-back");
    } else {
        println!("filetest: WRONG private write-back");
    }

    // The two marks.
    let log = a.create(ROOT, 0, "log", kind::FILE, mark::NO_HISTORY, false)?;
    let deed = a.create(ROOT, 0, "deed", kind::FILE, mark::NEVER_PURGE, false)?;
    let old = a.write(log, 0, 0, b"line one", true)?;
    a.write(deed, 0, 0, b"the deed", true)?;
    a.write(log, 0, 0, b"line two", true)?;
    let root_then = a.open_at(ROOT, old.commit)?;
    let log_then = a.lookup(root_then, 0, "log")?;
    let mut fine = expect("the past of a file without history", a.read(log_then, 0, 0, &mut buffer).map(drop), status::NO_HISTORY);
    fine &= a.stat(log_then, 0)?.size == 8;
    let got = a.read(log, 0, 0, &mut buffer)?;
    fine &= same("a file without history", &buffer[..got], b"line two");
    fine &= a.versions(log, &mut versions)? == 1;
    fine &= a.stat(deed, 0)?.marks == mark::NEVER_PURGE && a.stat(log, 0)?.marks == mark::NO_HISTORY;
    a.set_never_purge(deed, 0, false, false)?;
    fine &= a.stat(deed, 0)?.marks == 0;
    let kept = a.commits(ROOT)?;
    let (dropped, _, _) = a.retain(ROOT, 10)?;
    fine &= a.commits(ROOT)? == kept - dropped;
    if fine {
        println!("filetest: a file without history kept only what it holds now; the never-purge mark was set and cleared; a retention pass ran");
    }
    for handle in [then, docs_then, root_then, log_then] {
        a.release(handle)?;
    }

    // A file removed while another program has it open.
    let report = a.create(ROOT, 0, "report", kind::FILE, 0, false)?;
    let said = a.write(report, 0, 0, b"what it said", true)?;
    b.remove(ROOT, 0, "report", true)?;
    let mut fine = expect("a read of a removed file", a.read(report, 0, 0, &mut buffer).map(drop), status::REMOVED);
    fine &= expect("a write to a removed file", a.write(report, 0, 0, b"x", false).map(drop), status::REMOVED);
    let then = a.open_at(report, said.commit)?;
    let got = a.read(then, 0, 0, &mut buffer)?;
    fine &= same("the history of a removed file", &buffer[..got], b"what it said");
    if fine {
        println!("filetest: a file removed under an open handle answered REMOVED, and its history still read");
    }

    // The client the root task ended: what it had committed is here, what
    // it had open is not, and the service answers.
    let kept = a.lookup(ROOT, 0, "victim-kept")?;
    let got = a.read(kept, 0, 0, &mut buffer)?;
    let mut fine = same("what the ended client committed", &buffer[..got], b"committed before the end");
    fine &= expect("what the ended client had open", a.lookup(ROOT, 0, "victim-lost").map(drop), status::NOT_FOUND);
    if fine {
        println!("filetest: the service outlived a client ended in a transaction, and nothing of that transaction landed");
    }

    // The client that filled every place and exited between requests.
    let kept = a.lookup(ROOT, 0, "between-kept")?;
    let got = a.read(kept, 0, 0, &mut buffer)?;
    let mut fine = same("what the exited client committed", &buffer[..got], b"committed between requests");
    fine &= expect("what the exited client had open", a.lookup(ROOT, 0, "between-lost").map(drop), status::NOT_FOUND);
    if fine {
        println!("filetest: a client that exited between requests was reaped, and nothing it left open landed");
    }

    // A caller that gives up while it is served: the answer finds nobody,
    // and the service closes the session and goes on.
    let mut gone = false;
    for attempt in 0..20 {
        // The create makes a checkpoint, so the write that follows is held
        // back for the gap between checkpoints. Its deadline has to pass
        // after the service has taken the call and before it has answered.
        // How soon it takes a call depends on the machine: under emulation
        // that can be many milliseconds after its last answer, and a call
        // whose deadline passes first is never served. So 2, 4, 8 and 16 ms
        // in turn.
        let scratch = b.create(ROOT, 0, "scratch", kind::FILE, 0, true)?;
        b.deadline = clock() + (2_000_000 << (attempt % 4));
        let hurried = b.write(scratch, 0, 0, b"x", true);
        b.deadline = NEVER;
        if hurried == Err(Refused::Call(Error::TimedOut)) {
            // Unless the call was late before it was made, the service was
            // serving it, and its answer found nobody.
            // A write kept for the checkpoint is answered after the gap, so
            // the answer finds nobody a little later: look for a few gaps.
            let nap = create_notification(BUDGET).map_err(Refused::Call)?;
            for _ in 0..8 {
                gone = matches!(b.info(), Err(Refused::Status(status::NO_SESSION) | Refused::Gone));
                if gone {
                    break;
                }
                let _ = wait_until(nap, 0, clock() + nacre_files::service::group::CHECKPOINT_GAP_NS / 2);
            }
            let _ = delete(nap);
            if gone {
                break;
            }
        }
        b.remove(ROOT, 0, "scratch", false)?;
    }
    if gone && a.info().is_ok() {
        println!("filetest: a caller that gave up while it was served lost its session, and the service went on");
    } else if !gone {
        println!("filetest: WRONG, no call timed out while it was served");
    }
    let _ = b.close();

    // Sessions are counted.
    let mut more = [const { None }; SESSIONS];
    let mut open = 1;
    let mut refused = None;
    for place in more.iter_mut() {
        match Session::open(grant) {
            Ok(session) => {
                *place = Some(session);
                open += 1;
            }
            Err(error) => {
                refused = Some(error);
                break;
            }
        }
    }
    let still = more.iter_mut().flatten().all(|session| session.info().is_ok()) && a.info().is_ok();
    if open == SESSIONS && refused == Some(Refused::Status(status::FULL)) && still {
        println!("filetest: {open} sessions open, and one more was refused");
    } else {
        println!("filetest: WRONG, {open} sessions open and then {refused:?}");
    }
    for session in more.into_iter().flatten() {
        session.close()?;
    }
    // A place given up can be taken again.
    Session::open(grant)?.close()?;
    a.close()
}

/// Opens every session, commits one file, leaves a transaction open with
/// another, says so, and returns. Returning ends the domain between
/// requests: nothing here calls `CLOSE`. Dropping the sessions deletes only
/// this program's capabilities.
#[inline(never)]
fn between() -> Result<(), Refused> {
    let mut sessions = [const { None }; SESSIONS];
    for place in &mut sessions {
        *place = Some(Session::open(wiring::SERVICE)?);
    }
    let session = sessions[0].as_mut().unwrap();
    let kept = session.create(ROOT, 0, "between-kept", kind::FILE, 0, false)?;
    session.write(kept, 0, 0, b"committed between requests", true)?;
    let t = session.begin()?;
    let lost = session.create(ROOT, t, "between-lost", kind::FILE, 0, false)?;
    session.write(lost, t, 0, b"never committed", false)?;
    call(wiring::REPORT, &Message::new(wiring::READY, [0; 4]), 0, NEVER).map_err(Refused::Call)?;
    Ok(())
}

/// Small files as fast as they can be made through a grant with a cap, until the
/// service says that the cap is used up. The library waits whenever it is told to
/// ask again. The other client stores something then, and this one tidies up.
#[inline(never)]
fn greedy() -> Result<(), Refused> {
    slots::reserve(wiring::OTHER);
    let mut session = Session::open(wiring::SERVICE)?;
    let mut other = Session::open(wiring::OTHER)?;
    other.sync()?;
    let free = other.info()?[2];
    let mut made = 0;
    let refused = loop {
        let one = session.create(ROOT, 0, &format!("greedy {made}"), kind::FILE, 0, false).and_then(|file| {
            session.write(file, 0, 0, &[7; 100], false)?;
            session.release(file)
        });
        match one {
            Ok(()) if made < 100_000 => made += 1,
            Ok(()) => break None,
            Err(error) => break Some(error),
        }
    };
    let beside = other.create(ROOT, 0, "beside the greedy one", kind::FILE, 0, false)?;
    other.write(beside, 0, 0, &[9; 5000], true)?;
    session.remove(ROOT, 0, "greedy 0", true)?;
    let stored = free.saturating_sub(other.info()?[2]) * 4;
    let cap = u64::from(wiring::GREEDY_MIB) << 10;
    let right = matches!(refused, Some(user::files::Error::Status(status::NO_SPACE)));
    if !right || made < 5 || !(cap / 4..=2 * cap).contains(&stored) {
        println!("filegreedy: WRONG, {made} files and {stored} KiB with a cap of {cap} KiB, then {refused:?}");
        return Ok(());
    }
    println!("filegreedy: a cap of {cap} KiB held after {made} files and {stored} KiB; another client went on, and one file was removed");
    Ok(())
}

/// Opens a session, commits one file, leaves a transaction open with
/// another, says so, and then writes without end: the root task ends it.
#[inline(never)]
fn victim() -> Refused {
    let run = || -> Result<core::convert::Infallible, Refused> {
        let mut session = Session::open(wiring::SERVICE)?;
        let kept = session.create(ROOT, 0, "victim-kept", kind::FILE, 0, false)?;
        session.write(kept, 0, 0, b"committed before the end", true)?;
        let t = session.begin()?;
        let lost = session.create(ROOT, t, "victim-lost", kind::FILE, 0, false)?;
        session.write(lost, t, 0, b"never committed", false)?;
        call(wiring::REPORT, &Message::new(wiring::READY, [0; 4]), 0, NEVER).map_err(Refused::Call)?;
        loop {
            session.write(lost, t, 0, b"never committed", false)?;
        }
    };
    match run() {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[POOL_AT, BUFFERS_AT, DISK_AT, BOOT_ID_AT, SECOND_STACK_AT, FRAME, VERSION_STACK],
    user::files::SPOTS,
    user::spawn::SPOTS,
]));
