//! A GUID partition table, read and checked (`docs/gpt.md`).
//!
//! The note is accepted. Nothing here makes a system call. The storage
//! manager, which would hand out one range per partition, is not in this crate.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod write;
pub use write::{table, usable, NewPartition};

use alloc::string::String;
use alloc::vec::Vec;

/// On-disk bytes of the EFI system partition type.
pub const ESP: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

const SIGNATURE: &[u8] = b"EFI PART";
const REVISION: u32 = 0x0001_0000;
const HEADER_BYTES: usize = 92;
const NAME_BYTES: usize = 72;
/// The entry array of a hostile image stops here.
const ARRAY_MAX: usize = 1 << 20;

/// Why a disk was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than two blocks, or not a whole number of blocks.
    Truncated,
    /// Not 512 or 4096.
    Block,
    /// No protective MBR.
    Protective,
    /// The signature, the revision, or a reserved word.
    Header,
    /// A header or an entry array whose CRC does not match.
    Crc,
    /// The backup header does not agree with the primary.
    Backup,
    /// The entry array does not fit where the header says.
    Entries,
    /// A partition is outside the usable range, or two overlap.
    Range,
    /// A name is not UTF-16.
    Name,
    /// A sector the table needs could not be read.
    Read,
}

/// Reads whole logical blocks of a disk, starting at the one named: as many as
/// the buffer holds. `Err` is [`Error::Read`].
pub type Reader<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), Error> + 'a;

/// One used partition. `end` is inclusive, in logical blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// The number of its entry in the table, from one, which is the
    /// partition's number in other systems too. Not its place on the disk.
    pub number: u32,
    /// The type, in on-disk GUID order.
    pub type_guid: [u8; 16],
    /// The partition's own GUID, in on-disk order.
    pub unique_guid: [u8; 16],
    /// First logical block.
    pub start: u64,
    /// Last logical block.
    pub end: u64,
    /// The attribute word. Bit 0 is required, bit 1 is not a block device.
    pub attributes: u64,
    /// The name, with the trailing NUL removed.
    pub name: String,
}

impl Partition {
    /// How many logical blocks the partition covers.
    pub fn blocks(&self) -> Option<u64> {
        self.end.checked_sub(self.start).map(|n| n + 1)
    }
}

/// IEEE CRC-32, the polynomial GPT uses.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// The used partitions of `disk`, whose logical block is `block` bytes.
///
/// Both headers must be present and agree. An all-zero type GUID is an
/// unused entry and is left out.
pub fn partitions(disk: &[u8], block: usize) -> Result<Vec<Partition>, Error> {
    if block != 512 && block != 4096 {
        return Err(Error::Block);
    }
    if disk.len() < block.saturating_mul(2) || disk.len() % block != 0 {
        return Err(Error::Truncated);
    }
    let blocks = (disk.len() / block) as u64;
    partitions_from(blocks, block, &mut |lba, into| {
        let at = usize::try_from(lba).ok().and_then(|lba| lba.checked_mul(block)).ok_or(Error::Read)?;
        let end = at.checked_add(into.len()).ok_or(Error::Read)?;
        into.copy_from_slice(disk.get(at..end).ok_or(Error::Read)?);
        Ok(())
    })
}

/// [`partitions`] of a disk of `blocks` logical blocks that is read as the
/// table needs it: the first block, the two headers and their entry arrays,
/// and nothing else.
pub fn partitions_from(blocks: u64, block: usize, read: &mut Reader<'_>) -> Result<Vec<Partition>, Error> {
    partitions_capped(blocks, block, usize::MAX, read)
}

/// [`partitions_from`] that refuses, before reading it, a table with more
/// than `most` entry slots, or more bytes than `most` slots of 128: what a
/// program with a small budget allows.
pub fn partitions_capped(
    blocks: u64,
    block: usize,
    most: usize,
    read: &mut Reader<'_>,
) -> Result<Vec<Partition>, Error> {
    if block != 512 && block != 4096 {
        return Err(Error::Block);
    }
    if blocks < 2 {
        return Err(Error::Truncated);
    }
    let mut first = alloc::vec![0; block];
    read(0, &mut first)?;
    protective(&first)?;
    let primary = header(read, block, 1, blocks)?;
    let backup = header(read, block, primary.other, blocks)?;
    if backup.other != 1
        || backup.mine != primary.other
        || backup.first != primary.first
        || backup.last != primary.last
        || backup.guid != primary.guid
        || backup.entries != primary.entries
        || backup.entry_bytes != primary.entry_bytes
        || backup.entries_crc != primary.entries_crc
    {
        return Err(Error::Backup);
    }
    if primary.entries > most || primary.entries.saturating_mul(primary.entry_bytes) > most.saturating_mul(128) {
        return Err(Error::Entries);
    }
    let primary_array = array(read, block, blocks, &primary)?;
    let backup_array = array(read, block, blocks, &backup)?;
    if primary_array != backup_array {
        return Err(Error::Backup);
    }
    let mut found = Vec::new();
    let mut at = 0;
    while at + primary.entry_bytes <= primary_array.len() {
        let entry = &primary_array[at..at + primary.entry_bytes];
        let number = (at / primary.entry_bytes) as u32 + 1;
        at += primary.entry_bytes;
        if entry[..16].iter().all(|&b| b == 0) {
            continue;
        }
        found.push(partition(entry, number, primary.first, primary.last)?);
    }
    found.sort_by_key(|part| part.start);
    for pair in found.windows(2) {
        if pair[1].start <= pair[0].end {
            return Err(Error::Range);
        }
    }
    Ok(found)
}

