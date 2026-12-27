//! Reading a volume from anywhere (`docs/design-one-kernel.md` 3.4): folders a
//! piece at a time, a file at an offset, and every name FAT allows.

mod common;

use common::{Build, Mem, Shape, SMALL};
use nacre_fat::{Device, Error, Fault, Volume, MAX_FILE, MAX_TRANSFER};

fn open(bytes: Vec<u8>) -> Volume<Mem> {
    Volume::open(Mem::new(bytes, 512)).unwrap()
}

/// Every name of the folder, asked for `most` at a time.
fn names(volume: &mut Volume<Mem>, path: &[&str], most: usize) -> Vec<(String, u32, bool)> {
    let (mut all, mut from) = (Vec::new(), 0);
    loop {
        let piece = volume.list(path, from, most).unwrap();
        assert!(piece.entries.len() <= most.max(1));
        all.extend(piece.entries.iter().map(|e| (String::from_utf8_lossy(e.name()).into_owned(), e.size, e.folder)));
        let Some(next) = piece.next else { return all };
        assert!(next > from, "a piece that does not go on");
        from = next;
    }
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 512) as u8).collect()
}

#[test]
fn a_folder_is_listed_a_piece_at_a_time() {
    let mut b = Build::new(SMALL);
    b.entry(2, b"STICK      ", 0x08, 0, 0);
    let dir = b.dir(2, b"DIR        ");
    b.long_name(dir);
    b.file(dir, b"A       TXT", b"abc");
    b.file(dir, b"GONE    TXT", b"x");
    let sub = b.dir(dir, b"SUB        ");
    // Enough to take the folder over several clusters.
    for n in 0..40 {
        let name = format!("F{n:<7}BIN");
        b.entry(dir, name.as_bytes().try_into().unwrap(), 0x20, 0, 0);
    }
    b.file(sub, b"DEEP    DAT", &[1; 5]);
    // Last: the builder does not clear a freed cluster a folder then takes.
    b.delete(dir, 4);
    let mut volume = open(b.finish());

    assert_eq!(names(&mut volume, &[], 10), [("DIR".into(), 0, true)]);
    let mut want: Vec<(String, u32, bool)> = vec![("A.TXT".into(), 3, false), ("SUB".into(), 0, true)];
    want.extend((0..40).map(|n| (format!("F{n}.BIN"), 0, false)));
    for most in [0, 1, 3, 16, 41, 42, 1000] {
        assert_eq!(names(&mut volume, &["dir"], most), want, "{most}");
    }
    assert_eq!(names(&mut volume, &["DIR", "SUB"], 8), [("DEEP.DAT".into(), 5, false)]);
    // Past the end, and far past it.
    for from in [1000, u32::MAX] {
        let piece = volume.list(&["DIR"], from, 8).unwrap();
        assert!(piece.entries.is_empty() && piece.next.is_none());
    }
    assert_eq!(volume.list(&["NOPE"], 0, 8), Err(Error::NotFound));
    assert_eq!(volume.list(&["DIR", "A.TXT"], 0, 8), Err(Error::NotFound));
    assert_eq!(volume.list(&["D"; 16], 0, 8), Err(Error::Name));
}

#[test]
fn odd_short_names_are_listed_and_found_but_not_made() {
    let mut b = Build::new(SMALL);
    let dir = b.dir(2, b"MY_DIR~1   ");
    b.file(dir, b"MEETIN~1TXT", b"notes");
    b.file(dir, b"A B$%'- @{ ", b"odd");
    b.file(dir, b"\x05\x80      BIN", b"not ascii");
    let mut volume = open(b.finish());
    assert_eq!(volume.read(&["my_dir~1", "meetin~1.txt"], 100).unwrap(), b"notes");
    assert_eq!(volume.read(&["MY_DIR~1", "A B$%'-.@{"], 100).unwrap(), b"odd");
    assert_eq!(volume.size(&["MY_DIR~1", "MEETIN~1.TXT"]), Ok(5));
    let listed = volume.list(&["MY_DIR~1"], 0, 10).unwrap().entries;
    assert_eq!(listed[1].name(), b"A B$%'-.@{");
    assert_eq!(listed[2].name(), b"\xE5\x80.BIN");
    // Not names to ask for.
    for name in ["a*b", "a?b", "a b ", "a:b", "a|b", "a\\b", "a/b", "a\"b", "a\u{7f}", "a\u{1b}[", ""] {
        assert_eq!(volume.size(&[name]), Err(Error::Name), "{name:?}");
    }
    // Names that only a long name could be.
    for name in [" a", "a.b.c", "é", "ninechars", "a.four"] {
        assert_eq!(volume.size(&[name]), Err(Error::NotFound), "{name:?}");
    }
    // New files, and the folders on the way to one, keep the strict rule.
    assert_eq!(volume.create(&["A_B.TXT"], b"x"), Err(Error::Name));
    assert_eq!(volume.create(&["MY_DIR~1", "NEW.TXT"], b"x"), Err(Error::Name));
    assert_eq!(volume.install(&["MY_DIR~1", "NEW.TXT"], b"x"), Err(Error::Name));
    assert!(!nacre_fat::new_name_ok("A_B.TXT"));
}

