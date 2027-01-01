//! Where volumes are: the whole disk, an MBR, a GPT; and what is refused.

mod common;

use common::*;
use nacre_fat::{find, Error, Kind, Place, Volume, MAX_FILE};

const FILE: &[&str] = &["HELLO.TXT"];

fn put32(v: &mut [u8], at: usize, value: u32) {
    v[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn small() -> Vec<u8> {
    let mut b = Build::new(SMALL);
    b.file(2, b"HELLO   TXT", b"hello");
    b.finish()
}

/// Finds, reads, writes, and sees that only the partition changed.
fn works(disk: Vec<u8>, place: Place) {
    // An EFI system partition is opened only when it is named.
    let mut device = Mem::new(disk.clone(), 512);
    assert_eq!(find(&mut device), Ok(vec![place]));
    assert!(device.log.is_empty());
    device.window = place.start..place.start + place.blocks;
    if place.kind.is_efi_system() {
        assert_eq!(Volume::open(&mut device).err(), Some(Error::SystemPartition));
    }
    let mut volume = Volume::open_at(&mut device, place).unwrap();
    assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), b"hello");
    volume.install(FILE, &pattern(1, 3000)).unwrap();
    assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), pattern(1, 3000));
    let from = place.start as usize * 512;
    let to = from + place.blocks as usize * 512;
    assert_eq!(device.bytes[..from], disk[..from]);
    assert_eq!(device.bytes[to..], disk[to..]);
    sound(&device.bytes[from..to]);
}

#[test]
fn the_whole_disk() {
    let v = small();
    let blocks = v.len() as u64 / 512;
    works(v, Place { start: 0, blocks, read_only: false, kind: Kind::Whole });
}

#[test]
fn a_partition_of_an_mbr() {
    let v = small();
    let n = v.len() / 512;
    for kind in [0x0B, 0x0C, 0xEF, 0x83] {
        let disk = mbr(64 + n + 10, &[(kind, 64, n, &v)]);
        works(disk, Place { start: 64, blocks: n as u64, read_only: false, kind: Kind::Mbr(kind) });
    }
}

#[test]
fn a_partition_of_a_gpt() {
    let v = small();
    let n = v.len() as u64 / 512;
    works(gpt(&v, 0), Place { start: 40, blocks: n, read_only: false, kind: Kind::Gpt([7; 16]) });
    let mut device = Mem::new(gpt(&v, 1 << 60), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), b"hello");
    assert_eq!(volume.install(FILE, b"no"), Err(Error::ReadOnly));
    assert!(device.log.is_empty());
    let mut bad = gpt(&v, 0);
    bad[512 + 40] ^= 1;
    assert_eq!(find(&mut Mem::new(bad, 512)), Err(Error::Table));
}

#[test]
fn every_fat32_partition_is_listed_in_order() {
    let v = small();
    let n = v.len() / 512;
    let disk = mbr(64 + 3 * n, &[(7, 64, 8, b""), (0x0C, 64 + n, n, &v), (0x0C, 64 + 2 * n, n, &v)]);
    let found = find(&mut Mem::new(disk.clone(), 512)).unwrap();
    assert_eq!(found.iter().map(|p| p.start).collect::<Vec<_>>(), [64 + n as u64, 64 + 2 * n as u64]);
    // Which one is the caller's to say.
    assert_eq!(Volume::open(Mem::new(disk.clone(), 512)).err(), Some(Error::Several));
    let mut volume = Volume::open_at(Mem::new(disk, 512), found[1]).unwrap();
    assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), b"hello");
}

fn refused(disk: Vec<u8>, why: Error) {
    let mut device = Mem::new(disk, 512);
    assert_eq!(find(&mut device), Err(why));
    assert_eq!(Volume::open(&mut device).err(), Some(why));
    assert!(device.log.is_empty());
}

fn boot_sector(change: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let mut v = small();
    change(&mut v);
    v
}

