//! Volumes built by hand, a device that remembers what was written, and a
//! checker that reads an image its own way, sharing no code with the crate.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use nacre_fat::{Device, Fault, MAX_TRANSFER};

/// What was asked of a device, a block at a time.
#[derive(Clone)]
pub enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

pub struct Mem {
    pub bytes: Vec<u8>,
    pub block: usize,
    pub log: Vec<Op>,
    pub reads: u64,
    pub blocks_read: u64,
    /// Writes outside these blocks fail the test.
    pub window: std::ops::Range<u64>,
    /// Operations (writes and flushes) after which every one fails.
    pub fail_after: Option<usize>,
}

impl Mem {
    pub fn new(bytes: Vec<u8>, block: usize) -> Mem {
        let blocks = (bytes.len() / block) as u64;
        Mem { bytes, block, log: Vec::new(), reads: 0, blocks_read: 0, window: 0..blocks, fail_after: None }
    }

    fn dead(&mut self) -> bool {
        match &mut self.fail_after {
            Some(0) => true,
            Some(left) => {
                *left -= 1;
                false
            }
            None => false,
        }
    }
}

impl Device for Mem {
    fn block_bytes(&self) -> usize {
        self.block
    }
    fn blocks(&self) -> u64 {
        (self.bytes.len() / self.block) as u64
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        assert!(into.len().is_multiple_of(self.block) && !into.is_empty() && into.len() <= MAX_TRANSFER);
        self.reads += 1;
        self.blocks_read += (into.len() / self.block) as u64;
        let at = block as usize * self.block;
        into.copy_from_slice(self.bytes.get(at..at + into.len()).ok_or(Fault)?);
        Ok(())
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        assert!(from.len().is_multiple_of(self.block) && !from.is_empty() && from.len() <= MAX_TRANSFER);
        let count = (from.len() / self.block) as u64;
        assert!(
            block >= self.window.start && block + count <= self.window.end,
            "a write of blocks {block}+{count} outside {:?}",
            self.window
        );
        if self.dead() {
            return Err(Fault);
        }
        for (n, part) in from.chunks(self.block).enumerate() {
            let at = (block as usize + n) * self.block;
            self.bytes[at..at + self.block].copy_from_slice(part);
            self.log.push(Op::Write(block + n as u64, part.to_vec()));
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Fault> {
        if self.dead() {
            return Err(Fault);
        }
        self.log.push(Op::Flush);
        Ok(())
    }
}

/// The shape of a volume.
#[derive(Clone, Copy)]
pub struct Shape {
    pub sector: usize,
    pub per_cluster: usize,
    pub fats: usize,
    pub clusters: usize,
    pub info: bool,
    /// Only this FAT copy is in use.
    pub only: Option<usize>,
}

pub const SMALL: Shape = Shape { sector: 512, per_cluster: 1, fats: 2, clusters: 200, info: true, only: None };

pub const RESERVED: usize = 32;
const EOC: u32 = 0x0FFF_FFFF;

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn get16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}
fn get32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

impl Shape {
    pub fn fat_sectors(&self) -> usize {
        ((self.clusters + 2) * 4).div_ceil(self.sector)
    }
    pub fn data_sector(&self) -> usize {
        RESERVED + self.fats * self.fat_sectors()
    }
    pub fn sectors(&self) -> usize {
        self.data_sector() + self.clusters * self.per_cluster
    }
    pub fn cluster_bytes(&self) -> usize {
        self.sector * self.per_cluster
    }
    pub fn cluster_at(&self, cluster: u32) -> usize {
        (self.data_sector() + (cluster as usize - 2) * self.per_cluster) * self.sector
    }
    pub fn entry_at(&self, copy: usize, cluster: u32) -> usize {
        (RESERVED + copy * self.fat_sectors()) * self.sector + cluster as usize * 4
    }
}

/// An empty volume of `shape`, its root in cluster 2.
pub fn mkfs(shape: Shape) -> Vec<u8> {
    let mut v = vec![0u8; shape.sectors() * shape.sector];
    v[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    v[3..11].copy_from_slice(b"NACRE   ");
    put16(&mut v, 11, shape.sector as u16);
    v[13] = shape.per_cluster as u8;
    put16(&mut v, 14, RESERVED as u16);
    v[16] = shape.fats as u8;
    v[21] = 0xF8;
    put32(&mut v, 32, shape.sectors() as u32);
    put32(&mut v, 36, shape.fat_sectors() as u32);
    put16(&mut v, 40, shape.only.map_or(0, |copy| 0x80 | copy as u16));
    put32(&mut v, 44, 2);
    put16(&mut v, 48, if shape.info { 1 } else { 0 });
    put16(&mut v, 50, 6);
    v[82..90].copy_from_slice(b"FAT32   ");
    v[510] = 0x55;
    v[511] = 0xAA;
    let boot = v[..shape.sector].to_vec();
    v[6 * shape.sector..7 * shape.sector].copy_from_slice(&boot);
    for copy in 0..shape.fats {
        for (cluster, value) in [(0, 0x0FFF_FFF8), (1, EOC), (2, EOC)] {
            put32(&mut v, shape.entry_at(copy, cluster), value);
        }
    }
    if shape.info {
        let at = shape.sector;
        put32(&mut v, at, 0x4161_5252);
        put32(&mut v, at + 484, 0x6141_7272);
        put32(&mut v, at + 488, shape.clusters as u32 - 1);
        put32(&mut v, at + 492, 2);
        put32(&mut v, at + 508, 0xAA55_0000);
    }
    v
}

/// Builds a volume's files and directories by hand.
pub struct Build {
    pub shape: Shape,
    pub v: Vec<u8>,
}

impl Build {
    pub fn new(shape: Shape) -> Build {
        Build { shape, v: mkfs(shape) }
    }

    fn read_fat(&self, cluster: u32) -> u32 {
        get32(&self.v, self.shape.entry_at(self.shape.only.unwrap_or(0), cluster)) & EOC
    }

    pub fn set_fat(&mut self, cluster: u32, value: u32) {
        for copy in 0..self.shape.fats {
            put32(&mut self.v, self.shape.entry_at(copy, cluster), value);
        }
    }

    fn take(&mut self) -> u32 {
        let cluster = (2..self.shape.clusters as u32 + 2).find(|&c| self.read_fat(c) == 0).expect("the image is full");
        self.set_fat(cluster, EOC);
        cluster
    }

    pub fn chain(&self, mut cluster: u32) -> Vec<u32> {
        let mut out = vec![cluster];
        while self.read_fat(cluster) < 0x0FFF_FFF8 {
            cluster = self.read_fat(cluster);
            out.push(cluster);
        }
        out
    }

    /// Where slot `index` of the directory at `start` is, growing it.
    pub fn slot(&mut self, start: u32, index: usize) -> usize {
        let per = self.shape.cluster_bytes() / 32;
        let mut chain = self.chain(start);
        while chain.len() <= index / per {
            let new = self.take();
            self.set_fat(*chain.last().unwrap(), new);
            chain.push(new);
        }
        self.shape.cluster_at(chain[index / per]) + (index % per) * 32
    }

    fn end_of(&mut self, start: u32) -> usize {
        let per = self.shape.cluster_bytes() / 32;
        let chain = self.chain(start);
        for index in 0..chain.len() * per {
            let at = self.slot(start, index);
            if self.v[at] == 0 {
                return index;
            }
        }
        chain.len() * per
    }

    /// Adds an entry at the end of the directory at `start`.
    pub fn entry(&mut self, start: u32, name: &[u8; 11], attr: u8, first: u32, size: u32) {
        let index = self.end_of(start);
        let at = self.slot(start, index);
        self.v[at..at + 11].copy_from_slice(name);
        self.v[at + 11] = attr;
        put16(&mut self.v, at + 20, (first >> 16) as u16);
        put16(&mut self.v, at + 26, first as u16);
        put32(&mut self.v, at + 28, size);
    }

    pub fn dir(&mut self, parent: u32, name: &[u8; 11]) -> u32 {
        let new = self.take();
        let up = if parent == 2 { 0 } else { parent };
        self.entry(parent, name, 0x10, new, 0);
        self.entry(new, b".          ", 0x10, new, 0);
        self.entry(new, b"..         ", 0x10, up, 0);
        new
    }

    pub fn file(&mut self, parent: u32, name: &[u8; 11], data: &[u8]) -> u32 {
        let mut first = 0;
        let mut last = 0;
        for part in data.chunks(self.shape.cluster_bytes()) {
            let cluster = self.take();
            if first == 0 {
                first = cluster;
            } else {
                self.set_fat(last, cluster);
            }
            last = cluster;
            let at = self.shape.cluster_at(cluster);
            self.v[at..at + part.len()].copy_from_slice(part);
        }
        self.entry(parent, name, 0x20, first, data.len() as u32);
        first
    }

    /// Deletes the file in slot `index` of the directory at `start`.
    pub fn delete(&mut self, start: u32, index: usize) {
        let at = self.slot(start, index);
        self.v[at] = 0xE5;
        let first = u32::from(get16(&self.v, at + 26));
        if first != 0 {
            for cluster in self.chain(first) {
                self.set_fat(cluster, 0);
            }
        }
    }

    /// Fills slots of the directory with empty files up to `index`.
    pub fn fill(&mut self, start: u32, upto: usize) {
        let mut n = 0;
        while self.end_of(start) < upto {
            let name = format!("F{n:<7}BIN");
            self.entry(start, name.as_bytes().try_into().unwrap(), 0x20, 0, 0);
            n += 1;
        }
    }

    /// Makes FSInfo say what the FAT says.
    pub fn finish(mut self) -> Vec<u8> {
        if self.shape.info {
            let free = (2..self.shape.clusters as u32 + 2).filter(|&c| self.read_fat(c) == 0).count();
            let at = self.shape.sector + 488;
            put32(&mut self.v, at, free as u32);
        }
        self.v
    }
}

/// What an image holds, read independently of the crate.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// Files by path; directories end in `/` and are empty.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Clusters marked used that nothing holds.
    pub lost: usize,
    pub copies_differ: bool,
    pub clean: bool,
    pub info_free: Option<u32>,
    pub free: u32,
}

/// Reads the volume at the start of `v`. An error is damage that no order of
/// writes is allowed to leave: a broken or shared chain, or a wrong size.
pub fn check(v: &[u8]) -> Result<Report, String> {
    let sector = get16(v, 11) as usize;
    let per = v[13] as usize;
    let reserved = get16(v, 14) as usize;
    let fats = v[16] as usize;
    let fat_sectors = get32(v, 36) as usize;
    let flags = get16(v, 40);
    let data = reserved + fats * fat_sectors;
    let clusters = ((get32(v, 32) as usize - data) / per) as u32;
    let used = if flags & 0x80 != 0 { (flags & 15) as usize } else { 0 };
    let fat = |copy: usize, c: u32| get32(v, (reserved + copy * fat_sectors) * sector + c as usize * 4) & EOC;
    let mut claimed = BTreeSet::new();
    let mut chain = |start: u32, what: &str| -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut c = start;
        loop {
            if c < 2 || c >= clusters + 2 {
                return Err(format!("{what}: cluster {c} is outside"));
            }
            if !claimed.insert(c) {
                return Err(format!("{what}: cluster {c} is used twice"));
            }
            let at = (data + (c as usize - 2) * per) * sector;
            out.extend_from_slice(&v[at..at + per * sector]);
            c = fat(used, c);
            if c >= 0x0FFF_FFF8 {
                return Ok(out);
            }
        }
    };
    let mut files = BTreeMap::new();
    let mut dirs = vec![(String::new(), get32(v, 44))];
    while let Some((path, start)) = dirs.pop() {
        let bytes = chain(start, &path)?;
        for entry in bytes.chunks(32) {
            if entry[0] == 0 {
                break;
            }
            if entry[0] == 0xE5 || entry[11] & 0x08 != 0 || entry[0] == b'.' {
                continue;
            }
            let name = format!("{path}/{}", String::from_utf8_lossy(&entry[..11]));
            let first = u32::from(get16(entry, 20)) << 16 | u32::from(get16(entry, 26));
            let size = get32(entry, 28) as usize;
            let previous = if entry[11] & 0x10 != 0 {
                files.insert(format!("{name}/"), Vec::new());
                dirs.push((name.clone(), first));
                None
            } else if size == 0 && first == 0 {
                files.insert(name.clone(), Vec::new())
            } else {
                let mut content = chain(first, &name)?;
                if content.len() != size.div_ceil(per * sector) * per * sector {
                    return Err(format!("{name}: {size} bytes in {} of chain", content.len()));
                }
                content.truncate(size);
                files.insert(name.clone(), content)
            };
            if previous.is_some() {
                return Err(format!("{name}: twice in its directory"));
            }
        }
    }
    let lost = (2..clusters + 2).filter(|&c| fat(used, c) != 0 && !claimed.contains(&c)).count();
    let free = (2..clusters + 2).filter(|&c| fat(used, c) == 0).count() as u32;
    let copies_differ = flags & 0x80 == 0
        && (1..fats).any(|copy| (2..clusters + 2).any(|c| fat(copy, c) != fat(0, c)));
    let info = get16(v, 48) as usize;
    let info_free = (info != 0).then(|| get32(v, info * sector + 488));
    Ok(Report { files, lost, copies_differ, clean: fat(used, 1) & 0x0800_0000 != 0, info_free, free })
}

/// A checked image with nothing at all wrong.
pub fn sound(v: &[u8]) -> Report {
    let report = check(v).unwrap();
    assert_eq!(report.lost, 0, "lost clusters");
    assert!(!report.copies_differ, "the FAT copies differ");
    if let Some(free) = report.info_free {
        assert!(free == u32::MAX || free == report.free, "FSInfo says {free} free of {}", report.free);
    }
    report
}

pub fn pattern(seed: u8, length: usize) -> Vec<u8> {
    (0..length).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1).collect()
}

pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