#[test]
fn an_entry_says_whether_its_name_finds_it() {
    let mut b = Build::new(SMALL);
    let names: [(&[u8; 11], &[u8], bool); 14] = [
        (b"PLAIN   TXT", b"PLAIN.TXT", true),
        (b"MY_A~1     ", b"MY_A~1", true),
        (b"A B     C D", b"A B.C D", true),
        (b"A.B        ", b"A.B", false),
        (b"A.B     TXT", b"A.B.TXT", false),
        (b"A       .B ", b"A..B", false),
        (b"A/B        ", b"A/B", false),
        (b"lower   txt", b"lower.txt", false),
        (b"UPPER   tXT", b"UPPER.tXT", false),
        (b"        TXT", b".TXT", false),
        (b"           ", b"", false),
        (b" LEAD      ", b" LEAD", false),
        (b"\x05BC        ", b"\xE5BC", false),
        (b"CAF\x82       ", b"CAF\x82", false),
    ];
    for (i, (raw, _, _)) in names.iter().enumerate() {
        b.file(2, raw, &vec![b'x'; i + 1]);
    }
    let mut volume = open(b.finish());
    let listed = volume.list(&[], 0, 100).unwrap().entries;
    assert_eq!(listed.len(), names.len());
    for (i, (entry, (_, name, findable))) in listed.iter().zip(names).enumerate() {
        assert_eq!((entry.name(), entry.findable), (name, findable), "{i}");
        let asked = core::str::from_utf8(name).map(|name| volume.open_file(&[name]).map(|file| file.size()));
        if findable {
            assert_eq!(asked, Ok(Ok(entry.size)), "{i}");
        } else {
            // Nothing else here has the name, so it opens nothing.
            assert!(!matches!(asked, Ok(Ok(_))), "{i}");
        }
    }
}

#[test]
fn of_two_equal_entries_the_first_is_opened() {
    let mut b = Build::new(SMALL);
    b.file(2, b"A       BIN", b"first");
    b.file(2, b"A       BIN", b"the second");
    let mut volume = open(b.finish());
    let listed = volume.list(&[], 0, 10).unwrap().entries;
    assert!(listed.iter().all(|entry| entry.findable && entry.name() == b"A.BIN"));
    assert_eq!(volume.read(&["A.BIN"], 100).unwrap(), b"first");
    assert_eq!(volume.open_file(&["A.BIN"]).unwrap().size(), 5);
}

/// A folder of `clusters` one-sector clusters: deleted entries, then one file
/// in the last cluster, after which the chain ends. `apart` leaves a cluster
/// between each two of the folder's.
fn long_folder(clusters: usize, apart: bool) -> Vec<u8> {
    let shape = Shape { clusters: 1300, ..SMALL };
    let mut b = Build::new(shape);
    let dir = b.dir(2, b"DIR        ");
    let step = if apart { 2 } else { 1 };
    let chain: Vec<u32> = (0..clusters as u32).map(|i| if i == 0 { dir } else { dir + i * step }).collect();
    for pair in chain.windows(2) {
        b.set_fat(pair[0], pair[1]);
    }
    b.set_fat(*chain.last().unwrap(), 0x0FFF_FFFF);
    for (n, &cluster) in chain.iter().enumerate() {
        let at = shape.cluster_at(cluster);
        // `.` and `..` stay.
        for slot in (if n == 0 { 2 } else { 0 })..16 {
            b.v[at + slot * 32] = 0xE5;
        }
    }
    let last = shape.cluster_at(*chain.last().unwrap()) + 15 * 32;
    b.v[last..last + 11].copy_from_slice(b"LAST    BIN");
    b.v[last + 11] = 0x20;
    b.finish()
}

