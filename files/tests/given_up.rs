//! A commit the service keeps, given up by a host that has no bound and makes
//! one checkpoint: the runs it freed still wait, and the service takes them up
//! in its own memory (`budget/`).
//!
//! No test harness.

mod budget;

use budget::{SPARE, said};
use nacre_files::proto::{DURABLE, ROOT_HANDLE, kind, op};
use nacre_fs::{Durability, FormatOptions, Fs, OpenOptions, Retention, Stamp};

/// Waiting runs the host leaves, about.
const RUNS: u64 = 150_000;

fn write(fs: &mut Fs<budget::Drive>, file: &nacre_fs::Handle, step: u64, count: u64) {
    let chunk = [0; 4096];
    for part in 0..count.div_ceil(1024) {
        let mut txn = fs.begin();
        for n in part * 1024..count.min((part + 1) * 1024) {
            fs.write(&mut txn, file, n * step * 4096, &chunk).unwrap();
        }
        fs.commit(txn, Durability::Atomic).unwrap();
    }
    fs.checkpoint().unwrap();
}

fn give_up_all_but(fs: &mut Fs<budget::Drive>, keep: u64) {
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() && commit.sequence != keep {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    fs.checkpoint().unwrap();
    // What waits for reuse is free before anything goes on: a checkpoint
    // frees only so much of it.
    let mut n = 0;
    while n < 4 || fs.info().waiting_blocks > 1000 {
        let (mut txn, root) = (fs.begin(), fs.root());
        fs.create_file(&mut txn, &root, &format!("s{}.{n}", fs.head())).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        n += 1;
    }
}

fn main() {
    let drive = budget::drive(RUNS * 6, *b"file given up!!!");
    let pool = Fs::format(drive, FormatOptions { pool: *b"file given up!!!", retention: Retention::DEFAULT, ..FormatOptions::default() });
    let mut fs = pool.unwrap();
    fs.set_time(Stamp { boot: [7; 16], monotonic: 1, wall: Some(1_800_000_000) });
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    write(&mut fs, &file, 1, 2 * RUNS);
    write(&mut fs, &file, 2, RUNS);
    give_up_all_but(&mut fs, 0);
    give_up_all_but(&mut fs, 0);
    let held = fs.head();
    let mut txn = fs.begin();
    fs.remove(&mut txn, &root, "f").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    drop(fs);
    // The host.
    let mut fs = Fs::open(drive, OpenOptions::default()).unwrap();
    for commit in fs.commits().unwrap() {
        if commit.sequence < held {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    fs.drop_commit(held).unwrap();
    fs.checkpoint().unwrap();
    assert!(fs.info().waiting_blocks > RUNS, "{}", fs.info().waiting_blocks);
    drop(fs);

    let mut rig = budget::start(drive);
    said("opened");
    let file = rig.create(0, ROOT_HANDLE, 0, "new", kind::FILE);
    for _ in 0..60 {
        rig.now += 61_000_000_000;
        rig.ok(0, op::WRITE | DURABLE, [file, 0, 0, 4096], &[5; 4096]);
    }
    said("served");
    let waiting = rig.service.fs().unwrap().info().waiting_blocks;
    assert!(waiting < 1000, "{waiting} blocks still wait");
    let (ever, heap) = budget::ever();
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
}
