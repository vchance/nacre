//! The storage manager for the one disk (`docs/storage.md`).
//!
//! Slot 0 is the endpoint the block driver receives on. Slot 1 is the
//! endpoint clients call. This program reads the partition table and keeps
//! the driver session on the whole device. Each client is badged with a
//! partition. A transfer outside that partition is refused here and is not
//! sent to the driver. `HANDOFF` asks the driver for a kernel range of that
//! partition and moves the capability to the client.
//!
//! Started with argument 1 (the NVMe path, `docs/design-nvme.md` section 5.2),
//! the EFI partition is another system's: it is handed out read-only.

#![no_std]
#![no_main]

extern crate alloc;


use user::mapping::Spot;
use nacre_blk::{answer, info_flag, op, Unflushed};
use nacre_files::open::{holds, volume_of, Holds};
use nacre_fs::device::{BlockDevice, DeviceError, DeviceInfo, BLOCK};
use nacre_store::free::{self, Free, FREE_BADGE, USED_AT};
use nacre_store::{choose, may_look, partitions_from, same_volume, Range, INFO_NACRE, INFO_OTHERS_SHIFT, NACRE_POOL, PARTS_MOST};
use user::{
    allocate, call, clock, create_reply, delete, guarded, map, println, receive, reply, Message,
    BUDGET, NEVER, NO_SLOT,
};

/// The driver endpoint, the slot root lends.
const DRIVER: u64 = 0;
/// The endpoint clients call.
const CLIENTS: u64 = 1;
/// Root starts the partition clients after this signal.
const READY: u64 = 2;
/// The driver endpoint badged `RANGE_BADGE`: `RANGE` and nothing else.
const RANGES: u64 = 3;
/// The buffer the device writes and reads, `MAX_PAGES` pages.
const BUFFER_AT: Spot = user::spot!(0xb000_0000, 16 << 20);
/// Where its windows are, one after another.
const WINDOWS_AT: Spot = user::spot!(0xe000_0000, 512 << 20);
/// The most pages one client's buffer, and so one transfer, may be.
const MAX_PAGES: u64 = nacre_blk::SESSION_PAGES;
/// From one partition's buffer to the next.
const WINDOW_STRIDE: usize = 0x20_0000;
/// The most of it a buffer may take. Nothing is ever mapped after that, so
/// that a larger object is found there.
const WINDOW: usize = MAX_PAGES as usize * PAGE;
const _: () = assert!(WINDOW < WINDOW_STRIDE);
/// How long one call to the driver may take: longer than any wait the driver makes.
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;
const PAGE: usize = 4096;
/// The EFI partition, and those of one volume.
const RANGES_MOST: usize = 1 + PARTS_MOST;
const _: () = assert!(FREE_BADGE > RANGES_MOST as u64);
const _: () = assert!(PARTS_MOST == nacre_fs::format::PARTS_MOST && PARTS_MOST == nacre_blk::PARTS_MOST as usize);
const _: () = assert!(RANGES_MOST * WINDOW_STRIDE <= 512 << 20);
/// What of the driver's `INFO` flags a partition's client is told.
const FLAGS_PASSED: u64 = info_flag::VOLATILE
    | info_flag::FLUSH
    | info_flag::FUA
    | info_flag::READ_ONLY
    | info_flag::WRITES_REFUSED;

user::program!(main);

fn main(argument: usize) {
    user::slots::reserve(DRIVER);
    user::slots::reserve(CLIENTS);
    user::slots::reserve(READY);
    user::slots::reserve(RANGES);
    if let Err(what) = run(argument == 1) {
        println!("store: WRONG, {what}");
    }
}

