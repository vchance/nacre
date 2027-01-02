//! The partitions of the type [`NACRE_POOL`] that are in no volume, which
//! `join` may take (`docs/design-strands.md` 7.1). The storage manager, which
//! parsed the drive's table, says which they are; the root task believes none
//! of it before [`Record::check`].

use alloc::vec::Vec;

use crate::{Partition, Range, NACRE_POOL};

/// How many free partitions are told of. The rest wait for the next start.
pub const FREE_MOST: usize = 8;

/// Asked for the place `USED_AT + n`, the storage manager says the same of the
/// partition that it handed out as the `n`th of the volume: for its number, which
/// nobody else knows.
pub const USED_AT: u64 = FREE_MOST as u64;

/// The badge of the storage manager's endpoint that is answered about free
/// partitions and nothing else. Only the root task has it. The badges below it
/// name the partitions that are handed out.
pub const FREE_BADGE: u64 = 32;

/// A partition that is in no volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Free {
    /// Its number in the partition table, from one.
    pub number: u32,
    /// First logical block.
    pub start: u64,
    /// How many logical blocks.
    pub blocks: u64,
}

/// The partitions of `found` that may be joined: of the type [`NACRE_POOL`],
/// writable, and neither handed out (`parts`) nor one of which it is not known
/// whether it is of the volume (`unknown`, by first block). At most
/// [`FREE_MOST`], the first in the table.
pub fn free(found: &[Partition], parts: &[Range], unknown: &[u64]) -> Vec<Free> {
    let may = |part: &&Partition| {
        let start = part.range.start;
        part.type_guid == NACRE_POOL && part.range.write && !unknown.contains(&start) && !parts.iter().any(|used| used.start == start)
    };
    found.iter().filter(may).take(FREE_MOST).map(of).collect()
}

fn of(part: &Partition) -> Free {
    Free { number: part.number, start: part.range.start, blocks: part.range.blocks }
}

/// The partitions that are handed out, `parts`, in that order.
pub fn used(found: &[Partition], parts: &[Range]) -> Vec<Free> {
    parts.iter().filter_map(|used| found.iter().find(|part| part.range.start == used.start)).map(of).collect()
}

/// Why a record is void.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Void {
    /// It has more entries than places.
    TooMany,
    /// An entry has no number, or one that another has.
    Number,
    /// An entry is empty, or does not end within the drive.
    Outside,
    /// An entry overlaps another, or a partition in use.
    Overlaps,
}

/// The free partitions of one drive, as the root task keeps them: each was
/// checked against the drive, the others and the partitions in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    entries: [Free; FREE_MOST],
    count: usize,
    /// The drive's logical blocks.
    drive: u64,
}

impl Record {
    /// Nothing can be joined.
    pub const NONE: Self = Self { entries: [Free { number: 0, start: 0, blocks: 0 }; FREE_MOST], count: 0, drive: 0 };

    /// What was told, if all of it can be so on a drive of `drive` logical
    /// blocks where `used`, each a first block and a number of blocks, are in
    /// use. One entry that fails voids them all.
    pub fn check(told: &[Free], drive: u64, used: &[(u64, u64)]) -> Result<Self, Void> {
        if told.len() > FREE_MOST {
            return Err(Void::TooMany);
        }
        let mut record = Self { drive, ..Self::NONE };
        for entry in told {
            let end = entry.start.checked_add(entry.blocks).ok_or(Void::Outside)?;
            if entry.blocks == 0 || end > drive {
                return Err(Void::Outside);
            }
            if entry.number == 0 || record.all().iter().any(|other| other.number == entry.number) {
                return Err(Void::Number);
            }
            // One in use whose end does not fit a word reaches the end of all.
            let meets = |start: u64, blocks: u64| entry.start < start.saturating_add(blocks) && start < end;
            if used.iter().any(|&(start, blocks)| meets(start, blocks)) || record.all().iter().any(|other| meets(other.start, other.blocks)) {
                return Err(Void::Overlaps);
            }
            record.entries[record.count] = *entry;
            record.count += 1;
        }
        Ok(record)
    }

    /// The entries.
    pub fn all(&self) -> &[Free] {
        &self.entries[..self.count]
    }

    /// Whether `asked`, which a person confirmed, is one of them: its number,
    /// its start and its size.
    pub fn has(&self, asked: Free) -> bool {
        self.all().contains(&asked)
    }

    /// `taken` is in use from now on.
    pub fn take(&mut self, taken: Free) {
        if let Some(at) = self.all().iter().position(|entry| *entry == taken) {
            self.entries.copy_within(at + 1..self.count, at);
            self.count -= 1;
        }
    }

    /// `taken` was not used after all.
    pub fn give_back(&mut self, taken: Free) {
        if self.count < FREE_MOST && self.drive != 0 && !self.has(taken) {
            self.entries[self.count] = taken;
            self.count += 1;
        }
    }

    /// The driver was started again and says that the drive has `drive` logical
    /// blocks, if it says anything: with any other size it is another drive,
    /// and the record is void. Whether it is kept.
    pub fn driver_restarted(&mut self, drive: Option<u64>) -> bool {
        let same = drive == Some(self.drive);
        if !same {
            *self = Self::NONE;
        }
        same
    }
}
