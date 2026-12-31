//! Removing, and cutting short, a file without history that lies in very many
//! pieces, at the service's heap (`budget/`): its blocks wait for reuse at
//! once, and what waits is written down as the pieces go.
//!
//! No test harness.

mod budget;

use budget::{SPARE, said};
use nacre_files::proto::{ROOT_HANDLE, op};
use nacre_fs::{Durability, FileFlags, FormatOptions, Fs, Retention};

/// Pieces of each of the two files.
const PIECES: u64 = 75_000;

/// Two files without history in chunks of 4 KiB, every second chunk written
/// again, so that the others lie apart.
fn make(drive: budget::Drive) {
    let pool = Fs::format(drive, FormatOptions { pool: *b"file removal pl!", retention: Retention::DEFAULT, ..FormatOptions::default() });
    let mut fs = pool.unwrap();
    let root = fs.root();
    for name in ["removed", "cut"] {
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, name, 12, FileFlags::NO_HISTORY).unwrap();
        fs.commit(txn, Durability::Atomic).unwrap();
        for step in [1, 2] {
            let count = 2 * PIECES / step;
            for part in 0..count.div_ceil(1024) {
                let mut txn = fs.begin();
                for n in part * 1024..count.min((part + 1) * 1024) {
                    fs.write(&mut txn, &file, n * step * 4096, &[0; 4096]).unwrap();
                }
                fs.commit(txn, Durability::Atomic).unwrap();
            }
            fs.checkpoint().unwrap();
        }
    }
}

fn main() {
    let drive = budget::drive(PIECES * 12, *b"file removal pl!");
    make(drive);
    let mut rig = budget::start(drive);
    let free = |rig: &mut budget::Rig| rig.ok(0, op::INFO, [0; 4], &[])[2];
    let before = free(&mut rig);
    rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, 7, 0], b"removed");
    said("removed");
    let file = rig.ok(0, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"cut")[0];
    rig.ok(0, op::TRUNCATE, [file, 0, 0, 0], &[]);
    said("cut short");
    assert!(free(&mut rig) > before, "nothing came back");
    let (ever, heap) = budget::ever();
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
}
