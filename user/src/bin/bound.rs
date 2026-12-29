//! Reads the EFI system partition through a kernel range after `store` is gone.
//!
//! Slot 0 is the storage manager, badged for the EFI partition. Slot 1 is the
//! block driver. Slot 2 is signalled once the range capability is here. Slot 3
//! is waited on until the root task has ended the storage manager. The driver
//! then has to enforce the range itself. Slot 4 is the driver again, under
//! another badge, for a second session at once; slot 5 is the storage manager
//! badged for the data partition, for a second range.

#![no_std]
#![no_main]

use user::mapping::Spot;
use nacre_blk::{answer, op};
use user::rights::SEND;
use user::{
    allocate, call, clock, delete, derive, map, println, range_create, range_info, signal, wait_until, BUDGET, Message, NO_SLOT,
};

const STORE: u64 = 0;
const DRIVER: u64 = 1;
const READY: u64 = 2;
const GO: u64 = 3;
const SECOND: u64 = 4;
const DATA: u64 = 5;
const AT: Spot = user::spot!(0xb000_0000, 2 << 20);
/// The second session's buffer.
const AT_SECOND: Spot = AT.after::<{ 2 << 20 }>();
/// The second session's buffer for vectored calls: a list page and data.
const AT_VECTOR: Spot = AT_SECOND.after::<{ 2 << 20 }>();
/// The buffers of [`shared_flush`], a page each.
const AT_SHARED: Spot = AT_VECTOR.after::<{ 2 << 20 }>();
/// Longer than any wait the driver makes in one call, a shutdown's flush and
/// drive wait included.
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;

user::program!(main);

fn main(argument: usize) {
    user::slots::reserve(STORE);
    user::slots::reserve(DRIVER);
    user::slots::reserve(READY);
    user::slots::reserve(GO);
    user::slots::reserve(SECOND);
    user::slots::reserve(DATA);
    if let Err(what) = run(argument & 1 == 1, argument & 2 != 0) {
        println!("bound: WRONG, {what}");
    }
}

/// `probe`: the NVMe build, whose writes are probed too. `expect_data`: the root
/// task took a range of the data partition, so this run has one too.
fn run(probe: bool, expect_data: bool) -> Result<(), &'static str> {
    let handed = call(STORE, &Message::new(op::HANDOFF, [0; 4]), 1, deadline()).map_err(|_| "handoff failed")?;
    if handed.label != answer::OK || handed.slots[0] == NO_SLOT {
        return Err("the storage manager gave no range");
    }
    // Only reads are made through the ranges this program holds: a copy of each
    // that cannot be written is all it keeps, whatever the storage manager gave.
    let range = read_only(u64::from(handed.slots[0]))?;
    // The data partition's range too, if the disk has one.
    let data = match call(DATA, &Message::new(op::HANDOFF, [0; 4]), 1, deadline()) {
        Ok(a) if a.label == answer::OK && a.slots[0] != NO_SLOT => Some(read_only(u64::from(a.slots[0]))?),
        _ => None,
    };
    if expect_data && data.is_none() {
        return Err("the storage manager gave no range of the data partition, and the root task has one");
    }
    store_buffers()?;
    signal(READY).map_err(|_| "could not say the range is here")?;
    wait_until(GO, 0, deadline()).map_err(|_| "the storage manager was not ended")?;

    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT.at(4096)).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
    let opened = call(DRIVER, &open, 0, deadline()).map_err(|_| "virtio-blk open failed")?;
    if opened.label != answer::OK {
        return Err("virtio-blk open failed");
    }

    let boot = read_at(range, 0)?;
    if boot != 0xeb {
        return Err("the EFI boot sector did not start with the jump");
    }
    // The first block past the partition, whatever its size (a laptop's EFI
    // partition is far larger than a test disk's).
    let past = call_at(range, range_info(range).map_err(|_| "could not look at the range")?.blocks)?;
    if past != answer::INVALID {
        return Err("a block past the partition was not refused");
    }
    let forged = range_create(BUDGET, 0, 4096, 1).map_err(|_| "could not make a range")?;
    let elsewhere = call_at(forged, 0)?;
    if elsewhere != answer::INVALID {
        return Err("a range from elsewhere was not refused");
    }
    println!(
        "bound: read the EFI boot sector after store was gone; a block past the partition was refused, and so was a range from elsewhere; store had refused a buffer larger than a session's"
    );
    two_sessions(range, data)?;
    if probe {
        refused_writes(range)?;
    }
    // Last: it opens both sessions again, on other buffers.
    shared_flush()?;
    Ok(())
}

