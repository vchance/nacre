//! What the writer makes passes the strict reader, and what it is given
//! that is wrong is refused.

use nacre_gpt::{partitions, table, usable, Error, NewPartition, Partition, ESP};

const POOL: [u8; 16] = [
    0x8e, 0xbc, 0xb6, 0x48, 0xe2, 0x8e, 0x16, 0x49, 0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca,
];

fn apply(blocks: u64, block: usize, writes: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut disk = vec![0u8; blocks as usize * block];
    for (lba, bytes) in writes {
        assert_eq!(bytes.len() % block, 0, "whole blocks");
        let at = *lba as usize * block;
        assert!(disk[at..at + bytes.len()].iter().all(|&b| b == 0), "no two writes overlap");
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    }
    disk
}

fn two<'a>(first: u64, esp_end: u64, last: u64) -> [NewPartition<'a>; 2] {
    [
        NewPartition { type_guid: ESP, unique_guid: [1; 16], start: first, end: esp_end, attributes: 0, name: "NACRE" },
        NewPartition {
            type_guid: POOL,
            unique_guid: [2; 16],
            start: esp_end + 1,
            end: last,
            attributes: 0,
            name: "PEARL",
        },
    ]
}

#[test]
fn a_512_byte_disk_is_read_back_as_it_was_written() {
    let blocks = 20_000u64;
    let (first, last) = usable(blocks, 512).unwrap();
    assert_eq!((first, last), (34, blocks - 34));
    let parts = two(first, 9_999, last);
    let disk = apply(blocks, 512, &table(blocks, 512, [7; 16], &parts).unwrap());
    let found = partitions(&disk, 512).unwrap();
    assert_eq!(
        found,
        vec![
            Partition { number: 1, type_guid: ESP, unique_guid: [1; 16], start: 34, end: 9_999, attributes: 0, name: "NACRE".into() },
            Partition { number: 2, type_guid: POOL, unique_guid: [2; 16], start: 10_000, end: last, attributes: 0, name: "PEARL".into() },
        ]
    );
}

#[test]
fn a_4096_byte_disk_is_read_back_as_it_was_written() {
    let blocks = 2_000u64;
    let (first, last) = usable(blocks, 4096).unwrap();
    assert_eq!((first, last), (6, blocks - 6));
    let parts = two(first, 499, last);
    let disk = apply(blocks, 4096, &table(blocks, 4096, [9; 16], &parts).unwrap());
    let found = partitions(&disk, 4096).unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].start, found[0].end, found[1].start, found[1].end), (6, 499, 500, last));
}

#[test]
fn the_protective_block_and_both_headers_are_where_a_reader_looks() {
    let blocks = 20_000u64;
    let (first, last) = usable(blocks, 512).unwrap();
    let writes = table(blocks, 512, [7; 16], &two(first, 9_999, last)).unwrap();
    let places: Vec<u64> = writes.iter().map(|(lba, _)| *lba).collect();
    assert_eq!(places, vec![0, 1, 2, blocks - 33, blocks - 1]);
    let disk = apply(blocks, 512, &writes);
    assert_eq!((disk[510], disk[511]), (0x55, 0xaa));
    assert_eq!(disk[446 + 4], 0xee);
    assert_eq!(&disk[512..520], b"EFI PART");
    let at = (blocks as usize - 1) * 512;
    assert_eq!(&disk[at..at + 8], b"EFI PART");
}

#[test]
fn a_change_of_any_byte_of_the_table_is_caught_or_is_the_same_table() {
    let blocks = 3_000u64;
    let (first, last) = usable(blocks, 512).unwrap();
    let disk = apply(blocks, 512, &table(blocks, 512, [7; 16], &two(first, 999, last)).unwrap());
    let want = partitions(&disk, 512).unwrap();
    let used = [0usize, 1, 2, blocks as usize - 33, blocks as usize - 1];
    for block in used {
        // Only the first 92 bytes of a header and the 2 entries' 256 bytes are the table's.
        for offset in 0..(if block == 2 || block == blocks as usize - 33 { 256 } else { 92 }) {
            let mut bad = disk.clone();
            bad[block * 512 + offset] ^= 0x01;
            if block == 0 && !(446..512).contains(&offset) {
                continue;
            }
            match partitions(&bad, 512) {
                Err(_) => {}
                Ok(same) => assert_eq!(same, want, "block {block} byte {offset}"),
            }
        }
    }
}

#[test]
fn what_is_wrong_is_refused() {
    let blocks = 20_000u64;
    let (first, last) = usable(blocks, 512).unwrap();
    let good = two(first, 9_999, last);
    assert_eq!(table(blocks, 1024, [7; 16], &good).err(), Some(Error::Block));
    assert_eq!(table(60, 512, [7; 16], &good).err(), Some(Error::Truncated));
    assert_eq!(table(blocks, 512, [7; 16], &[]).err(), Some(Error::Entries));
    let mut outside = good;
    outside[0].start = first - 1;
    assert_eq!(table(blocks, 512, [7; 16], &outside).err(), Some(Error::Range));
    let mut outside = good;
    outside[1].end = last + 1;
    assert_eq!(table(blocks, 512, [7; 16], &outside).err(), Some(Error::Range));
    let mut backwards = good;
    backwards[0].start = 9_999;
    backwards[0].end = 9_000;
    assert_eq!(table(blocks, 512, [7; 16], &backwards).err(), Some(Error::Range));
    let mut overlap = good;
    overlap[1].start = 9_999;
    assert_eq!(table(blocks, 512, [7; 16], &overlap).err(), Some(Error::Range));
    let mut unused = good;
    unused[1].type_guid = [0; 16];
    assert_eq!(table(blocks, 512, [7; 16], &unused).err(), Some(Error::Header));
    let mut named = good;
    named[1].name = "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX";
    assert_eq!(table(blocks, 512, [7; 16], &named).err(), Some(Error::Name));
}
