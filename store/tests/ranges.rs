//! Ranges from a table built the same way as `gpt/tests/read.rs`.

use nacre_gpt::{crc32, ESP};
use nacre_store::{admit, choose, derive, may_look, others_of, partitions, place, same_volume, Error, Partition, Range};
use nacre_store::{INFO_NACRE, INFO_OTHERS_SHIFT, LOOK_MOST_NS, LOOK_NS, NACRE_POOL, PARTS_MOST};

#[test]
fn a_table_hands_out_one_writable_range_and_skips_a_hidden_one() {
    let disk = image(&[(34, 34, 0), (36, 36, 1 << 1)]);
    let found = partitions(&disk, 512).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].type_guid, ESP);
    assert_eq!(found[0].name, "EFI system partition");
    assert_eq!(found[0].range, Range { start: 34, blocks: 1, write: true });
}

#[test]
fn a_read_only_attribute_clears_write() {
    let disk = image(&[(34, 40, 1 << 60)]);
    let range = partitions(&disk, 512).unwrap()[0].range;
    assert_eq!(range, Range { start: 34, blocks: 7, write: false });
    assert_eq!(admit(range, 34, 7, false), Ok(()));
    assert_eq!(admit(range, 34, 1, true), Err(Error::ReadOnly));
    assert_eq!(derive(range, 35, 2, false).unwrap(), Range { start: 35, blocks: 2, write: false });
    assert_eq!(derive(range, 35, 2, true), Err(Error::ReadOnly));
}

#[test]
fn derive_narrows_and_admit_stays_inside() {
    let whole = Range { start: 10, blocks: 20, write: true };
    let child = derive(whole, 12, 4, true).unwrap();
    assert_eq!(child, Range { start: 12, blocks: 4, write: true });
    assert_eq!(derive(child, 12, 4, false).unwrap().write, false);
    assert_eq!(admit(child, 12, 4, true), Ok(()));
    assert_eq!(admit(child, 15, 2, false), Err(Error::Outside));
    assert_eq!(admit(child, 11, 1, false), Err(Error::Outside));
    assert_eq!(derive(whole, 9, 1, true), Err(Error::Outside));
    assert_eq!(derive(whole, 10, 21, false), Err(Error::Outside));
    assert_eq!(derive(whole, 10, 0, false), Err(Error::Empty));
    assert_eq!(admit(whole, 10, 0, false), Err(Error::Empty));
    assert_eq!(place(child, 1, 1, true), Ok(13));
    assert_eq!(place(child, 4, 1, false), Err(Error::Outside));
}

fn image(parts: &[(u64, u64, u64)]) -> Vec<u8> {
    const BLOCK: usize = 512;
    const SECTORS: u64 = 80;
    let mut table = vec![0u8; 128 * 128];
    for (i, &(start, end, attributes)) in parts.iter().enumerate() {
        let entry = &mut table[i * 128..(i + 1) * 128];
        entry[..16].copy_from_slice(&ESP);
        entry[16..32].fill(0x22);
        entry[32..40].copy_from_slice(&start.to_le_bytes());
        entry[40..48].copy_from_slice(&end.to_le_bytes());
        entry[48..56].copy_from_slice(&attributes.to_le_bytes());
        let name: Vec<u8> = "EFI system partition".encode_utf16().flat_map(|unit| unit.to_le_bytes()).collect();
        entry[56..56 + name.len()].copy_from_slice(&name);
    }
    let mut disk = vec![0u8; BLOCK * SECTORS as usize];
    disk[446 + 4] = 0xee;
    disk[510] = 0x55;
    disk[511] = 0xaa;
    let sum = crc32(&table);
    let span = (table.len() / BLOCK) as u64;
    let backup = SECTORS - 1 - span;
    for (mine, other, entries) in [(1u64, SECTORS - 1, 2u64), (SECTORS - 1, 1, backup)] {
        let mut header = [0u8; 92];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&mine.to_le_bytes());
        header[32..40].copy_from_slice(&other.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&(SECTORS - 34).to_le_bytes());
        header[56..72].fill(0x11);
        header[72..80].copy_from_slice(&entries.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&sum.to_le_bytes());
        let crc = crc32(&header);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = mine as usize * BLOCK;
        disk[at..at + 92].copy_from_slice(&header);
        let eat = entries as usize * BLOCK;
        disk[eat..eat + table.len()].copy_from_slice(&table);
    }
    disk
}

fn part(type_guid: [u8; 16], start: u64, write: bool) -> Partition {
    Partition { number: 1, range: Range { start, blocks: 8, write }, type_guid, name: String::new() }
}

#[test]
fn partitions_are_chosen_by_type_and_not_by_position() {
    let found = [part([9; 16], 34, true), part(NACRE_POOL, 50, true), part(ESP, 60, true)];
    let chosen = choose(&found, &mut unasked);
    assert_eq!(chosen.pool.unwrap().start, 50);
    assert_eq!(chosen.esp.unwrap().start, 60);
    assert!(chosen.alone);
    let found = [part(NACRE_POOL, 34, false), part(ESP, 50, false), part(ESP, 60, true)];
    let chosen = choose(&found, &mut unasked);
    assert_eq!(chosen.pool.unwrap(), Range { start: 34, blocks: 8, write: false });
    assert_eq!(chosen.esp.unwrap().start, 60);
    assert!(chosen.alone);
}

