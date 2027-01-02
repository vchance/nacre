//! Damage (`docs/filesystem-format.md` 11, oracle 4): bits flipped, ranges
//! zeroed, noise and blocks put in the wrong place, in every kind of block
//! the pool keeps. Nothing may panic or loop; what is read is either what
//! the model says or an error; and the scrub names the damaged block.

mod common;

use std::collections::BTreeMap;

use common::world::{End, Step, World};
use common::{fresh, pattern, same, sound};
use nacre_fs::device::BLOCK;
use nacre_fs::format::{DATA_FIRST, Geometry, RootRecord, SLOTS, UNIT};
use nacre_fs::model::{Model, Op, observe, tree_of};
use nacre_fs::*;

const BLOCKS: u64 = 3072;

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A pool with a volume tree and a pool tree of more than one level, files
/// of every form, a dead list, a pin, and blocks that were freed and written
/// again; and the model at every checkpoint, by sequence number.
fn built() -> (Vec<u8>, BTreeMap<u64, Model>) {
    let mut world = World::new(fresh(BLOCKS));
    let durable = |ops| Step::Txn(ops, End::Durable);
    let mut steps = Vec::new();
    let mut ops = vec![
        Op::Mkdir { dir: String::new(), name: "d".into() },
        Op::CreateFile { dir: String::new(), name: "big".into(), shift: 12 },
        Op::Write { path: "big".into(), offset: 0, data: pattern(1, 320 * 4096) },
        Op::CreateFile { dir: "d".into(), name: "wide".into(), shift: 17 },
        Op::Write { path: "d/wide".into(), offset: 0, data: pattern(2, 300_000) },
    ];
    for i in 0..160u64 {
        let name = format!("s{i}");
        ops.push(Op::CreateFile { dir: "d".into(), name: name.clone(), shift: 12 });
        ops.push(Op::Write { path: format!("d/{name}"), offset: 0, data: pattern(100 + i, 600 + (i as usize * 13) % 1400) });
        if i % 4 == 0 {
            ops.push(Op::SetAttr { path: format!("d/{name}"), name: "user.note".into(), value: Some(pattern(i, 900)) });
        }
    }
    steps.push(durable(ops));
    for round in 0..7u64 {
        // Every other chunk of the big file, each a write of its own: a
        // dead list and a free table of many items.
        let mut ops: Vec<Op> = (0..320u64)
            .filter(|c| c % 2 == round % 2)
            .map(|c| Op::Write { path: "big".into(), offset: c * 4096, data: pattern(round * 1000 + c, 4096) })
            .collect();
        ops.push(Op::Write { path: format!("d/s{round}"), offset: 0, data: pattern(round, 5000) });
        steps.push(durable(ops));
        match round {
            1 => steps.push(Step::Pin(0, 1)),
            2..=5 => steps.push(Step::Drop(2)),
            _ => {}
        }
    }
    steps.push(Step::Checkpoint);
    for step in &steps {
        world.run(step).unwrap_or_else(|e| panic!("{e}"));
    }
    assert!(!world.reclaimed);
    let snapshots = world.snapshots.iter().map(|(_, model)| (model.seq, model.clone())).collect();
    let mut fs = world.into_fs();
    sound(&mut fs).unwrap();
    (fs.into_device().into_image(), snapshots)
}

#[derive(Default, Debug)]
struct Seen {
    cases: u64,
    refused: u64,
    older_root: u64,
    scrub_named: u64,
    reads_failed: u64,
    reads_right: u64,
}

