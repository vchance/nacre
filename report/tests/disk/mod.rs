//! The stick the tests of `report` and `put` write.
#![allow(dead_code)]

use nacre_fat::{Device, Fault};
use nacre_report::Disk;

use crate::common::{Mem, Op};

/// A disk in memory that enforces the narrowed range as the driver does.
pub struct Stick {
    pub mem: Mem,
    pub narrowed: Vec<(u64, u64)>,
    pub wide: bool,
    /// Flips a byte of the data of every block read after a write, from then on.
    pub lies: bool,
    pub wrote: bool,
    pub switched_off: bool,
    pub no_flush: bool,
    /// Every flush fails, of a disk that has one.
    pub flush_fails: bool,
    /// The write of this number is done, and then said to have failed.
    pub done_then_fail: Option<usize>,
    pub written: usize,
    /// The answer of the next narrowing is lost.
    pub lose_narrow: bool,
    pub reads: usize,
    /// The read of this number fails.
    pub fail_read: Option<usize>,
    /// From the read of this number on, after a write, zeros come back.
    pub garble: Option<usize>,
}

impl Stick {
    pub fn new(image: Vec<u8>) -> Stick {
        Stick { mem: Mem::new(image, 512), narrowed: Vec::new(), wide: true, lies: false, wrote: false, switched_off: false, no_flush: false, flush_fails: false, done_then_fail: None, written: 0, lose_narrow: false, reads: 0, fail_read: None, garble: None }
    }
    pub fn writes(&self) -> usize {
        self.mem.log.iter().filter(|op| matches!(op, Op::Write(..))).count()
    }
}

impl Device for Stick {
    fn block_bytes(&self) -> usize {
        self.mem.block_bytes()
    }
    fn blocks(&self) -> u64 {
        self.mem.blocks()
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let number = self.reads;
        self.reads += 1;
        if self.fail_read == Some(number) {
            return Err(Fault);
        }
        self.mem.read(block, into)?;
        if self.wrote && self.garble.is_some_and(|from| number >= from) {
            into.fill(0);
        }
        if self.lies && self.wrote && into.starts_with(b"figures") {
            into[0] ^= 1;
        }
        Ok(())
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        self.wrote = true;
        let number = self.written;
        self.written += 1;
        self.mem.write(block, from)?;
        if self.done_then_fail == Some(number) {
            return Err(Fault);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Fault> {
        if self.no_flush || self.flush_fails {
            return Err(Fault);
        }
        self.mem.flush()
    }
}

impl Disk for Stick {
    fn narrow(&mut self, start: u64, blocks: u64) -> Result<(), Fault> {
        assert!(self.wide, "narrowed twice");
        self.wide = false;
        self.narrowed.push((start, blocks));
        self.mem.window = start..start + blocks;
        if std::mem::take(&mut self.lose_narrow) {
            return Err(Fault);
        }
        Ok(())
    }
    fn widen(&mut self) -> Result<(), Fault> {
        self.wide = true;
        self.mem.window = 0..self.mem.blocks();
        Ok(())
    }
    fn read_only(&self) -> bool {
        self.switched_off
    }
    fn cannot_flush(&self) -> bool {
        self.no_flush
    }
    fn refresh(&mut self) -> Result<(), Fault> {
        Ok(())
    }
}

/// An MBR disk of the volumes, each with its partition type.
pub fn disk(parts: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0; 512 * 64];
    let mut at = 64usize;
    for (i, (kind, image)) in parts.iter().enumerate() {
        let entry = 446 + 16 * i;
        out[entry + 4] = *kind;
        out[entry + 8..entry + 12].copy_from_slice(&(at as u32).to_le_bytes());
        out[entry + 12..entry + 16].copy_from_slice(&((image.len() / 512) as u32).to_le_bytes());
        out.extend_from_slice(image);
        at += image.len() / 512;
    }
    out[510] = 0x55;
    out[511] = 0xAA;
    out
}

pub fn part(disk: &[u8], i: usize) -> Vec<u8> {
    let entry = 446 + 16 * i;
    let at = u32::from_le_bytes(disk[entry + 8..entry + 12].try_into().unwrap()) as usize * 512;
    let n = u32::from_le_bytes(disk[entry + 12..entry + 16].try_into().unwrap()) as usize * 512;
    disk[at..at + n].to_vec()
}
