//! A nearly full pool that is opened again (format note, sections 7 and 8):
//! the root the opening owes takes no block where there is no room for a tree,
//! and the runs that wait are free once it is flushed, so nothing can be done less than by the instance that
//! filled the pool.

mod common;

use common::{options, pattern, sound};
use nacre_fs::device::BLOCK;
use nacre_fs::format::{DATA_FIRST, RootRecord, SLOTS};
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
                let before = fs.info().sequence;
                fs.checkpoint().unwrap_or_else(|e| panic!("{context}: {e:?}"));
                assert!(fs.info().sequence > before && !fs.durable_pending(), "{context}");
                sound(&mut fs).unwrap_or_else(|e| panic!("{context}: {e}"));
            }
        }
        assert!(levels > 20, "version {version}: {levels}");
    }
}

/// A data area with no room for a tree at all: the opening's root is a copy of
/// the one read. It is written all the same, and it is not a checkpoint of
/// trees ([`Fs::checkpointed`]).
#[test]
fn a_pool_with_no_room_for_a_tree_writes_a_copy_of_its_root() {
    // Pins take no account of space: as many as leave the pool tree nowhere
    // to be written again.
    let mut fs = (131..).find_map(|blocks| Fs::format(MemDevice::new(blocks), options()).ok()).unwrap();
    let head = fs.head();
    let mut found = None;
    for n in 0..2000 {
        if fs.pin(&format!("{n:0200}"), head).and_then(|()| fs.checkpoint()).is_err() {
            break;
        }
        let mut reopened = again(&fs);
        if reopened.checkpoint().is_ok() && reopened.checkpointed() == 0 {
            found = Some((n, again(&fs)));
            break;
        }
    }
    let (n, mut fs) = found.expect("a pool with no room for a tree");
    println!("after {n} pins");
    let before = fs.info();
    fs.checkpoint().unwrap();
    let after = fs.info();
    assert_eq!(fs.checkpointed(), 0);
    assert_eq!((after.sequence, after.free_blocks), (before.sequence + 1, before.free_blocks));
    assert!(!fs.durable_pending());
    sound(&mut fs).unwrap();
}

/// The root in the newest slot with a damaged tree: what a pool that was only
/// opened and synced, `quiet` times over, still has to step back to.
#[test]
fn quiet_openings_leave_an_older_tree_to_step_back_to() {
    for version in [1, 2] {
        let mut fs = Fs::format(MemDevice::new(1024), FormatOptions { version, ..options() }).unwrap();
        put(&mut fs, "a", 3 * BLOCK).unwrap();
        put(&mut fs, "b", 3 * BLOCK).unwrap();
        for quiet in 0..=70 {
            let newest = fs.info().sequence;
            let mut image = fs.device().image().to_vec();
            let slot = 1 + (newest % SLOTS) as usize;
            let root = RootRecord::decode(&image[slot * BLOCK..][..BLOCK], true).unwrap().unwrap();
            assert_eq!(root.sequence, newest);
            image[(DATA_FIRST + root.tree.address) as usize * BLOCK + 9] ^= 1;
            let context = format!("version {version}, {quiet} quiet openings");
            let refused = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default());
            assert!(matches!(refused, Err(Error::OlderRoot { readable, .. }) if readable + 1 == newest), "{context}: {:?}", refused.err());
            let options = OpenOptions { allow_rollback: true, ..OpenOptions::default() };
            let mut older = Fs::open(MemDevice::from_image(image), options).unwrap_or_else(|e| panic!("{context}: {e:?}"));
            let root = older.root();
            assert!(older.lookup(None, &root, "a").is_ok(), "{context}");
            older.checkpoint().unwrap();
            sound(&mut older).unwrap_or_else(|e| panic!("{context}: {e}"));
            // The next quiet opening.
            fs = again(&fs);
            fs.checkpoint().unwrap();
        }
    }
}

/// Version 2: dropping a commit replaces nodes of the object tree, also when
/// the volume did not change. They are recorded as free at that checkpoint, or
/// a restart forgets them and they have no owner.
#[test]
fn a_dropped_commit_leaves_no_block_without_an_owner_after_a_restart() {
    let mut fs = Fs::format(MemDevice::new(1024), FormatOptions { version: 2, ..options() }).unwrap();
    for n in 0..12 {
        put(&mut fs, &format!("f{n}"), 2 * BLOCK).unwrap();
        remove(&mut fs, &format!("f{n}")).unwrap();
    }
    for round in 0..6 {
        let oldest = fs.commits().unwrap().first().unwrap().sequence;
        fs.drop_commit(oldest).unwrap();
        fs.checkpoint().unwrap();
        fs = again(&fs);
        sound(&mut fs).unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
}

/// A removal that is refused for space leaves the counts right.
#[test]
fn a_refused_removal_leaves_no_block_without_an_owner() {
    let mut refused = 0;
    for ballast in 0..60 {
        let mut fs = Fs::format(MemDevice::new(384), FormatOptions { version: 2, ..options() }).unwrap();
        if ballast > 0 && put(&mut fs, "ballast", ballast * BLOCK).is_err() {
            break;
        }
        let mut files = 0;
        while files < 400 && put(&mut fs, &format!("s{files}"), BLOCK).is_ok() {
            files += 1;
        }
        for n in 0..files.min(6) {
            fs = again(&fs);
            refused += usize::from(remove(&mut fs, &format!("s{n}")).is_err());
            sound(&mut fs).unwrap_or_else(|e| panic!("ballast {ballast}, remove {n}: {e}"));
        }
    }
    println!("{refused} removals refused");
}