/// What a damaged pool must still do. Opens `image` read-only (so the image
/// comes back as it went in). `damaged` is the virtual address of a live run
/// that was damaged, if that is what was done.
fn probe(image: Vec<u8>, snapshots: &BTreeMap<u64, Model>, damaged: Option<u64>, seen: &mut Seen) -> Vec<u8> {
    seen.cases += 1;
    let newest = *snapshots.keys().next_back().unwrap();
    let device = MemDevice::from_image(image);
    let backup = device.image().to_vec();
    let mut fs = match Fs::open(device, OpenOptions { read_only: true, ..OpenOptions::default() }) {
        Ok(fs) => fs,
        Err(error) => {
            assert!(
                matches!(error, Error::Mismatch(_) | Error::Corrupt(_) | Error::NotFormatted),
                "an odd refusal: {error:?}"
            );
            seen.refused += 1;
            return backup;
        }
    };
    let sequence = fs.info().sequence;
    assert!(sequence <= newest);
    if sequence < newest {
        seen.older_root += 1;
    }
    let model = snapshots.get(&sequence).unwrap_or_else(|| panic!("opened at {sequence}, which was never a checkpoint"));

    let scrub = fs.scrub().expect("scrub goes on past what it cannot read");
    let named = damaged.is_some_and(|address| scrub.errors.iter().any(|e| e.address == address));
    if named {
        seen.scrub_named += 1;
    }
    for error in &scrub.errors {
        assert!(matches!(error.error, Error::Mismatch(_) | Error::Corrupt(_)), "{error:?}");
    }
    if damaged.is_some() {
        assert!(named || sequence < newest, "damage at {damaged:?} went unseen: {:?}", scrub.errors);
    }

    // Whatever is read is right, or an error.
    let root = fs.root();
    let mut failed = false;
    match observe(&mut fs, &root) {
        Ok(tree) => assert!(tree == model.tree(), "the head was read wrong: {}", common::difference(&tree, &model.tree())),
        Err(error) => {
            assert!(matches!(error, Error::Mismatch(_) | Error::Corrupt(_)), "{error:?}");
            failed = true;
        }
    }
    match fs.commits() {
        Ok(commits) => {
            for commit in commits {
                let old = match fs.open_at(&root, commit.sequence) {
                    Ok(old) => old,
                    Err(_) => {
                        failed = true;
                        continue;
                    }
                };
                match (observe(&mut fs, &old), model.commits.get(&commit.sequence)) {
                    (Ok(tree), Some(objects)) => assert!(tree == tree_of(objects), "commit {} was read wrong", commit.sequence),
                    (Ok(_), None) => panic!("commit {} should not be there", commit.sequence),
                    (Err(error), _) => {
                        assert!(matches!(error, Error::Mismatch(_) | Error::Corrupt(_)), "{error:?}");
                        failed = true;
                    }
                }
            }
        }
        Err(_) => failed = true,
    }
    if failed {
        seen.reads_failed += 1;
    } else {
        seen.reads_right += 1;
    }
    if !failed && scrub.errors.is_empty() && sequence == newest {
        // Nothing wrong was found, so nothing may be wrong.
        same(&mut fs, model).unwrap();
    }

    // The checker and the export finish, and say so when something is wrong.
    match fs.check() {
        // The checker reads every node and no file data.
        Ok(report) => assert!(scrub.errors.iter().all(|e| e.what == "chunk") || !report.ok(), "scrub found {:?} and check found nothing", scrub.errors),
        Err(error) => assert!(matches!(error, Error::Mismatch(_) | Error::Corrupt(_)), "{error:?}"),
    }
    let mut sink = Sink::default();
    // The export goes on past what it cannot read; only when the place to
    // start from cannot be read is there nothing to go on with.
    match fs.export(&root, &mut sink) {
        Ok(counts) => {
            assert_eq!(counts.errors, sink.errors);
            assert_eq!(counts.bytes, sink.bytes);
            if !failed && sequence == newest && scrub.errors.is_empty() {
                assert_eq!(counts.errors, 0);
            }
        }
        Err(error) => assert!(failed && matches!(error, Error::Mismatch(_) | Error::Corrupt(_)), "{error:?}"),
    }
    let image = fs.into_device().into_image();
    assert!(image == backup, "a read-only pool wrote to its device");
    image
}