fn run(foreign_esp: bool) -> Result<(), &'static str> {
    let info = call_ok(&Message::new(op::INFO, [0; 4]), "virtio-blk info failed")?;
    let logical = info.words[0] as u32;
    let blocks = info.words[1];
    if logical != 512 && logical != 4096 {
        return Err("virtio-blk logical block is not 512 or 4096");
    }
    if blocks == 0 {
        return Err("the disk has no blocks");
    }
    let logical_usize = logical as usize;
    let flags = info.words[3] & FLAGS_PASSED;
    let buffer = allocate(MAX_PAGES as usize).map_err(|_| "could not allocate the buffer")?;
    let slot = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    map(buffer, BUFFER_AT.at(MAX_PAGES as usize * PAGE)).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [MAX_PAGES, 0, 0, 0]).with_capabilities(&[slot], false);
    call_ok(&open, "virtio-blk open failed")?;

    // Only what the table is in, a page at most at a time.
    let found = partitions_from(blocks, logical_usize, &mut |lba, into| {
        read_disk(lba, into, logical_usize, PAGE).map_err(|_| nacre_gpt::Error::Read)
    })
    .map_err(|_| "the partition table was refused")?;
    for part in &found {
        println!("store: partition {}: LBA {} to {}, {}", part.number, part.range.start, part.range.start + part.range.blocks - 1, part.name);
    }
    let number_at = |start: u64| found.iter().find(|part| part.range.start == start).map_or(0, |part| part.number);
    // With two partitions of the pool type or more, their labels and root
    // rings are read, and nothing else of them.
    let mut dead = false;
    let mut held = alloc::vec::Vec::new();
    let several = found.iter().filter(|part| part.type_guid == NACRE_POOL).count() as u64;
    let first = clock();
    let mut chosen = choose(&found, &mut |range| {
        let mut part = Part { range, logical: logical_usize, several, first, own: clock(), dead, late: false, unread: false };
        let what = holds(&mut part);
        dead = part.dead;
        held.push((range.start, what, part.late));
        what
    });
    if let Some(pool) = chosen.pool.filter(|_| !chosen.alone) {
        println!("store: {} partitions of the Nacre pool type: none of them is formatted", held.len());
        for (start, what, late) in held {
            let n = number_at(start);
            let verdict = if start == pool.start { "taken" } else { "left alone" };
            if late {
                println!("store: partition {n} is slow to read, and was looked at only in part");
            }
            println!("store: partition {n} {}: {verdict}", said(what));
        }
    }
    // The other partitions of the volume that was taken, by their labels. They
    // have the time that is left of their own share.
    let mut unseen = alloc::vec::Vec::new();
    let (mut parts, left_out) = match chosen.pool {
        Some(pool) => same_volume(&found, pool, &mut |range| {
            let mut part = Part { range, logical: logical_usize, several, first, own: clock(), dead, late: false, unread: false };
            let volume = volume_of(&mut part);
            dead = part.dead;
            let why = match &part {
                Part { dead: true, .. } => Some("could not be read, as the driver gave no answer"),
                Part { late: true, .. } => Some("is slow to read"),
                Part { unread: true, .. } => Some("has a bad block where its label would be"),
                _ => None,
            };
            if let Some(why) = why.filter(|_| volume.is_none()) {
                unseen.push((range.start, why));
            }
            volume
        }),
        None => (alloc::vec::Vec::new(), 0),
    };
    // Not missing, and not another's: not known.
    for &(start, why) in &unseen {
        let n = number_at(start);
        match chosen.pool {
            Some(pool) if pool.start == start => println!("store: partition {n} {why}: whether others are of its volume is not known, and none is handed out with it"),
            _ => println!("store: partition {n} {why}: whether it is of the same volume is not known, and it is not handed out"),
        }
    }
    for range in parts.iter().skip(1) {
        let n = number_at(range.start);
        println!("store: partition {n} is of the same volume, and is handed out with it");
    }
    if left_out != 0 {
        println!("store: WRONG, {left_out} partitions more say that they are of that volume: not handed out");
    }
    if chosen.esp.is_none() {
        return Err("the disk has no writable EFI system partition");
    }
    if chosen.pool.is_none() {
        println!("store: the disk has no partition of the Nacre pool type");
    }
    if foreign_esp && let Some(esp) = chosen.esp.as_mut() {
        esp.write = false;
        println!("store: the EFI partition is handed out read-only");
    }
    // A range of a disk that takes no writes does not either: the driver
    // would refuse to derive a writable one.
    let takes_none = flags & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0;
    if takes_none {
        for range in chosen.esp.iter_mut().chain(&mut parts) {
            range.write = false;
        }
    }
    // What `join` may take, for the root task. None where that is not sure: the
    // volume has more partitions than were handed out, or its own label was
    // not seen, so that of no other one it is known whose it is.
    let unknown: alloc::vec::Vec<u64> = unseen.iter().map(|&(start, _)| start).collect();
    let sure = !takes_none && left_out == 0 && chosen.pool.is_some_and(|pool| !unknown.contains(&pool.start));
    let free = if sure { free::free(&found, &parts, &unknown) } else { alloc::vec::Vec::new() };
    for one in &free {
        println!("store: partition {} is in no volume in use", one.number);
    }
    let used = free::used(&found, &parts);
    // The range capability makes ranges and nothing else. Probed with calls
    // that do nothing when answered (`SHUTDOWN` and `RELEASE` are not fired
    // at a live driver, even to be refused).
    for label in [op::INFO, op::OPEN] {
        match call(RANGES, &Message::new(label, [0; 4]), 0, deadline()) {
            Ok(a) if a.label == answer::NOT_PERMITTED => {}
            _ => return Err("the range capability was not refused a call other than RANGE"),
        }
    }
    println!("store: its range capability is refused INFO and OPEN, so every call but RANGE");
    // Badge 1 is the EFI partition and badge 2 the pool; what other partitions
    // its volume has are badges 3 and up.
    let mut ranges = [None; RANGES_MOST];
    ranges[0] = chosen.esp;
    for (place, range) in ranges[1..].iter_mut().zip(parts) {
        *place = Some(range);
    }
    serve(&ranges, &free, &used, chosen.alone, logical_usize, flags)
}