/// The storage manager, while it is still there, takes a buffer of as many
/// pages as a session's may be, and refuses one of a page more, whatever is
/// claimed of it.
fn store_buffers() -> Result<(), &'static str> {
    let most = nacre_blk::SESSION_PAGES as usize;
    for (pages, wanted) in [(most, answer::OK), (most + 1, answer::INVALID)] {
        let buffer = allocate(pages).map_err(|_| "could not allocate a buffer for the storage manager")?;
        let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
        if call(STORE, &open, 0, deadline()).map_err(|_| "storage manager open failed")?.label != wanted {
            return Err("the storage manager's answer to a buffer's size was wrong");
        }
        delete(buffer).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// A range over the same blocks as the one in `slot` that takes no writes; the
/// one in `slot` is deleted.
fn read_only(slot: u64) -> Result<u64, &'static str> {
    let info = range_info(slot).map_err(|_| "could not look at a range")?;
    let narrow = user::range_derive(slot, info.start, info.blocks, 0).map_err(|_| "could not derive a read-only range")?;
    let _ = delete(slot);
    match range_info(narrow) {
        Ok(now) if !now.write && now.start == info.start && now.blocks == info.blocks => Ok(narrow),
        _ => Err("the read-only range is not read-only"),
    }
}

/// A call of the second session's badge, with the range presented if any.
fn call_second(range: Option<u64>, label: u32, words: [u64; 4]) -> Result<u32, &'static str> {
    let mut message = Message::new(label, words);
    if let Some(range) = range {
        message = message.with_capabilities(&[range as u16], false);
    }
    call(SECOND, &message, 0, deadline()).map(|a| a.label).map_err(|_| "virtio-blk call failed")
}

/// The first bytes of the page mapped at `at`, as the device last left them.
fn prefix(at: usize) -> [u8; 32] {
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        // SAFETY: `at` is a page this program mapped for a session's buffer.
        *byte = unsafe { ((at + i) as *const u8).read_volatile() };
    }
    bytes
}

