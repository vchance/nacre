//! Reads the EFI system partition through a kernel range after `store` is gone.
//!
//! Slot 0 is the storage manager, badged for the EFI partition. Slot 1 is the
//! block driver. Slot 2 is signalled once the range capability is here. Slot 3
//! is waited on until the root task has ended the storage manager. The driver
//! then has to enforce the range itself.

#![no_std]
#![no_main]

use nacre_blk::{answer, op};
use user::rights::SEND;
use user::{
    allocate, call, clock, derive, map, println, range_create, range_info, signal, wait_until, BUDGET, Message, NO_SLOT,
};

const STORE: u64 = 0;
const DRIVER: u64 = 1;
const READY: u64 = 2;
const GO: u64 = 3;
const AT: usize = 0x4000_b000_0000;
/// Longer than any wait the driver makes in one call, a shutdown's flush and
/// drive wait included.
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;

user::program!(main);

fn main(argument: usize) {
    user::slots::reserve(STORE);
    user::slots::reserve(DRIVER);
    user::slots::reserve(READY);
    user::slots::reserve(GO);
    if let Err(what) = run(argument == 1) {
        println!("bound: WRONG, {what}");
    }
}

fn run(probe: bool) -> Result<(), &'static str> {
    let handed = call(STORE, &Message::new(op::HANDOFF, [0; 4]), 1, deadline()).map_err(|_| "handoff failed")?;
    if handed.label != answer::OK || handed.slots[0] == NO_SLOT {
        return Err("the storage manager gave no range");
    }
    let range = u64::from(handed.slots[0]);
    signal(READY).map_err(|_| "could not say the range is here")?;
    wait_until(GO, 0, deadline()).map_err(|_| "the storage manager was not ended")?;

    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT).map_err(|_| "could not map the buffer")?;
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
        "bound: read the EFI boot sector after store was gone; a block past the partition was refused, and so was a range from elsewhere"
    );
    if probe {
        refused_writes(range)?;
    }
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
        *byte = unsafe { ((AT + i) as *const u8).read_volatile() };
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
    Ok(unsafe { (AT as *const u8).read_volatile() })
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
