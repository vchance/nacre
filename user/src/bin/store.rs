//! The storage manager for the one virtio disk (`docs/storage.md`).
//!
//! Slot 0 is the endpoint the block driver receives on. This program reads
//! the partition table, narrows the session to the first writable partition,
//! and checks a write and a read inside it. The driver refuses a transfer
//! outside that range.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;

use nacre_blk::{answer, op};
use nacre_store::partitions;
use user::{allocate, call, clock, map, println, Message};

/// The endpoint, the slot root lends.
const ENDPOINT: u64 = 0;
/// The buffer the device writes and reads. One page.
const BUFFER_AT: usize = 0x4000_b000_0000;
/// How long one call may take. The driver gives up after two seconds.
const PATIENCE_NS: u64 = 15_000_000_000;
const PAGE: usize = 4096;
/// A disk larger than this is not what this program reads whole.
const BLOCKS_MAX: u64 = 256;

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(ENDPOINT);
    if let Err(what) = run() {
        println!("store: WRONG, {what}");
    }
}

fn run() -> Result<(), &'static str> {
    let info = call_ok(&Message::new(op::INFO, [0; 4]), "virtio-blk info failed")?;
    let logical = info.words[0] as u32;
    let blocks = info.words[1];
    if logical != 512 && logical != 4096 {
        return Err("virtio-blk logical block is not 512 or 4096");
    }
    if blocks == 0 || blocks > BLOCKS_MAX {
        return Err("the disk is not a size this program reads whole");
    }
    let logical_usize = logical as usize;
    let bytes = (blocks as usize)
        .checked_mul(logical_usize)
        .ok_or("the disk is not a size this program reads whole")?;
    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    let slot = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    map(buffer, BUFFER_AT).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[slot], false);
    call_ok(&open, "virtio-blk open failed")?;

    let per = (PAGE / logical_usize) as u64;
    let mut disk = vec![0u8; bytes];
    let mut at = 0u64;
    while at < blocks {
        let count = (blocks - at).min(per);
        call_ok(&Message::new(op::READ, [at, count, 0, 0]), "virtio-blk read failed")?;
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let offset = at as usize * logical_usize;
        let len = count as usize * logical_usize;
        for i in 0..len {
            disk[offset + i] = read_byte(BUFFER_AT + i);
        }
        at += count;
    }

    let found = partitions(&disk, logical_usize).map_err(|_| "the partition table was refused")?;
    let Some(part) = found.into_iter().find(|part| part.range.write) else {
        return Err("the disk has no writable partition");
    };
    let range = part.range;
    call_ok(
        &Message::new(op::DERIVE, [range.start, range.blocks, 1, 0]),
        "virtio-blk derive failed",
    )?;
    write_pattern(BUFFER_AT, logical_usize);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    call_ok(
        &Message::new(op::WRITE, [range.start, 1, 0, 0]),
        "virtio-blk write failed",
    )?;
    call_ok(&Message::new(op::FLUSH, [0; 4]), "virtio-blk flush failed")?;
    for i in 0..logical_usize {
        write_byte(BUFFER_AT + i, 0);
    }
    call_ok(&Message::new(op::READ, [range.start, 1, 0, 0]), "virtio-blk read failed")?;
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    if !(0..logical_usize).all(|i| read_byte(BUFFER_AT + i) == pattern(i)) {
        return Err("the partition read back different bytes");
    }
    println!("store: wrote a pattern inside the partition and read it back");
    let outside = if range.start == 0 { range.start + range.blocks } else { 0 };
    match call(ENDPOINT, &Message::new(op::READ, [outside, 1, 0, 0]), 0, deadline()) {
        Ok(answer) if answer.label == answer::INVALID => {}
        _ => return Err("a transfer outside the partition was not refused"),
    }
    println!("store: a transfer outside the partition was refused");
    Ok(())
}

fn call_ok(message: &Message, what: &'static str) -> Result<Message, &'static str> {
    match call(ENDPOINT, message, 0, deadline()) {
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

fn pattern(index: usize) -> u8 {
    (index as u8).wrapping_mul(3).wrapping_add(1)
}

fn read_byte(at: usize) -> u8 {
    // SAFETY: `at` is inside the page mapped at `BUFFER_AT` for this read.
    unsafe { (at as *const u8).read_volatile() }
}

fn write_byte(at: usize, value: u8) {
    // SAFETY: the same page as `read_byte`.
    unsafe { (at as *mut u8).write_volatile(value) }
}

fn write_pattern(at: usize, bytes: usize) {
    for i in 0..bytes {
        write_byte(at + i, pattern(i));
    }
}