/// Fills the first bytes of the page at `at` with `value`.
fn mark(at: usize, value: u8) {
    for i in 0..32 {
        // SAFETY: `at` is a page this program mapped for a session's buffer, and
        // no call of the driver is in flight.
        unsafe { ((at + i) as *mut u8).write_volatile(value) };
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
}

/// Two sessions at once, under two badges: each has its own buffer and its own
/// narrowed range, and the other's reads and `DERIVE` change neither
/// (`docs/design-storage-perf.md` S2). The first session is the one `run`
/// opened, on the page at `AT`; `range` is the EFI partition's, `data` the data
/// partition's, when the disk has one.
fn two_sessions(range: u64, data: Option<u64>) -> Result<(), &'static str> {
    let buffer = allocate(1).map_err(|_| "could not allocate the second buffer")?;
    map(buffer, AT_SECOND.at(4096)).map_err(|_| "could not map the second buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
    if call(SECOND, &open, 0, deadline()).map_err(|_| "second open failed")?.label != answer::OK {
        return Err("a second session was not opened beside the first");
    }
    let esp = range_info(range).map_err(|_| "could not look at the range")?;
    // The two buffers, each marked, then filled by its own session's read
    // alone. (The two partitions' first blocks may well be alike, so the marks
    // are what tell whose read reached which page.)
    if let Some(data) = data {
        mark(AT.here(), 0xaa);
        mark(AT_SECOND.here(), 0x55);
        call_at(range, 0)?;
        let first = prefix(AT.here());
        if first == [0xaa; 32] || prefix(AT_SECOND.here()) != [0x55; 32] {
            return Err("the first session's read did not land in its own buffer alone");
        }
        let message = Message::new(op::READ, [0, 1, 0, 0]).with_capabilities(&[data as u16], false);
        if call(SECOND, &message, 0, deadline()).map_err(|_| "second read failed")?.label != answer::OK {
            return Err("the second session could not read its range");
        }
        if prefix(AT_SECOND.here()) == [0x55; 32] || prefix(AT.here()) != first {
            return Err("the second session's read did not land in its own buffer alone");
        }
        println!("bound: two sessions at once, neither saw the other's buffer");
        // The data partition's range it holds takes no writes: a write through
        // it is refused, and the pool's first block is as it was.
        let write = Message::new(op::WRITE, [0, 1, 0, 0]).with_capabilities(&[data as u16], false);
        if call(SECOND, &write, 0, deadline()).map_err(|_| "second write failed")?.label != answer::READ_ONLY {
            return Err("a write through the data partition's read-only range was not refused");
        }
        println!("bound: the ranges it holds are read-only: a write through the data partition's was refused");
    }
    // Each narrows its own range: the first to the EFI partition's first block
    // (absolute), the second not at all. The first then reads only there, the
    // second still reads the whole disk.
    let derive_first = Message::new(op::DERIVE, [esp.start, 1, 0, 0]);
    if call(DRIVER, &derive_first, 0, deadline()).map_err(|_| "derive failed")?.label != answer::OK {
        return Err("a session could not narrow its own range");
    }
    let read = |session: u64, block: u64| -> Result<u32, &'static str> {
        call(session, &Message::new(op::READ, [block, 1, 0, 0]), 0, deadline()).map(|a| a.label).map_err(|_| "read failed")
    };
    if read(DRIVER, esp.start)? != answer::OK {
        return Err("a session could not read what it narrowed to");
    }
    if read(DRIVER, 0)? != answer::INVALID {
        return Err("a session read outside the range it narrowed to");
    }
    if read(SECOND, 0)? != answer::OK || read(SECOND, esp.start)? != answer::OK {
        return Err("the other session's range was narrowed by the first's");
    }
    // The second narrows to block 0 alone; the first's range does not move.
    if call_second(None, op::DERIVE, [0, 1, 0, 0])? != answer::OK {
        return Err("the second session could not narrow its own range");
    }
    if read(SECOND, esp.start)? != answer::INVALID || read(DRIVER, esp.start)? != answer::OK {
        return Err("a session's narrowed range reached the other's");
    }
    println!("bound: two sessions at once, neither saw the other's narrowed range");
    // An open that claims more pages than its object has is refused, and the
    // driver (which would otherwise send a device past the window) serves on.
    let small = allocate(1).map_err(|_| "could not allocate a small buffer")?;
    let short = Message::new(op::OPEN, [2, 0, 0, 0]).with_capabilities(&[small as u16], false);
    if call(SECOND, &short, 0, deadline()).map_err(|_| "short open failed")?.label != answer::INVALID {
        return Err("an open of a buffer smaller than it claimed was not refused");
    }
    if read(SECOND, 0)? != answer::INVALID || read(DRIVER, esp.start)? != answer::OK {
        return Err("the driver did not go on after a short open");
    }
    println!("bound: an open of a buffer smaller than it claimed was refused, and the driver served on");
    vectored(range)
}

/// A byte of the page at `AT_VECTOR + offset`, as the device last left it.
fn vector_byte(offset: usize) -> u8 {
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    // SAFETY: `AT_VECTOR` is the buffer mapped for the second session, 4 pages, and
    // `offset` is inside it; no call of the driver is in flight.
    unsafe { ((AT_VECTOR.here() + offset) as *const u8).read_volatile() }
}