/// Reads whole logical blocks of the disk through this program's buffer,
/// `step` bytes at a time. An error is the driver's answer.
fn read_disk(lba: u64, into: &mut [u8], logical: usize, step: usize) -> Result<(), u32> {
    let step = step.min(MAX_PAGES as usize * PAGE);
    for (n, piece) in into.chunks_mut(step).enumerate() {
        let at = lba + (n * (step / logical)) as u64;
        let count = (piece.len() / logical) as u64;
        match call(DRIVER, &Message::new(op::READ, [at, count, 0, 0]), 0, deadline()) {
            Ok(done) if done.label == answer::OK => {}
            Ok(failed) => return Err(failed.label),
            Err(_) => return Err(answer::GONE),
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        // SAFETY: the driver just wrote `piece.len()` bytes at `BUFFER_AT`, inside
        // the `MAX_PAGES` pages mapped there (`step` is at most that), and
        // `piece` is this program's own.
        unsafe { core::ptr::copy_nonoverlapping(BUFFER_AT.here() as *const u8, piece.as_mut_ptr(), piece.len()) };
    }
    Ok(())
}

/// A partition that is looked at, to see whether it holds a volume. It takes
/// no writes.
struct Part {
    range: Range,
    logical: usize,
    /// How many such partitions there are, when the first of them was looked
    /// at, and when this one was (`nacre_store::may_look`).
    several: u64,
    first: u64,
    own: u64,
    /// A read was not begun, its time being over. What was found before it
    /// counts.
    late: bool,
    /// The driver gave no answer in time, or is gone. Nothing more is asked of
    /// it: the root task waits for about one such call (`docs/storage-waits.md`).
    dead: bool,
    /// The drive gave up on a block.
    unread: bool,
}

impl BlockDevice for Part {
    fn info(&self) -> DeviceInfo {
        let blocks = self.range.blocks / (BLOCK / self.logical) as u64;
        nacre_files::open::partition_info(blocks, false, false, true)
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        if self.dead {
            return Err(DeviceError::Gone);
        }
        // Never given up on inside a call: the driver would still be using
        // the buffer.
        if !may_look(self.first, self.own, clock(), self.several) {
            self.late = true;
            return Err(DeviceError::Timeout);
        }
        let factor = (BLOCK / self.logical) as u64;
        let count = (buffer.len() / self.logical) as u64;
        let relative = block.checked_mul(factor).ok_or(DeviceError::Range)?;
        let at = nacre_store::place(self.range, relative, count, false).map_err(|_| DeviceError::Range)?;
        read_disk(at, buffer, self.logical, MAX_PAGES as usize * PAGE).map_err(|label| {
            // Not done this time is as good as not readable here: the search goes
            // on, and nothing is made where something was not read.
            if matches!(label, answer::MEDIUM | answer::FAILED) {
                self.unread = true;
                return DeviceError::Medium(block);
            }
            self.dead = true;
            DeviceError::Gone
        })
    }
    fn write(&mut self, _: u64, _: &[u8], _: bool) -> Result<(), DeviceError> {
        Err(DeviceError::ReadOnly)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        Err(DeviceError::ReadOnly)
    }
}

fn said(what: Holds) -> &'static str {
    match what {
        Holds::Nothing => "holds no volume",
        Holds::Unread => "shows no volume, as far as it was read",
        Holds::Traces => "holds traces of a volume",
        Holds::Unknown => "holds a volume of a version not known here",
        Holds::Volume => "holds a volume",
    }
}