#[test]
fn one_list_reads_a_bounded_part_of_a_folder() {
    for apart in [false, true] {
        // Exactly the bound, one sector over it, and several pieces.
        for (clusters, pieces) in [(256, 1), (257, 2), (600, 3)] {
            let bytes = long_folder(clusters, apart);
            let mut device = Mem::new(bytes, 512);
            let mut volume = Volume::open(&mut device).unwrap();
            volume.list(&["DIR"], u32::MAX, 8).unwrap();
            drop(volume);
            let mut from = 0;
            let mut all = Vec::new();
            for piece in 1..=pieces {
                // What opening and the walk cost, without the folder itself.
                let walk = {
                    let before = (device.reads, device.blocks_read);
                    let mut volume = Volume::open(&mut device).unwrap();
                    volume.list(&["DIR"], u32::MAX, 8).unwrap();
                    drop(volume);
                    (device.reads - before.0, device.blocks_read - before.1)
                };
                let before = (device.reads, device.blocks_read);
                let mut volume = Volume::open(&mut device).unwrap();
                let listing = volume.list(&["DIR"], from, 8).unwrap();
                drop(volume);
                let cost = (device.reads - before.0 - walk.0, device.blocks_read - before.1 - walk.1);
                let sectors = (clusters - (piece - 1) * 256).min(256) as u64;
                let reads = if apart { sectors } else { sectors.div_ceil(128) };
                assert_eq!(cost, (reads, sectors), "{apart} {clusters} {piece}");
                all.extend(listing.entries);
                if piece < pieces {
                    assert!(all.is_empty());
                    assert_eq!(listing.next, Some(piece as u32 * 256 * 16), "{apart} {clusters}");
                    from = listing.next.unwrap();
                } else {
                    assert_eq!(listing.next, None);
                }
            }
            assert_eq!(all.iter().map(|e| e.name().to_vec()).collect::<Vec<_>>(), [b"LAST.BIN"]);
        }
    }
}

/// A disk on which no read that takes in the block `bad` succeeds.
struct Bad {
    disk: Mem,
    bad: u64,
    failed: u32,
}

impl Device for Bad {
    fn block_bytes(&self) -> usize {
        self.disk.block_bytes()
    }
    fn blocks(&self) -> u64 {
        self.disk.blocks()
    }
    fn read(&mut self, block: u64, into: &mut [u8]) -> Result<(), Fault> {
        if (block..block + (into.len() / 512) as u64).contains(&self.bad) {
            self.failed += 1;
            return Err(Fault);
        }
        self.disk.read(block, into)
    }
    fn write(&mut self, block: u64, from: &[u8]) -> Result<(), Fault> {
        self.disk.write(block, from)
    }
    fn flush(&mut self) -> Result<(), Fault> {
        self.disk.flush()
    }
}

#[test]
fn a_bad_sector_after_the_end_of_a_folder_loses_nothing() {
    // A folder of eight clusters that lie together: `full` sectors of
    // entries, then the end mark.
    for (full, bad, fine) in [(0, 3, true), (2, 3, true), (2, 7, true), (3, 3, false), (2, 0, false)] {
        let mut b = Build::new(SMALL);
        let dir = b.dir(2, b"DIR        ");
        for i in 1..8 {
            b.set_fat(dir + i - 1, dir + i);
        }
        b.set_fat(dir + 7, 0x0FFF_FFFF);
        // With `.` and `..`, three entries past `full` sectors.
        for n in 0..full * 16 + 1 {
            let name = format!("F{n:<7}BIN");
            b.entry(dir, name.as_bytes().try_into().unwrap(), 0x20, 0, 0);
        }
        let shape = b.shape;
        let block = (shape.cluster_at(dir) / 512) as u64 + bad;
        let mut volume = Volume::open(Bad { disk: Mem::new(b.finish(), 512), bad: block, failed: 0 }).unwrap();
        let listed = volume.list(&["DIR"], 0, 1000).map(|piece| (piece.entries.len(), piece.next));
        let want = if fine { Ok((full * 16 + 1, None)) } else { Err(Error::Device) };
        assert_eq!(listed, want, "{full} {bad}");
    }
}

/// The whole file, `piece` bytes asked at a time from `from` on.
fn read_from(volume: &mut Volume<Mem>, path: &[&str], from: u32, piece: usize) -> Vec<u8> {
    let file = volume.open_file(path).unwrap();
    let (mut out, mut at) = (Vec::new(), from);
    let mut buffer = vec![0; piece];
    loop {
        let n = volume.read_at(&file, at, &mut buffer).unwrap();
        if n == 0 {
            assert!(at >= file.size());
            return out;
        }
        out.extend_from_slice(&buffer[..n]);
        at += n as u32;
    }
}