/// Puts `bytes` at `offset` of the vector buffer.
fn vector_put(offset: usize, bytes: &[u8]) {
    for (i, byte) in bytes.iter().enumerate() {
        // SAFETY: as `vector_byte`, and the call that follows is made after this returns.
        unsafe { ((AT_VECTOR.here() + offset + i) as *mut u8).write_volatile(*byte) };
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
}

/// The vectored calls (`docs/design-storage-perf.md` section 9) on the EFI
/// partition's read-only range: a list of two reads is served, every hostile
/// list is refused with the buffer left as it was, and a vectored write
/// through a range that takes none is refused.
fn vectored(range: u64) -> Result<(), &'static str> {
    let buffer = allocate(4).map_err(|_| "could not allocate the vector buffer")?;
    map(buffer, AT_VECTOR.at(4 * 4096)).map_err(|_| "could not map the vector buffer")?;
    let open = Message::new(op::OPEN, [4, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
    if call(SECOND, &open, 0, deadline()).map_err(|_| "vector open failed")?.label != answer::OK {
        return Err("the second session did not take a four-page buffer");
    }
    let blocks = range_info(range).map_err(|_| "could not look at the range")?.blocks;
    let page = nacre_blk::LIST_BYTES;
    let ask = |label: u32, count: u64, range: u64| -> Result<u32, &'static str> {
        let message = Message::new(label, [count, 0, 0, 0]).with_capabilities(&[range as u16], false);
        call(SECOND, &message, 0, deadline()).map(|a| a.label).map_err(|_| "a vectored call failed")
    };
    let list = |entries: &[(u64, u64, u64)]| {
        for (i, &(offset, block, count)) in entries.iter().enumerate() {
            vector_put(i * nacre_blk::EXTENT_BYTES, &nacre_blk::entry(offset, block, count));
        }
    };
    // Two extents: the boot sector into the second page, block 1 into the third.
    vector_put(page as usize, &[0xaa; 8]);
    vector_put(2 * page as usize, &[0xaa; 8]);
    list(&[(page, 0, 1), (2 * page, 1, 1)]);
    if ask(op::READV, 2, range)? != answer::OK {
        return Err("a list of two reads was not served");
    }
    if vector_byte(page as usize) != 0xeb || vector_byte(2 * page as usize) == 0xaa {
        return Err("a list of two reads did not fill both extents");
    }
    // Hostile lists. Each is refused whole; the second extent's page is still
    // marked afterwards, so the honest first extent of each list was not done.
    let hostile: [&[(u64, u64, u64)]; 8] = [
        &[(page, 0, 1), (page, 1, 1)],               // data over data
        &[(page, 0, 1), (2 * page, blocks, 1)],      // a block past the partition
        &[(page, 0, 1), (2 * page, u64::MAX, 2)],    // overflow
        &[(page, 0, 1), (2 * page, 1, 0)],           // empty
        &[(page, 0, 1), (2 * page + 1, 1, 1)],       // unaligned
        &[(page, 0, 1), (4 * page, 1, 1)],           // data past the buffer
        &[(page, 0, 1), (0, 1, 1)],                  // data over the list
        &[(page, 0, 1), (u64::MAX - 4095, 1, 1)],    // offset overflow
    ];
    for (n, entries) in hostile.iter().enumerate() {
        vector_put(page as usize, &[0xaa; 8]);
        vector_put(2 * page as usize, &[0xaa; 8]);
        list(entries);
        if ask(op::READV, entries.len() as u64, range)? != answer::BAD_LIST {
            println!("bound: hostile list {n}");
            return Err("a hostile list was not refused");
        }
        if vector_byte(page as usize) != 0xaa || vector_byte(2 * page as usize) != 0xaa {
            return Err("a refused list moved data");
        }
    }
    // Counts the list cannot carry.
    list(&[(page, 0, 1)]);
    for count in [0, nacre_blk::MAX_EXTENTS as u64 + 1, u64::MAX] {
        if ask(op::READV, count, range)? != answer::BAD_LIST {
            return Err("a count the list cannot carry was not refused");
        }
    }
    // A write through the range that takes none, one extent or two.
    list(&[(page, 0, 1), (2 * page, 1, 1)]);
    if ask(op::WRITEV, 2, range)? != answer::READ_ONLY {
        return Err("a vectored write through a read-only range was not refused");
    }
    // A write with no range presented is refused by the NVMe gate (the window
    // is not the EFI partition), or served for a disk with none: it is not tried.
    // The session serves on.
    list(&[(page, 0, 1)]);
    if ask(op::READV, 1, range)? != answer::OK {
        return Err("the session did not serve on after the hostile lists");
    }
    println!("bound: vectored: a list of two reads was served; eight hostile lists, three bad counts and a vectored write through a read-only range were refused, nothing moved");
    Ok(())
}

/// The serial number of the matrix's disk on which a write of block
/// [`FAULT_BLOCK`] fails (`x86-virtio-blk-flush-doubt`). No other disk is written.
const FAULT_SERIAL: &[u8] = b"NACRE-QEMU-FAULT";
/// Outside both partitions of the test disk, as are the two after it.
const FAULT_BLOCK: u64 = 1000;

/// Two clients on one disk, one of which has a write fail: the other's next
/// `FLUSH` must fail, once (`docs/filesystem.md` 4.3). Opening its session
/// again does not lose that.
fn shared_flush() -> Result<(), &'static str> {
    // Each session again: the whole disk, not what `two_sessions` narrowed to.
    let mut record = [0u8; 52];
    for (session, spot) in [(DRIVER, AT_SHARED), (SECOND, AT_SHARED.after::<4096>())] {
        let buffer = allocate(1).map_err(|_| "could not allocate a buffer")?;
        map(buffer, spot.at(4096)).map_err(|_| "could not map a buffer")?;
        let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
        if call(session, &open, 0, deadline()).map_err(|_| "open failed")?.label != answer::OK {
            return Err("a session did not open again");
        }
    }
    let ask = |session: u64, label: u32, block: u64| -> Result<u32, &'static str> {
        let words = if label == op::WRITE { [block, 1, 0, 0] } else { [0; 4] };
        call(session, &Message::new(label, words), 0, deadline()).map(|a| a.label).map_err(|_| "virtio-blk call failed")
    };
    let info = call(DRIVER, &Message::new(op::INFO, [0; 4]), 0, deadline()).map_err(|_| "info failed")?;
    for (i, byte) in record.iter_mut().enumerate() {
        // SAFETY: the page mapped for the session, which the driver wrote the
        // `INFO` record at the start of.
        *byte = unsafe { ((AT_SHARED.here() + i) as *const u8).read_volatile() };
    }
    if info.label != answer::OK || !record[32..].starts_with(FAULT_SERIAL) {
        return Ok(());
    }
    if ask(DRIVER, op::WRITE, FAULT_BLOCK + 1)? != answer::OK || ask(SECOND, op::WRITE, FAULT_BLOCK + 2)? != answer::OK {
        return Err("a write outside the partitions failed");
    }
    if ask(SECOND, op::WRITE, FAULT_BLOCK)? != answer::MEDIUM {
        return Err("the write that was to fail did not");
    }
    if ask(SECOND, op::FLUSH, 0)? != answer::OK {
        return Err("the client that had the failure was told twice");
    }
    if ask(DRIVER, op::FLUSH, 0)? != answer::MEDIUM {
        return Err("a FLUSH after another client's failed write was answered OK");
    }
    if ask(DRIVER, op::FLUSH, 0)? != answer::OK {
        return Err("the failure was answered a second time");
    }
    println!("bound: a write of one client failed; the other's next FLUSH failed once, and no other did");
    Ok(())
}