struct Header {
    mine: u64,
    other: u64,
    first: u64,
    last: u64,
    guid: [u8; 16],
    entry_lba: u64,
    entries: usize,
    entry_bytes: usize,
    entries_crc: u32,
}

fn protective(disk: &[u8]) -> Result<(), Error> {
    if disk.len() < 512 || disk[510] != 0x55 || disk[511] != 0xaa {
        return Err(Error::Protective);
    }
    let entries = &disk[446..446 + 64];
    if (0..4).any(|i| entries[i * 16 + 4] == 0xee) {
        Ok(())
    } else {
        Err(Error::Protective)
    }
}

fn header(read: &mut Reader<'_>, block: usize, lba: u64, blocks: u64) -> Result<Header, Error> {
    if lba == 0 || lba >= blocks {
        return Err(Error::Header);
    }
    let mut sector = alloc::vec![0; block];
    read(lba, &mut sector)?;
    if &sector[..8] != SIGNATURE {
        return Err(Error::Header);
    }
    let revision = u32::from_le_bytes(sector[8..12].try_into().unwrap());
    let size = u32::from_le_bytes(sector[12..16].try_into().unwrap()) as usize;
    let stored = u32::from_le_bytes(sector[16..20].try_into().unwrap());
    let reserved = u32::from_le_bytes(sector[20..24].try_into().unwrap());
    if revision != REVISION || reserved != 0 || size < HEADER_BYTES || size > block {
        return Err(Error::Header);
    }
    let mut covered = sector[..size].to_vec();
    covered[16..20].fill(0);
    if crc32(&covered) != stored {
        return Err(Error::Crc);
    }
    let mine = u64::from_le_bytes(sector[24..32].try_into().unwrap());
    let other = u64::from_le_bytes(sector[32..40].try_into().unwrap());
    let first = u64::from_le_bytes(sector[40..48].try_into().unwrap());
    let last = u64::from_le_bytes(sector[48..56].try_into().unwrap());
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&sector[56..72]);
    let entry_lba = u64::from_le_bytes(sector[72..80].try_into().unwrap());
    let entries = u32::from_le_bytes(sector[80..84].try_into().unwrap()) as usize;
    let entry_bytes = u32::from_le_bytes(sector[84..88].try_into().unwrap()) as usize;
    let entries_crc = u32::from_le_bytes(sector[88..92].try_into().unwrap());
    if mine != lba || other == mine || first > last || last >= blocks || entry_bytes < 128 || entry_bytes % 128 != 0
    {
        return Err(Error::Header);
    }
    Ok(Header {
        mine,
        other,
        first,
        last,
        guid,
        entry_lba,
        entries,
        entry_bytes,
        entries_crc,
    })
}

fn array(read: &mut Reader<'_>, block: usize, blocks: u64, header: &Header) -> Result<Vec<u8>, Error> {
    let bytes = header.entries.checked_mul(header.entry_bytes).ok_or(Error::Entries)?;
    if bytes == 0 || bytes > ARRAY_MAX {
        return Err(Error::Entries);
    }
    let span = bytes.div_ceil(block) as u64;
    if header.entry_lba.checked_add(span).is_none_or(|end| end > blocks) {
        return Err(Error::Entries);
    }
    let mut array = alloc::vec![0; span as usize * block];
    read(header.entry_lba, &mut array)?;
    array.truncate(bytes);
    if crc32(&array) != header.entries_crc {
        return Err(Error::Crc);
    }
    let last_lba = header.entry_lba.checked_add(span - 1).ok_or(Error::Entries)?;
    let covers_header = header.entry_lba <= header.mine && header.mine <= last_lba;
    let in_usable = header.entry_lba <= header.last && last_lba >= header.first;
    if covers_header || in_usable || header.entry_lba == 0 {
        return Err(Error::Entries);
    }
    Ok(array)
}

fn partition(entry: &[u8], number: u32, first: u64, last: u64) -> Result<Partition, Error> {
    let mut type_guid = [0u8; 16];
    let mut unique_guid = [0u8; 16];
    type_guid.copy_from_slice(&entry[..16]);
    unique_guid.copy_from_slice(&entry[16..32]);
    let start = u64::from_le_bytes(entry[32..40].try_into().unwrap());
    let end = u64::from_le_bytes(entry[40..48].try_into().unwrap());
    let attributes = u64::from_le_bytes(entry[48..56].try_into().unwrap());
    if start > end || start < first || end > last {
        return Err(Error::Range);
    }
    Ok(Partition {
        number,
        type_guid,
        unique_guid,
        start,
        end,
        attributes,
        name: name(&entry[56..56 + NAME_BYTES])?,
    })
}

fn name(bytes: &[u8]) -> Result<String, Error> {
    let mut units = Vec::new();
    for pair in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([pair[0], pair[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    char::decode_utf16(units)
        .map(|item| item.map_err(|_| Error::Name))
        .collect()
}
