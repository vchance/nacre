//! A file takes the chunk size the free space can give.

use nacre_fs::{Durability, FormatOptions, Fs, MemDevice};

/// Fills a pool with files of `4 << shift_blocks` KiB and removes every second
/// one, so that its free space is holes of that size, and one more file then
/// stored into them.
fn stored_into_holes(hole: usize, length: usize) -> u64 {
    let options = FormatOptions { version: 1, ..FormatOptions::default() };
    let mut fs = Fs::format(MemDevice::new(4096), options).unwrap();
    let root = fs.root();
    let mut names = 0;
    loop {
        let mut txn = fs.begin();
        let done = fs
            .create_file_with(&mut txn, &root, &format!("h{names}"), hole.ilog2() as u8)
            .and_then(|file| fs.write(&mut txn, &file, 0, &vec![1; hole]))
            .and_then(|()| fs.commit(txn, Durability::Durable).map(drop));
        if done.is_err() {
            break;
        }
        names += 1;
    }
    for n in (0..names).step_by(2) {
        let mut txn = fs.begin();
        fs.remove(&mut txn, &root, &format!("h{n}")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    // Their history too, or the blocks are not free.
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    // A few times more, so that what waits is free.
    for _ in 0..4 {
        let mut txn = fs.begin();
        fs.create_file(&mut txn, &root, "tick").unwrap();
        fs.remove(&mut txn, &root, "tick").unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.checkpoint().unwrap();
    }
    let mut txn = fs.begin();
    let file = fs.create_file(&mut txn, &root, "new").unwrap();
    let data = vec![2; length];
    fs.write(&mut txn, &file, 0, &data).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    assert_eq!(fs.read(None, &file, 0, length).unwrap(), data);
    assert!(fs.check().unwrap().errors.is_empty());
    fs.stat(None, &file).unwrap().chunk_size
}

#[test]
fn a_new_file_takes_the_chunk_that_fits_the_holes() {
    // Not 128 KiB, for which there is no room in one piece, and not 4 KiB.
    // Dropped nodes join some holes, so 32 KiB may do as well as 16.
    let chunk = stored_into_holes(16 << 10, 64 << 10);
    assert!((16 << 10..128 << 10).contains(&chunk), "{chunk}");
}