/// One client's buffer, and the partition its badge names.
struct Session {
    at: usize,
    /// What the client said its buffer holds.
    bytes: usize,
    range: Range,
    /// The buffer capability. A later open of this partition drops it.
    slot: u64,
}

/// `alone`: the pool is the disk's only partition of its type.
fn serve(ranges: &[Option<Range>; RANGES_MOST], free: &[Free], used: &[Free], alone: bool, logical: usize, device: u64) -> Result<(), &'static str> {
    guarded::arm().map_err(|_| "no recovery")?;
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    let mut sessions: [Option<Session>; RANGES_MOST] = [const { None }; RANGES_MOST];
    let others = ranges[1..].iter().flatten().count().saturating_sub(1) as u64;
    // The driver knows of one client here, this program: which of its own has
    // writes that no flush has covered is kept here (`nacre_blk::Unflushed`).
    let mut unflushed = Unflushed::new();
    println!("store: serving {} partitions", ranges.iter().flatten().count());
    user::signal(READY).map_err(|_| "could not signal partition readiness")?;
    let _ = delete(READY);
    loop {
        let incoming = match receive(CLIENTS, answer_slot, 1, NEVER) {
            Ok(incoming) => incoming,
            Err(_) => return Ok(()),
        };
        let brought = incoming.message.slots[0];
        let index = incoming.badge.wrapping_sub(1) as usize;
        let named = ranges.get(index).copied().flatten().filter(|_| incoming.message.called());
        let (label, words, grant) = if let Some(named) = named {
            match incoming.message.label {
                op::INFO => {
                    drop_slot(brought);
                    let pool = match index {
                        0 => 0,
                        _ if alone => INFO_NACRE,
                        _ => others << INFO_OTHERS_SHIFT,
                    };
                    let read_only = if named.write { 0 } else { info_flag::READ_ONLY };
                    let flags = device | read_only | pool;
                    (answer::OK, [named.blocks, logical as u64, named.start, flags], None)
                }
                op::OPEN => {
                    let (label, words) = open_client(&mut sessions[index], named, brought, incoming.message.slots[1], incoming.message.words[0], index);
                    (label, words, None)
                }
                op::READ => {
                    drop_slot(brought);
                    let (label, words) = transfer(&sessions[index], logical, incoming.message.words[0], incoming.message.words[1], None);
                    (label, words, None)
                }
                op::WRITE => {
                    drop_slot(brought);
                    let (label, words) = if incoming.message.words[2] != 0 {
                        (answer::UNSUPPORTED, [0; 4])
                    } else {
                        transfer(&sessions[index], logical, incoming.message.words[0], incoming.message.words[1], Some((&mut unflushed, incoming.badge)))
                    };
                    (label, words, None)
                }
                op::FLUSH => {
                    drop_slot(brought);
                    let (label, words) = flush(&sessions[index], &mut unflushed, incoming.badge);
                    (label, words, None)
                }
                op::HANDOFF => {
                    drop_slot(brought);
                    handoff(named)
                }
                _ => {
                    drop_slot(brought);
                    (answer::UNSUPPORTED, [0; 4], None)
                }
            }
        } else if incoming.badge == FREE_BADGE && incoming.message.called() && incoming.message.label == op::INFO {
            // The free partition of this place, and how many there are.
            drop_slot(brought);
            let count = free.len() as u64;
            let at = incoming.message.words[0];
            let (list, at) = match at.checked_sub(USED_AT) {
                Some(at) => (used, at),
                None => (free, at),
            };
            let words = match usize::try_from(at).ok().and_then(|at| list.get(at)) {
                Some(one) => [u64::from(one.number), one.start, one.blocks, count],
                None => [0, 0, 0, count],
            };
            (answer::OK, words, None)
        } else {
            drop_slot(brought);
            (answer::INVALID, [0; 4], None)
        };
        let mut message = Message::new(label, words);
        if let Some(slot) = grant {
            message = message.with_capabilities(&[slot as u16], true);
        }
        if reply(answer_slot, &message).is_err() {
            if let Some(slot) = grant {
                let _ = delete(slot);
            }
        }
    }
}