#[derive(Default)]
struct Sink {
    errors: u64,
    bytes: u64,
}

impl ExportSink for Sink {
    fn dir(&mut self, _: &str) {}
    fn file(&mut self, _: &str, _: u64) {}
    fn data(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len() as u64;
    }
    fn end(&mut self) {}
    fn attr(&mut self, _: &str, _: &str, _: &[u8]) {}
    fn error(&mut self, _: &str, _: Error) {
        self.errors += 1;
    }
}

/// A damaged pool opened for writing: it may refuse, or fail later, but it
/// does not panic, and if every step succeeds the result is sound. When only
/// an older root reads it refuses, having written nothing, until it is told
/// to go on from there.
fn write_to(image: Vec<u8>) {
    let mut device = MemDevice::from_image(image);
    let before = device.image().to_vec();
    let options = match Fs::open(&mut device, OpenOptions::default()).map(|_| ()) {
        Ok(()) => OpenOptions::default(),
        Err(Error::OlderRoot { newest, readable }) => {
            assert!(readable < newest);
            assert!(device.image() == before, "a refused open wrote to its device");
            OpenOptions { allow_rollback: true, ..OpenOptions::default() }
        }
        Err(Error::Unsure(_)) => {
            assert!(device.image() == before, "a refused open wrote to its device");
            OpenOptions { allow_rollback: true, ..OpenOptions::default() }
        }
        Err(_) => return,
    };
    let Ok(mut fs) = Fs::open(device, options) else {
        return;
    };
    let root = fs.root();
    let done = common::with(&mut fs, Durability::Durable, |fs, t| {
        let file = fs.create_file(t, &root, "after")?;
        fs.write(t, &file, 0, &pattern(9, 30_000))?;
        let big = fs.lookup(Some(t), &root, "big")?;
        fs.write(t, &big, 5000, &pattern(10, 20_000))?;
        fs.remove(t, &root, "d")
    });
    let _ = fs.drop_commit(2);
    let _ = fs.checkpoint();
    let _ = fs.check();
    let _ = done;
    let _ = Fs::open(fs.into_device(), OpenOptions::default());
}

fn offset_of(address: u64) -> usize {
    (DATA_FIRST + address - UNIT) as usize * BLOCK
}

/// The damages tried on a run of `bytes` hashed bytes at `at`.
fn damages(image: &mut [u8], at: usize, bytes: usize, which: usize, donor: &[u8]) -> &'static str {
    match which {
        0 => {
            image[at] ^= 0x01;
            "the first bit flipped"
        }
        1 => {
            image[at + bytes / 2] ^= 0x10;
            "a bit in the middle flipped"
        }
        2 => {
            image[at + bytes - 1] ^= 0x80;
            "the last bit flipped"
        }
        3 => {
            image[at..at + bytes].fill(0);
            "zeroed"
        }
        4 => {
            image[at..at + bytes.min(512)].fill(0);
            "the first sector zeroed"
        }
        5 => {
            let from = at + (mix(at as u64) as usize % bytes.saturating_sub(64).max(1));
            for (i, byte) in image[from..(from + 64).min(at + bytes)].iter_mut().enumerate() {
                *byte ^= (mix(i as u64) | 1) as u8;
            }
            "64 bytes of noise"
        }
        _ => {
            // A whole, valid block of the same kind from somewhere else.
            let n = bytes.min(donor.len());
            image[at..at + n].copy_from_slice(&donor[..n]);
            "another block's contents"
        }
    }
}

