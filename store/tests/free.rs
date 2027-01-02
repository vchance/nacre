//! The record of free partitions: what is told of, and what the root task
//! believes of it.

use nacre_store::free::{free, used, Free, Record, Void, FREE_MOST};
use nacre_store::{Partition, Range, NACRE_POOL};

const DRIVE: u64 = 10_000;
/// In use: the EFI partition and the volume's.
const USED: [(u64, u64); 2] = [(34, 100), (1000, 1000)];

fn entry(number: u32, start: u64, blocks: u64) -> Free {
    Free { number, start, blocks }
}

fn part(number: u32, type_guid: [u8; 16], start: u64, write: bool) -> Partition {
    Partition { number, range: Range { start, blocks: 8, write }, type_guid, name: String::new() }
}

#[test]
fn only_what_is_in_no_volume_is_told_of() {
    let found = [
        part(1, nacre_gpt::ESP, 10, true),
        part(2, NACRE_POOL, 20, true),
        part(4, NACRE_POOL, 30, true),
        part(5, NACRE_POOL, 40, false),
        part(6, NACRE_POOL, 50, true),
        part(7, [9; 16], 60, true),
        part(9, NACRE_POOL, 70, true),
    ];
    // 20 is the volume's, 40 takes no writes, and of 50 nothing is known.
    assert_eq!(free(&found, &[found[1].range], &[50]), [entry(4, 30, 8), entry(9, 70, 8)]);
    let many: Vec<Partition> = (0..20).map(|n| part(n + 1, NACRE_POOL, 10 * u64::from(n), true)).collect();
    let told = free(&many, &[many[0].range], &[]);
    assert_eq!((told.len(), told[0].number), (FREE_MOST, 2));
    // The volume's own, in its order and not the table's.
    assert_eq!(used(&found, &[found[4].range, found[1].range]), [entry(6, 50, 8), entry(2, 20, 8)]);
}

#[test]
fn one_entry_that_cannot_be_voids_the_record() {
    let good = [entry(3, 134, 866), entry(7, 2000, 8000)];
    // They touch what is in use, and the drive's end.
    let record = Record::check(&good, DRIVE, &USED).unwrap();
    assert_eq!(record.all(), good);
    assert_eq!(Record::check(&[], DRIVE, &USED).unwrap().all(), []);
    for (bad, why) in [
        (entry(0, 3000, 10), Void::Number),
        (entry(3, 3000, 10), Void::Number),
        (entry(4, 3000, 0), Void::Outside),
        (entry(4, 9000, 1001), Void::Outside),
        (entry(4, 10_000, 1), Void::Outside),
        (entry(4, u64::MAX, 2), Void::Outside),
        (entry(4, 5, u64::MAX), Void::Outside),
        (entry(4, 0, 35), Void::Overlaps),
        (entry(4, 50, 10), Void::Overlaps),
        (entry(4, 999, 2), Void::Overlaps),
        (entry(4, 1999, 2), Void::Overlaps),
        (entry(4, 900, 1200), Void::Overlaps),
        (entry(4, 134, 866), Void::Overlaps),
        (entry(4, 999, 1), Void::Overlaps),
    ] {
        assert_eq!(Record::check(&[good[0], bad], DRIVE, &USED), Err(why), "{bad:?}");
    }
    assert_eq!(Record::check(&[entry(4, 5000, 10)], DRIVE, &[(4000, u64::MAX)]), Err(Void::Overlaps));
    let many: Vec<Free> = (0..=FREE_MOST as u32).map(|n| entry(n + 1, 3000 + 10 * u64::from(n), 10)).collect();
    assert_eq!(Record::check(&many, DRIVE, &USED), Err(Void::TooMany));
    assert_eq!(Record::check(&many[1..], DRIVE, &USED).unwrap().all().len(), FREE_MOST);
}

#[test]
fn only_what_was_confirmed_is_taken_and_only_of_the_same_drive() {
    let told = [entry(3, 200, 10), entry(4, 300, 10), entry(5, 400, 10)];
    let mut record = Record::check(&told, DRIVE, &USED).unwrap();
    assert!(record.has(told[1]));
    for other in [entry(5, 300, 10), entry(4, 301, 10), entry(4, 300, 11), entry(0, 0, 0)] {
        assert!(!record.has(other), "{other:?}");
        record.take(other);
    }
    record.take(told[1]);
    assert_eq!(record.all(), [told[0], told[2]]);
    assert!(!record.has(told[1]));
    assert!(record.driver_restarted(Some(DRIVE)));
    assert_eq!(record.all().len(), 2);
    for said in [None, Some(DRIVE - 1), Some(DRIVE + 1)] {
        let mut record = record;
        assert!(!record.driver_restarted(said));
        assert_eq!(record, Record::NONE);
    }
}

#[test]
fn what_was_taken_and_not_used_is_given_back_once() {
    let told = [entry(3, 200, 10), entry(4, 300, 10)];
    let mut record = Record::check(&told, DRIVE, &USED).unwrap();
    record.take(told[0]);
    record.give_back(told[0]);
    record.give_back(told[0]);
    assert_eq!(record.all(), [told[1], told[0]]);
    // Not to a record that became void meanwhile.
    record.take(told[0]);
    assert!(!record.driver_restarted(None));
    record.give_back(told[0]);
    assert_eq!(record, Record::NONE);
}