#[test]
fn other_volumes_are_refused_by_name() {
    let exfat = boot_sector(|v| v[3..11].copy_from_slice(b"EXFAT   "));
    let ntfs = boot_sector(|v| v[3..11].copy_from_slice(b"NTFS    "));
    // The older layout: a root of fixed size and a 16-bit FAT length.
    let older = |clusters: u32| {
        boot_sector(move |v| {
            v[17..19].copy_from_slice(&512u16.to_le_bytes());
            v[22..24].copy_from_slice(&64u16.to_le_bytes());
            put32(v, 32, 32 + 128 + 32 + clusters);
        })
    };
    for (v, why) in [(exfat, Error::ExFat), (ntfs, Error::Ntfs), (older(5000), Error::Fat16), (older(100), Error::Fat12)] {
        let n = v.len() / 512;
        refused(v.clone(), why);
        refused(mbr(64 + n, &[(7, 64, n, &v)]), why);
    }
    refused(vec![0; 4096], Error::NoVolume);
    refused(mbr(100, &[]), Error::NoVolume);
    refused(mbr(100, &[(5, 10, 20, b"")]), Error::NoVolume);
}

#[test]
fn a_bad_table_is_refused() {
    let v = small();
    let n = v.len() / 512;
    let all = 64 + n;
    // Past the end, over the table, and two that overlap.
    refused(mbr(all, &[(0x0C, 64, n + 1, &v)]), Error::Table);
    refused(mbr(all, &[(0x0C, 0, n, b"")]), Error::Table);
    refused(mbr(all, &[(0x0C, 64, n, &v), (0x0C, 100, 8, b"")]), Error::Table);
    refused(mbr(all, &[(0x0C, 0xFFFF_FFFF, 0xFFFF_FFFF, b"")]), Error::Table);
    let mut not_a_table = mbr(all, &[(0x0C, 64, n, &v)]);
    not_a_table[446] = 0x12;
    refused(not_a_table, Error::NoVolume);
}

#[test]
fn a_boot_sector_that_does_not_hold_together() {
    for (at, value) in [(32, u32::MAX), (36, 0), (36, u32::MAX), (44, 0), (44, 1), (44, 100_000), (42, 1)] {
        refused(boot_sector(|v| put32(v, at, value)), Error::Volume);
    }
    // A volume longer than its partition.
    let v = small();
    let n = v.len() / 512;
    refused(mbr(64 + n + 8, &[(0x0C, 64, n - 1, &v)]), Error::Volume);
    // Sectors smaller than the device's blocks.
    let mut device = Mem::new([small(), vec![0; 4096]].concat()[..25 * 4096].to_vec(), 4096);
    assert_eq!(find(&mut device), Err(Error::Sector));
}

#[test]
fn the_backup_boot_sector_reads_and_never_writes() {
    let mut v = small();
    let n = v.len() as u64 / 512;
    v[..512].fill(0);
    let mut device = Mem::new(v.clone(), 512);
    assert_eq!(find(&mut device), Ok(vec![Place { start: 0, blocks: n, read_only: true, kind: Kind::Whole }]));
    let mut volume = Volume::open(&mut device).unwrap();
    assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), b"hello");
    assert_eq!(volume.install(FILE, b"no"), Err(Error::ReadOnly));
    // Another kind of volume, formatted over it, hides the old backup.
    v = small();
    v[3..11].copy_from_slice(b"EXFAT   ");
    refused(v, Error::ExFat);
    // A backup that does not say it is one is not used.
    let mut v = small();
    v[..512].fill(0);
    v[6 * 512 + 50] = 0;
    refused(v, Error::NoVolume);
}

#[test]
fn the_dirty_marks() {
    let dirty = |v: Vec<u8>| Volume::open(Mem::new(v, 512)).unwrap().dirty().unwrap();
    assert!(!dirty(small()));
    assert!(dirty(boot_sector(|v| v[65] = 1)));
    for value in [0x07FF_FFFF, 0x0BFF_FFFF] {
        assert!(dirty(boot_sector(|v| put32(v, SMALL.entry_at(0, 1), value))));
    }
}

#[test]
fn an_efi_system_partition_is_marked() {
    let v = small();
    let n = v.len() / 512;
    let found = find(&mut Mem::new(mbr(64 + n, &[(0xEF, 64, n, &v)]), 512)).unwrap();
    assert!(found[0].kind.is_efi_system());
    assert!(Kind::Gpt(nacre_gpt::ESP).is_efi_system());
    for kind in [Kind::Whole, Kind::Mbr(0x0C), Kind::Gpt([7; 16])] {
        assert!(!kind.is_efi_system());
    }
}

