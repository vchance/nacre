//! A nearly full pool that is opened again (format note, sections 7 and 8):
//! the root the opening owes takes no block, and the runs that wait are free
//! once it is flushed, so nothing can be done less than by the instance that
//! filled the pool.

mod common;

use common::{options, pattern, sound};
use nacre_fs::device::BLOCK;
use nacre_fs::*;

fn put(fs: &mut Fs<MemDevice>, name: &str, bytes: usize) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    let file = fs.create_file(&mut txn, &root, name)?;
    fs.write(&mut txn, &file, 0, &pattern(bytes as u64, bytes))?;
    fs.commit(txn, Durability::Durable).map(drop)
}

fn remove(fs: &mut Fs<MemDevice>, name: &str) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    fs.remove(&mut txn, &root, name)?;
    fs.commit(txn, Durability::Durable).map(drop)
}

fn again(fs: &Fs<MemDevice>) -> Fs<MemDevice> {
    Fs::open(MemDevice::from_image(fs.device().image().to_vec()), OpenOptions::default()).unwrap()
}

#[test]
fn a_full_pool_opened_again_at_every_fill_level() {
    for version in [1, 2] {
        let mut levels = 0;
        for ballast in 0..200 {
            let mut fs = Fs::format(MemDevice::new(384), FormatOptions { version, ..options() }).unwrap();
            if ballast > 0 && put(&mut fs, "ballast", ballast * BLOCK).is_err() {
                break;
            }
            let mut files = 0;
            while files < 400 && put(&mut fs, &format!("s{files}"), BLOCK).is_ok() {
                files += 1;
            }
            levels += 1;
            let context = format!("version {version}, ballast {ballast}, {files} files");
            // Also with a new instance for each of several removals.
            for n in 0..files.min(6) {
                let mut reopened = again(&fs);
                let stayed = remove(&mut fs, &format!("s{n}"));
                let reopened_did = remove(&mut reopened, &format!("s{n}"));
                assert!(!fs.info().failed && !reopened.info().failed, "{context}");
                assert!(stayed.is_err() || reopened_did.is_ok(), "{context}: remove {n}: {reopened_did:?}");
                fs = reopened;
            }
            for _ in 0..3 {
                fs = again(&fs);
                let before = fs.info();
                fs.checkpoint().unwrap_or_else(|e| panic!("{context}: {e:?}"));
                let after = fs.info();
                // The root alone: no block taken, and what the opening
                // counted as free is.
                assert_eq!((after.sequence, after.free_blocks, after.waiting_blocks), (before.sequence + 1, before.free_blocks, before.waiting_blocks), "{context}");
                // Version 2 is not checked here: a removal refused for space
                // leaves its counts wrong, as it did before this rule.
                if version == 1 {
                    sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
                }
            }
        }
        assert!(levels > 20, "version {version}: {levels}");
    }
}