/// Asks the driver for this partition's range and moves that capability on.
fn handoff(range: Range) -> (u32, [u64; 4], Option<u64>) {
    match driver_range(range.start, range.blocks, u64::from(range.write)) {
        Ok(slot) => (answer::OK, [0; 4], Some(slot)),
        Err(_) => (answer::INVALID, [0; 4], None),
    }
}

fn driver_range(start: u64, count: u64, write: u64) -> Result<u64, &'static str> {
    let message = Message::new(op::RANGE, [start, count, write, 0]);
    match call(RANGES, &message, 1, deadline()) {
        Ok(answer) if answer.label == answer::OK && answer.slots[0] != NO_SLOT => Ok(u64::from(answer.slots[0])),
        _ => Err("virtio-blk range failed"),
    }
}

fn open_client(
    session: &mut Option<Session>,
    range: Range,
    brought: u16,
    extra: u16,
    pages: u64,
    index: usize,
) -> (u32, [u64; 4]) {
    let slot = u64::from(brought);
    if brought == NO_SLOT || extra != NO_SLOT || pages == 0 || pages > MAX_PAGES {
        drop_slot(brought);
        return (answer::INVALID, [0; 4]);
    }
    if let Some(old) = session.take() {
        let _ = delete(old.slot);
    }
    let window = WINDOWS_AT.part(index * WINDOW_STRIDE, WINDOW);
    let at = window.get();
    // SAFETY: after this partition's window nothing is mapped but the rest of
    // this object, if it has one.
    if map(slot, window).is_err() || unsafe { guarded::reaches_past(at, WINDOW) } {
        let _ = delete(slot);
        return (answer::INVALID, [0; 4]);
    }
    *session = Some(Session { at, bytes: pages as usize * PAGE, range, slot });
    (answer::OK, [0; 4])
}