/// A stick that was formatted whole and partitioned later keeps the old boot
/// sector around the new table. Which is meant cannot be told.
#[test]
fn a_boot_sector_that_is_also_a_table_is_refused() {
    let v = small();
    let n = v.len() / 512;
    for kind in [0x0C, 0x07, 0xEE] {
        let mut disk = mbr(64 + n, &[(kind, 64, n, &v)]);
        disk[..440].copy_from_slice(&v[..440]);
        refused(disk, Error::Ambiguous);
    }
    let mut exfat = boot_sector(|v| v[3..11].copy_from_slice(b"EXFAT   "));
    exfat[446 + 4] = 7;
    exfat[446 + 12] = 1;
    refused(exfat, Error::Ambiguous);
    // Boot code and messages where a table would be are not one.
    for change in [
        (|s: &mut [u8]| s.copy_from_slice(&b"Remove disks or other media.\xFFDisk error. Press any key to go on now"[..64])) as fn(&mut [u8]),
        |s| s.fill(0x90),
        |s| (s[4], s[0]) = (0x0C, 0x80),
        |s| (s[12], s[16]) = (1, 0x80),
    ] {
        let v = boot_sector(|v| change(&mut v[446..510]));
        let mut volume = Volume::open(Mem::new(v, 512)).unwrap();
        assert_eq!(volume.read(FILE, MAX_FILE).unwrap(), b"hello");
    }
}

#[test]
fn bitlocker_is_refused_by_name() {
    let to_go = boot_sector(|v| {
        v[3..11].copy_from_slice(b"MSWIN4.1");
        v[424..440].copy_from_slice(&[0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0, 0x01]);
    });
    let fixed = boot_sector(|v| v[3..11].copy_from_slice(b"-FVE-FS-"));
    for v in [to_go, fixed] {
        let n = v.len() / 512;
        refused(v.clone(), Error::BitLocker);
        refused(mbr(64 + n, &[(0x0C, 64, n, &v)]), Error::BitLocker);
    }
}

/// An old volume on the whole disk with a GPT written after it, block 0 left
/// as it was.
#[test]
fn a_volume_with_a_gpt_header_behind_it_is_refused() {
    let mut v = small();
    v[512..520].copy_from_slice(b"EFI PART");
    refused(v.clone(), Error::Ambiguous);
    // And one found only by its backup.
    v[..512].fill(0);
    refused(v, Error::Ambiguous);
}

#[test]
fn open_leaves_an_efi_system_partition_alone() {
    let v = small();
    let n = v.len() / 512;
    let mut device = Mem::new(mbr(64 + n, &[(0xEF, 64, n, &v)]), 512);
    assert_eq!(Volume::open(&mut device).err(), Some(Error::SystemPartition));
    let place = find(&mut device).unwrap()[0];
    assert!(Volume::open_at(&mut device, place).is_ok());
    assert!(device.log.is_empty());
}

#[test]
fn what_tells_a_volume_from_others() {
    let mut b = Build::new(SMALL);
    b.v[67..71].copy_from_slice(&0x1234_ABCDu32.to_le_bytes());
    // The boot sector's copy of a label is not the label.
    b.v[71..82].copy_from_slice(b"STALE      ");
    b.file(2, b"HELLO   TXT", b"hello");
    b.named(2, "a long name", b"ALONGN~1   ");
    b.entry(2, b"GONE       ", 0x08, 0, 0);
    let deleted = b.slot(2, 2);
    b.v[deleted] = 0xE5;
    // A folder with the label's bit, and an entry with data, are not one.
    b.entry(2, b"FOLDER     ", 0x18, 0, 0);
    b.entry(2, b"DATA       ", 0x08, 5, 0);
    let without = b.v.clone();
    b.entry(2, b"\x05 STICK    ", 0x28, 0, 0);
    b.entry(2, b"SECOND     ", 0x08, 0, 0);
    let labelled = b.finish();

    let mut volume = Volume::open(Mem::new(labelled.clone(), 512)).unwrap();
    assert_eq!(volume.label(), Ok(Some(*b"\xe5 STICK    ")));
    assert_eq!(volume.serial(), 0x1234_ABCD);
    assert_eq!(volume.sector_bytes(), 512);
    assert_eq!(volume.sectors(), SMALL.sectors() as u64);
    assert_eq!(volume.partition(), Ok(None));
    assert_eq!(Volume::open(Mem::new(without, 512)).unwrap().label(), Ok(None));

    let mut volume = Volume::open(Mem::new(gpt_named(&labelled, 0, "My Stick \u{e9}"), 512)).unwrap();
    let partition = volume.partition().unwrap().unwrap();
    assert_eq!((partition.name.as_str(), partition.unique_guid), ("My Stick \u{e9}", [8; 16]));
}

