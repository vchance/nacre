//! Changes of a file's metadata and of its bytes, in every order.

mod common;

use common::{fresh, sound, with};
use nacre_fs::*;

/// A change of bytes after one of metadata keeps the bytes it does not write:
/// whatever changed the metadata, whether checkpoints came between, and
/// whether the file is small enough for its record.
#[test]
fn a_write_after_a_change_of_metadata_keeps_the_other_bytes() {
    let length = |small: bool| if small { 1500 } else { 6000 };
    for variant in 0..64 {
        let [small, link, first, between, truncate, marked] = [0, 1, 2, 3, 4, 5].map(|bit| variant & 1 << bit != 0);
        let how = |durable| if durable { Durability::Durable } else { Durability::Atomic };
        let mut fs = fresh(2048);
        let root = fs.root();
        let flags = if marked { FileFlags::NO_HISTORY } else { FileFlags(0) };
        let mut wanted = common::pattern(variant, length(small));
        let file = with(&mut fs, how(first), |fs, txn| {
            let file = fs.create_file_flagged(txn, &root, "f", 12, flags)?;
            fs.write(txn, &file, 0, &wanted)?;
            Ok(file)
        })
        .unwrap();
        let snapshot = first.then(|| (fs.head(), wanted.clone()));
        with(&mut fs, how(between), |fs, txn| {
            if link {
                fs.link(txn, &file, &root, "second")
            } else {
                fs.set_attr(txn, &file, "user.note", Some(b"n"))
            }
        })
        .unwrap();
        assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), wanted, "variant {variant}, metadata");
        if between {
            sound(&mut fs).unwrap_or_else(|e| panic!("variant {variant}, metadata: {e}"));
        }
        with(&mut fs, how(between), |fs, txn| {
            if truncate {
                fs.truncate(txn, &file, wanted.len() as u64 - 100)
            } else {
                fs.write(txn, &file, 10, &[9; 300])
            }
        })
        .unwrap();
        if truncate {
            wanted.truncate(wanted.len() - 100);
        } else {
            wanted[10..310].fill(9);
        }
        assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), wanted, "variant {variant}");
        fs.checkpoint().unwrap();
        let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
        assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), wanted, "variant {variant}, opened again");
        if let Some((sequence, bytes)) = snapshot.filter(|_| !marked) {
            let old = fs.open_at(&file, sequence).unwrap();
            assert_eq!(fs.read(None, &old, 0, 8192).unwrap(), bytes, "variant {variant}, before");
            fs.drop_commit(sequence).unwrap();
            fs.checkpoint().unwrap();
            assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), wanted, "variant {variant}, dropped");
        }
        sound(&mut fs).unwrap_or_else(|e| panic!("variant {variant}: {e}"));
    }
}

/// A file the transaction has made is in no tree yet: removing or cutting it
/// there still finds the chunks it wrote.
#[test]
fn a_file_made_and_removed_or_cut_at_once_leaves_no_chunks() {
    for variant in 0..6 {
        let flags = if variant % 2 == 0 { FileFlags(0) } else { FileFlags::NO_HISTORY };
        let mut fs = fresh(2048);
        let root = fs.root();
        with(&mut fs, Durability::Atomic, |fs, txn| {
            let file = fs.create_file_flagged(txn, &root, "f", 12, flags)?;
            fs.write(txn, &file, 0, &[1; 3 * 4096])?;
            match variant / 2 {
                0 => fs.remove(txn, &root, "f"),
                1 => fs.truncate(txn, &file, 100),
                _ => {
                    fs.truncate(txn, &file, 100)?;
                    fs.truncate(txn, &file, 3 * 4096)
                }
            }
        })
        .unwrap();
        if variant / 2 != 0 {
            let file = fs.lookup(None, &root, "f").unwrap();
            let length = if variant / 2 == 1 { 100 } else { 3 * 4096 };
            let mut wanted = vec![1; 100];
            wanted.resize(length, 0);
            assert_eq!(fs.read(None, &file, 0, 1 << 16).unwrap(), wanted, "variant {variant}");
        }
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap_or_else(|e| panic!("variant {variant}: {e}"));
    }
}

/// A transaction changes the metadata of a file it wrote, after another's
/// commit: the bytes stay its own.
#[test]
fn bytes_stay_their_writers_when_another_commit_comes_between() {
    for written_later in [false, true] {
        let mut fs = fresh(4096);
        let root = fs.root();
        if written_later {
            with(&mut fs, Durability::Atomic, |fs, txn| fs.create_file(txn, &root, "b").map(drop)).unwrap();
        }
        let (mut one, mut two) = (fs.begin(), fs.begin());
        fs.create_file(&mut one, &root, "a").unwrap();
        let b = if written_later {
            let b = fs.lookup(Some(&mut two), &root, "b").unwrap();
            fs.write(&mut two, &b, 0, &[7; 5000]).unwrap();
            b
        } else {
            fs.create_file(&mut two, &root, "b").unwrap()
        };
        // Durable: the pool's next sequence moves on between.
        fs.commit(one, Durability::Durable).unwrap();
        fs.set_attr(&mut two, &b, "user.a", Some(b"x")).unwrap();
        fs.commit(two, Durability::Atomic).unwrap();
        let b = fs.lookup(None, &root, "b").unwrap();
        let wanted = if written_later { vec![7; 5000] } else { Vec::new() };
        assert_eq!(fs.read(None, &b, 0, 8192).unwrap(), wanted);
        fs.checkpoint().unwrap();
        sound(&mut fs).unwrap();
    }
}
