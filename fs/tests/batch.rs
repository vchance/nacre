//! A checkpoint's device calls (`docs/design-storage-perf.md` S3): the node
//! and chunk writes go to the device as one batch, a flush follows, the two
//! root records are a second batch, and a second flush follows. The batches
//! hold no two writes to one block, and the store asserts it.

mod common;

use common::{options, pattern, with};
use nacre_fs::device::{BATCH_BYTES, BATCH_EXTENTS, Event};
use nacre_fs::*;

fn opened(fua: bool, blocks: u64) -> Fs<FaultDevice> {
    let image = Fs::format(MemDevice::new(blocks), options()).unwrap().into_device().into_image();
    Fs::open(FaultDevice::from_image(image).with_fua(fua), OpenOptions::default()).unwrap()
}

/// A pool that its instance has taken over.
fn on(fua: bool, blocks: u64) -> Fs<FaultDevice> {
    let mut fs = opened(fua, blocks);
    fs.checkpoint().unwrap();
    fs
}

/// An instance takes the pool over before its first change, and once: it
/// flushes, writes the spare copy of the root, flushes, writes the zeros and
/// flushes (format note, 7.3).
#[test]
fn the_first_change_after_an_opening_takes_the_pool_over() {
    for (fua, flushes_want) in [(false, 3), (true, 1)] {
        let mut fs = opened(fua, 1024);
        assert!(fs.device().log().is_empty());
        change(&mut fs, "a", 1, 3000);
        assert_eq!(fs.device().batches, (2, 18));
        assert_eq!(fs.device().counts.flushes, flushes_want);
        assert_eq!(fs.device().log()[0], Event::Flush);
        change(&mut fs, "b", 1, 3000);
        assert_eq!(fs.device().batches, (2, 18));
        assert_eq!(fs.device().overlaps, 0);
    }
}

fn change(fs: &mut Fs<FaultDevice>, name: &str, seed: u64, length: usize) {
    let root = fs.root();
    with(fs, Durability::Atomic, |fs, t| {
        let h = fs.create_file(t, &root, name)?;
        fs.write(t, &h, 0, &pattern(seed, length))
    })
    .unwrap();
}

#[test]
fn a_small_checkpoint_is_two_batches_and_two_flushes() {
    let mut fs = on(false, 1024);
    change(&mut fs, "a", 1, 3000);
    let (batches, flushes) = (fs.device().batches, fs.device().counts.flushes);
    fs.checkpoint().unwrap();
    let batches = (fs.device().batches.0 - batches.0, fs.device().batches.1 - batches.1);
    assert_eq!(batches.0, 2, "node and chunk writes, then the two roots");
    assert!(batches.1 >= 3, "{batches:?}");
    assert_eq!(fs.device().counts.flushes - flushes, 2);
    assert_eq!(fs.device().overlaps, 0);
    // With FUA the second flush is not made.
    let mut fs = on(true, 1024);
    change(&mut fs, "a", 1, 3000);
    let flushes = fs.device().counts.flushes;
    fs.checkpoint().unwrap();
    assert_eq!(fs.device().counts.flushes - flushes, 1);
}

#[test]
fn a_large_checkpoint_splits_at_the_batch_limits_only() {
    let mut fs = on(false, 8192);
    // Many small files: many node and chunk writes.
    for i in 0..300 {
        change(&mut fs, &format!("f{i}"), i, 700);
    }
    let before = (fs.device().batches, fs.device().counts.flushes);
    fs.checkpoint().unwrap();
    let batches = fs.device().batches.0 - before.0.0;
    let extents = fs.device().batches.1 - before.0.1;
    let flushes = fs.device().counts.flushes - before.1;
    assert_eq!(flushes, 2);
    // At least the roots' batch; the writes of the rest go at most
    // `BATCH_EXTENTS` and `BATCH_BYTES` a batch.
    assert!(batches >= 2 && batches <= 2 + extents / 8, "{batches} batches of {extents} extents");
    assert!(extents >= 2 + 1, "{extents}");
    assert!(BATCH_EXTENTS >= 1 && BATCH_BYTES >= 4096);
    assert_eq!(fs.device().overlaps, 0);
    let mut fs = Fs::open(MemDevice::from_image(fs.into_device().image().to_vec()), OpenOptions::default()).unwrap();
    assert!(fs.lookup(None, &fs.root(), "f299").is_ok());
}

/// A device that fails the writes after the first batch has gone out: the
/// checkpoint fails, nothing is acknowledged, and the pool opens at the
/// last durable checkpoint with its data.
#[test]
fn a_failed_batch_fails_the_checkpoint_and_the_pool_opens_at_the_last_one() {
    let mut fs = on(false, 1024);
    change(&mut fs, "kept", 1, 5000);
    fs.checkpoint().unwrap();
    change(&mut fs, "lost", 2, 5000);
    fs.device_mut().fail_writes_after = Some(1);
    assert!(fs.checkpoint().is_err());
    let device = fs.into_device();
    let mut again = Fs::open(MemDevice::from_image(device.image().to_vec()), OpenOptions::default()).unwrap();
    assert!(again.lookup(None, &again.root(), "kept").is_ok());
    assert!(again.lookup(None, &again.root(), "lost").is_err());
}