#[test]
fn every_kind_of_block() {
    let (mut image, snapshots) = built();
    let runs = Fs::open(MemDevice::from_image(image.clone()), OpenOptions { read_only: true, ..OpenOptions::default() })
        .unwrap()
        .live_runs()
        .unwrap();
    let mut kinds: BTreeMap<(&str, u8), Vec<LiveRun>> = BTreeMap::new();
    for run in &runs {
        kinds.entry((run.what, run.level.min(1))).or_default().push(*run);
    }
    for kind in [("pool node", 0), ("pool node", 1), ("volume node", 0), ("volume node", 1), ("chunk", 0)] {
        assert!(kinds.contains_key(&kind), "the pool has no {kind:?}: {:?}", kinds.keys());
    }
    let full = std::env::var("NACRE_FS_CORRUPT").as_deref() == Ok("full");
    for ((what, level), list) in &kinds {
        let mut seen = Seen::default();
        let limit = if full { usize::MAX } else { 10 };
        let stride = list.len().div_ceil(limit).max(1);
        for (i, run) in list.iter().enumerate().step_by(stride) {
            let at = offset_of(run.address);
            let bytes = run.bytes as usize;
            let other = list[(i + list.len() / 2 + 1) % list.len()];
            let donor = image[offset_of(other.address)..offset_of(other.address) + other.bytes as usize].to_vec();
            for which in 0..7 {
                let before = image[at..at + bytes].to_vec();
                let how = damages(&mut image, at, bytes, which, &donor);
                if image[at..at + bytes] == before[..] {
                    continue; // nothing changed
                }
                if which == 3 && i % 5 == 0 {
                    write_to(image.clone());
                }
                let cases = seen.cases;
                image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(std::mem::take(&mut image), &snapshots, Some(run.address), &mut seen)))
                    .unwrap_or_else(|_| panic!("{what} of level {} at {} (commit {}), {how}", run.level, run.address, run.commit));
                assert_eq!(seen.cases, cases + 1);
                image[at..at + bytes].copy_from_slice(&before);
            }
        }
        println!("{what}, level {level}{}: {} runs; {seen:?}", if *level == 1 { " and above" } else { "" }, list.len());
        // The root of the pool tree is the one block whose damage makes an
        // older root be used; any other is named by the scrub.
        assert!(seen.scrub_named + seen.older_root + seen.refused == seen.cases);
    }
    // The image is as it was.
    let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
    sound(&mut fs).unwrap();
}