/// What one partition of the type holds makes no difference, and is not read.
fn unasked(_: Range) -> u8 {
    panic!("a partition was read with no other to weigh it against")
}

#[test]
fn of_two_nacre_partitions_the_one_that_holds_a_volume_is_taken() {
    let found = [part(NACRE_POOL, 34, true), part(ESP, 50, true), part(NACRE_POOL, 60, true), part(NACRE_POOL, 70, true)];
    // What each of the three holds, and which is taken.
    for (held, taken) in [
        ([0, 2, 0], 60),
        ([0, 0, 2], 70),
        ([2, 0, 0], 34),
        ([1, 2, 1], 60),
        ([0, 1, 2], 70),
        // As much in each: the first of them.
        ([0, 2, 2], 60),
        ([2, 2, 2], 34),
        ([0, 0, 0], 34),
    ] {
        let mut asked = Vec::new();
        let chosen = choose(&found, &mut |range| {
            asked.push(range.start);
            held[asked.len() - 1]
        });
        assert_eq!(chosen.pool.unwrap().start, taken, "{held:?}");
        // Whatever they hold, none of several may be formatted.
        assert!(!chosen.alone);
        assert_eq!(asked, [34, 60, 70]);
    }
}

#[test]
fn a_slow_partition_does_not_use_up_the_time_of_the_next() {
    const S: u64 = 1_000_000_000;
    // Each read of the first takes 4 s and fails. It has half of the time.
    let (start, mut now, mut reads) = (100 * S, 100 * S, 0);
    while may_look(start, start, now, 2) {
        now += 4 * S;
        reads += 1;
    }
    assert_eq!((reads, now), (3, start + 12 * S));
    // The second has its own half all the same, counted from its own start.
    let own = now;
    assert!(may_look(start, own, own, 2) && may_look(start, own, own + 9 * S, 2));
    assert!(!may_look(start, own, own + 10 * S, 2));
    // Nothing begins after the whole time, and one call at its longest then
    // still ends before the root task gives up.
    assert!(!may_look(start, start + LOOK_MOST_NS, start + LOOK_MOST_NS, 2));
    assert!(LOOK_MOST_NS + 45 * S < 90 * S && LOOK_NS < LOOK_MOST_NS);
    assert!(!may_look(0, 0, 0, 0));
}

#[test]
fn a_disk_with_no_pool_type_hands_out_no_pool() {
    // Two EFI partitions, and a type one bit from the pool's.
    let mut near = NACRE_POOL;
    near[15] ^= 1;
    let found = [part(ESP, 34, true), part(ESP, 50, true), part(near, 60, true)];
    let chosen = choose(&found, &mut unasked);
    assert_eq!(chosen.pool, None);
    assert!(!chosen.alone);
}

/// The partitions of one volume are handed out together, the one that was taken
/// first; another volume's, one without a label and another type's never are, and
/// of more than a volume may have the last are left out and counted.
#[test]
fn every_partition_of_the_volume_that_was_taken_is_handed_out_and_no_other() {
    let found = [
        part(NACRE_POOL, 10, true),
        part(NACRE_POOL, 20, true),
        part(ESP, 30, true),
        part(NACRE_POOL, 40, true),
        part(NACRE_POOL, 50, false),
        part([9; 16], 60, true),
    ];
    let starts = |ranges: &[Range]| ranges.iter().map(|range| range.start).collect::<Vec<_>>();
    let volume = |range: Range| match range.start {
        10 | 40 | 50 => Some(1),
        20 => Some(2),
        30 | 60 => panic!("a partition of another type was read"),
        _ => None,
    };
    let of = |start: usize| same_volume(&found, found[start].range, &mut { volume });
    let (parts, left_out) = of(3);
    assert_eq!((starts(&parts), left_out), (vec![40, 10, 50], 0));
    assert!(!parts[2].write);
    let (parts, left_out) = of(1);
    assert_eq!((starts(&parts), left_out), (vec![20], 0));
    // One that is alone is not read, and one without a label has no others.
    let (parts, _) = same_volume(&found[1..3], found[1].range, &mut |_| -> Option<u8> { panic!("read") });
    assert_eq!(starts(&parts), [20]);
    let (parts, _) = same_volume(&found, found[0].range, &mut |_| None::<u8>);
    assert_eq!(starts(&parts), [10]);
    let many: Vec<Partition> = (0..PARTS_MOST as u64 + 2).map(|n| part(NACRE_POOL, 10 * n, true)).collect();
    let (parts, left_out) = same_volume(&many, many[5].range, &mut |_| Some(1));
    assert_eq!((starts(&parts), left_out), (vec![50, 0, 10, 20], 2));
    for others in 0..PARTS_MOST {
        assert_eq!(others_of((others as u64) << INFO_OTHERS_SHIFT | INFO_NACRE), others);
    }
}
