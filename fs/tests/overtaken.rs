//! A transaction whose view another commit has made not fit together: it has a
//! record of its own, and the items beside it are the head's. That is a lost
//! race and is answered as one, not as damage.

mod common;

use common::options;
use nacre_fs::*;

const VERSIONS: [u32; 2] = [1, 2];

fn pool(version: u32) -> Fs<MemDevice> {
    Fs::format(MemDevice::new(2048), FormatOptions { version, ..options() }).unwrap()
}

fn commit(fs: &mut Fs<MemDevice>, change: impl FnOnce(&mut Fs<MemDevice>, &mut Txn)) {
    let mut txn = fs.begin();
    change(fs, &mut txn);
    fs.commit(txn, Durability::Atomic).unwrap();
}

/// A pool with a small file `f`, which is inline.
fn with_file(version: u32) -> (Fs<MemDevice>, Handle) {
    let mut fs = pool(version);
    let root = fs.root();
    commit(&mut fs, |fs, t| {
        let f = fs.create_file(t, &root, "f").unwrap();
        fs.write(t, &f, 0, b"small").unwrap();
    });
    let f = fs.lookup(None, &root, "f").unwrap();
    (fs, f)
}

/// Each way a transaction comes to hold `f`'s record, and each way another
/// commit then changes `f`: what the transaction's operations answer is what
/// they would have, or `Conflict`, and its commit is `Conflict`.
#[test]
fn a_file_changed_by_two_is_a_lost_race_and_not_damage() {
    type Hold = fn(&mut Fs<MemDevice>, &mut Txn, &Handle);
    let holds: [(&str, Hold); 2] = [
        ("an attribute", |fs, t, f| fs.set_attr(t, f, "user.a", Some(b"x")).unwrap()),
        ("a mark", |fs, t, f| fs.set_never_purge(t, f, true).unwrap()),
    ];
    for version in VERSIONS {
        for (held, hold) in holds {
            for length in [9000, 9, 0] {
                let what = format!("format {version}, holds {held}, then {length} bytes");
                let (mut fs, f) = with_file(version);
                let mut txn = fs.begin();
                hold(&mut fs, &mut txn, &f);
                commit(&mut fs, |fs, t| {
                    if length == 0 {
                        fs.truncate(t, &f, 0).unwrap();
                    } else {
                        fs.write(t, &f, 0, &vec![7; length]).unwrap();
                    }
                });
                let answers = [
                    fs.read(Some(&mut txn), &f, 0, 100).err(),
                    fs.write(&mut txn, &f, 1, b"y").err(),
                    fs.append(&mut txn, &f, b"y").err(),
                    fs.truncate(&mut txn, &f, 2).err(),
                    fs.truncate(&mut txn, &f, 9000).err(),
                ];
                for answer in &answers {
                    assert!(matches!(answer, None | Some(Error::Conflict)), "{what}: {answers:?}");
                }
                assert_eq!(fs.commit(txn, Durability::Atomic), Err(Error::Conflict), "{what}");
                fs.checkpoint().unwrap();
                assert!(fs.check().unwrap().ok(), "{what}");
            }
        }
    }
}

/// A name a transaction moved, whose file another commit removed.
#[test]
fn a_name_of_a_file_removed_by_another_is_a_lost_race() {
    for version in VERSIONS {
        let (mut fs, _) = with_file(version);
        let root = fs.root();
        let mut txn = fs.begin();
        fs.rename(&mut txn, &root, "f", &root, "g").unwrap();
        commit(&mut fs, |fs, t| fs.remove(t, &root, "f").unwrap());
        assert_eq!(fs.remove(&mut txn, &root, "g"), Err(Error::Conflict), "format {version}");
    }
}
