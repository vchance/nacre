//! Updates the EFI system partition (`docs/fat.md`).
//!
//! Slot 0 is the storage manager's endpoint, badged for the EFI partition.
//! The boot file stays as it was. The other copy is installed beside it.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use nacre_blk::{answer, op};
use nacre_fat::{install, read};
use user::{allocate, call, clock, map, println, Message};

const ENDPOINT: u64 = 0;
const AT: usize = 0x4000_b000_0000;
/// Longer than `store`'s own wait on the driver.
const PATIENCE_NS: u64 = nacre_blk::ESP_CALL_WAIT_NS;
const PAGE: usize = 4096;
const BOOT: &[&str] = &["EFI", "BOOT", "BOOTX64.EFI"];
const OTHER: &[&str] = &["EFI", "BOOT", "BOOTB.EFI"];

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(ENDPOINT);
    if let Err(what) = run() {
        println!("esp: WRONG, {what}");
    }
}

fn run() -> Result<(), &'static str> {
    let info = call_ok(&Message::new(op::INFO, [0; 4]), "info failed")?;
    let blocks = info.words[0];
    let logical = info.words[1] as usize;
    if logical != 512 || blocks == 0 || blocks > 256 {
        return Err("the EFI partition is not the volume this program updates");
    }
    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    let slot = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[slot], false);
    call_ok(&open, "open failed")?;
    let mut volume = read_partition(blocks, logical)?;
    let original = read(&volume, BOOT).map_err(|_| "the boot file is not on the partition")?;
    install(&mut volume, OTHER, b"boot-b").map_err(|_| "could not install the other copy")?;
    if read(&volume, BOOT).map_err(|_| "the boot file is not on the partition")? != original {
        return Err("installing the other copy changed the boot file");
    }
    write_partition(&volume, logical)?;
    let stored = read_partition(blocks, logical)?;
    if read(&stored, BOOT).ok().as_deref() != Some(original.as_slice()) {
        return Err("the boot file did not survive being written back");
    }
    if read(&stored, OTHER).ok().as_deref() != Some(b"boot-b".as_slice()) {
        return Err("the other copy was not written back");
    }
    println!("esp: the boot file is unchanged and the other copy is installed");
    Ok(())
}

fn read_partition(blocks: u64, logical: usize) -> Result<Vec<u8>, &'static str> {
    let per = (PAGE / logical) as u64;
    let mut volume = vec![0u8; blocks as usize * logical];
    let mut at = 0u64;
    while at < blocks {
        let count = (blocks - at).min(per);
        call_ok(&Message::new(op::READ, [at, count, 0, 0]), "read failed")?;
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let offset = at as usize * logical;
        for i in 0..count as usize * logical {
            volume[offset + i] = read_byte(AT + i);
        }
        at += count;
    }
    Ok(volume)
}

fn write_partition(volume: &[u8], logical: usize) -> Result<(), &'static str> {
    let per = PAGE / logical;
    let blocks = volume.len() / logical;
    let mut at = 0usize;
    while at < blocks {
        let count = (blocks - at).min(per);
        for i in 0..count * logical {
            write_byte(AT + i, volume[at * logical + i]);
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        call_ok(&Message::new(op::WRITE, [at as u64, count as u64, 0, 0]), "write failed")?;
        at += count;
    }
    call_ok(&Message::new(op::FLUSH, [0; 4]), "flush failed")?;
    Ok(())
}

fn call_ok(message: &Message, what: &'static str) -> Result<Message, &'static str> {
    match call(ENDPOINT, message, 0, clock().saturating_add(PATIENCE_NS)) {
        Ok(answer) if answer.label == answer::OK => Ok(answer),
        Ok(_) => Err(what),
        Err(_) => Err(what),
    }
}

fn read_byte(at: usize) -> u8 {
    // SAFETY: `at` is inside the page mapped at `AT`.
    unsafe { (at as *const u8).read_volatile() }
}

fn write_byte(at: usize, value: u8) {
    // SAFETY: the same page as `read_byte`.
    unsafe { (at as *mut u8).write_volatile(value) }
}