/// The start of the serial number of the matrix's NVMe drives.
const TEST_SERIAL: &[u8] = b"NACRE-QEMU-";

/// Writes that must all be answered `READ_ONLY`, in both builds.
fn refused_writes(range: u64) -> Result<(), &'static str> {
    let info = call(DRIVER, &Message::new(op::INFO, [0; 4]), 0, deadline()).map_err(|_| "info failed")?;
    let blocks = info.words[1];
    let mut record = [0u8; 52];
    for (i, byte) in record.iter_mut().enumerate() {
        // SAFETY: the page mapped for the session, which the driver wrote the
        // `INFO` record at the start of.
        *byte = unsafe { ((AT.here() + i) as *const u8).read_volatile() };
    }
    if info.label != answer::OK || !record[32..].starts_with(TEST_SERIAL) {
        println!("bound: not a test disk: no write is tried");
        return Ok(());
    }
    no_shutdown()?;
    // The EFI partition's range does not take writes.
    let through = Message::new(op::WRITE, [0, 1, 0, 0]).with_capabilities(&[range as u16], false);
    let mut refused = call(DRIVER, &through, 0, deadline()).map_err(|_| "write failed")?.label == answer::READ_ONLY;
    // The whole disk: the protective MBR, the GPT's header and entries, the
    // EFI partition, two blocks that straddle the start of the test disk's
    // pool, and the backup header.
    for (lba, count) in [(0, 1), (1, 1), (2, 8), (34, 8), (2047, 2), (blocks - 1, 1)] {
        let write = Message::new(op::WRITE, [lba, count, 0, 0]);
        refused &= call(DRIVER, &write, 0, deadline()).map_err(|_| "write failed")?.label == answer::READ_ONLY;
    }
    if !refused {
        return Err("a write outside what may be written was not refused");
    }
    println!("bound: seven writes outside what may be written were refused");
    Ok(())
}

