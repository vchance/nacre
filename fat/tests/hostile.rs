//! Volumes that lie, and volumes too large to hold.

mod common;

use std::collections::HashMap;

use common::*;
use nacre_fat::{Device, Error, Fault, Volume, MAX_FILE, MAX_SEARCH, MAX_TRANSFER};

const A: &[&str] = &["DIR", "A.BIN"];
const EOC: u32 = 0x0FFF_FFFF;

/// DIR (cluster 3) with A (clusters 4, 5, 6) and B (7, 8).
fn base() -> Build {
    let mut b = Build::new(SMALL);
    let dir = b.dir(2, b"DIR        ");
    assert_eq!((dir, b.file(dir, b"A       BIN", &pattern(1, 1500))), (3, 4));
    assert_eq!(b.file(dir, b"B       BIN", &pattern(2, 1000)), 7);
    b
}

/// The change is refused and nothing is written.
fn refused(b: Build, path: &[&str], why: Error) {
    let mut device = Mem::new(b.finish(), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    assert_eq!(volume.install(path, b"new"), Err(why));
    assert!(device.log.is_empty());
}

fn unreadable(b: Build, path: &[&str]) {
    let mut volume = Volume::open(Mem::new(b.v.clone(), 512)).unwrap();
    assert_eq!(volume.read(path, MAX_FILE), Err(Error::Chain));
}

#[test]
fn broken_chains() {
    for (cluster, value) in [(5, 4), (5, 5), (6, 4), (5, 0), (5, 1), (5, 202), (5, 0x0FFF_FFF7), (5, 0x0FFF_0000)] {
        let mut b = base();
        b.set_fat(cluster, value);
        unreadable(b, A);
        let mut b = base();
        b.set_fat(cluster, value);
        refused(b, A, Error::Chain);
    }
    // Shorter and longer than the size needs.
    for (cluster, value) in [(5, EOC), (6, 9)] {
        let mut b = base();
        b.set_fat(cluster, value);
        b.set_fat(9, EOC);
        unreadable(b, A);
        let mut b = base();
        b.set_fat(cluster, value);
        b.set_fat(9, EOC);
        refused(b, A, Error::Chain);
    }
}

#[test]
fn a_directory_that_loops() {
    // Into itself, and into the directory above.
    for (cluster, value, why) in [(2, 2, Error::Chain), (3, 3, Error::Chain), (3, 2, Error::CrossLinked)] {
        let mut b = base();
        b.fill(3, 16);
        b.fill(2, 16);
        b.set_fat(cluster, value);
        refused(b, &["DIR", "NEW.BIN"], why);
    }
}

#[test]
fn a_file_that_crosses_another() {
    // A into B, B's start inside A, A into its own directory and the root.
    let mut b = base();
    b.set_fat(5, 7);
    b.set_fat(7, EOC);
    refused(b, A, Error::CrossLinked);
    for stolen in [2, 3] {
        let mut b = base();
        b.set_fat(5, stolen);
        refused(b, A, Error::CrossLinked);
    }
    // The file's own entry points at its directory.
    let mut b = base();
    let at = b.slot(3, 2);
    b.v[at + 26] = 3;
    b.v[at + 28..at + 32].copy_from_slice(&100u32.to_le_bytes());
    refused(b, A, Error::CrossLinked);
}

/// Another file's entry names a cluster the FAT calls free: it is not given
/// out to a neighbour.
#[test]
fn a_free_cluster_a_neighbour_claims_is_not_taken() {
    let mut b = base();
    b.entry(3, b"C       BIN", 0x20, 9, 100);
    let mut volume = Volume::open(Mem::new(b.v.clone(), 512)).unwrap();
    volume.install(&["DIR", "NEW.BIN"], b"new").unwrap();
    assert_eq!(volume.read(&["DIR", "C.BIN"], MAX_FILE), Err(Error::Chain));
}

#[test]
fn sizes_and_names_are_checked() {
    let mut b = base();
    let at = b.slot(3, 2);
    b.v[at + 28..at + 32].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut volume = Volume::open(Mem::new(b.v.clone(), 512)).unwrap();
    assert_eq!(volume.read(A, MAX_FILE), Err(Error::TooLarge));
    assert_eq!(volume.install(A, b"new"), Err(Error::TooLarge));
    let mut volume = Volume::open(Mem::new(base().finish(), 512)).unwrap();
    assert_eq!(volume.read(A, 1499), Err(Error::TooLarge));
    assert_eq!(volume.size(A), Ok(1500));
    assert_eq!(volume.size(&["DIR"]), Err(Error::NotFound));
    for path in [&[] as &[&str], &["toolongname"], &["A.LONG"], &["A B"], &["D"; 17]] {
        assert_eq!(volume.install(path, b"x"), Err(Error::Name));
    }
    assert_eq!(volume.install(&["NO", "A.BIN"], b"x"), Err(Error::NotFound));
    assert_eq!(volume.install(&["DIR", "A.BIN", "C"], b"x"), Err(Error::NotFound));
}

#[test]
fn a_full_volume_and_a_read_only_file() {
    let shape = Shape { clusters: 12, ..SMALL };
    let mut b = Build::new(shape);
    b.file(2, b"A       BIN", &pattern(1, 5 * 512));
    let base = b.finish();
    let mut device = Mem::new(base.clone(), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    // Six are free, and the old five are not free until the new one is in.
    assert_eq!(volume.install(&["A.BIN"], &pattern(2, 7 * 512)), Err(Error::Full));
    assert!(device.log.is_empty());
    let mut locked = base.clone();
    locked[shape.cluster_at(2) + 11] = 0x21;
    let mut volume = Volume::open(Mem::new(locked, 512)).unwrap();
    assert_eq!(volume.install(&["A.BIN"], b"x"), Err(Error::Protected));
}

/// With mirroring off, one copy is the FAT and the others are not looked at
/// or written, whatever they hold.
#[test]
fn only_the_copy_in_use_is_read_and_written() {
    for only in [0, 1] {
        let shape = Shape { only: Some(only), ..SMALL };
        let mut b = Build::new(shape);
        b.file(2, b"A       BIN", &pattern(1, 1500));
        let mut base = b.finish();
        let other = shape.entry_at(1 - only, 0)..shape.entry_at(1 - only, 0) + shape.fat_sectors() * 512;
        base[other.clone()].fill(0x5A);
        let mut volume = Volume::open(Mem::new(base.clone(), 512)).unwrap();
        assert_eq!(volume.read(&["A.BIN"], MAX_FILE).unwrap(), pattern(1, 1500));
        let mut device = Mem::new(base.clone(), 512);
        Volume::open(&mut device).unwrap().install(&["A.BIN"], &pattern(2, 2500)).unwrap();
        assert_eq!(device.bytes[other.clone()], base[other]);
        sound(&device.bytes);
    }
}

/// A directory of the most entries there may be does not grow.
#[test]
fn a_directory_has_a_largest_size() {
    let shape = Shape { per_cluster: 128, clusters: 40, ..SMALL };
    let mut b = Build::new(shape);
    // 2 MiB of directory: 32 clusters of 64 KiB.
    let mut chain = vec![2u32];
    chain.extend(3..34);
    for pair in chain.windows(2) {
        b.set_fat(pair[0], pair[1]);
    }
    b.set_fat(33, EOC);
    for &cluster in &chain {
        let at = shape.cluster_at(cluster);
        for entry in b.v[at..at + 65536].chunks_mut(32) {
            entry[..11].copy_from_slice(b"FILL    BIN");
        }
    }
    refused(b, &["NEW.BIN"], Error::Full);
}

/// A device far larger than memory: only what was written is kept.
struct Sparse {
    blocks: u64,
    kept: HashMap<u64, [u8; 512]>,
    read: u64,
    longest: usize,
}

impl Device for Sparse {
    fn block_bytes(&self) -> usize {
        512
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.longest = self.longest.max(into.len());
        for (n, part) in into.chunks_mut(512).enumerate() {
            self.read += 1;
            part.copy_from_slice(self.kept.get(&(block + n as u64)).unwrap_or(&[0; 512]));
        }
        Ok(())
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        for (n, part) in from.chunks(512).enumerate() {
            assert!(block + (n as u64) < self.blocks);
            self.kept.insert(block + n as u64, part.try_into().unwrap());
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Fault> {
        Ok(())
    }
}

impl Sparse {
    /// A 64 GB stick of 32 KiB clusters whose first `used` clusters are taken,
    /// FSInfo's hint being `next`.
    fn stick(used: u32, next: u32) -> Sparse {
        Sparse::of(1_953_000, used, next)
    }

    fn of(clusters: usize, used: u32, next: u32) -> Sparse {
        let shape = Shape { per_cluster: 64, clusters, ..SMALL };
        let small = mkfs(Shape { clusters: 100, ..shape });
        let mut boot: [u8; 512] = small[..512].try_into().unwrap();
        boot[32..36].copy_from_slice(&(shape.sectors() as u32).to_le_bytes());
        boot[36..40].copy_from_slice(&(shape.fat_sectors() as u32).to_le_bytes());
        let mut info: [u8; 512] = small[512..1024].try_into().unwrap();
        info[488..492].copy_from_slice(&(shape.clusters as u32 - used).to_le_bytes());
        info[492..496].copy_from_slice(&next.to_le_bytes());
        let mut disk = Sparse { blocks: shape.sectors() as u64, kept: HashMap::from([(0, boot), (1, info)]), read: 0, longest: 0 };
        // Clusters 2 to `used + 1`: the root, and then files' worth of ends.
        for sector in 0..(used + 2).div_ceil(128) {
            let mut fat = [0u8; 512];
            for i in 0..128 {
                let cluster = sector * 128 + i;
                if cluster < used + 2 {
                    let value = if cluster == 0 { 0x0FFF_FFF8 } else { EOC };
                    fat[i as usize * 4..][..4].copy_from_slice(&value.to_le_bytes());
                }
            }
            for copy in 0..2 {
                disk.kept.insert((shape.entry_at(copy, 0) / 512) as u64 + u64::from(sector), fat);
            }
        }
        disk
    }
}

#[test]
fn free_space_is_found_without_reading_the_whole_fat() {
    // The FAT is over 15 000 sectors, and half of it is taken.
    let used = 1_000_000;
    let reads = |next: u32| {
        let mut disk = Sparse::stick(used, next);
        let mut volume = Volume::open(&mut disk).unwrap();
        volume.install(&["A.TXT"], &pattern(1, 100_000)).unwrap();
        assert_eq!(volume.read(&["A.TXT"], MAX_FILE).unwrap(), pattern(1, 100_000));
        disk.read
    };
    let good = reads(used + 1);
    // A window of each copy, and little else.
    assert!(good < 600, "{good} blocks read");
    // A hint that is nonsense, or behind, costs a search and nothing else.
    for bad in [0, 1, u32::MAX, 5_000_000] {
        let all = reads(bad);
        assert!((7_000..20_000).contains(&all), "{all} blocks read");
    }
    // One past the last free cluster goes round to the start.
    let mut disk = Sparse::stick(used, 1_953_001);
    Volume::open(&mut disk).unwrap().install(&["A.TXT"], &pattern(1, 100_000)).unwrap();
}

/// Free space is looked for in windows as large as one command, and in no
/// more of the FAT than the cap.
#[test]
fn the_search_for_free_space_has_an_end() {
    let clusters = MAX_SEARCH + 100_000;
    // The only free clusters are further from the hint than is searched.
    let mut disk = Sparse::of(clusters as usize, MAX_SEARCH + 10, 2);
    assert_eq!(Volume::open(&mut disk).unwrap().install(&["A.TXT"], b"x"), Err(Error::Searched));
    let fat = u64::from(MAX_SEARCH) / 128;
    assert!((fat..fat + 1000).contains(&disk.read), "{} blocks read", disk.read);
    assert_eq!(disk.longest, MAX_TRANSFER);
    // With a hint near them they are found.
    let mut disk = Sparse::of(clusters as usize, MAX_SEARCH + 10, MAX_SEARCH);
    Volume::open(&mut disk).unwrap().install(&["A.TXT"], b"x").unwrap();
}

#[test]
fn create_takes_only_a_new_name() {
    let mut b = base();
    b.entry(3, b"LABEL   BIN", 0x08, 0, 0);
    let mut device = Mem::new(b.finish(), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    assert_eq!(volume.create(A, b"x"), Err(Error::Exists));
    assert_eq!(volume.create(&["DIR"], b"x"), Err(Error::Exists));
    assert!(device.log.is_empty());
    let mut volume = Volume::open(&mut device).unwrap();
    volume.create(&["DIR", "LABEL.BIN"], b"x").unwrap();
    assert_eq!(volume.create(&["DIR", "label.bin"], b"y"), Err(Error::Exists));
    assert_eq!(volume.read(&["DIR", "LABEL.BIN"], 10).unwrap(), b"x");
}

/// What is asked before several files are created, and nothing written for it.
#[test]
fn room_for_several_files_is_known_before_the_first() {
    let mut b = Build::new(SMALL);
    b.dir(2, b"DIR        ");
    let mut device = Mem::new(b.finish(), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    // The root and `DIR` have two of the 200 clusters.
    let (half, rest) = (99 * 512, 99 * 512 - 511);
    volume.room_for(&[]).unwrap();
    volume.room_for(&[half, 0, rest]).unwrap();
    assert_eq!(volume.room_for(&[half, rest, 1]), Err(Error::Full));
    assert_eq!(volume.room_for(&[u32::MAX; 16]), Err(Error::Full));
    volume.can_create(&["NEW.TXT"]).unwrap();
    assert_eq!(volume.can_create(&["dir"]), Err(Error::Exists));
    assert!(device.log.is_empty());
    // And so it is.
    let mut volume = Volume::open(&mut device).unwrap();
    volume.create(&["A"], &pattern(1, half as usize)).unwrap();
    volume.create(&["B"], &pattern(2, rest as usize)).unwrap();
    assert_eq!(volume.create(&["C"], b"x"), Err(Error::Full));
}

#[test]
fn windows_device_names_are_not_made() {
    let mut device = Mem::new(base().finish(), 512);
    let mut volume = Volume::open(&mut device).unwrap();
    for name in ["CON", "prn.txt", "AUX.BIN", "NUL", "COM0", "com9.a", "LPT1", "LPT5.TXT"] {
        assert_eq!(volume.create(&["DIR", name], b"x"), Err(Error::Name), "{name}");
        assert_eq!(volume.install(&["DIR", name], b"x"), Err(Error::Name), "{name}");
    }
    assert!(device.log.is_empty());
    let mut volume = Volume::open(&mut device).unwrap();
    for name in ["CONS", "COM", "COM10", "LPTA", "NULL.TXT", "A.CON"] {
        volume.create(&["DIR", name], b"x").unwrap();
    }
    // One that is there already is replaced.
    let mut b = base();
    b.file(3, b"NUL        ", b"old");
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    volume.install(&["DIR", "NUL"], b"new").unwrap();
}

#[test]
fn hidden_system_and_read_only_files_are_not_replaced() {
    for attributes in [0x01, 0x02, 0x04, 0x22, 0x24] {
        let mut b = base();
        let at = b.slot(3, 2);
        b.v[at + 11] = attributes;
        refused(b, A, Error::Protected);
    }
    // A replaced file is marked as changed, and keeps the rest.
    let mut b = base();
    let at = b.slot(3, 2);
    b.v[at + 11] = 0;
    let before = b.finish();
    let mut device = Mem::new(before.clone(), 512);
    Volume::open(&mut device).unwrap().install(A, b"new").unwrap();
    assert_eq!(device.bytes[at + 11], 0x20);
    strict(&before, &device.bytes, A, "replaced");
}

#[test]
fn a_dirty_volume_is_not_written() {
    for value in [0x07FF_FFFF, 0x0BFF_FFFF] {
        let mut b = base();
        b.set_fat(1, value);
        let mut device = Mem::new(b.finish(), 512);
        let mut volume = Volume::open(&mut device).unwrap();
        assert_eq!(volume.create(&["NEW.BIN"], b"x"), Err(Error::Dirty));
        assert_eq!(volume.install(A, b"x"), Err(Error::Dirty));
        assert_eq!(volume.read(A, MAX_FILE).unwrap(), pattern(1, 1500));
        assert!(device.log.is_empty());
        Volume::open(&mut device).unwrap().install_on_dirty(A, b"x").unwrap();
        // The marks are as they were.
        let at = SMALL.entry_at(0, 1);
        assert_eq!(device.bytes[at..at + 4], value.to_le_bytes());
    }
}

/// The first copy is damaged and the second is not: a change that would copy
/// the damage over the good one is refused.
#[test]
fn copies_that_differ_where_a_change_writes_are_refused() {
    // Entries of A lost, of B lost, and top bits alone.
    for (cluster, value) in [(5, 0), (6, 0), (8, 0), (9, EOC), (100, 0x1000_0000), (0, 0), (1, 0x0BFF_FFFF)] {
        let mut b = base();
        b.set_fat(3, EOC);
        let mut v = b.finish();
        let at = SMALL.entry_at(1, cluster);
        v[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
        for path in [A, &["DIR", "NEW.BIN"]] {
            let mut device = Mem::new(v.clone(), 512);
            let mut volume = Volume::open(&mut device).unwrap();
            assert_eq!(volume.install(path, b"new"), Err(Error::FatsDiffer), "entry {cluster}");
            assert!(device.log.is_empty());
        }
    }
    // The clean flag alone is what a cut leaves, and elsewhere is not ours.
    let shape = Shape { clusters: 600, ..SMALL };
    for cluster in [1, 400] {
        let b = Build::new(shape);
        let mut v = b.finish();
        v[shape.entry_at(1, cluster) + 3] &= !0x08;
        v[shape.entry_at(1, 400) + 1] ^= u8::from(cluster == 400);
        let mut volume = Volume::open(Mem::new(v, 512)).unwrap();
        volume.install(&["NEW.BIN"], b"new").unwrap();
    }
}

/// A cluster one copy calls used is not free, whichever copy it is.
#[test]
fn a_cluster_used_in_either_copy_is_not_taken() {
    let shape = Shape { clusters: 600, ..SMALL };
    let mut v = Build::new(shape).finish();
    // FSInfo points into the second FAT sector, which the second copy fills.
    v[512 + 492..512 + 496].copy_from_slice(&128u32.to_le_bytes());
    for cluster in 128..256 {
        v[shape.entry_at(1, cluster) + 2] = 1;
    }
    let mut device = Mem::new(v.clone(), 512);
    Volume::open(&mut device).unwrap().install(&["NEW.BIN"], b"new").unwrap();
    let sector = shape.entry_at(1, 128)..shape.entry_at(1, 256);
    assert_eq!(device.bytes[sector.clone()], v[sector]);
}

/// Each sector a change writes is compared: the clean flag's, the old file's,
/// the new file's and that of a directory's last cluster, here each a sector of
/// its own.
#[test]
fn every_fat_sector_a_change_writes_is_compared() {
    let shape = Shape { clusters: 800, ..SMALL };
    let mut b = Build::new(shape);
    // The directory is cluster 130, full; A is at 260; free space from 390.
    for c in 3..130 {
        b.set_fat(c, 0x0FFF_FFF7);
    }
    let dir = b.dir(2, b"DIR        ");
    assert_eq!(dir, 130);
    for c in 131..260 {
        b.set_fat(c, 0x0FFF_FFF7);
    }
    assert_eq!(b.file(2, b"A       BIN", &pattern(1, 1500)), 260);
    b.fill(dir, 16);
    let mut base = b.finish();
    base[512 + 492..512 + 496].copy_from_slice(&390u32.to_le_bytes());
    let cases: [(&[&str], u32); 4] = [(&["A.BIN"], 50), (&["A.BIN"], 300), (&["A.BIN"], 450), (&["DIR", "NEW.BIN"], 135)];
    for (path, cluster) in cases {
        let mut v = base.clone();
        v[shape.entry_at(1, cluster)] ^= 1;
        let mut device = Mem::new(v, 512);
        let mut volume = Volume::open(&mut device).unwrap();
        assert_eq!(volume.install(path, b"new"), Err(Error::FatsDiffer), "entry {cluster}");
        assert!(device.log.is_empty());
    }
    // And one that none of them writes.
    let mut v = base.clone();
    v[shape.entry_at(1, 600)] ^= 1;
    Volume::open(Mem::new(v, 512)).unwrap().install(&["A.BIN"], b"new").unwrap();
}

/// A long name entry as another system writes it, for the short name `short`.
fn long_entry(b: &mut Build, dir: u32, name: &str, short: &[u8; 11]) {
    let mut entry = [0xFF; 32];
    (entry[0], entry[11], entry[12], entry[26], entry[27]) = (0x41, 0x0F, 0, 0, 0);
    entry[13] = short.iter().fold(0u8, |sum, &c| sum.rotate_right(1).wrapping_add(c));
    let units: Vec<u16> = name.encode_utf16().chain([0]).collect();
    for (at, unit) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().zip(units) {
        entry[at..at + 2].copy_from_slice(&unit.to_le_bytes());
    }
    b.entry(dir, b"Al.o.n.g.n.", 0x0F, 0, 0);
    let per = 512 / 32;
    let mut at = 0;
    for index in 0..per * 2 {
        at = b.slot(dir, index);
        if b.v[at..at + 11] == *b"Al.o.n.g.n." {
            break;
        }
    }
    b.v[at..at + 32].copy_from_slice(&entry);
}

#[test]
fn a_long_name_is_a_name_that_is_taken() {
    for name in ["report.txt", "REPORT.TXT", "Report.Txt", "abcdefgh.txt", "plain"] {
        let mut b = base();
        long_entry(&mut b, 3, name, b"REPORT~1TXT");
        b.file(3, b"REPORT~1TXT", b"theirs");
        let mut device = Mem::new(b.finish(), 512);
        let mut volume = Volume::open(&mut device).unwrap();
        for ours in [name, &name.to_ascii_uppercase()] {
            assert_eq!(volume.create(&["DIR", ours], b"ours"), Err(Error::Exists), "{name}");
            assert_eq!(volume.install(&["DIR", ours], b"ours"), Err(Error::Exists), "{name}");
        }
        assert!(device.log.is_empty());
        // Nearly the name is not the name.
        let mut volume = Volume::open(&mut device).unwrap();
        volume.create(&["DIR", "REPOR.TXT"], b"ours").unwrap();
        volume.create(&["DIR", "REPORT.TX"], b"ours").unwrap();
    }
    // A long name that lost its file, whose checksum is another's, names
    // nothing.
    let mut b = base();
    long_entry(&mut b, 3, "report.txt", b"GONE~1  TXT");
    b.file(3, b"REPORT~1TXT", b"theirs");
    Volume::open(Mem::new(b.finish(), 512)).unwrap().create(&["DIR", "REPORT.TXT"], b"ours").unwrap();
}

/// The new file's last cluster, and a directory's new one, hold nothing of
/// what was there before.
#[test]
fn what_a_new_cluster_held_is_gone() {
    let mut b = base();
    b.fill(3, 16);
    let mut v = b.finish();
    let shape = SMALL;
    for cluster in 9..40 {
        v[shape.cluster_at(cluster)..][..512].fill(0xEE);
    }
    let mut device = Mem::new(v, 512);
    Volume::open(&mut device).unwrap().create(&["DIR", "NEW.BIN"], &pattern(5, 700)).unwrap();
    // Clusters 9 and 10 take the file, and 11 the directory.
    assert_eq!(device.bytes[shape.cluster_at(9)..][..700], pattern(5, 700));
    assert!(device.bytes[shape.cluster_at(9) + 700..shape.cluster_at(11)].iter().all(|&byte| byte == 0));
    assert!(device.bytes[shape.cluster_at(11) + 32..][..480].iter().all(|&byte| byte == 0));
}

/// A directory's new cluster is compared too, in a FAT sector of its own.
#[test]
fn the_sector_of_a_directorys_new_cluster_is_compared() {
    let shape = Shape { clusters: 400, ..SMALL };
    for sector in [0, 2] {
        let mut b = Build::new(shape);
        b.fill(2, 16);
        let mut v = b.finish();
        v[512 + 492..512 + 496].copy_from_slice(&300u32.to_le_bytes());
        v[shape.entry_at(1, sector * 128 + 100)] ^= 1;
        let mut device = Mem::new(v, 512);
        // An empty file: nothing but the directory takes a cluster.
        let mut volume = Volume::open(&mut device).unwrap();
        assert_eq!(volume.create(&["NEW.TXT"], b""), Err(Error::FatsDiffer), "sector {sector}");
        assert!(device.log.is_empty());
    }
}
