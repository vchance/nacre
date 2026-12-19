//! Reads the EFI system partition through a kernel range after `store` is gone.
//!
//! Slot 0 is the storage manager, badged for the EFI partition. Slot 1 is the
//! block driver. Slot 2 is signalled once the range capability is here. Slot 3
//! is waited on until the root task has ended the storage manager. The driver
//! then has to enforce the range itself.

#![no_std]
#![no_main]

use nacre_blk::{answer, op};
use user::{
    allocate, call, clock, map, println, range_create, signal, wait_until, BUDGET, Message, NO_SLOT,
};

const STORE: u64 = 0;
const DRIVER: u64 = 1;
const READY: u64 = 2;
const GO: u64 = 3;
const AT: usize = 0x4000_b000_0000;
const PATIENCE_NS: u64 = 20_000_000_000;

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(STORE);
    user::slots::reserve(DRIVER);
    user::slots::reserve(READY);
    user::slots::reserve(GO);
    if let Err(what) = run() {
        println!("bound: WRONG, {what}");
    }
}

fn run() -> Result<(), &'static str> {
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
    let past = call_at(range, 200)?;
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