/// `writes`: for a write, where it is recorded and whose it is.
fn transfer(
    session: &Option<Session>,
    logical: usize,
    relative: u64,
    count: u64,
    writes: Option<(&mut Unflushed, u64)>,
) -> (u32, [u64; 4]) {
    let write = writes.is_some();
    let Some(session) = session else {
        return (answer::INVALID, [0; 4]);
    };
    let absolute = match nacre_store::place(session.range, relative, count, write) {
        Ok(absolute) => absolute,
        Err(nacre_store::Error::ReadOnly) => return (answer::READ_ONLY, [0; 4]),
        Err(_) => return (answer::INVALID, [0; 4]),
    };
    let Some(bytes) = (count as usize).checked_mul(logical) else {
        return (answer::INVALID, [0; 4]);
    };
    if bytes == 0 || bytes > session.bytes {
        return (answer::INVALID, [0; 4]);
    }
    if let Some((unflushed, badge)) = writes {
        // SAFETY: `session.at` is this client's buffer, mapped for the session,
        // and `bytes` is at most its size. The copy is the guarded one, so a
        // deleted buffer faults here. `BUFFER_AT` is this program's own buffer of
        // `MAX_PAGES` pages and `bytes` is at most that (checked above), so the
        // two do not overlap and the device buffer is the one place the payload
        // is staged.
        if unsafe { guarded::copy(BUFFER_AT.here() as *mut u8, session.at as *const u8, bytes) }.is_err() {
            return (answer::GONE, [0; 4]);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        match call(DRIVER, &Message::new(op::WRITE, [absolute, count, 0, 0]), 0, deadline()) {
            Ok(a) if a.label == answer::OK => unflushed.wrote(badge),
            // Refused: the drive was not asked.
            Ok(a) if a.label == answer::READ_ONLY || a.label == answer::UNSUPPORTED => return (answer::INVALID, [0; 4]),
            _ => {
                unflushed.write_failed(badge);
                return (answer::INVALID, [0; 4]);
            }
        }
    } else {
        if call_ok(&Message::new(op::READ, [absolute, count, 0, 0]), "virtio-blk read failed").is_err() {
            return (answer::INVALID, [0; 4]);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        // SAFETY: the same client buffer as the write path, and the device's
        // buffer holds the `bytes` just read.
        if unsafe { guarded::copy(session.at as *mut u8, BUFFER_AT.here() as *const u8, bytes) }.is_err() {
            return (answer::GONE, [0; 4]);
        }
    }
    (answer::OK, [0; 4])
}

fn flush(session: &Option<Session>, unflushed: &mut Unflushed, badge: u64) -> (u32, [u64; 4]) {
    let Some(session) = session else {
        return (answer::INVALID, [0; 4]);
    };
    if !session.range.write {
        return (answer::READ_ONLY, [0; 4]);
    }
    if unflushed.take_failure(badge) {
        return (answer::INVALID, [0; 4]);
    }
    match call_ok(&Message::new(op::FLUSH, [0; 4]), "virtio-blk flush failed") {
        Ok(_) => {
            unflushed.flushed();
            (answer::OK, [0; 4])
        }
        // The driver's own answer for another of its clients comes here too.
        Err(_) => {
            unflushed.flush_failed(badge);
            (answer::INVALID, [0; 4])
        }
    }
}

fn drop_slot(slot: u16) {
    if slot != NO_SLOT {
        let _ = delete(u64::from(slot));
    }
}

fn call_ok(message: &Message, what: &'static str) -> Result<Message, &'static str> {
    match call(DRIVER, message, 0, deadline()) {
        Ok(answer) if answer.label == answer::OK => Ok(answer),
        Ok(answer) if answer.label == answer::TIMEOUT => Err("virtio-blk timed out"),
        Ok(answer) if answer.label == answer::READ_ONLY => Err("virtio-blk refused a write"),
        Ok(_) => Err(what),
        Err(_) => Err(what),
    }
}

fn deadline() -> u64 {
    clock().saturating_add(PATIENCE_NS)
}

const _: () = assert!(user::mapping::apart(&[
    &[BUFFER_AT, WINDOWS_AT],
]));
