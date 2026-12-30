//! Updates the EFI system partition (`docs/fat.md`).
//!
//! Slot 0 is the storage manager's endpoint, badged for the EFI partition.
//! The boot file stays as it was. The other copy is installed beside it.

#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use nacre_blk::{answer, op};
use nacre_fat::{Device, Error, Fault, Volume};
use user::{allocate, call, clock, map, println, Message};

const ENDPOINT: u64 = 0;
const AT: Spot = user::spot!(0xb000_0000, 16 << 20);
/// Longer than `store`'s own wait on the driver.
const PATIENCE_NS: u64 = nacre_blk::ESP_CALL_WAIT_NS;
const PAGE: usize = 4096;
const BOOT: &[&str] = &["EFI", "BOOT", "BOOTX64.EFI"];
const OTHER: &[&str] = &["EFI", "BOOT", "BOOTB.EFI"];
/// The most of a boot file this program reads: more than the test volume holds.
const BOOT_LIMIT: usize = 64 * 1024;

user::program!(main);

fn main(_argument: usize) {
    user::slots::reserve(ENDPOINT);
    if let Err(what) = run() {
        println!("esp: WRONG, {what}");
    }
}

/// The session on the EFI partition, one page of it at a time.
struct Partition {
    blocks: u64,
    block: usize,
}

impl Device for Partition {
    fn block_bytes(&self) -> usize {
        self.block
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let mut at = block;
        for page in into.chunks_mut(PAGE) {
            let count = (page.len() / self.block) as u64;
            ask(op::READ, [at, count, 0, 0])?;
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            for (i, byte) in page.iter_mut().enumerate() {
                *byte = read_byte(AT.here() + i);
            }
            at += count;
        }
        Ok(())
    }

    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        let mut at = block;
        for page in from.chunks(PAGE) {
            let count = (page.len() / self.block) as u64;
            for (i, &byte) in page.iter().enumerate() {
                write_byte(AT.here() + i, byte);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            ask(op::WRITE, [at, count, 0, 0])?;
            at += count;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Fault> {
        ask(op::FLUSH, [0; 4])
    }
}

fn run() -> Result<(), &'static str> {
    let info = call_ok(&Message::new(op::INFO, [0; 4]), "info failed")?;
    let blocks = info.words[0];
    let block = info.words[1] as usize;
    // The partition this program updates is the test volume, and no other: a
    // larger one is somebody's.
    if block != 512 || blocks == 0 || blocks > 256 {
        return Err("the EFI partition is not the volume this program updates");
    }
    let buffer = allocate(1).map_err(|_| "could not allocate the buffer")?;
    let slot = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT.at(4096)).map_err(|_| "could not map the buffer")?;
    let open = Message::new(op::OPEN, [1, 0, 0, 0]).with_capabilities(&[slot], false);
    call_ok(&open, "open failed")?;
    let mut partition = Partition { blocks, block };
    let mut volume = Volume::open(&mut partition).map_err(|_| "the partition holds no FAT32 volume")?;
    let original = volume.read(BOOT, BOOT_LIMIT).map_err(|_| "the boot file is not on the partition")?;
    // A power cut during the last boot's update leaves the volume dirty, and
    // nothing else will ever clean it: this update must still go in.
    match volume.install_on_dirty(OTHER, b"boot-b") {
        Ok(()) => {}
        // The one cut that stops the next update (docs/fat.md, "`esp`").
        Err(Error::FatsDiffer) => {
            println!("esp: the two FAT copies differ, as a power cut can leave them; nothing is updated");
            return Ok(());
        }
        Err(_) => return Err("could not install the other copy"),
    }
    // Opened again: what is read now comes from the disk.
    let mut stored = Volume::open(&mut partition).map_err(|_| "the volume did not survive the update")?;
    if stored.read(BOOT, BOOT_LIMIT).ok().as_deref() != Some(original.as_slice()) {
        return Err("the boot file did not survive the update");
    }
    if stored.read(OTHER, BOOT_LIMIT).ok().as_deref() != Some(b"boot-b".as_slice()) {
        return Err("the other copy was not written");
    }
    println!("esp: the boot file is unchanged and the other copy is installed");
    Ok(())
}

fn ask(label: u32, words: [u64; 4]) -> Result<(), Fault> {
    call_ok(&Message::new(label, words), "").map(|_| ()).map_err(|_| Fault)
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

const _: () = assert!(user::mapping::apart(&[&[AT]]));
