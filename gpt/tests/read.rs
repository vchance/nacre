//! A disk built the way `scripts/test-matrix.py` builds the boot stick.

use nacre_gpt::{crc32, partitions, partitions_from, Error, Partition, ESP};

#[test]
fn crc32_matches_the_known_vector() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn only_the_table_is_read() {
    // 4 GiB of logical blocks, of which nothing but the table exists.
    let small = image(512, 68, 128, 34, 34);
    let blocks = (small.len() / 512) as u64;
    let mut read = Vec::new();
    let found = partitions_from(blocks, 512, &mut |lba, into| {
        read.extend(lba..lba + (into.len() / 512) as u64);
        let at = lba as usize * 512;
        into.copy_from_slice(&small[at..at + into.len()]);
        Ok(())
    })
    .unwrap();
    assert_eq!(found, partitions(&small, 512).unwrap());
    let mut wanted: Vec<u64> = vec![0, 1, blocks - 1];
    wanted.extend(2..34);
    wanted.extend(blocks - 33..blocks - 1);
    read.sort_unstable();
    wanted.sort_unstable();
    assert_eq!(read, wanted);
}

#[test]
fn a_sector_that_does_not_read_is_reported() {
    let disk = image(512, 68, 128, 34, 34);
    let got = partitions_from((disk.len() / 512) as u64, 512, &mut |_, _| Err(Error::Read));
    assert_eq!(got, Err(Error::Read));
}

#[test]
fn a_primary_and_its_backup_name_one_partition() {
    let disk = image(512, 68, 128, 34, 34);
    let found = partitions(&disk, 512).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0],
        Partition {
            number: 1,
            type_guid: ESP,
            unique_guid: [0x22; 16],
            start: 34,
            end: 34,
            attributes: 0,
            name: "EFI system partition".into(),
        }
    );
    assert_eq!(found[0].blocks(), Some(1));
}

#[test]
fn a_4096_byte_block_is_read_the_same_way() {
    let disk = image(4096, 6, 4, 3, 3);
    let found = partitions(&disk, 4096).unwrap();
    assert_eq!(found[0].start, 3);
    assert_eq!(found[0].end, 3);
    assert_eq!(found[0].name, "EFI system partition");
}

#[test]
fn a_bad_header_crc_or_a_missing_backup_is_refused() {
    let mut disk = image(512, 68, 128, 34, 34);
    disk[512 + 56] ^= 0xff;
    assert_eq!(partitions(&disk, 512), Err(Error::Crc));
    let mut disk = image(512, 68, 128, 34, 34);
    let last = disk.len() - 512;
    disk[last..last + 92].fill(0);
    assert_eq!(partitions(&disk, 512), Err(Error::Header));
}

#[test]
fn a_partition_outside_the_usable_range_is_refused() {
    let disk = image(512, 68, 128, 33, 34);
    assert_eq!(partitions(&disk, 512), Err(Error::Range));
}

#[test]
fn two_overlapping_partitions_are_refused() {
    let disk = image(512, 70, 128, 34, 36);
    assert!(matches!(partitions(&overlap(disk), 512), Err(Error::Range)));
}

fn image(block: usize, sectors: u64, entries: usize, start: u64, end: u64) -> Vec<u8> {
    let mut disk = vec![0u8; block * sectors as usize];
    disk[446 + 4] = 0xee;
    disk[510] = 0x55;
    disk[511] = 0xaa;
    let mut table = vec![0u8; entries * 128];
    write_entry(&mut table[..128], start, end);
    let span = table.len().div_ceil(block) as u64;
    let first = 2 + span;
    let last = sectors - span - 2;
    place(&mut disk, block, sectors, &table, first, last);
    disk
}

fn overlap(mut disk: Vec<u8>) -> Vec<u8> {
    let mut table = vec![0u8; 128 * 128];
    write_entry(&mut table[..128], 34, 35);
    write_entry(&mut table[128..256], 35, 36);
    place(&mut disk, 512, 70, &table, 34, 36);
    disk
}

fn write_entry(entry: &mut [u8], start: u64, end: u64) {
    entry[..16].copy_from_slice(&ESP);
    entry[16..32].fill(0x22);
    entry[32..40].copy_from_slice(&start.to_le_bytes());
    entry[40..48].copy_from_slice(&end.to_le_bytes());
    let name: Vec<u8> = "EFI system partition".encode_utf16().flat_map(|unit| unit.to_le_bytes()).collect();
    entry[56..56 + name.len()].copy_from_slice(&name);
}

fn place(disk: &mut [u8], block: usize, sectors: u64, table: &[u8], first: u64, last: u64) {
    let sum = crc32(table);
    let span = table.len().div_ceil(block) as u64;
    let backup = sectors - 1 - span;
    for (mine, other, entries) in [(1, sectors - 1, 2u64), (sectors - 1, 1, backup)] {
        let mut header = [0u8; 92];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&mine.to_le_bytes());
        header[32..40].copy_from_slice(&other.to_le_bytes());
        header[40..48].copy_from_slice(&first.to_le_bytes());
        header[48..56].copy_from_slice(&last.to_le_bytes());
        header[56..72].fill(0x11);
        header[72..80].copy_from_slice(&entries.to_le_bytes());
        header[80..84].copy_from_slice(&(table.len() as u32 / 128).to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&sum.to_le_bytes());
        let crc = crc32(&header);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = mine as usize * block;
        disk[at..at + 92].copy_from_slice(&header);
        let eat = entries as usize * block;
        disk[eat..eat + table.len()].copy_from_slice(table);
    }
}