/// Root records: with the newest gone from one ring the other serves; with
/// it gone from both, the one before is used, whole, and so on for as many
/// as the reuse delay promises.
#[test]
fn root_records_and_labels() {
    let (image, snapshots) = built();
    let geo = Geometry::new(BLOCKS).unwrap();
    let newest = *snapshots.keys().next_back().unwrap();
    let slot = |ring: usize, sequence: u64| geo.slot(ring, sequence % SLOTS) as usize * BLOCK;
    let open = |image: &[u8]| Fs::open(MemDevice::from_image(image.to_vec()), OpenOptions::default());

    for ring in 0..2 {
        for bit in [0usize, 77, 511 * 8 + 7] {
            let mut damaged = image.clone();
            damaged[slot(ring, newest) + bit / 8] ^= 1 << (bit % 8);
            let mut fs = open(&damaged).unwrap();
            assert_eq!(fs.info().sequence, newest);
            same(&mut fs, &snapshots[&newest]).unwrap();
            // The checker notes that one ring lacks the root.
            let report = fs.check().unwrap();
            assert!(report.ok() && report.notes.len() == 1, "{report:?}");
            // The next checkpoints write over the damage.
            for _ in 0..SLOTS {
                let root = fs.root();
                common::with(&mut fs, Durability::Durable, |fs, t| {
                    let file = fs.lookup(Some(t), &root, "d/s1")?;
                    fs.write(t, &file, 0, b"again")
                })
                .unwrap();
            }
            sound(&mut fs).unwrap();
            assert!(fs.check().unwrap().notes.is_empty());
        }
    }

    for back in 1..=nacre_fs::format::REUSE_DELAY {
        let mut damaged = image.clone();
        for sequence in newest + 1 - back..=newest {
            for ring in 0..2 {
                damaged[slot(ring, sequence) + 100] ^= 0xff;
            }
        }
        let mut fs = open(&damaged).unwrap();
        let sequence = newest - back;
        assert_eq!(fs.info().sequence, sequence);
        let mut model = snapshots[&sequence].clone();
        model.crash();
        same(&mut fs, &model).unwrap_or_else(|e| panic!("{back} roots back: {e}"));
        sound(&mut fs).unwrap_or_else(|e| panic!("{back} roots back: {e}"));
        let scrub = fs.scrub().unwrap();
        assert!(scrub.errors.is_empty(), "{back} roots back: {:?}", scrub.errors);
        // And it goes on from there.
        let root = fs.root();
        for round in 0..5 {
            common::with(&mut fs, Durability::Durable, |fs, t| {
                let file = fs.lookup(Some(t), &root, "big")?;
                fs.write(t, &file, round * 40_000, &pattern(round, 30_000))
            })
            .unwrap();
            sound(&mut fs).unwrap();
        }
        let mut fs = open(fs.into_device().image()).unwrap();
        sound(&mut fs).unwrap();
    }

    // Every root gone: nothing to open, and no panic.
    let mut damaged = image.clone();
    for ring in 0..2 {
        for s in 0..SLOTS {
            damaged[slot(ring, s) + 9] ^= 0x40;
        }
    }
    assert!(matches!(open(&damaged), Err(Error::NotFormatted | Error::Corrupt(_))));

    // Labels: either serves; with both gone it is not a pool.
    let [a, b] = geo.labels().map(|block| block as usize * BLOCK);
    for (first, second) in [(a, b), (b, a)] {
        let mut damaged = image.clone();
        damaged[first + 20] ^= 4;
        let mut fs = open(&damaged).unwrap();
        same(&mut fs, &snapshots[&newest]).unwrap();
        damaged[second + 3] ^= 4;
        assert!(matches!(open(&damaged), Err(Error::NotFormatted | Error::Corrupt(_))));
    }
}

