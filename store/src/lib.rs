//! One range of a whole device per partition (`docs/storage.md`).
//!
//! The note is accepted. This crate reads the table with [`nacre_gpt`] and
//! does not call a device. The block driver still serves the whole device
//! and does not parse a partition table.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

pub mod free;

/// Firmware does not expose this partition as a block device.
const NO_BLOCK_IO: u64 = 1 << 1;
/// The platform is asked not to write it.
const READ_ONLY: u64 = 1 << 60;

/// The partition type of a Nacre pool, `48b6bc8e-8ee2-4916-8b74-dcfd944aabca`,
/// in on-disk GUID order (`docs/design-files-on-disk.md`). Only a partition of
/// this type is ever handed out as data, and only such a one is formatted.
pub const NACRE_POOL: [u8; 16] = [
    0x8e, 0xbc, 0xb6, 0x48, 0xe2, 0x8e, 0x16, 0x49, 0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca,
];

/// In the flags word of the storage manager's `INFO` answer (word 3, beside
/// `nacre_blk::info_flag`): the range is a partition of the type
/// [`NACRE_POOL`], and the disk has no other one ([`Chosen::alone`]). Only
/// such a partition may be formatted.
pub const INFO_NACRE: u64 = 1 << 32;

/// Whether what the storage manager's `INFO` said of a partition (its blocks,
/// word 0, and its first block, word 2) is the partition the range it handed
/// over covers. A client that trusts [`INFO_NACRE`] to format must have the
/// partition the flag is about.
pub fn describes(info_blocks: u64, info_start: u64, range_blocks: u64, range_start: u64) -> bool {
    info_blocks != 0 && info_blocks == range_blocks && info_start == range_start
}

/// The two partitions the storage manager serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chosen {
    /// The first writable EFI system partition.
    pub esp: Option<Range>,
    /// Of the partitions of the type [`NACRE_POOL`], writable or not, the one
    /// that holds most of a volume, and the first of those that hold as much.
    pub pool: Option<Range>,
    /// `pool` is the only partition of its type among those handed out. With
    /// two, an empty one may be there for something else, or the volume's own
    /// partition may be the one that did not read: neither is formatted.
    pub alone: bool,
}

/// Chooses by type and by what the partitions hold, never by position in the
/// table alone. `holds` says how much of a volume a partition holds, more
/// being greater; it is asked only when there are two or more of the type
/// [`NACRE_POOL`], once for each and in the order of `found`.
pub fn choose<H: Ord>(found: &[Partition], holds: &mut dyn FnMut(Range) -> H) -> Chosen {
    let esp = found.iter().find(|p| p.type_guid == nacre_gpt::ESP && p.range.write).map(|p| p.range);
    let mut pools = found.iter().filter(|p| p.type_guid == NACRE_POOL).map(|p| p.range);
    let first = pools.next();
    let (Some(first), Some(second)) = (first, pools.next()) else {
        return Chosen { esp, pool: first, alone: first.is_some() };
    };
    let mut best = (holds(first), first);
    for range in core::iter::once(second).chain(pools) {
        let held = holds(range);
        if held > best.0 {
            best = (held, range);
        }
    }
    Chosen { esp, pool: Some(best.1), alone: false }
}

/// The most partitions of one volume that are handed out (`nacre_fs`'s
/// `PARTS_MOST`; `store` asserts they agree).
pub const PARTS_MOST: usize = 4;

/// Where the flags word of the storage manager's `INFO` answer has how many
/// partitions of the volume there are beside the one that was asked about.
pub const INFO_OTHERS_SHIFT: u32 = 33;

/// How many others the flags word of an `INFO` answer says there are.
pub const fn others_of(flags: u64) -> usize {
    (flags >> INFO_OTHERS_SHIFT & 7) as usize
}

/// The partitions that say they are of the same volume as `pool`, that one
/// first and the others as the table has them. Only those of the type
/// [`NACRE_POOL`] are looked at, and only where there are two or more. `volume`
/// says which volume's label a partition has; one without is nobody's. Whether
/// they fit together is not decided here. Of more than [`PARTS_MOST`] the last
/// are left out, and the second answer is how many.
pub fn same_volume<V: PartialEq>(found: &[Partition], pool: Range, volume: &mut dyn FnMut(Range) -> Option<V>) -> (Vec<Range>, usize) {
    let mut parts = alloc::vec![pool];
    let mut left_out = 0;
    let others: Vec<Range> = found.iter().filter(|p| p.type_guid == NACRE_POOL && p.range != pool).map(|p| p.range).collect();
    if others.is_empty() {
        return (parts, 0);
    }
    let Some(own) = volume(pool) else { return (parts, 0) };
    for other in others {
        if volume(other).is_some_and(|its| its == own) {
            if parts.len() < PARTS_MOST { parts.push(other) } else { left_out += 1 }
        }
    }
    (parts, left_out)
}