#[test]
fn a_disk_is_sorted_by_its_partitions() {
    use nacre_fat::{classify, Class, PEARL};
    let v = small();
    let n = v.len() / 512;
    let at = |disk: Vec<u8>| classify(&mut Mem::new(disk, 512), usize::MAX);
    let (fat, other) = ([7u8; 16], [9u8; 16]);
    // No Pearl partition: the FAT reader's.
    assert_eq!(at(gpt_parts(200 + 2 * n, &[(fat, 64, n, &v)])), Ok(Class::Other));
    assert_eq!(at(v.clone()), Ok(Class::Other));
    assert_eq!(at(mbr(64 + n, &[(0x0C, 64, n, &v)])), Ok(Class::Other));
    // A Pearl partition and a boot stick's EFI system partition beside it: Pearl, and the boot one not opened.
    let mut device = Mem::new(gpt_parts(200 + 2 * n, &[(nacre_gpt::ESP, 64, n, &v), (PEARL, 64 + n, 40, b"")]), 512);
    let class = classify(&mut device, usize::MAX).unwrap();
    assert_eq!(class, Class::Pearl(Place { start: 64 + n as u64, blocks: 40, read_only: false, kind: Kind::Gpt(PEARL) }));
    assert!(device.log.is_empty());
    // Pearl alone; and beside a partition that is no FAT volume.
    let alone = gpt_parts(200 + 2 * n, &[(PEARL, 64, 40, b"")]);
    assert!(matches!(at(alone), Ok(Class::Pearl(place)) if place.start == 64));
    let beside = gpt_parts(200 + 2 * n, &[(other, 64, n, &vec![0xAA; n * 512]), (PEARL, 64 + n, 40, b"")]);
    assert!(matches!(at(beside), Ok(Class::Pearl(_))));
    // Beside a FAT data volume, or with a second Pearl partition: not served.
    assert_eq!(at(gpt_parts(200 + 2 * n, &[(fat, 64, n, &v), (PEARL, 64 + n, 40, b"")])), Ok(Class::Mixed));
    assert_eq!(at(gpt_parts(200 + 2 * n, &[(PEARL, 64, 40, b""), (PEARL, 64 + n, 40, b"")])), Ok(Class::Mixed));
    // A table that is refused is refused.
    let mut bad = gpt_parts(200 + 2 * n, &[(PEARL, 64, 40, b"")]);
    bad[2 * 512 + 40] ^= 1;
    assert_eq!(at(bad), Err(Error::Table));
}

/// Puts the CRCs of a GPT made by `gpt_parts` right again after a test changed bytes: the table's and both headers'.
fn mend_gpt(disk: &mut [u8], blocks: usize) {
    let put32 = |v: &mut [u8], at: usize, value: u32| v[at..at + 4].copy_from_slice(&value.to_le_bytes());
    for (header, entries) in [(1, 2), (blocks - 1, blocks - 33)] {
        let crc = nacre_gpt::crc32(&disk[entries * 512..entries * 512 + 128 * 128]);
        put32(disk, header * 512 + 88, crc);
        put32(disk, header * 512 + 16, 0);
        let crc = nacre_gpt::crc32(&disk[header * 512..header * 512 + 92]);
        put32(disk, header * 512 + 16, crc);
    }
}

