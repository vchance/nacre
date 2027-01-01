//! Tiny and misaligned Pearl partitions, from a table to the verdict: the partition `classify` finds is refused by
//! `Report::check` unless it is whole 4,096-byte blocks at a multiple of 4,096 bytes and a mebibyte or more.

#[path = "../../fat/tests/common/mod.rs"]
mod common;

use common::{gpt_parts, Mem};
use nacre_fat::{classify, Class, PEARL};
use nacre_stick::pearl::{Refused, Report};

#[test]
fn a_partition_of_any_size_and_place_is_served_only_if_whole_blocks_and_a_mebibyte() {
    let mut served = 0;
    for start in 64usize..=72 {
        for count in [1usize, 2, 7, 8, 9, 255, 256, 2047, 2048, 2049, 2056] {
            let total = start + count + 100;
            let disk = gpt_parts(total, &[(PEARL, start, count, b"")]);
            let Ok(Class::Pearl(place)) = classify(&mut Mem::new(disk, 512), usize::MAX) else {
                panic!("a Pearl partition at {start} of {count} blocks is not found");
            };
            assert_eq!((place.start, place.blocks), (start as u64, count as u64));
            let report = Report { start: place.start, blocks: place.blocks, total: total as u64, logical: 512 };
            let expected = if start % 8 != 0 || count % 8 != 0 {
                Err(Refused::Unaligned)
            } else if count * 512 < 1 << 20 {
                Err(Refused::Small)
            } else {
                Ok(())
            };
            assert_eq!(report.check(), expected, "start {start}, {count} blocks");
            served += usize::from(expected.is_ok());
        }
    }
    // Only a place at a multiple of eight blocks, of a whole number of them, and at least 2,048, is served: (64 and 72, each with 2048 or 2056 blocks).
    assert_eq!(served, 4, "{served}");
}

/// The same at blocks of 4,096 bytes, which `check` is told of by the disk's own `logical` (the table's own blocks are 512 here).
#[test]
fn at_four_kilobyte_blocks_every_whole_place_is_aligned_and_only_size_is_in_question() {
    for start in [34u64, 35, 256] {
        for blocks in [1u64, 100, 255, 256, 257] {
            let report = Report { start, blocks, total: 1 << 20, logical: 4096 };
            let expected = if blocks * 4096 < 1 << 20 { Err(Refused::Small) } else { Ok(()) };
            // Below 34 blocks of 512 bytes, which is 5 blocks of 4,096, a place is in the table's room.
            assert_eq!(report.check(), expected, "start {start}, {blocks} blocks");
        }
    }
}