/// The owner's rule (`docs/review-2026-12-15.md` 12o.1): when the trees of
/// the newest root do not read and an older root's do, an open for writing
/// refuses and writes nothing; a read-only open uses the older root; and an
/// open that was told to go on erases the newer roots first, so that the
/// pool opens for writing from then on.
#[test]
fn a_writable_open_refuses_an_older_root() {
    let (image, snapshots) = built();
    let geo = Geometry::new(BLOCKS).unwrap();
    let newest = *snapshots.keys().next_back().unwrap();
    let slot = |ring: usize, sequence: u64| geo.slot(ring, sequence % SLOTS) as usize * BLOCK;
    let read_only = OpenOptions { read_only: true, ..OpenOptions::default() };
    let rollback = OpenOptions { allow_rollback: true, ..OpenOptions::default() };

    // Undamaged, the option changes nothing and nothing is written.
    let fs = Fs::open(MemDevice::from_image(image.clone()), rollback).unwrap();
    assert_eq!((fs.info().sequence, fs.info().rolled_back_from), (newest, None));
    assert!(fs.into_device().image() == image);

    for back in 1..=nacre_fs::format::REUSE_DELAY {
        // The root node of the pool tree of each of the newest roots.
        let mut damaged = image.clone();
        for sequence in newest + 1 - back..=newest {
            let at = slot(0, sequence);
            let record = nacre_fs::format::RootRecord::decode(&image[at..at + BLOCK], true).unwrap().unwrap();
            assert_eq!(record.sequence, sequence);
            damaged[offset_of(record.tree.address) + 40] ^= 0x04;
        }
        let readable = newest - back;
        let mut model = snapshots[&readable].clone();
        model.crash();

        // Read-only: the older root, and it says so.
        let mut fs = Fs::open(MemDevice::from_image(damaged.clone()), read_only).unwrap();
        assert_eq!((fs.info().sequence, fs.info().rolled_back_from), (readable, Some(newest)));
        same(&mut fs, &model).unwrap();
        assert!(fs.into_device().image() == damaged);
        // So does a device that takes no writes, whatever was asked.
        let fs = Fs::open(MemDevice::from_image(damaged.clone()).read_only(), rollback).unwrap();
        assert!(fs.info().read_only && fs.info().rolled_back_from == Some(newest));
        assert!(fs.into_device().image() == damaged);

        // For writing: refused, and nothing written.
        let mut device = MemDevice::from_image(damaged.clone());
        let refused = Fs::open(&mut device, OpenOptions::default()).map(|_| ());
        assert_eq!(refused, Err(Error::OlderRoot { newest, readable }), "{back} roots back");
        assert!(device.image() == damaged);

        // A power cut while the newer roots were being erased leaves some
        // of them; each is as unreadable as before, so the answer is the
        // same and nothing was lost by starting.
        let mut partly = damaged.clone();
        partly[slot(0, newest)..slot(0, newest) + BLOCK].fill(0);
        let refused = Fs::open(MemDevice::from_image(partly.clone()), OpenOptions::default()).map(|_| ());
        assert_eq!(refused, Err(Error::OlderRoot { newest, readable }));
        partly[slot(1, newest)..slot(1, newest) + BLOCK].fill(0);
        let refused = Fs::open(MemDevice::from_image(partly), OpenOptions::default()).map(|_| ());
        if back == 1 {
            assert_eq!(refused, Ok(()));
        } else {
            assert_eq!(refused, Err(Error::OlderRoot { newest: newest - 1, readable }));
        }

        // Told to go on: the older root, whole, and the newer roots are gone
        // from both rings.
        let mut fs = Fs::open(&mut device, rollback).unwrap();
        assert_eq!((fs.info().sequence, fs.info().rolled_back_from), (readable, Some(newest)));
        assert!(!fs.info().read_only);
        same(&mut fs, &model).unwrap();
        sound(&mut fs).unwrap();
        drop(fs);
        // Their slots are zero, or hold the spare copy of the older one.
        for sequence in readable + 1..=newest {
            for ring in 0..2 {
                let at = slot(ring, sequence);
                let block = &device.image()[at..at + BLOCK];
                let left = RootRecord::decode(block, true).unwrap().map(|record| record.sequence);
                assert!(left == Some(readable) || block.iter().all(|&b| b == 0), "{left:?}");
            }
        }
        // Even before anything else is written, it now opens as any pool.
        let mut fs = Fs::open(&mut device, OpenOptions::default()).unwrap();
        assert_eq!((fs.info().sequence, fs.info().rolled_back_from), (readable, None));
        // It goes on from there, over the numbers the lost roots had.
        let root = fs.root();
        for round in 0..2 * back + 2 {
            common::with(&mut fs, Durability::Durable, |fs, t| {
                let file = fs.lookup(Some(t), &root, "big")?;
                fs.write(t, &file, round * 40_000, &pattern(round, 30_000))
            })
            .unwrap();
            sound(&mut fs).unwrap();
        }
        assert!(fs.info().sequence > newest);
        drop(fs);
        let mut fs = Fs::open(&mut device, OpenOptions::default()).unwrap();
        assert_eq!(fs.info().rolled_back_from, None);
        sound(&mut fs).unwrap();
        assert!(fs.scrub().unwrap().errors.is_empty());
    }

    // No root reads: the reason is the damage, not this rule.
    let mut damaged = image.clone();
    for ring in 0..2 {
        for s in 0..SLOTS {
            let at = geo.slot(ring, s) as usize * BLOCK;
            if let Ok(Some(record)) = nacre_fs::format::RootRecord::decode(&image[at..at + BLOCK], true) {
                damaged[offset_of(record.tree.address) + 40] |= 0x04;
            }
        }
    }
    for options in [OpenOptions::default(), read_only, rollback] {
        let refused = Fs::open(MemDevice::from_image(damaged.clone()), options).map(|_| ());
        assert!(matches!(refused, Err(Error::Mismatch(_) | Error::Corrupt(_))), "{refused:?}");
    }
}

