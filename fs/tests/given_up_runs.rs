//! What is given up is written down as it goes, also where each part joins
//! the one before it and the map of waiting runs does not grow.

use nacre_fs::*;

/// A file without history cut from its end a chunk at a time, one change each:
/// every block freed lies just below the last.
#[test]
fn cuts_that_join_are_written_too() {
    const CHUNKS: u64 = 20_000;
    let mut fs = Fs::format(MemDevice::new(3 * CHUNKS), FormatOptions::default()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NO_HISTORY).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    for part in 0..CHUNKS.div_ceil(1024) {
        let mut txn = fs.begin();
        for n in part * 1024..CHUNKS.min((part + 1) * 1024) {
            fs.write(&mut txn, &file, n * 4096, &[1; 4096]).unwrap();
        }
        fs.commit(txn, Durability::Atomic).unwrap();
    }
    fs.checkpoint().unwrap();
    let before = fs.info().sequence;
    for n in (0..CHUNKS).rev() {
        let mut txn = fs.begin();
        fs.truncate(&mut txn, &file, n * 4096).unwrap();
        fs.commit(txn, Durability::Atomic).unwrap();
    }
    // A checkpoint for every 8,192 at least.
    assert!(fs.info().sequence >= before + 2, "{} after {before}", fs.info().sequence);
    fs.checkpoint().unwrap();
    assert!(fs.check().unwrap().errors.is_empty());
}
