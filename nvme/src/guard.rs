//! The partition-table guard of the write build (`docs/design-nvme.md`
//! section 15): before the driver lets itself write, it reads the drive's GPT,
//! primary and backup, and checks that the window it was built with is exactly
//! the one Nacre-type partition and nothing else's. When any check fails the
//! build serves read-only. Pure arithmetic on bytes the drive gave; nothing
//! here sends a command.
//!
//! The tables are the usual ones: 128 entries of 128 bytes, the primary at LBA
//! 1 (header) and LBA 2 (entries), the backup's entries just before the last
//! LBA, its header in it. A table of another shape is refused, not followed.

use crate::gate::{Drive, Gate};
use crate::report::crc32;

/// Entries in the array, and bytes of each.
const ENTRIES: usize = 128;
const ENTRY: usize = 128;
const ARRAY: usize = ENTRIES * ENTRY;
const HEADER: usize = 92;
const REVISION: u32 = 0x0001_0000;

/// The Nacre pool partition type, 48b6bc8e-8ee2-4916-8b74-dcfd944aabca, as GPT
/// stores it.
pub const NACRE_TYPE: [u8; 16] = [
    0x8e, 0xbc, 0xb6, 0x48, 0xe2, 0x8e, 0x16, 0x49, 0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca,
];

/// Why the window is not trusted. The driver then serves read-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The block size is not 512 or 4096.
    Block,
    /// The buffers are not the size [`blocks_read`] says.
    Short,
    /// A header's signature, revision or size is not a GPT header's.
    Header(Table),
    /// A header's CRC does not match.
    HeaderCrc(Table),
    /// A header does not name itself, its twin, or its entries where a GPT of
    /// this drive has them.
    Place(Table),
    /// Not 128 entries of 128 bytes.
    Shape(Table),
    /// An entry array's CRC does not match its header.
    ArrayCrc(Table),
    /// The two tables differ.
    Differ,
    /// An entry ends before it starts, or is outside the usable range.
    Entry(Table),
    /// No entry of the Nacre type.
    NoNacre,
    /// More than one entry of the Nacre type.
    SeveralNacre,
    /// The Nacre entry is not the window.
    NotTheWindow,
    /// An entry other than the Nacre one overlaps the window.
    Overlap,
    /// The window is empty, or runs into the backup table or past the drive.
    Reaches,
}

/// Which copy of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    /// The one at LBA 1.
    Primary,
    /// The one at the end of the drive.
    Backup,
}

impl Refusal {
    /// What is wrong, for the console.
    pub fn why(self) -> &'static str {
        match self {
            Refusal::Block => "the block size is not 512 or 4096",
            Refusal::Short => "the partition table was not read whole",
            Refusal::Header(Table::Primary) => "the primary GPT header is not one",
            Refusal::Header(Table::Backup) => "the backup GPT header is not one",
            Refusal::HeaderCrc(Table::Primary) => "the primary GPT header's CRC is wrong",
            Refusal::HeaderCrc(Table::Backup) => "the backup GPT header's CRC is wrong",
            Refusal::Place(Table::Primary) => "the primary GPT header is not where or as a GPT of this drive is",
            Refusal::Place(Table::Backup) => "the backup GPT header is not where or as a GPT of this drive is",
            Refusal::Shape(Table::Primary) => "the primary GPT does not have 128 entries of 128 bytes",
            Refusal::Shape(Table::Backup) => "the backup GPT does not have 128 entries of 128 bytes",
            Refusal::ArrayCrc(Table::Primary) => "the primary GPT's entry array CRC is wrong",
            Refusal::ArrayCrc(Table::Backup) => "the backup GPT's entry array CRC is wrong",
            Refusal::Differ => "the primary and the backup GPT do not agree",
            Refusal::Entry(Table::Primary) => "a primary GPT entry is outside the usable blocks or ends before it starts",
            Refusal::Entry(Table::Backup) => "a backup GPT entry is outside the usable blocks or ends before it starts",
            Refusal::NoNacre => "no partition has the Nacre type",
            Refusal::SeveralNacre => "more than one partition has the Nacre type",
            Refusal::NotTheWindow => "the Nacre partition is not the window this build names",
            Refusal::Overlap => "another partition overlaps the window",
            Refusal::Reaches => "the window is empty or reaches the backup GPT or the end of the drive",
        }
    }
}

