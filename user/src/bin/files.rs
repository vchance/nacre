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

use alloc::format;
use alloc::vec;

use nacre_files::open::{self, Opened};
use nacre_files::proto::{self, BUFFER, SESSIONS, kind, mark, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::{FormatOptions, Fs, Retention, Stamp, WallClock};
use user::files::{Error as Refused, Session, wiring};
use user::rights::{READ, SEND, WRITE};
use user::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, create_endpoint, create_notification, create_reply, delete,
    derive, guarded, map, println, receive, reply, revoke, send, slots, time, wait_until,
};

user::program!(main);

fn main(argument: usize) {
    // What the root task put in the table, before the library hands the
    // slots to anything else.
    slots::reserve(wiring::SERVICE);
    slots::reserve(wiring::CLOCK);
    let instance = (argument >> wiring::ROLE_BITS) as u32;
    match argument & ((1 << wiring::ROLE_BITS) - 1) {
        wiring::ROLE_SERVICE => {
            let error = serve(instance);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_DISK_SERVICE => {
            slots::reserve(DISK);
            let error = serve_disk(instance);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_DISK_RANGE => {
            slots::reserve(DISK);
            slots::reserve(RANGE);
            let error = serve_disk_range(instance);
            println!("files: WRONG, the service stopped: {error:?}");
        }
        wiring::ROLE_NOTE => match note() {
            Ok(()) => {}
            Err(error) => println!("files: WRONG, the data partition client failed: {error:?}"),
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
const POOL_AT: usize = 0x4000_d000_0000;
const BUFFERS_AT: usize = 0x4000_e000_0000;
const BUFFER_SPAN: usize = 1 << 20;
const PAGE: usize = 4096;
/// What the service's heap is given at the start: the pool's nodes in
/// memory, what is committed and not yet written, and the sessions' state.
const HEAP_BYTES: usize = 12 << 20;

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
/// Slot [`DISK`] is the storage manager, badged for that partition, or the
/// driver once the storage manager has ended. Slot [`RANGE`] is the kernel
/// range in that second case, and every transfer presents it.
const DISK: u64 = 2;
/// The data partition's range, when the driver is enforcing it.
const RANGE: u64 = 3;
const DISK_AT: usize = 0x4000_b000_0000;
/// The pages of the buffer the disk is read and written through: as many
/// filesystem blocks go in one request. One block a request made the check
/// that a partition is blank, which reads all of it, take thousands of calls.
const DISK_PAGES: u64 = nacre_blk::SESSION_PAGES;
/// Longer than the storage manager's own wait on the driver, which is longer
/// than the driver's longest (`nacre_blk::STORE_CALL_WAIT_NS`).
const DISK_WAIT: u64 = nacre_blk::STORE_CALL_WAIT_NS;

#[derive(Clone, Copy)]
struct DiskDevice {
    factor: u64,
    fs_blocks: u64,
    /// Copied into each transfer. None while the storage manager checks the bounds.
    range: Option<u64>,
    /// The storage manager said this partition has the Nacre pool type. Never
    /// set on the way through the driver, which never formats.
    nacre: bool,
    /// What the driver said of the disk, and the range of the partition.
    volatile_cache: bool,
    flush: bool,
    read_only: bool,
}

impl DiskDevice {
    fn open() -> Result<Self, Error> {
        let info = disk_call(&Message::new(nacre_blk::op::INFO, [0; 4]), None)?;
        let logical = info.words[1];
        let blocks = info.words[0];
        let mut device = Self::opened(logical, blocks, None, info.words[3])?;
        device.nacre = info.words[3] & nacre_store::INFO_NACRE != 0;
        Ok(device)
    }

    /// The storage manager has ended. The driver serves this partition's range.
    fn open_range() -> Result<Self, Error> {
        let view = user::range_info(RANGE)?;
        if view.blocks == 0 {
            return Err(Error::Invalid);
        }
        let info = disk_call(&Message::new(nacre_blk::op::INFO, [0; 4]), None)?;
        let logical = info.words[0] & 0xffff_ffff;
        let mut device = Self::opened(logical, view.blocks, Some(RANGE), info.words[3])?;
        device.read_only |= !view.write;
        // The first block the range does not cover. The driver refuses it.
        match disk_call(&Message::new(nacre_blk::op::READ, [view.blocks, 1, 0, 0]), Some(RANGE)) {
            Err(Error::Invalid) => {}
            _ => {
                println!("files: WRONG, a block past the data partition was served");
                return Err(Error::Invalid);
            }
        }
        println!("files: a block past the data partition was refused");
        Ok(device)
    }

    /// `flags` is word 3 of the `INFO` answer (`nacre_blk::info_flag`).
    fn opened(logical: u64, blocks: u64, range: Option<u64>, flags: u64) -> Result<Self, Error> {
        if logical == 0 || (BLOCK as u64) % logical != 0 || blocks == 0 || blocks % ((BLOCK as u64) / logical) != 0 {
            return Err(Error::Invalid);
        }
        let factor = (BLOCK as u64) / logical;
        let fs_blocks = blocks / factor;
        let buffer = allocate(DISK_PAGES as usize)?;
        let slot = u16::try_from(buffer).map_err(|_| Error::Invalid)?;
        map(buffer, DISK_AT)?;
        let open = Message::new(nacre_blk::op::OPEN, [DISK_PAGES, 0, 0, 0]).with_capabilities(&[slot], false);
        // The buffer is the one capability. The range rides on the transfers.
        disk_call(&open, None)?;
        use nacre_blk::info_flag;
        Ok(Self {
            factor,
            fs_blocks,
            range,
            nacre: false,
            volatile_cache: flags & info_flag::VOLATILE != 0,
            flush: flags & info_flag::FLUSH != 0,
            read_only: flags & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0,
        })
    }

    fn exchange(&mut self, relative: u64, count: u64, write: bool) -> Result<(), DeviceError> {
        let label = if write { nacre_blk::op::WRITE } else { nacre_blk::op::READ };
        match disk_call(&Message::new(label, [relative, count, 0, 0]), self.range) {
            Ok(_) => Ok(()),
            Err(Error::TimedOut) => Err(DeviceError::Timeout),
            Err(_) => Err(DeviceError::Gone),
        }
    }
}

/// A call to the disk, counted and timed (`user::storetime`).
fn disk_call(message: &Message, range: Option<u64>) -> Result<Message, Error> {
    let started = clock();
    let answer = disk_call_untimed(message, range);
    user::storetime::disk(message.label, message.words[1], started, clock());
    answer
}

fn disk_call_untimed(message: &Message, range: Option<u64>) -> Result<Message, Error> {
    let message = match range {
        Some(range) => message.with_capabilities(&[range as u16], false),
        None => *message,
    };
    match call(DISK, &message, 0, clock().saturating_add(DISK_WAIT)) {
        Ok(answer) if answer.label == nacre_blk::answer::OK => Ok(answer),
        Ok(answer) if answer.label == nacre_blk::answer::INVALID => Err(Error::Invalid),
        Ok(answer) if answer.label == nacre_blk::answer::TIMEOUT => Err(Error::TimedOut),
        Ok(_) => Err(Error::Invalid),
        Err(error) => Err(error),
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
            // SAFETY: `DISK_AT` holds `DISK_PAGES` pages, and the part just
            // read is no longer. `part` is the caller's.
            unsafe { core::ptr::copy_nonoverlapping(DISK_AT as *const u8, part.as_mut_ptr(), part.len()) };
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        self.whole(block, data.len())?;
        for (n, part) in data.chunks(DISK_PAGES as usize * BLOCK).enumerate() {
            let at = block + n as u64 * DISK_PAGES;
            // SAFETY: `DISK_AT` is the `DISK_PAGES` pages mapped for this
            // device, and `part` is no longer. `part` is the caller's, so the two
            // do not overlap. The fence and the call that follow publish the copy.
            unsafe { core::ptr::copy_nonoverlapping(part.as_ptr(), DISK_AT as *mut u8, part.len()) };
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            self.exchange(at * self.factor, (part.len() / BLOCK) as u64 * self.factor, true)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        // A device that takes none is not asked: the driver would refuse.
        if !self.flush {
            return Ok(());
        }
        match disk_call(&Message::new(nacre_blk::op::FLUSH, [0; 4]), self.range) {
            Ok(_) => Ok(()),
            Err(Error::TimedOut) => Err(DeviceError::Timeout),
            Err(_) => Err(DeviceError::Gone),
        }
    }
}

impl DiskDevice {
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

/// The time as the engine wants it. The wall clock counts as confirmed only
/// when something set it (`TIME_SET`, which a time service holds the right
/// to): what the machine's own clock said at boot is nobody's word.
fn now(boot: [u8; 16]) -> Clock {
    let monotonic = clock();
    let (wall, seconds) = match time::now(wiring::CLOCK) {
        Ok(read) => {
            let seconds = read.seconds() as i64;
            let confirmed = read.source == time::source::SET;
            (if confirmed { WallClock::Confirmed(seconds) } else { WallClock::Unconfirmed }, Some(seconds))
        }
        Err(_) => (WallClock::Unconfirmed, None),
    };
    Clock {
        monotonic,
        wall,
        stamp: Stamp { boot, monotonic, wall: seconds },
    }
}

/// A session's buffer as the service holds it, and the client's token.
#[derive(Clone, Copy)]
struct Shared {
    snapshot: Option<u64>,
    /// The capability the memory is mapped through, and that each client's
    /// is derived from.
    memory: u64,
    at: usize,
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
        let at = self.at + BUFFER;
        let result = map(memory, at).and_then(|()| {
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
        if let Err(lost) = unsafe { guarded::copy_out(&ZEROS, self.at as *mut u8) } {
            panic!("the service lost its own memory at {:#x}", lost.address);
        }
    }
}

fn serve(instance: u32) -> Error {
    let device = match ram_device() {
        Ok(device) => device,
        Err(error) => return error,
    };
    match run_service(device, POOL_BLOCKS, "in memory", None, instance) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

fn serve_disk(instance: u32) -> Error {
    let device = match DiskDevice::open() {
        Ok(device) => device,
        Err(error) => {
            println!("files: refusing the data partition: there is none to open: {error:?}");
            refuse_every_call()
        }
    };
    let blocks = device.fs_blocks;
    match run_service(device, blocks, "on the data partition", Some(device.nacre), instance) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

fn serve_disk_range(instance: u32) -> Error {
    let device = match DiskDevice::open_range() {
        Ok(device) => device,
        Err(error) => return error,
    };
    let blocks = device.fs_blocks;
    // The pool is there already, or the first start refused the partition.
    match run_service(device, blocks, "on the data partition through the driver", Some(false), instance) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

fn ram_device() -> Result<RamDevice, Error> {
    let memory = allocate(POOL_BLOCKS as usize)?;
    map(memory, POOL_AT)?;
    Ok(RamDevice { base: POOL_AT, blocks: POOL_BLOCKS })
}

/// Serves a pool on `device`. `disk` is `None` for the pool in memory, which
/// is made each time; on a partition it is whether the partition may be
/// formatted when it is blank (`nacre_files::open`). A partition that is
/// refused is served to nobody, and is not written.
fn run_service<D: BlockDevice + Clone>(
    device: D,
    blocks: u64,
    place: &str,
    disk: Option<bool>,
    instance: u32,
) -> Result<core::convert::Infallible, Error> {
    // Before any thread but this one, and nothing else calls `recover`.
    guarded::arm()?;
    let answer = create_reply(BUDGET)?;
    // Never signalled: waiting on it with a deadline is how the service
    // holds a request back.
    let sleep = create_notification(BUDGET)?;
    let mut shared = [Shared { snapshot: None, memory: 0, at: 0, token: None }; SESSIONS];
    for (n, slot) in shared.iter_mut().enumerate() {
        *slot = Shared { snapshot: None, memory: allocate(BUFFER / PAGE)?, at: BUFFERS_AT + n * BUFFER_SPAN, token: None };
        map(slot.memory, slot.at)?;
    }
    // The heap in one object: this program has few slots, and they are the
    // sessions' (`docs/filesystem-service.md`, "Slots").
    if !user::heap::reserve(HEAP_BYTES) {
        println!("files: the budget does not pay for a heap of {} KiB in one piece", HEAP_BYTES / 1024);
    }
    // Neither identifier is a secret: the times of this start will do.
    let started = now([0; 16]);
    let mut boot = [0u8; 16];
    boot[..8].copy_from_slice(&started.monotonic.to_le_bytes());
    boot[8..].copy_from_slice(&started.stamp.wall.unwrap_or(0).to_le_bytes());
    let options = FormatOptions {
        pool: boot,
        name: "ram".into(),
        retention: Retention::DEFAULT,
        stamp: now(boot).stamp,
        version: 1,
    };
    let opening = clock();
    let (fs, how) = match disk {
        None => match Fs::format(device, options) {
            Ok(fs) => (fs, Opened::Formatted),
            Err(error) => {
                println!("files: WRONG, could not make the pool: {error:?}");
                return Err(Error::Invalid);
            }
        },
        Some(may_format) => match open::open_pool(device, may_format.then_some(options)) {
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
    let Some(mut service) = Service::new(fs, Config::F3).with_instance(instance) else {
        println!("files: WRONG, instance {instance} is past the limit");
        return Err(Error::Invalid);
    };
    let mut private = vec![0u8; BUFFER];
    let verb = if how == Opened::Formatted { "serving" } else { "opened" };
    println!("files: {verb} a pool of {} KiB {place}, {SESSIONS} sessions at most", blocks * 4);
    loop {
        // Before waiting, and so before a request that is already queued.
        // `request` ticks again with the clock it is given. A client that
        // keeps calling cannot postpone the age, the checkpoint or the
        // retention pass, and a client that has ended is reaped while
        // others are in the queue.
        service.tick(&now(boot));
        reap(&mut service, &mut shared);
        // One capability may come with a call: the token, at `OPEN`.
        let incoming = match receive(wiring::SERVICE, answer, 1, service.next_deadline(clock())) {
            Ok(incoming) => incoming,
            Err(Error::TimedOut) => continue,
            Err(error) => return Err(error),
        };
        let (label, words) = (incoming.message.label, incoming.message.words);
        let came = Some(u64::from(incoming.message.slots[0])).filter(|&slot| slot != u64::from(user::NO_SLOT));
        let opening = incoming.badge & proto::SESSION_BADGE == 0 && label == op::OPEN;
        if !incoming.message.called() || !opening {
            // A capability nobody asked for.
            if let Some(slot) = came {
                let _ = delete(slot);
            }
        }
        if !incoming.message.called() {
            // Nobody waits for an answer: nothing is done.
            continue;
        }
        let plain = |status: u32, words: [u64; 4]| Message::new(status, words);
        // A grant's capability opens a session and does nothing else.
        if incoming.badge & proto::SESSION_BADGE == 0 {
            if label != op::OPEN {
                let _ = reply(answer, &plain(status::NO_SESSION, [0; 4]));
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
            if service.sessions() == SESSIONS {
                reap(&mut service, &mut shared);
            }
            let opened = match service.open(incoming.badge, words[0], clock()) {
                Ok(opened) => opened,
                Err(status) => {
                    let _ = delete(token);
                    let _ = reply(answer, &plain(status, [0; 4]));
                    continue;
                }
            };
            let place = &mut shared[opened.slot];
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
                service.close(opened.slot);
                place.reclaim();
                if error != Error::Gone {
                    let _ = reply(answer, &plain(status::FULL, [0; 4]));
                }
            }
            continue;
        }
        let Some(slot) = service.session_of(incoming.badge) else {
            let _ = reply(answer, &plain(status::NO_SESSION, [0; 4]));
            continue;
        };
        // Leave room for every remaining token, OPEN's two outgoing
        // capabilities and the next receive window.
        let spare = shared.iter().filter(|entry| entry.token.is_none()).count() + 3;
        let place = &mut shared[slot];
        let outcome = match proto::input_len(label, words) {
            None => plain(status::TOO_LARGE, [0; 4]),
            Some(input) => {
                // The request's bytes are copied out once, and only the copy
                // is looked at: the client can change its buffer at any time.
                // SAFETY: the buffer is the service's own memory, `BUFFER`
                // bytes mapped at `place.at`; `private` is as long.
                let copied = unsafe { guarded::copy_in(place.at as *const u8, &mut private[..input]) };
                if let Err(lost) = copied {
                    panic!("the service lost its own memory at {:#x}", lost.address);
                }
                let wait = service.delay(label, clock());
                if wait != 0 {
                    let _ = wait_until(sleep, 0, clock() + wait);
                }
                let began = clock();
                let done = service.request(slot, label, words, &mut private, &now(boot));
                if disk.is_some() && (label & proto::DURABLE != 0 || label & proto::OP_MASK == op::SYNC) {
                    user::storetime::durable(clock().saturating_sub(began));
                }
                if label == op::UNMAP_VERSION && done.status == status::OK {
                    place.unmap_version();
                }
                if label == op::MAP_VERSION && done.status == status::OK {
                    if place.snapshot.is_some() || slots::free() <= spare {
                        plain(status::FULL, [0; 4])
                    } else if done.out == 0 {
                        plain(status::INVALID, [0; 4])
                    } else {
                        place.snapshot(&private[..done.out]).unwrap_or_else(|_| plain(status::FULL, [0; 4]))
                    }
                } else {
                    // SAFETY: as above, written this time.
                    if let Err(lost) = unsafe { guarded::copy_out(&private[..done.out], place.at as *mut u8) } {
                        panic!("the service lost its own memory at {:#x}", lost.address);
                    }
                    plain(done.status, done.words)
                }
            }
        };
        let closed = label & proto::OP_MASK == op::CLOSE;
        if closed {
            place.reclaim();
            if disk.is_some() {
                user::storetime::report();
            }
        }
        let mut sent = reply(answer, &outcome);
        if sent.is_err() && outcome.slots[0] != user::NO_SLOT {
            let _ = delete(u64::from(outcome.slots[0]));
            place.unmap_version();
            if sent != Err(Error::Gone) {
                sent = reply(answer, &plain(status::FULL, [0; 4]));
            }
        }
        if sent == Err(Error::Gone) && !closed {
            // The client went while it was being served: its session goes
            // with it, and what it had open is aborted.
            service.close(slot);
            place.reclaim();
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

/// Counts the boots of this pool in `/boots`, so that one boot can see what an
/// earlier one wrote (`docs/design-files-on-disk.md` section 3).
fn note() -> Result<(), &'static str> {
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
    churn(&mut session)
}

/// Durable commits, one after another, for a machine to be killed among
/// (`docs/design-files-on-disk.md` section 6.1). `/churn` holds a number and
/// its hash; `files: durable k` is printed only once the commit that wrote `k`
/// has been answered.
const CHURN: u64 = 200;

fn churn(session: &mut Session) -> Result<(), &'static str> {
    let (mut file, found) = match session.lookup(proto::ROOT_HANDLE, 0, "churn") {
        Ok(file) => (Some(file), read_churn(session, file)?),
        Err(Refused::Status(status::NOT_FOUND)) => (None, 0),
        Err(_) => return Err("could not look for the churn file"),
    };
    match file {
        Some(_) => println!("files: churn found {found}"),
        None => println!("files: churn found none"),
    }
    for k in found + 1..=found + CHURN {
        let txn = session.begin().map_err(|_| "could not begin")?;
        let handle = match file {
            Some(file) => file,
            None => session
                .create(proto::ROOT_HANDLE, txn, "churn", kind::FILE, 0, false)
                .map_err(|_| "could not create")?,
        };
        session.write(handle, txn, 0, &churn_record(k), false).map_err(|_| "could not write")?;
        session.commit(txn, true).map_err(|_| "could not commit")?;
        println!("files: durable {k}");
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

// ---- the storage bench (docs/storage-bench.md) ----

/// The file the bench leaves, so that the second start of the pool can say it
/// is the same one.
const BENCH_MARKER: &str = "bench-marker";
/// The request that leaves bytes of a transaction in the service's memory
/// until it commits: a transaction of this many bytes at most.
const BENCH_TXN: u64 = 512 << 10;

fn bench() -> Result<(), &'static str> {
    use nacre_files::bench::{COMMITS, PHASE_BYTES, SIZES, kib_per_second, pattern, spread};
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
    session.create(proto::ROOT_HANDLE, 0, BENCH_MARKER, kind::FILE, 0, true).map_err(|_| "could not leave the marker")?;
    session.close().map_err(|_| "could not close the session")?;
    let s = spread(&mut times).ok_or("no commits")?;
    println!(
        "bench: durable commit latency over {} commits: median {} us, p90 {} us, max {} us (includes the service's {} ms gap)",
        s.count, s.median / 1000, s.p90 / 1000, s.max / 1000, nacre_files::service::Config::F3.checkpoint_gap / 1_000_000
    );
    Ok(())
}

/// The pool, opened a second time, still has what the bench left.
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
    let address = wiring::REGION_AT as *const u8;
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

fn demand_version(session: &mut Session, version: u64) -> Result<(), Refused> {
    const FRAME: usize = 0x4000_a500_0000;
    const STACK: usize = 0x4000_a600_0000;
    const BADGE: u64 = 73;
    let mut file = session.demand_mapping(version, 0, PAGE as u64, false)?;
    let source = allocate(1).map_err(Refused::Call)?;
    map(source, FRAME).map_err(Refused::Call)?;
    let endpoint = create_endpoint(BUDGET).map_err(Refused::Call)?;
    let answer = create_reply(BUDGET).map_err(Refused::Call)?;
    let done = create_notification(BUDGET).map_err(Refused::Call)?;
    user::pager::attach(wiring::REGION, [Some(source), None], endpoint, BADGE).map_err(Refused::Call)?;
    let stack = allocate(8).map_err(Refused::Call)?;
    map(stack, STACK).map_err(Refused::Call)?;
    let thread = user::thread_create(BUDGET).map_err(Refused::Call)?;
    user::thread_start(thread, read_version, STACK + 8 * PAGE, done as usize).map_err(Refused::Call)?;
    let deadline = clock() + 10_000_000_000;
    let got = receive(endpoint, answer, 0, deadline).map_err(Refused::Call)?;
    // SAFETY: FRAME maps the sole fresh source page. Only the waiting
    // reader will see it after publication. We never write it again.
    let retry = unsafe {
        file.serve_read(&got.message, BADGE, wiring::REGION, 0, &mut *(FRAME as *mut [u8; PAGE]))?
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
    let at = snapshot.address();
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
    map(second, at).map_err(Refused::Call)?;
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
            gone = matches!(b.info(), Err(Refused::Status(status::NO_SESSION) | Refused::Gone));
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

/// Opens a session, commits one file, leaves a transaction open with
/// another, says so, and then writes without end: the root task ends it.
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