/// Damage anywhere, several places at once, read and then written to.
#[test]
fn random_damage() {
    let (mut image, snapshots) = built();
    let runs = Fs::open(MemDevice::from_image(image.clone()), OpenOptions { read_only: true, ..OpenOptions::default() })
        .unwrap()
        .live_runs()
        .unwrap();
    let full = std::env::var("NACRE_FS_CORRUPT").as_deref() == Ok("full");
    let mut seen = Seen::default();
    for seed in 0..if full { 4000u64 } else { 150 } {
        let mut undo = Vec::new();
        let mut state = mix(seed);
        let mut next = || {
            state = mix(state);
            state as usize
        };
        for _ in 0..1 + next() % 6 {
            // Mostly in blocks that are in use, and among those mostly in
            // nodes; sometimes anywhere, rings and labels included.
            let at = match next() % 10 {
                0 => next() % image.len(),
                1..=5 => {
                    let nodes: Vec<&LiveRun> = runs.iter().filter(|r| r.what != "chunk").collect();
                    let run = nodes[next() % nodes.len()];
                    offset_of(run.address) + next() % run.bytes as usize
                }
                _ => {
                    let run = runs[next() % runs.len()];
                    offset_of(run.address) + next() % run.bytes as usize
                }
            };
            let length = match next() % 4 {
                0 => 1,
                1 => 1 + next() % 16,
                2 => 512,
                _ => 4096,
            }
            .min(image.len() - at);
            undo.push((at, image[at..at + length].to_vec()));
            match next() % 3 {
                0 => image[at] ^= 1 << (next() % 8),
                1 => image[at..at + length].fill(0),
                _ => {
                    for byte in &mut image[at..at + length] {
                        *byte = next() as u8;
                    }
                }
            }
        }
        if seed % 3 == 0 {
            write_to(image.clone());
        }
        image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(std::mem::take(&mut image), &snapshots, None, &mut seen))).unwrap_or_else(|_| panic!("seed {seed}"));
        for (at, bytes) in undo.into_iter().rev() {
            image[at..at + bytes.len()].copy_from_slice(&bytes);
        }
    }
    println!("{seen:?}");
}

/// The checker and the scrub read the device, not what the pool holds in
/// memory: a node read before and damaged since is found.
#[test]
fn a_node_damaged_after_it_was_read_is_found() {
    let (image, _) = built();
    let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
    let runs = fs.live_runs().unwrap();
    // Everything is walked, and the nodes are in memory.
    sound(&mut fs).unwrap();
    for what in ["pool node", "volume node"] {
        let run = runs.iter().rev().find(|run| run.what == what).unwrap();
        let at = offset_of(run.address) + 100;
        fs.device_mut().image_mut()[at] ^= 1;
        let report = fs.check().unwrap();
        assert!(!report.ok(), "the checker calls a damaged {what} sound");
        let scrub = fs.scrub().unwrap();
        assert!(scrub.errors.iter().any(|e| e.address == run.address), "the scrub does not name a damaged {what}: {:?}", scrub.errors);
        fs.device_mut().image_mut()[at] ^= 1;
        sound(&mut fs).unwrap();
    }
}

/// One damaged label breaks no rule, and the pool opens by the other; the
/// checker says so.
#[test]
fn a_damaged_label_is_noted() {
    let (image, _) = built();
    let last = image.len() - BLOCK;
    for at in [0, last] {
        let mut image = image.clone();
        image[at + 20] ^= 1;
        let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
        assert!(report.notes.iter().any(|note| note.contains("label")), "{:?}", report.notes);
    }
}