/// A table that lies, at every byte of what it holds, changed three ways: the header's fields that the two copies must agree
/// on, and the first three entries, the same in both copies (a change in one copy is refused as a difference between
/// them), with the CRCs put right so that the change reaches the reader. A disk is never sorted as a Pearl volume whose
/// place is outside the disk, inside the table's room, or overlapping another partition's; and the test sees some places
/// that differ from the disk's own and some refusals from an overlap, so that it looks at something.
#[test]
fn a_table_that_lies_at_any_byte_never_gives_a_pearl_place_that_overlaps_or_leaves_the_disk() {
    use nacre_fat::{classify, Class, PEARL};
    let v = small();
    let n = v.len() / 512;
    let blocks = 200 + 2 * n;
    let base = gpt_parts(blocks, &[(nacre_gpt::ESP, 64, n, &v), (PEARL, 64 + n, 40, b"")]);
    let original = match classify(&mut Mem::new(base.clone(), 512), usize::MAX) {
        Ok(Class::Pearl(place)) => place,
        other => panic!("the disk itself is not a Pearl disk: {other:?}"),
    };
    // The used entries of the primary table: (is Pearl, start, last).
    let entries = |disk: &[u8]| {
        (0..3)
            .filter_map(|i| {
                let e = &disk[2 * 512 + i * 128..2 * 512 + (i + 1) * 128];
                let u64_at = |at: usize| u64::from_le_bytes(e[at..at + 8].try_into().unwrap());
                e[..16].iter().any(|b| *b != 0).then(|| (e[..16] == PEARL, u64_at(32), u64_at(40)))
            })
            .collect::<Vec<_>>()
    };
    let headers = [1, blocks - 1];
    let tables = [2, blocks - 33];
    // Where a byte is changed, in both copies: the header's fields that must agree, and the entries.
    let mut spots: Vec<[usize; 2]> = Vec::new();
    for at in (0..24).chain(40..72).chain(80..88) {
        spots.push([headers[0] * 512 + at, headers[1] * 512 + at]);
    }
    for at in 0..3 * 128 {
        spots.push([tables[0] * 512 + at, tables[1] * 512 + at]);
    }
    let (mut changed, mut refused_overlap) = (0, 0);
    for [first, second] in spots {
        for change in [|b: u8| b ^ 1, |_| 0x00, |_| 0xFF] {
            let mut disk = base.clone();
            let was = disk[first];
            let now = change(was);
            if now == was {
                continue;
            }
            disk[first] = now;
            disk[second] = now;
            mend_gpt(&mut disk, blocks);
            // One copy changed alone is a difference, and is never another place.
            let mut alone = base.clone();
            alone[first] = now;
            mend_gpt(&mut alone, blocks);
            if let Ok(Class::Pearl(place)) = classify(&mut Mem::new(alone, 512), usize::MAX) {
                assert_eq!(place, original, "byte {first}: a change in one copy gave another place");
            }
            let result = classify(&mut Mem::new(disk.clone(), 512), usize::MAX);
            let Ok(Class::Pearl(place)) = result else {
                // The entries as they now are: two that overlap are refused, whatever the way.
                let used = entries(&disk);
                let overlap = used.iter().enumerate().any(|(i, a)| used[i + 1..].iter().any(|b| a.1 <= b.2 && b.1 <= a.2));
                refused_overlap += usize::from(overlap && result.is_err());
                continue;
            };
            if place != original {
                changed += 1;
            }
            assert!(place.blocks > 0 && place.start >= 34, "byte {first}: {place:?}");
            assert!(place.start + place.blocks <= blocks as u64, "byte {first}: {place:?} leaves a disk of {blocks} blocks");
            for (is_pearl, start, last) in entries(&disk) {
                if is_pearl {
                    continue;
                }
                assert!(
                    place.start + place.blocks <= start || last < place.start,
                    "byte {first}: {place:?} overlaps a partition ({start}..={last})"
                );
            }
        }
    }
    assert!(changed > 0, "no change gave another Pearl place: the test looks at nothing");
    assert!(refused_overlap > 0, "no overlap was refused: the test looks at nothing");
}
