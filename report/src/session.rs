//! The block session on the disk, over whatever carries its calls.

use nacre_blk::{info_flag, op};
use nacre_fat::{Device, Fault, MAX_TRANSFER};

use crate::Disk;

/// What carries a session's calls to the driver: `usbfat`'s endpoint and
/// buffer, or a driver in a test.
pub trait Wire {
    /// `OPEN` with the buffer, which also widens the session to the whole
    /// disk. Whether the driver answered that it did.
    fn open(&mut self) -> bool;
    /// A call that carries no capability: the answer's words if it was done.
    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]>;
    /// The start of the buffer into `into`, after a `READ`.
    fn copy_in(&mut self, into: &mut [u8]);
    /// `from` to the start of the buffer, before a `WRITE`.
    fn copy_out(&mut self, from: &[u8]);
    /// Whether a call since the last asking got no answer in time: the driver
    /// may still be at it, with the buffer.
    fn unanswered(&mut self) -> bool {
        false
    }
    /// Whether the last call was answered that the disk cannot do it.
    fn unsupported(&self) -> bool {
        false
    }
}

/// What `INFO` says of the disk (`nacre_blk::info_words`).
#[derive(Clone, Copy)]
struct Facts {
    block: usize,
    blocks: u64,
    /// Bytes of one transfer: whole blocks, at most [`MAX_TRANSFER`].
    chunk: usize,
    read_only: bool,
}

impl Facts {
    fn ask(wire: &mut impl Wire) -> Result<Facts, &'static str> {
        let words = wire.call(op::INFO, [0; 4]).ok_or("the disk did not answer")?;
        let block = (words[0] & u64::from(u32::MAX)) as usize;
        if !matches!(block, 512 | 1024 | 2048 | 4096) {
            return Err("the disk's blocks are not ones this program takes");
        }
        let largest = usize::try_from(words[2]).unwrap_or(usize::MAX).min(MAX_TRANSFER);
        let chunk = largest / block * block;
        if chunk == 0 {
            return Err("the disk takes no transfer of even one block");
        }
        let read_only = words[3] & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED) != 0;
        Ok(Facts { block, blocks: words[1], chunk, read_only })
    }
}

/// One session on one disk. If the disk's size or block size is ever other
/// than at the start, nothing more is read or written.
pub struct Session<W> {
    wire: W,
    facts: Facts,
    changed: bool,
    /// The session may still be narrow: `OPEN` is to be sent again.
    narrow: bool,
    /// A call was not answered: the buffer is not touched and nothing else is
    /// asked until another `OPEN` has been answered.
    waiting: bool,
    /// The last flush was answered that the disk has none.
    no_flush: bool,
}

impl<W: Wire> Session<W> {
    /// Asks what the disk is and opens the session.
    pub fn new(mut wire: W) -> Result<Self, &'static str> {
        let facts = Facts::ask(&mut wire)?;
        if !wire.open() {
            return Err("the disk session did not open");
        }
        Ok(Session { wire, facts, changed: false, narrow: false, waiting: false, no_flush: false })
    }

    /// Whether the disk is no longer the one the session began on.
    pub fn changed(&self) -> bool {
        self.changed
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Result<(), Fault> {
        if self.changed || self.waiting {
            return Err(Fault);
        }
        let answer = self.wire.call(label, words);
        self.waiting |= self.wire.unanswered();
        answer.map(drop).ok_or(Fault)
    }
}

impl<W: Wire> Device for Session<W> {
    fn block_bytes(&self) -> usize {
        self.facts.block
    }

    fn blocks(&self) -> u64 {
        self.facts.blocks
    }

    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        let mut at = block;
        for part in into.chunks_mut(self.facts.chunk) {
            let count = (part.len() / self.facts.block) as u64;
            self.call(op::READ, [at, count, 0, 0])?;
            self.wire.copy_in(part);
            at += count;
        }
        Ok(())
    }

    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        let mut at = block;
        for part in from.chunks(self.facts.chunk) {
            let count = (part.len() / self.facts.block) as u64;
            if self.waiting {
                return Err(Fault);
            }
            self.wire.copy_out(part);
            self.call(op::WRITE, [at, count, 0, 0])?;
            at += count;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Fault> {
        let asked = !(self.changed || self.waiting);
        let flushed = self.call(op::FLUSH, [0; 4]);
        self.no_flush = asked && flushed.is_err() && self.wire.unsupported();
        flushed
    }
}

impl<W: Wire> Disk for Session<W> {
    fn narrow(&mut self, start: u64, blocks: u64) -> Result<(), Fault> {
        self.call(op::DERIVE, [start, blocks, 1, 0])
    }

    fn widen(&mut self) -> Result<(), Fault> {
        self.narrow = true;
        self.refresh()
    }

    fn read_only(&self) -> bool {
        self.facts.read_only
    }

    fn cannot_flush(&self) -> bool {
        self.no_flush
    }

    fn refresh(&mut self) -> Result<(), Fault> {
        // Widened first: `INFO` of a narrow session is of the partition.
        if self.narrow || self.waiting {
            let opened = self.wire.open();
            // Asked and not told: still waiting.
            let _ = self.wire.unanswered();
            if !opened {
                return Err(Fault);
            }
            (self.narrow, self.waiting) = (false, false);
        }
        let now = Facts::ask(&mut self.wire);
        self.waiting |= self.wire.unanswered();
        let now = now.map_err(|_| Fault)?;
        self.changed |= now.block != self.facts.block || now.blocks != self.facts.blocks;
        if self.changed {
            return Err(Fault);
        }
        self.facts = now;
        Ok(())
    }
}
