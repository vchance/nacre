//! One client of the storage manager (`docs/storage.md`).
//!
//! The argument is the partition number, 0 or 1. Slot 0 is an endpoint
//! badged for that partition. This program writes one logical block at the
//! start of the partition and reads it back, then asks for a block outside it.

#![no_std]
#![no_main]

use nacre_blk::{answer, op};
use user::{allocate, call, clock, map, println, Message};

const ENDPOINT: u64 = 0;
const AT: usize = 0x4000_b000_0000;
const PATIENCE_NS: u64 = 15_000_000_000;

user::program!(main);

fn main(argument: usize) {
    user::slots::reserve(ENDPOINT);
    if let Err(what) = run(argument) {
        println!("part: WRONG, partition {argument}: {what}");
    }
}

fn run(partition: usize) -> Result<(), &'static str> {
    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    let slot = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[slot], false);
    call_ok(&open, "open failed")?;
    let logical = 512;
    for i in 0..logical {
        write_byte(AT + i, pattern(partition, i));
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    call_ok(&Message::new(op::WRITE, [0, 1, 0, 0]), "write failed")?;
    call_ok(&Message::new(op::FLUSH, [0; 4]), "flush failed")?;
    for i in 0..logical {
        write_byte(AT + i, 0);
    }
    call_ok(&Message::new(op::READ, [0, 1, 0, 0]), "read failed")?;
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    if !(0..logical).all(|i| read_byte(AT + i) == pattern(partition, i)) {
        return Err("read back different bytes");
    }
    println!("part: wrote a pattern in partition {partition} and read it back");
    match call(ENDPOINT, &Message::new(op::READ, [100, 1, 0, 0]), 0, deadline()) {
        Ok(answer) if answer.label == answer::INVALID => {}
        _ => return Err("a transfer outside the partition was not refused"),
    }
    println!("part: a transfer outside partition {partition} was refused");
    Ok(())
}

fn call_ok(message: &Message, what: &'static str) -> Result<Message, &'static str> {
    match call(ENDPOINT, message, 0, deadline()) {
        Ok(answer) if answer.label == answer::OK => Ok(answer),
        Ok(_) => Err(what),
        Err(_) => Err(what),
    }
}

fn deadline() -> u64 {
    clock().saturating_add(PATIENCE_NS)
}

fn pattern(partition: usize, index: usize) -> u8 {
    (index as u8).wrapping_mul(3).wrapping_add(partition as u8).wrapping_add(1)
}

fn read_byte(at: usize) -> u8 {
    // SAFETY: `at` is inside the page mapped at `AT`.
    unsafe { (at as *const u8).read_volatile() }
}

fn write_byte(at: usize, value: u8) {
    // SAFETY: the same page as `read_byte`.
    unsafe { (at as *mut u8).write_volatile(value) }
}
