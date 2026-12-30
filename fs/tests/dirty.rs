//! The memory that committed, unwritten content holds is bounded
//! (`nacre_fs::DIRTY_LIMIT`), by writing it ahead of the checkpoint.

mod common;

use common::{fresh, pattern, sound, with};
use nacre_fs::format::INLINE_MAX;
use nacre_fs::device::FaultDevice;
use nacre_fs::*;

const PIECE: usize = 512 << 10;

#[test]
fn a_copy_that_is_not_durable_holds_a_bounded_amount_and_flushes_nothing() {
    let mut fs = fresh(32 << 10);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, t| fs.create_file(t, &root, "copy")).unwrap();
    let before = fs.device().counts;
    for n in 0..80 {
        let at = (n * PIECE) as u64;
        with(&mut fs, Durability::Atomic, |fs, t| fs.write(t, &file, at, &pattern(n as u64, PIECE))).unwrap();
        assert!(fs.dirty_held() <= DIRTY_LIMIT, "{} after {n}", fs.dirty_held());
    }
    let after = fs.device().counts;
    assert_eq!(after.flushes, before.flushes);
    assert!(after.bytes_written - before.bytes_written > 30 << 20);
    // Read before the checkpoint and after it.
    for durable in [false, true] {
        if durable {
            fs.checkpoint().unwrap();
        }
        for n in 0..80 {
            let got = fs.read(None, &file, (n * PIECE) as u64, PIECE).unwrap();
            assert!(got == pattern(n as u64, PIECE), "piece {n}, durable {durable}");
        }
    }
    sound(&mut fs).unwrap();
}

/// A chunk of little more than half a page holds a page or more.
#[test]
fn many_small_files_are_counted_as_what_they_hold() {
    let mut fs = fresh(32 << 10);
    let root = fs.root();
    let before = fs.device().counts.bytes_written;
    for n in 0..900 {
        with(&mut fs, Durability::Atomic, |fs, t| {
            let file = fs.create_file(t, &root, &format!("{n}"))?;
            fs.write(t, &file, 0, &[b'x'; INLINE_MAX + 1])
        })
        .unwrap();
        assert!(fs.dirty_held() <= DIRTY_LIMIT, "{} after {n}", fs.dirty_held());
    }
    assert!(fs.device().counts.bytes_written > before, "nothing was written");
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
}

/// An instance's first writes come after a flush, also where they are content
/// written ahead: the instance before wrote the same blocks and may not have
/// flushed them.
#[test]
fn content_written_ahead_by_a_new_instance_overwrites_nothing_unflushed() {
    let device = FaultDevice::new(8 << 10);
    let mut fs = Fs::format(device, common::options()).unwrap();
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, t| fs.create_file(t, &root, "copy")).unwrap();
    let copy = |fs: &mut Fs<FaultDevice>| {
        for n in 0..20 {
            let at = (n * PIECE) as u64;
            with(fs, Durability::Atomic, |fs, t| fs.write(t, &file, at, &pattern(n as u64, PIECE))).unwrap();
        }
    };
    copy(&mut fs);
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    copy(&mut fs);
    assert_eq!(fs.device().overlaps, 0, "blocks written twice between flushes");
    fs.checkpoint().unwrap();
    sound(&mut fs).unwrap();
}

/// The writing ahead allocates what was admitted: a pool filled this way says
/// it is full, and keeps what it took.
#[test]
fn a_pool_filled_without_checkpoints_is_full_and_sound() {
    let mut fs = fresh(4 << 10);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, t| fs.create_file(t, &root, "fill")).unwrap();
    let mut taken = 0;
    let full = loop {
        let at = (taken * PIECE) as u64;
        match with(&mut fs, Durability::Atomic, |fs, t| fs.write(t, &file, at, &pattern(taken as u64, PIECE))) {
            Ok(()) => taken += 1,
            Err(error) => break error,
        }
        assert!(taken < 64, "never full");
    };
    assert!(matches!(full, Error::NoSpace), "{full:?}");
    fs.checkpoint().unwrap();
    for n in 0..taken {
        let got = fs.read(None, &file, (n * PIECE) as u64, PIECE).unwrap();
        assert!(got == pattern(n as u64, PIECE), "piece {n}");
    }
    sound(&mut fs).unwrap();
}

/// Names and small content are in the trees' changed nodes, not in
/// `dirty_held`: past `CHANGED_LIMIT` a commit makes a checkpoint. Small
/// files are what a program that writes and a folder being copied leave.
#[test]
fn many_names_and_small_files_that_are_not_durable_checkpoint() {
    for length in [0, INLINE_MAX - 48] {
        let mut fs = fresh(64 << 10);
        let root = fs.root();
        let before = fs.written().checkpoints;
        for n in 0..6000 {
            with(&mut fs, Durability::Atomic, |fs, t| {
                let file = fs.create_file(t, &root, &format!("{n:0>240}"))?;
                fs.write(t, &file, 0, &pattern(n, length))
            })
            .unwrap();
            // One look in 64 keys: a few commits go unmeasured.
            assert!(fs.changed_held() <= CHANGED_LIMIT + (1 << 20), "{} after {n}", fs.changed_held());
        }
        assert!(fs.written().checkpoints > before);
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap();
    }
}
