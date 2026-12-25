//! Volumes that lie, and volumes too large to hold.

mod common;

use std::collections::HashMap;

use common::*;
use nacre_fat::{Device, Error, Fault, Volume, MAX_FILE};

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
    assert_eq!(volume.install(&["A.BIN"], b"x"), Err(Error::ReadOnly));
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
}

impl Device for Sparse {
    fn block_bytes(&self) -> usize {
        512
    }
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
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
        let shape = Shape { per_cluster: 64, clusters: 1_953_000, ..SMALL };
        let small = mkfs(Shape { clusters: 100, ..shape });
        let mut boot: [u8; 512] = small[..512].try_into().unwrap();
        boot[32..36].copy_from_slice(&(shape.sectors() as u32).to_le_bytes());
        boot[36..40].copy_from_slice(&(shape.fat_sectors() as u32).to_le_bytes());
        let mut info: [u8; 512] = small[512..1024].try_into().unwrap();
        info[488..492].copy_from_slice(&(shape.clusters as u32 - used).to_le_bytes());
        info[492..496].copy_from_slice(&next.to_le_bytes());
        let mut disk = Sparse { blocks: shape.sectors() as u64, kept: HashMap::from([(0, boot), (1, info)]), read: 0 };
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
