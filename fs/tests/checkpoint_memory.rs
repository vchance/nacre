//! A checkpoint that writes its changed nodes early
//! (`docs/design-checkpoint-memory.md`).

use nacre_fs::device::{crash_image, BlockDevice, DeviceError, DeviceInfo, Event, Fate, FileDevice};
use nacre_fs::{Durability, FaultDevice, FormatOptions, Fs, MemDevice, OpenOptions};

const BLOCKS: u64 = 16 << 10;
const CHUNKS: u64 = 3000;

/// A file of 4 KiB chunks with every second one written again and no history:
/// some 1,500 free runs.
fn image() -> Vec<u8> {
    let mut fs = Fs::format(MemDevice::new(BLOCKS), FormatOptions::default()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    for n in 0..CHUNKS {
        fs.write(&mut txn, &file, n << 12, &[1; 4096]).unwrap();
    }
    fs.commit(txn, Durability::Durable).unwrap();
    let mut txn = fs.begin();
    for n in 0..CHUNKS / 2 {
        fs.write(&mut txn, &file, (2 * n) << 12, &[2; 4096]).unwrap();
    }
    fs.commit(txn, Durability::Durable).unwrap();
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    for n in 0..5 {
        let mut txn = fs.begin();
        fs.create_file(&mut txn, &root, &format!("t{n}")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    fs.into_device().image().to_vec()
}

/// A change that takes blocks all over the free map, made durable.
fn change(fs: &mut Fs<FaultDevice>) -> Result<(), nacre_fs::Error> {
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.lookup(Some(&mut txn), &root, "f")?;
    for n in 0..CHUNKS / 4 {
        fs.write(&mut txn, &file, (4 * n + 1) << 12, &[3; 4096])?;
    }
    fs.commit(txn, Durability::Durable).map(drop)
}

/// With the feature of the other suites, a checkpoint of the smallest pool,
/// whose tree is one node, writes early: so theirs do.
#[cfg(feature = "small-spill")]
#[test]
fn the_feature_writes_early_in_the_smallest_pool() {
    let mut fs = Fs::format(MemDevice::new(512), FormatOptions::default()).unwrap();
    let root = fs.root();
    let before = fs.written().flushes;
    let mut txn = fs.begin();
    fs.create_file(&mut txn, &root, "a").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    // Without early writing: the one before the root and the root's own.
    assert!(fs.written().flushes - before > 3, "nothing was written early");
}

fn opened(image: &[u8], spill: usize) -> Fs<FaultDevice> {
    let mut fs = Fs::open(FaultDevice::from_image(image.to_vec()), OpenOptions::default()).unwrap();
    // No node is kept from before: what was written early is read back from
    // the device, as with the service's 2 MiB on a pool of thousands of nodes.
    fs.set_cache_limit(0);
    fs.set_spill_nodes(spill);
    fs
}

fn sound(image: &[u8]) -> u8 {
    let mut fs = Fs::open(MemDevice::from_image(image.to_vec()), OpenOptions::default()).unwrap();
    let report = fs.check().unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let root = fs.root();
    let file = fs.lookup(None, &root, "f").unwrap();
    let at = fs.read(None, &file, 1 << 12, 1).unwrap()[0];
    for n in [5u64, 1001, 2997] {
        assert_eq!(fs.read(None, &file, n << 12, 1).unwrap()[0], at, "half of a change");
    }
    at
}

#[test]
fn writing_early_changes_nothing_that_is_written_in_the_end() {
    let image = image();
    let run = |spill| {
        let mut fs = opened(&image, spill);
        let before = fs.written().flushes;
        change(&mut fs).unwrap();
        assert_eq!(fs.device().overlaps, 0);
        (fs.device().image().to_vec(), fs.written().flushes - before, fs.held_peak())
    };
    let (whole, flushes, held) = run(usize::MAX);
    assert!(held > 8, "the change is too small to show anything: {held} nodes");
    for spill in [1, 4, 8, 256] {
        let (early, more, peak) = run(spill);
        // Every root, table and node, byte for byte.
        assert!(early == whole, "spill {spill}: the pool differs");
        println!("spill {spill}: {} flushes more, {peak} nodes held at most", more - flushes);
        if held <= spill {
            assert_eq!(more, flushes, "a checkpoint under the bound flushed early");
        } else {
            assert!(more > flushes, "spill {spill}: nothing was written early");
            // The bound, and what one entry changes before it is looked at.
            assert!(peak <= spill + 2 * 8, "spill {spill}: {peak} nodes held");
        }
    }
}

/// Opens, changes again, and checks: what every failure must leave possible.
fn goes_on(image: &[u8], ok: bool, late: bool) {
    let at = sound(image);
    if ok {
        assert_eq!(at, 3);
    } else if !late {
        assert_eq!(at, 1, "a failed checkpoint changed the file");
    }
    let mut fs = opened(image, 1);
    change(&mut fs).unwrap();
    assert_eq!(fs.device().overlaps, 0);
    assert_eq!(sound(fs.device().image()), 3);
}

/// Some 200 of `0..n`, 30 in the short form of a pull request, and the last
/// eight.
fn some(n: u64) -> impl Iterator<Item = u64> {
    let short = std::env::var("NACRE_SHORT").is_ok_and(|short| short == "1");
    let step = (n / if short { 30 } else { 200 }).max(1) as usize;
    (0..n).step_by(step).chain(n.saturating_sub(8)..n)
}

#[test]
fn a_write_flush_or_read_that_fails_leaves_the_pool_sound() {
    let image = image();
    let during = |spill| {
        let mut fs = opened(&image, spill);
        let open = fs.device().counts;
        change(&mut fs).unwrap();
        let all = fs.device().counts;
        [all.writes - open.writes, all.flushes - open.flushes, all.reads - open.reads]
    };
    let [writes, flushes, reads] = during(1);
    let whole = during(usize::MAX);
    assert!(reads > whole[2], "nothing written early was read back: {reads} reads, {} without", whole[2]);
    let fail: [(u64, fn(&mut FaultDevice, u64)); 3] = [
        (writes, |d, n| d.fail_writes_after = Some(n)),
        (flushes, |d, n| d.fail_flushes_after = Some(n)),
        (reads, |d, n| d.fail_reads_after = Some(n)),
    ];
    for (kind, (total, set)) in fail.into_iter().enumerate() {
        for after in some(total) {
            let mut fs = opened(&image, 1);
            set(fs.device_mut(), after);
            let ok = change(&mut fs).is_ok();
            // The last two writes or flushes are the root's: after them, and
            // for them, the change may be on the medium.
            let late = kind < 2 && after + 4 >= total;
            goes_on(fs.device().image(), ok, late);
        }
    }
}

#[test]
fn a_power_cut_at_any_point_leaves_the_pool_sound() {
    let image = image();
    let mut fs = opened(&image, 1);
    change(&mut fs).unwrap();
    let device = fs.device();
    let log = device.log();
    let fates: [fn(usize) -> Fate; 4] = [
        |_| Fate::Lost,
        |_| Fate::Kept,
        |at| Fate::Prefix(1 + at % 7),
        |at| Fate::Mixed(at as u64),
    ];
    // The first write of a root record, in ring A.
    let root = log
        .iter()
        .position(|event| matches!(event, Event::Write { block, .. } if (1..=64).contains(block)))
        .expect("no root was written");
    for (n, cut) in some(log.len() as u64 + 1).chain([log.len() as u64]).enumerate() {
        let cut = cut as usize;
        for fate in fates {
            let cut_image = crash_image(device.base(), log, cut, &mut |at| fate(at));
            let at = sound(&cut_image);
            if cut < root {
                assert_eq!(at, 1, "cut {cut}: a change without a root");
            } else if cut == log.len() {
                assert_eq!(at, 3, "a durable change was lost");
            } else {
                assert!(at == 1 || at == 3);
            }
            if n % 20 == 0 {
                goes_on(&cut_image, at == 3, true);
            }
        }
    }
}

/// A device that hands back one damaged block: the `after`th read of a block
/// written through it.
struct Damaging {
    inner: FaultDevice,
    written: std::collections::BTreeSet<u64>,
    after: Option<u64>,
}

impl BlockDevice for Damaging {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.inner.read(block, buffer)?;
        if self.written.contains(&block) {
            match self.after {
                Some(0) => {
                    buffer[100] ^= 1;
                    self.after = None;
                }
                Some(left) => self.after = Some(left - 1),
                None => {}
            }
        }
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        for n in 0..data.len() / 4096 {
            self.written.insert(block + n as u64);
        }
        self.inner.write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush()
    }
}

#[test]
fn a_node_read_back_damaged_fails_the_checkpoint() {
    let image = image();
    for after in [0, 1] {
        let device = Damaging { inner: FaultDevice::from_image(image.clone()), written: Default::default(), after: None };
        let mut fs = Fs::open(device, OpenOptions::default()).unwrap();
        fs.set_cache_limit(0);
        fs.set_spill_nodes(1);
        fs.device_mut().written.clear();
        fs.device_mut().after = Some(after);
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.lookup(Some(&mut txn), &root, "f").unwrap();
        for n in 0..CHUNKS / 4 {
            fs.write(&mut txn, &file, (4 * n + 1) << 12, &[3; 4096]).unwrap();
        }
        let done = fs.commit(txn, Durability::Durable);
        assert!(fs.device().after.is_none(), "nothing written was read again");
        assert!(done.is_err(), "a damaged node went unnoticed");
        assert_eq!(sound(fs.device().inner.image()), 1);
    }
}

/// What writing early costs on a badly fragmented pool. By hand:
/// `test --release -p nacre-fs --test checkpoint_memory -- --ignored --nocapture`.
#[test]
#[ignore]
fn measure() {
    const CHUNKS: u64 = 1_100_000;
    let path = std::env::temp_dir().join("nacre-spill.img");
    let copy = std::env::temp_dir().join("nacre-spill.copy");
    let mut fs = Fs::format(FileDevice::create(&path, 2 << 20).unwrap(), FormatOptions::default()).unwrap();
    let root = fs.root();
    let mut file = None;
    for (from, step, byte) in [(0, 1, 1u8), (0, 2, 2)] {
        let mut n = from;
        while n < CHUNKS {
            let mut txn = fs.begin();
            let handle = match &file {
                Some(_) => fs.lookup(Some(&mut txn), &root, "f").unwrap(),
                None => fs.create_file_with(&mut txn, &root, "f", 12).unwrap(),
            };
            for _ in 0..8192 {
                if n < CHUNKS {
                    fs.write(&mut txn, &handle, n << 12, &[byte; 4096]).unwrap();
                    n += step;
                }
            }
            fs.commit(txn, Durability::Durable).unwrap();
            file = Some(handle);
        }
    }
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    for n in 0..80 {
        let mut txn = fs.begin();
        fs.create_file(&mut txn, &root, &format!("t{n}")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    drop(fs);
    // The root records of ring A after each: a root names its trees by their
    // sums, so equal records are equal pools.
    let mut roots = Vec::new();
    for spill in [usize::MAX, 32, 256, usize::MAX, 32, 256] {
        std::fs::copy(&path, &copy).unwrap();
        let mut fs = Fs::open(FileDevice::open(&copy, false).unwrap(), OpenOptions::default()).unwrap();
        fs.set_spill_nodes(spill);
        let before = fs.written();
        let (mut longest, mut total) = (0.0f64, 0.0);
        for round in 0..6u64 {
            let mut txn = fs.begin();
            let handle = fs.lookup(Some(&mut txn), &root, "f").unwrap();
            for n in (round * 8 + 1..CHUNKS).step_by(128) {
                fs.write(&mut txn, &handle, n << 12, &[3; 4096]).unwrap();
            }
            // The commit may checkpoint by itself: it is timed with the one
            // asked for.
            let start = std::time::Instant::now();
            fs.commit(txn, Durability::Durable).unwrap();
            fs.checkpoint().unwrap();
            let took = start.elapsed().as_secs_f64();
            longest = longest.max(took);
            total += took;
        }
        let after = fs.written();
        println!(
            "spill {spill}: longest {longest:.3} s, total {total:.3} s, pool nodes {} MiB, {} flushes, {} held at most",
            (after.pool_node_bytes - before.pool_node_bytes) >> 20,
            after.flushes - before.flushes,
            fs.held_peak()
        );
        assert!(fs.check().unwrap().errors.is_empty());
        let mut device = fs.into_device();
        let mut ring = vec![0; 64 * 4096];
        device.read(1, &mut ring).unwrap();
        roots.push(ring);
    }
    assert!(roots.iter().all(|ring| *ring == roots[0]), "the pools differ");
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(copy).unwrap();
}
