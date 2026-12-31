//! A commit that alone holds a large file in very many pieces is kept, not
//! given up, by a service with the memory it has (`budget/`): the pool opens,
//! serves and goes on, and says once that it keeps the commit.
//!
//! No test harness.

mod budget;

use budget::{Rig, SPARE, said};
use nacre_files::proto::{DURABLE, ROOT_HANDLE, kind, op};
use nacre_fs::{Durability, FormatOptions, Fs, Retention, Stamp};

/// Free runs the removed file leaves, about.
const RUNS: u64 = 150 << 10;

/// Writes the chunks `0, step, 2 * step ..` of `count`, many to a commit.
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

fn give_up_all_but(fs: &mut Fs<budget::Drive>) {
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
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

/// A file in chunks of 4 KiB with every second one written again, so that they
/// lie apart, and then removed: one commit alone holds it.
fn make(drive: budget::Drive) -> u64 {
    let pool = Fs::format(drive, FormatOptions { pool: *b"file large pl!!!", retention: Retention::DEFAULT, ..FormatOptions::default() });
    let mut fs = pool.unwrap();
    fs.set_time(Stamp { boot: [7; 16], monotonic: 1, wall: Some(1_800_000_000) });
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    write(&mut fs, &file, 1, 2 * RUNS);
    write(&mut fs, &file, 2, RUNS);
    give_up_all_but(&mut fs);
    give_up_all_but(&mut fs);
    let held = fs.head();
    let mut txn = fs.begin();
    fs.remove(&mut txn, &root, "f").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    held
}

/// Days of requests: retention comes to every commit.
fn serve(rig: &mut Rig, held: u64, name: &str) {
    rig.now += 400 * 86_400_000_000_000;
    let file = rig.create(0, ROOT_HANDLE, 0, name, kind::FILE);
    for _ in 0..100 {
        rig.now += 61_000_000_000;
        rig.ok(0, op::WRITE | DURABLE, [file, 0, 0, 4096], &[5; 4096]);
    }
    assert_eq!(rig.ok(0, op::READ, [file, 0, 0, 4096], &[])[0], 4096);
    let fs = rig.service.fs().unwrap();
    assert!(fs.commits().unwrap().iter().any(|c| c.sequence == held), "the commit is gone");
    assert_eq!(fs.take_kept_commits(), 1);
    assert_eq!(fs.take_kept_commits(), 0);
}

fn main() {
    let drive = budget::drive(RUNS * 6, *b"file large pl!!!");
    let held = make(drive);
    for name in ["first start", "second start"] {
        let mut rig = budget::start(drive);
        serve(&mut rig, held, name);
        said(name);
        let (ever, heap) = budget::ever();
        assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
    }
}
