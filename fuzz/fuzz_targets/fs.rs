//! The file system's open and parse path (docs/filesystem-format.md 11,
//! oracle 4). An input is either bytes for the codecs, or a list of patches
//! to a small pool that is then opened, read from end to end, checked,
//! scrubbed, exported and written to. In this build the store can be told
//! not to compare hashes, so that a patched node reaches the code that
//! reads it; both ways are run. Nothing may panic, run long, or take memory
//! out of proportion; and with hashes compared, whatever is read is right.
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use nacre_fs::device::BLOCK;
use nacre_fs::format::{self, CommitRecord, DATA_FIRST, Geometry, Label, NodeImage, ObjectRecord, Pointer, RootRecord, SLOTS, VolumeRecord};
use nacre_fs::model::observe;
use nacre_fs::{Durability, Error, ExportSink, FormatOptions, Fs, LiveRun, MemDevice, Moving, OpenOptions, Retention, Slice, Stamp, WallClock};

/// The bytes of a root record with anything in them, to the end of the first
/// four entries of its table of parts.
const ROOT_USED: usize = 1280;

struct Base {
    /// Each part's.
    images: Vec<Vec<u8>>,
    /// What is in use, and where its first block lies: the part, and the byte.
    runs: Vec<(LiveRun, usize, usize)>,
    sequence: u64,
    /// Of each part, the newest root's slot, in ring A and in ring B.
    roots: Vec<[usize; 2]>,
    /// What the head reads as.
    tree: std::collections::BTreeMap<String, nacre_fs::model::Entry>,
}

fn bytes(seed: u8, length: usize) -> Vec<u8> {
    (0..length).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

/// A pool of one part, of two, or of two the first of which is half moved off.
fn base(kind: usize) -> &'static Base {
    let two = kind > 0;
    static BASES: [OnceLock<Base>; 3] = [const { OnceLock::new() }; 3];
    BASES[kind].get_or_init(|| {
        let options = FormatOptions {
            pool: *b"nacre fuzz pool!",
            name: "fuzz".into(),
            retention: Retention::DEFAULT,
            stamp: Stamp { boot: [1; 16], monotonic: 1, wall: Some(1) },
        };
        let mut fs = Fs::format(MemDevice::new(if two { 300 } else { 512 }), options).unwrap();
        let root = fs.root();
        for round in 0..4u8 {
            if two && round == 1 {
                fs.set_smallest_part(256);
                fs.join(MemDevice::new(1000), [7; 16]).unwrap();
            }
            let mut t = fs.begin();
            if two && round > 0 {
                // So much that it lies on both.
                let f = fs.create_file(&mut t, &root, &format!("more{round}")).unwrap();
                fs.write(&mut t, &f, 0, &bytes(round, 200_000)).unwrap();
            }
            if round == 0 {
                let d = fs.create_dir(&mut t, &root, "d").unwrap();
                for i in 0..40u8 {
                    let f = fs.create_file(&mut t, &d, &format!("s{i}")).unwrap();
                    fs.write(&mut t, &f, 0, &bytes(i, 900)).unwrap();
                    fs.set_attr(&mut t, &f, "user.a", Some(&bytes(i, 700))).unwrap();
                }
                let f = fs.create_file_with(&mut t, &root, "chunked", 12).unwrap();
                fs.write(&mut t, &f, 0, &bytes(9, 60_000)).unwrap();
                fs.link(&mut t, &f, &d, "alias").unwrap();
            }
            let f = fs.lookup(Some(&mut t), &root, "chunked").unwrap();
            fs.write(&mut t, &f, u64::from(round) * 9000, &bytes(round, 7000)).unwrap();
            fs.commit(t, Durability::Durable).unwrap();
        }
        // By their order: a joining takes a number and makes no commit.
        let commits = fs.commits().unwrap();
        fs.pin("pin", commits[2].sequence).unwrap();
        fs.drop_commit(commits[1].sequence).unwrap();
        fs.checkpoint().unwrap();
        if kind == 2 {
            let first = fs.parts()[0].id;
            fs.separate(&first).unwrap();
            let holds = fs.separation().unwrap().left;
            while fs.separation().unwrap().left > holds / 2 {
                fs.move_some(Slice { blocks: 3, pieces: 3 }).unwrap();
            }
        }
        let sequence = fs.checkpoint().unwrap();
        let report = fs.check().unwrap();
        assert!(report.ok() && (report.moved_blocks > 5) == (kind == 2), "{report:?}");
        let tree = observe(&mut fs, &root).unwrap();
        let runs: Vec<(LiveRun, usize, usize)> = fs
            .live_runs()
            .unwrap()
            .into_iter()
            .map(|mut run| {
                // As far as it lies together, where it was moved in pieces.
                let (part, block, blocks) = fs.places(run.address, run.blocks).unwrap()[0];
                run.bytes = run.bytes.min(blocks * BLOCK as u64);
                (run, part, block as usize * BLOCK)
            })
            .collect();
        let images: Vec<Vec<u8>> = fs.into_devices().into_iter().map(MemDevice::into_image).collect();
        let slots = |image: &Vec<u8>| {
            let geo = Geometry::new((image.len() / BLOCK) as u64).unwrap();
            [0, 1].map(|ring| geo.slot(ring, sequence % SLOTS) as usize * BLOCK)
        };
        assert!(!two || [0, 1].iter().all(|part| runs.iter().any(|run| run.1 == *part)), "nothing lies on one part");
        Base { roots: images.iter().map(slots).collect(), images, runs, sequence, tree }
    })
}