/// What looking at all partitions of the type [`NACRE_POOL`] may take, shared
/// equally between them: some milliseconds do, but a drive may take seconds
/// over each bad block.
pub const LOOK_NS: u64 = 20_000_000_000;
/// After this, counted from the first look, no read is begun for any of them,
/// however late the earlier ones ended. With one call to the driver at its
/// longest (45 s) it stays within what the root task waits for the storage
/// manager (90 s, `docs/storage-waits.md`).
pub const LOOK_MOST_NS: u64 = 40_000_000_000;

/// Whether another read of a partition may begin at `now`: `first` is when the
/// first of `partitions` was looked at, `own` when this one was. Each has a
/// share of its own, so that a slow one in front does not use up the time of
/// the one that holds the volume.
pub const fn may_look(first: u64, own: u64, now: u64, partitions: u64) -> bool {
    let share = if partitions == 0 { 0 } else { LOOK_NS / partitions };
    now.saturating_sub(own) < share && now.saturating_sub(first) < LOOK_MOST_NS
}

/// Why a range was not handed out or a transfer was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The partition table was refused.
    Table(nacre_gpt::Error),
    /// The range is empty, or it does not fit in `u64`.
    Empty,
    /// A transfer, or a derived range, leaves its parent.
    Outside,
    /// A derived range asks to write when its parent cannot.
    ReadOnly,
}

/// A contiguous run of logical blocks, and whether it may be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    /// First logical block.
    pub start: u64,
    /// How many logical blocks.
    pub blocks: u64,
    /// Writes are admitted.
    pub write: bool,
}

/// A partition the storage manager can hand out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Its number in the partition table, from one.
    pub number: u32,
    /// Where it sits on the whole device.
    pub range: Range,
    /// The type, in on-disk GUID order.
    pub type_guid: [u8; 16],
    /// The name from the table.
    pub name: String,
}

/// The partitions of `disk` that are block devices.
///
/// A partition with the no-block-IO attribute is left out. One with the
/// read-only attribute is handed out with [`Range::write`] clear.
pub fn partitions(disk: &[u8], block: usize) -> Result<Vec<Partition>, Error> {
    handed_out(nacre_gpt::partitions(disk, block).map_err(Error::Table)?)
}

/// [`partitions`] of a disk of `blocks` logical blocks, of which only the
/// table is read (`nacre_gpt::partitions_from`).
pub fn partitions_from(
    blocks: u64,
    block: usize,
    read: &mut nacre_gpt::Reader<'_>,
) -> Result<Vec<Partition>, Error> {
    handed_out(nacre_gpt::partitions_from(blocks, block, read).map_err(Error::Table)?)
}

fn handed_out(found: Vec<nacre_gpt::Partition>) -> Result<Vec<Partition>, Error> {
    let mut out = Vec::new();
    for part in found {
        if part.attributes & NO_BLOCK_IO != 0 {
            continue;
        }
        let Some(blocks) = part.blocks() else {
            return Err(Error::Empty);
        };
        if blocks == 0 {
            return Err(Error::Empty);
        }
        out.push(Partition {
            number: part.number,
            range: Range { start: part.start, blocks, write: part.attributes & READ_ONLY == 0 },
            type_guid: part.type_guid,
            name: part.name,
        });
    }
    Ok(out)
}

/// A narrower range, or the same range without write.
///
/// `start` and `blocks` are on the whole device, as [`Range::start`] is.
/// `write` can only clear the parent's write.
pub fn derive(parent: Range, start: u64, blocks: u64, write: bool) -> Result<Range, Error> {
    if blocks == 0 {
        return Err(Error::Empty);
    }
    let end = start.checked_add(blocks).ok_or(Error::Empty)?;
    let parent_end = parent.start.checked_add(parent.blocks).ok_or(Error::Empty)?;
    if start < parent.start || end > parent_end {
        return Err(Error::Outside);
    }
    if write && !parent.write {
        return Err(Error::ReadOnly);
    }
    Ok(Range { start, blocks, write })
}

/// `relative` is a block within `range`. Returns that block on the whole device.
pub fn place(range: Range, relative: u64, count: u64, write: bool) -> Result<u64, Error> {
    let at = range.start.checked_add(relative).ok_or(Error::Empty)?;
    admit(range, at, count, write)?;
    Ok(at)
}

/// Whether `count` logical blocks at `at` may proceed.
pub fn admit(range: Range, at: u64, count: u64, write: bool) -> Result<(), Error> {
    if count == 0 {
        return Err(Error::Empty);
    }
    if write && !range.write {
        return Err(Error::ReadOnly);
    }
    let end = at.checked_add(count).ok_or(Error::Empty)?;
    let range_end = range.start.checked_add(range.blocks).ok_or(Error::Empty)?;
    if at < range.start || end > range_end {
        return Err(Error::Outside);
    }
    Ok(())
}

#[cfg(test)]
mod describes_tests {
    use super::describes;

    #[test]
    fn info_must_describe_the_range_it_came_with() {
        assert!(describes(100, 2048, 100, 2048));
        assert!(!describes(100, 2048, 99, 2048));
        assert!(!describes(100, 2048, 100, 2049));
        assert!(!describes(100, 0, 100, 2048));
        assert!(!describes(0, 5, 0, 5));
    }
}
