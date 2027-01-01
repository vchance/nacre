//! Writing a GUID partition table (`docs/design-pearl-sticks.md` 7).
//!
//! Nothing here touches a device. [`table`] returns the blocks to write, each
//! with its place, and what it makes must pass the strict reader of this
//! crate: both headers, the same 128 entries twice, the protective MBR.

use alloc::vec::Vec;

use crate::{crc32, Error};

/// Entry slots a table has.
const SLOTS: usize = 128;
/// Bytes of one entry.
const ENTRY: usize = 128;
/// Bytes of a header the CRC covers.
const HEADER_BYTES: usize = 92;
/// The most UTF-16 units of a name the writer takes (the entry has room for 36).
const NAME_UNITS: usize = 35;

/// A partition to be written. `end` is inclusive, in logical blocks.
#[derive(Clone, Copy, Debug)]
pub struct NewPartition<'a> {
    /// The type, in on-disk GUID order. Not all zero.
    pub type_guid: [u8; 16],
    /// The partition's own GUID, in on-disk order.
    pub unique_guid: [u8; 16],
    /// First logical block.
    pub start: u64,
    /// Last logical block.
    pub end: u64,
    /// The attribute word.
    pub attributes: u64,
    /// The name, at most 35 UTF-16 units.
    pub name: &'a str,
}

/// The first and last logical block a partition may use on a disk of `blocks`
/// logical blocks of `block` bytes, with the usual 128 entries.
pub fn usable(blocks: u64, block: usize) -> Result<(u64, u64), Error> {
    if block != 512 && block != 4096 {
        return Err(Error::Block);
    }
    let span = (SLOTS * ENTRY / block) as u64;
    if blocks < 2 * span + 4 {
        return Err(Error::Truncated);
    }
    Ok((2 + span, blocks - 2 - span))
}

/// The writes that make a table of `parts` on a disk of `blocks` logical
/// blocks of `block` bytes: the protective MBR, the primary header and array,
/// the backup array and header. Each is `(first block, bytes)`, the bytes a
/// whole number of blocks.
pub fn table(
    blocks: u64,
    block: usize,
    disk_guid: [u8; 16],
    parts: &[NewPartition<'_>],
) -> Result<Vec<(u64, Vec<u8>)>, Error> {
    let (first, last) = usable(blocks, block)?;
    if parts.is_empty() || parts.len() > SLOTS {
        return Err(Error::Entries);
    }
    let span = (SLOTS * ENTRY / block) as u64;
    let mut array = alloc::vec![0u8; SLOTS * ENTRY];
    for (i, part) in parts.iter().enumerate() {
        if part.type_guid == [0u8; 16] {
            return Err(Error::Header);
        }
        if part.start > part.end || part.start < first || part.end > last {
            return Err(Error::Range);
        }
        if parts[..i].iter().any(|other| part.start <= other.end && other.start <= part.end) {
            return Err(Error::Range);
        }
        let units: Vec<u16> = part.name.encode_utf16().collect();
        if units.len() > NAME_UNITS {
            return Err(Error::Name);
        }
        let at = i * ENTRY;
        array[at..at + 16].copy_from_slice(&part.type_guid);
        array[at + 16..at + 32].copy_from_slice(&part.unique_guid);
        array[at + 32..at + 40].copy_from_slice(&part.start.to_le_bytes());
        array[at + 40..at + 48].copy_from_slice(&part.end.to_le_bytes());
        array[at + 48..at + 56].copy_from_slice(&part.attributes.to_le_bytes());
        for (k, unit) in units.iter().enumerate() {
            let place = at + 56 + 2 * k;
            array[place..place + 2].copy_from_slice(&unit.to_le_bytes());
        }
    }
    let array_crc = crc32(&array);
    let backup_array = blocks - 1 - span;
    let header = |mine: u64, other: u64, entries_at: u64| -> Vec<u8> {
        let mut bytes = alloc::vec![0u8; block];
        bytes[..8].copy_from_slice(b"EFI PART");
        bytes[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
        // 16..20: the CRC, after the rest; 20..24: reserved, zero.
        bytes[24..32].copy_from_slice(&mine.to_le_bytes());
        bytes[32..40].copy_from_slice(&other.to_le_bytes());
        bytes[40..48].copy_from_slice(&first.to_le_bytes());
        bytes[48..56].copy_from_slice(&last.to_le_bytes());
        bytes[56..72].copy_from_slice(&disk_guid);
        bytes[72..80].copy_from_slice(&entries_at.to_le_bytes());
        bytes[80..84].copy_from_slice(&(SLOTS as u32).to_le_bytes());
        bytes[84..88].copy_from_slice(&(ENTRY as u32).to_le_bytes());
        bytes[88..92].copy_from_slice(&array_crc.to_le_bytes());
        let crc = crc32(&bytes[..HEADER_BYTES]);
        bytes[16..20].copy_from_slice(&crc.to_le_bytes());
        bytes
    };
    let mut mbr = alloc::vec![0u8; block];
    // One entry of type 0xEE that covers the disk from block 1, as far as 32 bits go.
    mbr[446 + 1..446 + 4].copy_from_slice(&[0x00, 0x02, 0x00]);
    mbr[446 + 4] = 0xee;
    mbr[446 + 5..446 + 8].copy_from_slice(&[0xff, 0xff, 0xff]);
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    let covered = (blocks - 1).min(u64::from(u32::MAX)) as u32;
    mbr[446 + 12..446 + 16].copy_from_slice(&covered.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xaa;
    Ok(alloc::vec![
        (0, mbr),
        (1, header(1, blocks - 1, 2)),
        (2, array.clone()),
        (backup_array, array),
        (blocks - 1, header(blocks - 1, 1, backup_array)),
    ])
}
