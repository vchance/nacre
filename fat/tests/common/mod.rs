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

/// A disk with an MBR; each part is `(type, first block, blocks, contents)`.
pub fn mbr(blocks: usize, parts: &[(u8, usize, usize, &[u8])]) -> Vec<u8> {
    let put32 = |v: &mut [u8], at: usize, value: u32| v[at..at + 4].copy_from_slice(&value.to_le_bytes());
    let mut disk = vec![0u8; blocks * 512];
    disk[510] = 0x55;
    disk[511] = 0xAA;
    for (i, &(kind, start, length, contents)) in parts.iter().enumerate() {
        let at = 446 + i * 16;
        disk[at + 4] = kind;
        put32(&mut disk, at + 8, start as u32);
        put32(&mut disk, at + 12, length as u32);
        if let Some(room) = disk.get_mut(start * 512..start * 512 + contents.len()) {
            room.copy_from_slice(contents);
        }
    }
    disk
}

/// A disk with a GPT of one partition at block 40.
pub fn gpt(contents: &[u8], attributes: u64) -> Vec<u8> {
    gpt_named(contents, attributes, "")
}

/// The same, with a name. Its type GUID is all 7s, its own all 8s.
pub fn gpt_named(contents: &[u8], attributes: u64, name: &str) -> Vec<u8> {
    let put32 = |v: &mut [u8], at: usize, value: u32| v[at..at + 4].copy_from_slice(&value.to_le_bytes());
    let put64 = |v: &mut [u8], at: usize, value: u64| v[at..at + 8].copy_from_slice(&value.to_le_bytes());
    let count = contents.len() / 512;
    let blocks = 40 + count + 40;
    let mut disk = mbr(blocks, &[(0xEE, 1, blocks - 1, &[])]);
    disk[40 * 512..(40 + count) * 512].copy_from_slice(contents);
    let mut table = vec![0u8; 128 * 128];
    table[..16].fill(7);
    table[16..32].fill(8);
    put64(&mut table, 32, 40);
    put64(&mut table, 40, 40 + count as u64 - 1);
    put64(&mut table, 48, attributes);
    for (i, unit) in name.encode_utf16().take(36).enumerate() {
        table[56 + 2 * i..58 + 2 * i].copy_from_slice(&unit.to_le_bytes());
    }
    for (mine, other, entries) in [(1, blocks - 1, 2), (blocks - 1, 1, blocks - 33)] {
        let mut header = vec![0u8; 512];
        header[..8].copy_from_slice(b"EFI PART");
        put32(&mut header, 8, 0x0001_0000);
        put32(&mut header, 12, 92);
        put64(&mut header, 24, mine as u64);
        put64(&mut header, 32, other as u64);
        put64(&mut header, 40, 34);
        put64(&mut header, 48, blocks as u64 - 34);
        put64(&mut header, 72, entries as u64);
        put32(&mut header, 80, 128);
        put32(&mut header, 84, 128);
        put32(&mut header, 88, nacre_gpt::crc32(&table));
        let crc = nacre_gpt::crc32(&header[..92]);
        put32(&mut header, 16, crc);
        disk[mine * 512..(mine + 1) * 512].copy_from_slice(&header);
        disk[entries * 512..entries * 512 + table.len()].copy_from_slice(&table);
    }
    disk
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
        if name[0] != b'.' {
            // Case flags, times and dates, as another system leaves them.
            for i in (12..20).chain(22..26) {
                self.v[at + i] = 0x40 + i as u8;
            }
        }
        put16(&mut self.v, at + 20, (first >> 16) as u16);
        put16(&mut self.v, at + 26, first as u16);
        put32(&mut self.v, at + 28, size);
    }

    /// The entries of the long name `long`, for the short entry `short` that
    /// the caller adds next.
    pub fn named(&mut self, start: u32, long: &str, short: &[u8; 11]) {
        let units: Vec<u16> = long.encode_utf16().collect();
        for part in parts(&units, short) {
            let index = self.end_of(start);
            let at = self.slot(start, index);
            self.v[at..at + 32].copy_from_slice(&part);
        }
    }

    /// Part of a long name, before the entry it belongs to.
    pub fn long_name(&mut self, start: u32) {
        self.entry(start, b"Al.o.n.g.n.", 0x0F, 0, u32::MAX);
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
            // What an earlier file left after the end of this one.
            self.v[at..at + self.shape.cluster_bytes()].fill(0xA5);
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

    /// Makes FSInfo say what the FAT says, and sets the four bits of each
    /// entry that nobody may change.
    pub fn finish(mut self) -> Vec<u8> {
        for copy in 0..self.shape.fats {
            for cluster in 2..self.shape.clusters as u32 + 2 {
                let at = self.shape.entry_at(copy, cluster) + 3;
                self.v[at] |= (cluster as u8).wrapping_mul(37) & 0xF0;
            }
        }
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
    let lost = (2..clusters + 2).filter(|&c| !matches!(fat(used, c), 0 | 0x0FFF_FFF7) && !claimed.contains(&c)).count();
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

const CLEAN_BIT: u32 = 0x0800_0000;

fn short(component: &str) -> [u8; 11] {
    let (base, ext) = component.split_once('.').unwrap_or((component, ""));
    let mut out = [b' '; 11];
    out[..base.len()].copy_from_slice(base.to_ascii_uppercase().as_bytes());
    out[8..8 + ext.len()].copy_from_slice(ext.to_ascii_uppercase().as_bytes());
    out
}

/// Holds `now` to `base`, a sound volume, after a change of the file at
/// `path` or part of one: every byte that belongs to something else is as it
/// was. That is the reserved area but FSInfo's two words; the four high bits
/// of every FAT entry; every entry that was in use, bad clusters among them,
/// but those of the old file and the link from a directory's last cluster; the
/// data of every such cluster, to its end; and every slot of every directory,
/// long names among them, but the file's own, which keeps all but its cluster,
/// size and archive bit.
pub fn strict(base: &[u8], now: &[u8], path: &[&str], what: &str) {
    let sector = get16(base, 11) as usize;
    let per = base[13] as usize;
    let reserved = get16(base, 14) as usize;
    let fats = base[16] as usize;
    let fat_sectors = get32(base, 36) as usize;
    let flags = get16(base, 40);
    let used = if flags & 0x80 != 0 { (flags & 15) as usize } else { 0 };
    let info = get16(base, 48) as usize;
    let data = reserved + fats * fat_sectors;
    let clusters = ((get32(base, 32) as usize - data) / per) as u32;
    let word = |v: &[u8], copy: usize, c: u32| get32(v, (reserved + copy * fat_sectors) * sector + c as usize * 4);
    let next = |c: u32| word(base, used, c) & EOC;
    let at = |c: u32| (data + (c as usize - 2) * per) * sector;
    let chain = |mut c: u32| {
        let mut out = Vec::new();
        while c >= 2 && c < clusters + 2 {
            out.push(c);
            c = next(c);
        }
        out
    };

    let mut head = [base[..reserved * sector].to_vec(), now[..reserved * sector].to_vec()];
    if info != 0 {
        for head in &mut head {
            head[info * sector + 488..info * sector + 496].fill(0);
        }
    }
    assert!(head[0] == head[1], "{what}: the reserved area");

    // The directory the file is in, and the clusters of the file as it was.
    let mut parent = get32(base, 44);
    let slots = |dir: u32| -> Vec<usize> {
        chain(dir).iter().flat_map(|&c| (0..per * sector / 32).map(move |i| (c, i))).map(|(c, i)| at(c) + i * 32).collect()
    };
    let file = |p: usize, name: &[u8; 11]| base[p] != 0xE5 && base[p + 11] & 0x08 == 0 && &base[p..p + 11] == name;
    for component in &path[..path.len() - 1] {
        let name = short(component);
        let p = slots(parent).into_iter().take_while(|&p| base[p] != 0).find(|&p| file(p, &name)).unwrap();
        parent = u32::from(get16(base, p + 20)) << 16 | u32::from(get16(base, p + 26));
    }
    let name = short(path[path.len() - 1]);
    let target = slots(parent).into_iter().take_while(|&p| base[p] != 0).find(|&p| file(p, &name));
    let old = target.map_or(Vec::new(), |p| chain(u32::from(get16(base, p + 20)) << 16 | u32::from(get16(base, p + 26))));
    let directory = chain(parent);

    for copy in 0..fats {
        let in_use = flags & 0x80 == 0 || copy == used;
        for c in 0..clusters + 2 {
            let (was, is) = (word(base, copy, c), word(now, copy, c));
            if !in_use {
                assert_eq!(was, is, "{what}: entry {c} of copy {copy}, which is not in use");
                continue;
            }
            assert_eq!(was >> 28, is >> 28, "{what}: the high bits of entry {c} in copy {copy}");
            if c == 1 {
                assert_eq!((was ^ is) & !CLEAN_BIT, 0, "{what}: entry 1");
                continue;
            }
            let links = Some(&c) == directory.last() && is & EOC < 0x0FFF_FFF8 && is & EOC >= 2;
            if was & EOC != 0 && !old.contains(&c) && !links {
                assert_eq!(was, is, "{what}: entry {c} of copy {copy}");
            }
        }
    }
    for c in 2..clusters + 2 {
        if next(c) != 0 && !old.contains(&c) && !directory.contains(&c) {
            assert!(base[at(c)..at(c) + per * sector] == now[at(c)..at(c) + per * sector], "{what}: cluster {c}");
        }
    }

    let mut dirs = vec![get32(base, 44)];
    while let Some(dir) = dirs.pop() {
        for p in slots(dir) {
            let was = &base[p..p + 32];
            if was[0] == 0 {
                break;
            }
            if was[0] == 0xE5 {
                continue;
            }
            let is = &now[p..p + 32];
            if Some(p) == target {
                assert_eq!(is[11], was[11] | 0x20, "{what}: the file's attributes");
                assert!(is[..11] == was[..11] && is[12..20] == was[12..20] && is[22..26] == was[22..26], "{what}: the file's entry");
                continue;
            }
            assert_eq!(was, is, "{what}: a slot of another");
            if was[11] & 0x08 == 0 && was[11] & 0x10 != 0 && was[0] != b'.' {
                dirs.push(u32::from(get16(base, p + 20)) << 16 | u32::from(get16(base, p + 26)));
            }
        }
    }
}

/// Where an entry's units are.
pub const AT: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];

fn name_checksum(short: &[u8; 11]) -> u8 {
    short.iter().fold(0, |sum: u8, &byte| sum.rotate_right(1).wrapping_add(byte))
}

/// The entries of the long name `units` before the short name `short`, as
/// Windows lays them out.
pub fn parts(units: &[u16], short: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut padded = units.to_vec();
    if padded.len() % 13 != 0 {
        padded.push(0);
        padded.resize(padded.len().next_multiple_of(13), 0xFFFF);
    }
    let count = padded.len() / 13;
    (1..=count)
        .rev()
        .map(|number| {
            let mut entry = [0; 32];
            entry[0] = number as u8 | if number == count { 0x40 } else { 0 };
            (entry[11], entry[13]) = (0x0F, name_checksum(short));
            for (&at, unit) in AT.iter().zip(&padded[(number - 1) * 13..]) {
                entry[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
            entry
        })
        .collect()
}

/// A GPT disk of `blocks` blocks with these partitions: type GUID, first block, blocks, contents (copied to the start).
pub fn gpt_parts(blocks: usize, parts: &[([u8; 16], usize, usize, &[u8])]) -> Vec<u8> {
    let put32 = |v: &mut [u8], at: usize, value: u32| v[at..at + 4].copy_from_slice(&value.to_le_bytes());
    let put64 = |v: &mut [u8], at: usize, value: u64| v[at..at + 8].copy_from_slice(&value.to_le_bytes());
    let mut disk = mbr(blocks, &[(0xEE, 1, blocks - 1, &[])]);
    let mut table = vec![0u8; 128 * 128];
    for (n, (kind, start, count, contents)) in parts.iter().enumerate() {
        disk[start * 512..start * 512 + contents.len()].copy_from_slice(contents);
        let entry = &mut table[n * 128..(n + 1) * 128];
        entry[..16].copy_from_slice(kind);
        entry[16..32].fill(n as u8 + 1);
        entry[32..40].copy_from_slice(&(*start as u64).to_le_bytes());
        entry[40..48].copy_from_slice(&((start + count - 1) as u64).to_le_bytes());
    }
    for (mine, other, entries) in [(1, blocks - 1, 2), (blocks - 1, 1, blocks - 33)] {
        let mut header = vec![0u8; 512];
        header[..8].copy_from_slice(b"EFI PART");
        put32(&mut header, 8, 0x0001_0000);
        put32(&mut header, 12, 92);
        put64(&mut header, 24, mine as u64);
        put64(&mut header, 32, other as u64);
        put64(&mut header, 40, 34);
        put64(&mut header, 48, blocks as u64 - 34);
        put64(&mut header, 72, entries as u64);
        put32(&mut header, 80, 128);
        put32(&mut header, 84, 128);
        put32(&mut header, 88, nacre_gpt::crc32(&table));
        let crc = nacre_gpt::crc32(&header[..92]);
        put32(&mut header, 16, crc);
        disk[mine * 512..(mine + 1) * 512].copy_from_slice(&header);
        disk[entries * 512..entries * 512 + table.len()].copy_from_slice(&table);
    }
    disk
}
