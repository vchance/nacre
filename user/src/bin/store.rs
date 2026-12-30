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
use nacre_store::{choose, partitions_from, Range, INFO_NACRE};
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
    let per = (PAGE / logical_usize) as u64;
    let found = partitions_from(blocks, logical_usize, &mut |lba, into| {
        for (n, page) in into.chunks_mut(PAGE).enumerate() {
            let at = lba + n as u64 * per;
            let count = (page.len() / logical_usize) as u64;
            call_ok(&Message::new(op::READ, [at, count, 0, 0]), "virtio-blk read failed")
                .map_err(|_| nacre_gpt::Error::Read)?;
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: the driver just wrote `page.len()` bytes at `BUFFER_AT`, inside
            // the `MAX_PAGES` pages mapped there, and `page` is this program's own.
            unsafe { core::ptr::copy_nonoverlapping(BUFFER_AT.here() as *const u8, page.as_mut_ptr(), page.len()) };
        }
        Ok(())
    })
    .map_err(|_| "the partition table was refused")?;
    for (n, part) in found.iter().enumerate() {
        println!("store: partition {}: LBA {} to {}, {}", n + 1, part.range.start, part.range.start + part.range.blocks - 1, part.name);
    }
    let mut chosen = choose(&found);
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
    if flags & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0 {
        for range in [chosen.esp.as_mut(), chosen.pool.as_mut()].into_iter().flatten() {
            range.write = false;
        }
    }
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
    // Badge 1 is the EFI partition and badge 2 the pool.
    serve(&[chosen.esp, chosen.pool], logical_usize, flags)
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

fn serve(ranges: &[Option<Range>; 2], logical: usize, device: u64) -> Result<(), &'static str> {
    guarded::arm().map_err(|_| "no recovery")?;
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    let mut sessions: [Option<Session>; 2] = [None, None];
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
                    let pool = if index == 1 { INFO_NACRE } else { 0 };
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