struct Null;

impl ExportSink for Null {
    fn dir(&mut self, _: &str) {}
    fn file(&mut self, _: &str, _: u64) {}
    fn data(&mut self, _: &[u8]) {}
    fn end(&mut self) {}
    fn attr(&mut self, _: &str, _: &str, _: &[u8]) {}
    fn error(&mut self, _: &str, _: Error) {}
}

/// Everything a reader does, then what a writer does.
fn exercise(base: &Base, images: Vec<Vec<u8>>, verify: bool, write: bool, patched: bool) {
    // A writer goes on from an older root too: the point is to reach the
    // code that writes, over damage.
    let options = OpenOptions { read_only: !write, allow_rollback: write, skip_verification_for_fuzzing: !verify, cache_limit: None, search_for_label: write };
    let Ok(mut fs) = Fs::open_parts(images.into_iter().map(MemDevice::from_image).collect(), options) else {
        assert!(patched, "the pool as it was made does not open");
        return;
    };
    let root = fs.root();
    let newest = fs.info().sequence == base.sequence;
    match observe(&mut fs, &root) {
        // With hashes compared, what is read from the newest root is right.
        Ok(tree) if verify && newest => assert!(tree == base.tree),
        _ => {}
    }
    let _ = fs.check();
    let _ = fs.scrub();
    let _ = fs.usage();
    let _ = fs.pins();
    if let Ok(commits) = fs.commits() {
        for commit in commits.iter().take(8) {
            if let Ok(old) = fs.open_at(&root, commit.sequence) {
                let _ = observe(&mut fs, &old);
            }
            let _ = fs.would_free(commit.sequence);
            let _ = fs.diff(commit.sequence, fs.head());
        }
    }
    if let Ok(file) = fs.lookup(None, &root, "chunked") {
        let _ = fs.versions(&file);
    }
    let _ = fs.export(&root, &mut Null);
    if !write {
        return;
    }
    let mut t = fs.begin();
    let _ = fs.lookup(Some(&mut t), &root, "chunked").and_then(|f| {
        fs.write(&mut t, &f, 3000, &bytes(77, 20_000))?;
        fs.truncate(&mut t, &f, 30_000)
    });
    let _ = fs.remove(&mut t, &root, "d/s3");
    let _ = fs.create_file(&mut t, &root, "new").and_then(|f| fs.write(&mut t, &f, 0, &bytes(1, 5000)));
    let _ = fs.rename(&mut t, &root, "chunked", &root, "moved");
    let _ = fs.commit(t, Durability::Durable);
    let _ = fs.unpin("pin");
    let _ = fs.drop_commit(3);
    let _ = fs.apply_retention(WallClock::Confirmed(1 << 40), 50);
    let _ = fs.checkpoint();
    let _ = fs.check();
    fs.set_smallest_part(256);
    let _ = fs.join(MemDevice::new(256), [9; 16]);
    let _ = fs.check();
    // A move goes on over the damage, or begins.
    let first = fs.parts()[0].id;
    let _ = fs.separate(&first);
    for _ in 0..200 {
        match fs.move_some(Slice::default()) {
            Ok(Moving::More) => {}
            Ok(Moving::Unread) => {
                let _ = fs.unread_files();
                let _ = fs.give_up_unread();
                break;
            }
            _ => break,
        }
    }
    let _ = fs.stop_separating();
    let _ = fs.check();
    let _ = Fs::open_parts(fs.into_devices(), options).map(|mut fs| fs.check());
}

