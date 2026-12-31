//! A pool whose free space is in very many pieces opens in the memory the
//! service has (`budget/`).
//!
//! No test harness.

mod budget;

use budget::{SPARE, said};
use nacre_fs::{Durability, FormatOptions, Fs, MemDevice, Retention};

/// A pool image with about `runs` free runs of one block: a file in chunks of
/// 4 KiB, every second one written again, and no history.
fn pieces(runs: u64, pool: [u8; 16]) -> Vec<u8> {
    let options = FormatOptions { pool, retention: Retention::DEFAULT, ..FormatOptions::default() };
    let mut fs = Fs::format(MemDevice::new(runs * 6), options).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    let chunk = [0; 4096];
    for (step, count) in [(1, 2 * runs), (2, runs)] {
        for part in 0..count.div_ceil(1024) {
            let mut txn = fs.begin();
            for n in part * 1024..count.min((part + 1) * 1024) {
                fs.write(&mut txn, &file, n * step * 4096, &chunk).unwrap();
            }
            fs.commit(txn, Durability::Atomic).unwrap();
        }
        fs.checkpoint().unwrap();
    }
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    for _ in 0..4 {
        let mut txn = fs.begin();
        let name = format!("s{}", fs.head());
        fs.create_file(&mut txn, &root, &name).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    assert!(fs.check().unwrap().ok());
    fs.into_device().image().to_vec()
}

fn main() {
    let runs: u64 = std::env::var("K").map_or(150_000, |v| v.parse().unwrap());
    let pool = *b"file open pool!!";
    let drive = budget::drive(runs * 6, pool);
    let image = pieces(runs, pool);
    drive.load(&image);
    drop(image);
    let mut rig = budget::start(drive);
    said("opened and served");
    let free = rig.ok(0, nacre_files::proto::op::INFO, [0; 4], &[])[2];
    assert!(free > runs, "{free}");
    let (ever, heap) = budget::ever();
    println!("{ever} of {heap}");
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
}