/// A client of the driver cannot become the one that shuts it down: its
/// capability is badged already, so deriving the shutdown badge fails, and a
/// shutdown asked with the badge it has is refused.
fn no_shutdown() -> Result<(), &'static str> {
    if derive(DRIVER, SEND, nacre_blk::SHUTDOWN_BADGE).is_ok() {
        return Err("a client derived the shutdown badge");
    }
    let asked = call(DRIVER, &Message::new(op::SHUTDOWN, [0; 4]), 0, deadline()).map_err(|_| "shutdown call failed")?;
    if asked.label != answer::INVALID {
        return Err("a client's shutdown was not refused");
    }
    // Nor can it mint itself a range: that is the supervisor's call.
    let range = call(DRIVER, &Message::new(op::RANGE, [0, 1, 0, 0]), 1, deadline()).map_err(|_| "range call failed")?;
    if range.label != answer::NOT_PERMITTED || range.slots[0] != NO_SLOT {
        return Err("a client's range request was not refused");
    }
    println!("bound: a client could not derive the shutdown badge, its shutdown was refused, and so was its range request");
    Ok(())
}

fn read_at(range: u64, block: u64) -> Result<u8, &'static str> {
    let label = call_at(range, block)?;
    if label != answer::OK {
        return Err("virtio-blk read failed");
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    // SAFETY: `AT` is the page mapped for this read, and the device wrote it.
    Ok(unsafe { (AT.here() as *const u8).read_volatile() })
}

fn call_at(range: u64, block: u64) -> Result<u32, &'static str> {
    let message = Message::new(op::READ, [block, 1, 0, 0]).with_capabilities(&[range as u16], false);
    match call(DRIVER, &message, 0, deadline()) {
        Ok(answer) => Ok(answer.label),
        Err(_) => Err("virtio-blk read failed"),
    }
}

fn deadline() -> u64 {
    clock().saturating_add(PATIENCE_NS)
}

const _: () = assert!(user::mapping::apart(&[
    &[AT, AT_SECOND, AT_VECTOR, AT_SHARED],
]));