/// Bytes straight into the codecs. What decodes, encodes to something that
/// decodes to the same.
fn codecs(data: &[u8]) {
    if let Ok(pointer) = Pointer::decode(data) {
        assert_eq!(Pointer::decode(&pointer.encode()), Ok(pointer));
    }
    if let Ok(label) = Label::decode(data) {
        assert_eq!(Label::decode(&label.encode()), Ok(label));
    }
    for check in [false, true] {
        if let Ok(Some(root)) = RootRecord::decode(data, check) {
            assert_eq!(RootRecord::decode(&root.encode(), true), Ok(Some(root)));
        }
    }
    if let Ok(record) = VolumeRecord::decode(data) {
        assert_eq!(VolumeRecord::decode(&record.encode()), Ok(record));
    }
    if let Ok(record) = CommitRecord::decode(data) {
        assert_eq!(CommitRecord::decode(&record.encode()).as_ref(), Ok(&record));
        let _ = record.id();
    }
    if let Ok(record) = ObjectRecord::decode(data) {
        assert_eq!(ObjectRecord::decode(&record.encode()), Ok(record));
    }
    let _ = format::entry_decode(data);
    if let Ok(text) = core::str::from_utf8(data) {
        let _ = format::name_ok(text);
    }
    if let Ok(node) = NodeImage::decode(data) {
        let again = node.encode().expect("a node that was decoded fits a node");
        assert!(NodeImage::decode(&again).is_ok());
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, mut rest)) = data.split_first() else {
        return;
    };
    if mode & 3 == 0 {
        codecs(rest);
        // And as a node of full size, so that the header's counts are met.
        let mut node = vec![0u8; format::NODE];
        let n = rest.len().min(node.len());
        node[..n].copy_from_slice(&rest[..n]);
        codecs(&node);
        // And as a label and a root record with the right hash.
        for magic in [format::LABEL_MAGIC, *b"PearlRT\0"] {
            let mut block = vec![0u8; BLOCK];
            let n = rest.len().min(4052);
            block[12..12 + n].copy_from_slice(&rest[..n]);
            block[..8].copy_from_slice(&magic);
            block[8..12].copy_from_slice(&format::VERSION.to_le_bytes());
            let hash = nacre_fs::blake3::hash(&block[..4064]);
            block[4064..].copy_from_slice(&hash);
            codecs(&block);
        }
        return;
    }
    // Patches: where (a kind of place, which one, an offset in it), how many
    // bytes, and the bytes.
    let base = base(if mode & 16 == 0 { 0 } else { 1 + usize::from(mode & 3 != 1) });
    let mut images = base.images.clone();
    let parts = images.len();
    let mut patched = false;
    while let [place, which, at_low, at_high, length, tail @ ..] = rest {
        let length = usize::from(*length % 24 + 1).min(tail.len());
        let (bytes, tail) = tail.split_at(length);
        rest = tail;
        let offset = usize::from(*at_low) | usize::from(*at_high) << 8;
        // The part, where a patch is not for a block that an address names.
        let part = usize::from(which >> 1) % parts;
        let (part, start, span) = match place % 8 {
            0 => (part, if which & 1 == 0 { 0 } else { images[part].len() - BLOCK }, 128),
            1 => (part, base.roots[part][usize::from(which & 1)], ROOT_USED),
            2 => {
                // Every copy of the newest root alike.
                let at = offset % ROOT_USED;
                let n = bytes.len().min(ROOT_USED - at);
                for (image, roots) in images.iter_mut().zip(&base.roots) {
                    for root in roots {
                        image[root + at..root + at + n].copy_from_slice(&bytes[..n]);
                    }
                }
                patched = true;
                continue;
            }
            3 => (part, offset % 130 * BLOCK % images[part].len(), BLOCK),
            _ => {
                // A block in use; nodes more often than chunks.
                let nodes = base.runs.iter().filter(|r| r.0.what != "chunk").count();
                let run = if place % 8 < 7 {
                    base.runs.iter().filter(|r| r.0.what != "chunk").nth(usize::from(*which) % nodes)
                } else {
                    base.runs.get(usize::from(*which) % base.runs.len())
                };
                let (run, part, start) = run.unwrap();
                (*part, *start, run.bytes as usize)
            }
        };
        let at = offset % span;
        let n = bytes.len().min(span - at);
        images[part][start + at..start + at + n].copy_from_slice(&bytes[..n]);
        patched = true;
    }
    // In the other order, with a part twice, or without one.
    match mode >> 5 {
        1 => images.reverse(),
        2 => images.push(images[0].clone()),
        3 | 4 if parts > 1 => drop(images.remove(usize::from(mode >> 5 == 4))),
        _ => {}
    }
    patched |= mode >> 5 > 1;
    exercise(base, images, mode & 4 != 0, mode & 8 != 0, patched);
});