/// Blocks of one table: the header and the entry array. The primary is read
/// from LBA 1, the backup from `blocks - blocks_read`. `None` for a block size
/// that is not 512 or 4096.
pub fn blocks_read(block_bytes: u32) -> Option<u64> {
    match block_bytes {
        512 | 4096 => Some(1 + (ARRAY as u64).div_ceil(u64::from(block_bytes))),
        _ => None,
    }
}

/// Where the backup read starts (its entries; its header is the last block).
pub fn backup_first(blocks: u64, block_bytes: u32) -> Option<u64> {
    blocks.checked_sub(blocks_read(block_bytes)?)
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// What a header says, once its own checks have passed.
struct Header<'a> {
    first_usable: u64,
    last_usable: u64,
    guid: &'a [u8],
    entries_crc: u32,
}

fn header<'a>(block: &'a [u8], which: Table, drive: &Drive, entries_lba: u64, back: u64) -> Result<Header<'a>, Refusal> {
    let block_bytes = block.len();
    if &block[..8] != b"EFI PART" || le32(block, 8) != REVISION {
        return Err(Refusal::Header(which));
    }
    let size = le32(block, 12) as usize;
    if !(HEADER..=block_bytes).contains(&size) {
        return Err(Refusal::Header(which));
    }
    let mut copy = [0u8; 512];
    let used = size.min(copy.len());
    copy[..used].copy_from_slice(&block[..used]);
    copy[16..20].fill(0);
    // A header larger than 512 bytes is not one the tools make; its CRC is not
    // checked here and so it is not trusted.
    if size > copy.len() || crc32(&copy[..size]) != le32(block, 16) {
        return Err(Refusal::HeaderCrc(which));
    }
    let (mine, other) = match which {
        Table::Primary => (1, drive.blocks - 1),
        Table::Backup => (drive.blocks - 1, 1),
    };
    let (first_usable, last_usable) = (le64(block, 40), le64(block, 48));
    if le64(block, 24) != mine
        || le64(block, 32) != other
        || le64(block, 72) != entries_lba
        || first_usable > last_usable
        || last_usable >= back
        || block[20..24] != [0; 4]
    {
        return Err(Refusal::Place(which));
    }
    if le32(block, 80) as usize != ENTRIES || le32(block, 84) as usize != ENTRY {
        return Err(Refusal::Shape(which));
    }
    Ok(Header {
        first_usable,
        last_usable,
        guid: &block[56..72],
        entries_crc: le32(block, 88),
    })
}

