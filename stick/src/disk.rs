//! `usbread`'s session on its disk: a block device that only reads. There is
//! no way to ask a write of it: [`Wire`] carries none.

use nacre_blk::op;
use nacre_fat::{Device, Fault, MAX_TRANSFER};

use crate::server::Stepped;

/// What carries the session's calls to the driver.
pub trait Wire {
    /// `OPEN` with the buffer. Whether the driver answered that it did.
    fn open(&mut self) -> bool;
    /// A call that carries no capability: the answer's words if it was done.
    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]>;
    /// The start of the buffer into `into`, after a `READ`.
    fn copy_in(&mut self, into: &mut [u8]);
    /// Whether a call since the last asking got no answer in time: the driver
    /// may still be at it, with the buffer.
    fn unanswered(&mut self) -> bool;
}

/// What `INFO` says of the disk.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Facts {
    block: usize,
    blocks: u64,
    /// Bytes of one transfer: whole blocks, at most [`MAX_TRANSFER`].
    chunk: usize,
}

impl Facts {
    fn ask(wire: &mut impl Wire) -> Option<Facts> {
        let words = wire.call(op::INFO, [0; 4])?;
        let block = (words[0] & u64::from(u32::MAX)) as usize;
        if !matches!(block, 512 | 1024 | 2048 | 4096) {
            return None;
        }
        let largest = usize::try_from(words[2]).unwrap_or(usize::MAX).min(MAX_TRANSFER);
        let chunk = largest / block * block;
        (chunk != 0).then_some(Facts { block, blocks: words[1], chunk })
    }
}

/// One session on one disk.
pub struct Disk<W> {
    wire: W,
    facts: Facts,
    /// A call was not answered: the buffer is not touched and nothing else is
    /// asked until another `OPEN` has been answered.
    waiting: bool,
    /// The disk is not the one the session began on: nothing more is read.
    changed: bool,
}

impl<W: Wire> Disk<W> {
    /// Asks what the disk is and opens the session.
    pub fn new(mut wire: W) -> Result<Self, &'static str> {
        let facts = Facts::ask(&mut wire).ok_or("the disk did not say what it is")?;
        if !wire.open() {
            return Err("the disk session did not open");
        }
        Ok(Disk { wire, facts, waiting: false, changed: false })
    }

    /// Whether the disk is no longer the one the session began on. It goes
    /// by what the disk says of itself, its size among it: **another stick of
    /// the same size is not noticed here**, only because `usbdisk` ends when
    /// a stick is pulled, and this program with it.
    pub fn changed(&self) -> bool {
        self.changed
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Result<(), Fault> {
        let answer = self.wire.call(label, words);
        self.waiting |= self.wire.unanswered();
        answer.map(drop).ok_or(Fault)
    }

    fn reopen(&mut self, go: &mut dyn FnMut() -> bool) -> Result<(), Fault> {
        if !go() {
            return Err(Fault);
        }
        let opened = self.wire.open();
        // Asked and not told: still waiting.
        let _ = self.wire.unanswered();
        if !opened || !go() {
            return Err(Fault);
        }
        let now = Facts::ask(&mut self.wire);
        let late = self.wire.unanswered();
        let now = now.ok_or(Fault)?;
        if late {
            return Err(Fault);
        }
        self.waiting = false;
        self.changed |= now != self.facts;
        Ok(())
    }
}

impl<W: Wire> Stepped for Disk<W> {
    fn read_while(&mut self, block: u64, into: &mut [u8], go: &mut dyn FnMut() -> bool) -> Result<(), Fault> {
        if self.waiting {
            self.reopen(go)?;
        }
        if self.changed {
            return Err(Fault);
        }
        let mut at = block;
        for part in into.chunks_mut(self.facts.chunk) {
            let count = (part.len() / self.facts.block) as u64;
            if !go() {
                return Err(Fault);
            }
            self.call(op::READ, [at, count, 0, 0])?;
            self.wire.copy_in(part);
            at += count;
        }
        Ok(())
    }
}

impl<W: Wire> Device for Disk<W> {
    fn block_bytes(&self) -> usize {
        self.facts.block
    }

    fn blocks(&self) -> u64 {
        self.facts.blocks
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.read_while(block, into, &mut || true)
    }

    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), Fault> {
        Err(Fault)
    }

    fn flush(&mut self) -> Result<(), Fault> {
        Err(Fault)
    }
}