#[test]
fn a_file_is_read_at_an_offset_in_pieces() {
    for shape in [SMALL, Shape { per_cluster: 4, ..SMALL }, Shape { sector: 4096, clusters: 60, ..SMALL }] {
        let data = content(shape.cluster_bytes() * 9 + 77);
        let mut b = Build::new(shape);
        // The file's clusters lie in two runs, the second before the first.
        b.file(2, b"HOLE    BIN", &vec![0; shape.cluster_bytes() * 3]);
        b.file(2, b"A       BIN", &data[..shape.cluster_bytes() * 4]);
        b.delete(2, 0);
        let first = b.file(2, b"EMPTY   BIN", b"");
        assert_eq!(first, 0);
        let mut chain = b.chain(5 + 1);
        chain.truncate(4);
        let tail = b.file(2, b"T       BIN", &data[shape.cluster_bytes() * 4..]);
        b.set_fat(*b.chain(chain[0]).last().unwrap(), tail);
        let at = b.slot(2, 1) + 28;
        b.v[at..at + 4].copy_from_slice(&(data.len() as u32).to_le_bytes());
        let block = shape.sector;
        let mut volume = Volume::open(Mem::new(b.finish(), block)).unwrap();
        for from in [0, 1, 511, 512, 513, shape.cluster_bytes() as u32 * 4 - 1, data.len() as u32 - 1, data.len() as u32] {
            for piece in [1, 100, 512, 4096, MAX_TRANSFER, MAX_TRANSFER + 4096] {
                if piece == 1 && from < data.len() as u32 - 1 {
                    continue;
                }
                assert_eq!(read_from(&mut volume, &["A.BIN"], from, piece), data[from as usize..], "{from} {piece}");
            }
        }
        assert_eq!(read_from(&mut volume, &["EMPTY.BIN"], 0, 512), b"");
        let file = volume.open_file(&["A.BIN"]).unwrap();
        assert_eq!(volume.read_at(&file, u32::MAX, &mut [0; 8]), Ok(0));
        assert_eq!(volume.read_at(&file, 0, &mut []), Ok(0));
    }
}

#[test]
fn a_read_at_an_offset_asks_the_device_once() {
    let mut b = Build::new(Shape { clusters: 400, ..SMALL });
    let data = content(MAX_TRANSFER + 3000);
    b.file(2, b"A       BIN", &data);
    let bytes = b.finish();
    let file = open(bytes.clone()).open_file(&["A.BIN"]).unwrap();
    for (offset, asked, got, blocks) in
        [(0, MAX_TRANSFER, MAX_TRANSFER, 128), (1, MAX_TRANSFER, MAX_TRANSFER - 1, 128), (512, 4096, 4096, 8), (700, 10, 10, 1)]
    {
        let mut device = Mem::new(bytes.clone(), 512);
        let mut volume = Volume::open(&mut device).unwrap();
        // Opening reads too: only what `read_at` asks for is counted.
        let mut buffer = vec![0; asked];
        volume.read_at(&file, offset, &mut []).unwrap();
        drop(volume);
        let opening = (device.reads, device.blocks_read);
        let mut volume = Volume::open(&mut device).unwrap();
        assert_eq!(volume.read_at(&file, offset, &mut buffer), Ok(got));
        drop(volume);
        let cost = (device.reads - 2 * opening.0, device.blocks_read - 2 * opening.1);
        assert_eq!(cost, (1, blocks), "{offset} {asked}");
        assert_eq!(buffer[..got], data[offset as usize..offset as usize + got]);
    }
}

#[test]
fn a_broken_file_is_refused_when_it_is_opened() {
    let cluster = SMALL.cluster_bytes();
    let base = |size: u32, fat: &dyn Fn(&mut Build, u32)| {
        let mut b = Build::new(SMALL);
        let first = b.file(2, b"A       BIN", &content(cluster * 3));
        let at = b.slot(2, 0) + 28;
        b.v[at..at + 4].copy_from_slice(&size.to_le_bytes());
        fat(&mut b, first);
        open(b.finish()).open_file(&["A.BIN"]).map(|file| file.size())
    };
    let three = cluster as u32 * 3;
    assert_eq!(base(three, &|_, _| {}), Ok(three));
    // Too short, too long, a loop, a free cluster, out of the volume.
    assert_eq!(base(three + 1, &|_, _| {}), Err(Error::Chain));
    assert_eq!(base(three - cluster as u32, &|_, _| {}), Err(Error::Chain));
    assert_eq!(base(three, &|b, first| b.set_fat(first + 1, first)), Err(Error::Chain));
    assert_eq!(base(three, &|b, first| b.set_fat(first + 1, 0)), Err(Error::Chain));
    assert_eq!(base(three, &|b, first| b.set_fat(first + 1, 5000)), Err(Error::Chain));
    assert_eq!(base(MAX_FILE as u32 + 1, &|_, _| {}), Err(Error::TooLarge));
    assert_eq!(base(u32::MAX, &|_, _| {}), Err(Error::TooLarge));
}