/// Judges the window `gate` names against the tables read from `drive`.
///
/// `primary` is [`blocks_read`] blocks from LBA 1: the header, then the entry
/// array. `backup` is that many blocks from [`backup_first`]: the entry array,
/// then the header in the drive's last block.
pub fn check(gate: &Gate, drive: &Drive, primary: &[u8], backup: &[u8]) -> Result<(), Refusal> {
    let block = drive.block_bytes as usize;
    let (Some(each), Some(back)) = (blocks_read(drive.block_bytes), backup_first(drive.blocks, drive.block_bytes)) else {
        return Err(Refusal::Block);
    };
    let bytes = each as usize * block;
    if primary.len() != bytes || backup.len() != bytes {
        return Err(Refusal::Short);
    }
    let (window_end, usable) = (gate.first.checked_add(gate.count), back);
    if gate.count == 0 || window_end.is_none_or(|end| end > usable) {
        return Err(Refusal::Reaches);
    }
    let first = header(&primary[..block], Table::Primary, drive, 2, back)?;
    let second = header(&backup[bytes - block..], Table::Backup, drive, back, back)?;
    let (primary_array, backup_array) = (&primary[block..block + ARRAY], &backup[..ARRAY]);
    if crc32(primary_array) != first.entries_crc {
        return Err(Refusal::ArrayCrc(Table::Primary));
    }
    if crc32(backup_array) != second.entries_crc {
        return Err(Refusal::ArrayCrc(Table::Backup));
    }
    if primary_array != backup_array
        || first.guid != second.guid
        || first.first_usable != second.first_usable
        || first.last_usable != second.last_usable
    {
        return Err(Refusal::Differ);
    }
    let (window_first, window_last) = (gate.first, gate.first + gate.count - 1);
    let mut nacre = 0;
    let mut exact = false;
    let mut overlap = false;
    for entry in primary_array.chunks_exact(ENTRY) {
        if entry[..16].iter().all(|&b| b == 0) {
            continue;
        }
        let (start, end) = (le64(entry, 32), le64(entry, 40));
        if end < start || start < first.first_usable || end > first.last_usable {
            return Err(Refusal::Entry(Table::Primary));
        }
        if entry[..16] == NACRE_TYPE {
            nacre += 1;
            exact = start == window_first && end == window_last;
        } else if start <= window_last && end >= window_first {
            overlap = true;
        }
    }
    match nacre {
        0 => Err(Refusal::NoNacre),
        1 if !exact => Err(Refusal::NotTheWindow),
        1 if overlap => Err(Refusal::Overlap),
        1 => Ok(()),
        _ => Err(Refusal::SeveralNacre),
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    const SERIAL: [u8; 20] = *b"S1                  ";
    const OTHER: [u8; 16] = [0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b];

    fn put(to: &mut [u8], at: usize, bytes: &[u8]) {
        to[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// The primary read and the backup read of a disk of `blocks` blocks with
    /// these (type, first, last) entries.
    fn tables(block: usize, blocks: u64, parts: &[([u8; 16], u64, u64)]) -> (Vec<u8>, Vec<u8>) {
        let mut array = vec![0u8; ARRAY];
        for (i, (kind, first, last)) in parts.iter().enumerate() {
            put(&mut array, i * ENTRY, kind);
            array[i * ENTRY + 16] = i as u8 + 1;
            put(&mut array, i * ENTRY + 32, &first.to_le_bytes());
            put(&mut array, i * ENTRY + 40, &last.to_le_bytes());
        }
        let each = blocks_read(block as u32).unwrap();
        let back = blocks - each;
        let header = |mine: u64, other: u64, at: u64| {
            let mut h = vec![0u8; block];
            put(&mut h, 0, b"EFI PART");
            put(&mut h, 8, &REVISION.to_le_bytes());
            put(&mut h, 12, &92u32.to_le_bytes());
            put(&mut h, 24, &mine.to_le_bytes());
            put(&mut h, 32, &other.to_le_bytes());
            put(&mut h, 40, &(each + 1).to_le_bytes());
            put(&mut h, 48, &(back - 1).to_le_bytes());
            put(&mut h, 56, &[0x11; 16]);
            put(&mut h, 72, &at.to_le_bytes());
            put(&mut h, 80, &128u32.to_le_bytes());
            put(&mut h, 84, &128u32.to_le_bytes());
            put(&mut h, 88, &crc32(&array).to_le_bytes());
            let crc = crc32(&h[..92]);
            put(&mut h, 16, &crc.to_le_bytes());
            h
        };
        let mut primary = header(1, blocks - 1, 2);
        primary.extend_from_slice(&array);
        primary.resize(each as usize * block, 0);
        let mut backup = array.clone();
        backup.resize((each as usize - 1) * block, 0);
        backup.extend(header(blocks - 1, 1, back));
        (primary, backup)
    }

    fn drive(block: u32, blocks: u64) -> Drive {
        Drive { serial: SERIAL, nsid: 1, block_bytes: block, blocks }
    }

    fn gate(block: u32, first: u64, count: u64) -> Gate {
        Gate { serial: SERIAL, nsid: 1, block_bytes: block, first, count }
    }

    /// The laptop's shape, scaled: ESP, a reserved partition, C:, the Nacre
    /// partition, a recovery partition.
    const BLOCKS: u64 = 100_000;
    fn parts() -> [([u8; 16], u64, u64); 5] {
        [
            (OTHER, 2048, 9999),
            (OTHER, 10_000, 12_999),
            (OTHER, 13_000, 59_999),
            (NACRE_TYPE, 60_000, 79_999),
            (OTHER, 80_000, 99_000),
        ]
    }

    fn run(block: usize, blocks: u64, parts: &[([u8; 16], u64, u64)], first: u64, count: u64) -> Result<(), Refusal> {
        let (p, b) = tables(block, blocks, parts);
        check(&gate(block as u32, first, count), &drive(block as u32, blocks), &p, &b)
    }

    #[test]
    fn the_window_that_is_the_partition_passes() {
        assert_eq!(run(512, BLOCKS, &parts(), 60_000, 20_000), Ok(()));
        // 4096-byte blocks: the array is four blocks, so five are read.
        assert_eq!(blocks_read(512), Some(33));
        assert_eq!(blocks_read(4096), Some(5));
        assert_eq!(blocks_read(1024), None);
        assert_eq!(run(4096, BLOCKS, &parts(), 60_000, 20_000), Ok(()));
    }

    #[test]
    fn a_window_off_by_one_is_refused() {
        for (first, count) in [(59_999, 20_000), (60_001, 19_999), (60_000, 19_999), (60_000, 20_001), (60_001, 20_000)] {
            assert_eq!(run(512, BLOCKS, &parts(), first, count), Err(Refusal::NotTheWindow), "{first} {count}");
            assert_eq!(run(4096, BLOCKS, &parts(), first, count), Err(Refusal::NotTheWindow), "{first} {count}");
        }
    }

    #[test]
    fn the_type_is_the_nacre_one_and_only_one_has_it() {
        let mut other = parts();
        other[3].0 = OTHER;
        assert_eq!(run(512, BLOCKS, &other, 60_000, 20_000), Err(Refusal::NoNacre));
        let mut two = parts();
        two[4] = (NACRE_TYPE, 80_000, 99_000);
        assert_eq!(run(512, BLOCKS, &two, 60_000, 20_000), Err(Refusal::SeveralNacre));
        // The other one is the window and the first is not: still several.
        assert_eq!(run(512, BLOCKS, &two, 80_000, 19_001), Err(Refusal::SeveralNacre));
    }

    #[test]
    fn nothing_else_may_overlap_the_window() {
        for (first, last) in [(59_000, 60_000), (79_999, 90_000), (65_000, 66_000), (50_000, 90_000)] {
            let mut p = parts().to_vec();
            p[2] = (OTHER, 13_000, 59_000);
            p[4] = (OTHER, 80_000, 99_000);
            p.push((OTHER, first, last));
            assert_eq!(run(512, BLOCKS, &p, 60_000, 20_000), Err(Refusal::Overlap), "{first} {last}");
        }
        // Touching is not overlapping.
        let mut p = parts().to_vec();
        p[2].2 = 59_999;
        p.push((OTHER, 99_001, 99_500));
        assert_eq!(run(512, BLOCKS, &p, 60_000, 20_000), Ok(()));
    }

    #[test]
    fn the_window_stays_off_the_backup_table() {
        // The backup's entries start at BLOCKS - 33 on 512-byte blocks.
        let mut p = parts();
        p[4] = (OTHER, 80_000, 80_100);
        let last = BLOCKS - 34;
        p[3] = (NACRE_TYPE, 80_200, last);
        assert_eq!(run(512, BLOCKS, &p, 80_200, last - 80_200 + 1), Ok(()));
        assert_eq!(run(512, BLOCKS, &p, 80_200, last - 80_200 + 2), Err(Refusal::Reaches));
        assert_eq!(run(512, BLOCKS, &p, 80_200, u64::MAX), Err(Refusal::Reaches));
        assert_eq!(run(512, BLOCKS, &p, u64::MAX, 2), Err(Refusal::Reaches));
        assert_eq!(run(512, BLOCKS, &p, 80_200, 0), Err(Refusal::Reaches));
        // With 4096-byte blocks the backup entries are four blocks, not 32.
        let last = BLOCKS - 6;
        p[3] = (NACRE_TYPE, 80_200, last);
        assert_eq!(run(4096, BLOCKS, &p, 80_200, last - 80_200 + 1), Ok(()));
        assert_eq!(run(4096, BLOCKS, &p, 80_200, last - 80_200 + 2), Err(Refusal::Reaches));
    }

    #[test]
    fn every_damaged_byte_of_a_table_is_refused_or_harmless() {
        let (primary, backup) = tables(512, BLOCKS, &parts());
        let (d, g) = (drive(512, BLOCKS), gate(512, 60_000, 20_000));
        // Only the header's tail, past its 92 bytes, is read by nothing.
        let harmless = |at: usize| (92..512).contains(&at);
        // Every byte of the headers and the first entries, and every 97th beyond.
        let sampled = |at: &usize| *at < 1024 || *at >= primary.len() - 1024 || at % 97 == 0;
        for at in (0..primary.len()).filter(sampled) {
            let mut p = primary.clone();
            p[at] ^= 0x01;
            assert_eq!(check(&g, &d, &p, &backup).is_ok(), harmless(at), "primary byte {at}");
            let mut b = backup.clone();
            let n = b.len();
            b[at] ^= 0x01;
            assert_eq!(check(&g, &d, &primary, &b).is_ok(), at >= n - 512 && harmless(at - (n - 512)), "backup byte {at}");
        }
    }

    #[test]
    fn crcs_and_places_are_each_refused() {
        let (primary, backup) = tables(512, BLOCKS, &parts());
        let (d, g) = (drive(512, BLOCKS), gate(512, 60_000, 20_000));
        let go = |p: &[u8], b: &[u8]| check(&g, &d, p, b);
        // The primary header's CRC.
        let mut p = primary.clone();
        p[16] ^= 1;
        assert_eq!(go(&p, &backup), Err(Refusal::HeaderCrc(Table::Primary)));
        // The backup header's CRC.
        let mut b = backup.clone();
        let n = b.len();
        b[n - 512 + 16] ^= 1;
        assert_eq!(go(&primary, &b), Err(Refusal::HeaderCrc(Table::Backup)));
        // An entry array, with its header's CRC still right for the header.
        let mut p = primary.clone();
        p[512 + 3 * ENTRY + 40] ^= 1;
        assert_eq!(go(&p, &backup), Err(Refusal::ArrayCrc(Table::Primary)));
        let mut b = backup.clone();
        b[3 * ENTRY + 40] ^= 1;
        assert_eq!(go(&primary, &b), Err(Refusal::ArrayCrc(Table::Backup)));
        // Signature.
        let mut p = primary.clone();
        p[0] = b'X';
        assert_eq!(go(&p, &backup), Err(Refusal::Header(Table::Primary)));
        // Wrong drive size: the backup header is not in the last block.
        assert_eq!(check(&g, &drive(512, BLOCKS + 1), &primary, &backup), Err(Refusal::Place(Table::Primary)));
        assert_eq!(check(&g, &d, &primary[..primary.len() - 1], &backup), Err(Refusal::Short));
        assert_eq!(check(&gate(512, 60_000, 20_000), &drive(1024, BLOCKS), &primary, &backup), Err(Refusal::Block));
    }

    #[test]
    fn a_primary_and_a_backup_that_differ_are_refused() {
        // Each is right by itself: another entry in the backup, its CRCs made again.
        let (primary, _) = tables(512, BLOCKS, &parts());
        let mut other = parts();
        other[4].2 = 98_000;
        let (_, backup) = tables(512, BLOCKS, &other);
        assert_eq!(
            check(&gate(512, 60_000, 20_000), &drive(512, BLOCKS), &primary, &backup),
            Err(Refusal::Differ)
        );
    }

    #[test]
    fn an_entry_outside_the_usable_blocks_is_refused() {
        for bad in [(OTHER, 5, 100), (OTHER, 99_000, BLOCKS), (OTHER, 5000, 4000)] {
            let mut p = parts().to_vec();
            p.push(bad);
            assert_eq!(run(512, BLOCKS, &p, 60_000, 20_000), Err(Refusal::Entry(Table::Primary)), "{bad:?}");
        }
    }

    #[test]
    fn hostile_bytes_do_not_panic() {
        let (primary, backup) = tables(512, BLOCKS, &parts());
        let (d, g) = (drive(512, BLOCKS), gate(512, 60_000, 20_000));
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..2_000 {
            let (mut p, mut b) = (primary.clone(), backup.clone());
            for _ in 0..1 + next() % 4 {
                let at = (next() % 700) as usize;
                p[at] = next() as u8;
                let at = (next() % 700) as usize;
                let n = b.len();
                b[n - 1 - at] = next() as u8;
            }
            let _ = check(&g, &d, &p, &b);
            let _ = check(&g, &drive(512, next() % 200_000), &p, &b);
        }
        let _ = check(&g, &drive(512, 0), &p0(), &p0());
    }

    fn p0() -> Vec<u8> {
        vec![0; 33 * 512]
    }
}
