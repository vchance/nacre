//! Version 2: a file's versions share only that file's bytes, a snapshot
//! names them, and a version-1 pool converts in one checkpoint.

mod common;

use common::{fresh, options, sound, with};
use nacre_fs::device::BLOCK;
use nacre_fs::format::{Label, VERSION_2};
use nacre_fs::*;

fn v2(blocks: u64) -> Fs<MemDevice> {
    let mut options = options();
    options.version = VERSION_2;
    Fs::format(MemDevice::new(blocks), options).unwrap()
}

#[test]
fn a_new_pool_is_version_2_and_its_label_stays_1() {
    let mut fs = v2(512);
    assert_eq!(fs.format_version(), 2);
    let label = Label::decode(&fs.device().image()[..BLOCK]).unwrap();
    assert_eq!(label.version, 1);
    let root = fs.root();
    assert!(fs.list(None, &root, None, 8).unwrap().is_empty());
    sound(&mut fs).unwrap();

    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(fs.format_version(), 2);
    sound(&mut fs).unwrap();
}

#[test]
fn two_contents_of_one_file_both_read() {
    let mut fs = v2(2048);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| {
        let file = fs.create_file_with(txn, &root, "f", 12)?;
        let mut bytes = vec![1u8; 8192];
        bytes[4096..].fill(2);
        fs.write(txn, &file, 0, &bytes)?;
        Ok(file)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, txn| fs.write(txn, &file, 0, &[9u8; 4096])).unwrap();

    let old = fs.open_at(&file, first).unwrap();
    let mut expect = vec![1u8; 8192];
    expect[4096..].fill(2);
    assert_eq!(fs.read(None, &old, 0, 8192).unwrap(), expect);
    let mut now = vec![9u8; 4096];
    now.extend(std::iter::repeat_n(2, 4096));
    assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), now);
    sound(&mut fs).unwrap();
}

#[test]
fn an_attribute_change_keeps_the_old_bytes() {
    let mut fs = v2(2048);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| {
        let file = fs.create_file_with(txn, &root, "f", 12)?;
        fs.write(txn, &file, 0, &vec![7u8; 8192])?;
        Ok(file)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, txn| {
        fs.set_attr(txn, &file, "user.note", Some(b"n"))?;
        Ok(())
    })
    .unwrap();
    let old = fs.open_at(&file, first).unwrap();
    assert_eq!(fs.read(None, &old, 0, 8192).unwrap(), vec![7u8; 8192]);
    assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), vec![7u8; 8192]);
    assert_eq!(fs.get_attr(None, &file, "user.note").unwrap().as_deref(), Some(&b"n"[..]));
    sound(&mut fs).unwrap();
}

#[test]
fn set_no_history_hides_old_bytes_and_keeps_the_name() {
    let mut fs = v2(2048);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| {
        let file = fs.create_file_with(txn, &root, "f", 12)?;
        fs.write(txn, &file, 0, b"hello")?;
        fs.set_attr(txn, &file, "user.note", Some(b"kept"))?;
        Ok(file)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, txn| {
        fs.truncate(txn, &file, 0)?;
        fs.write(txn, &file, 0, b"hi")
    })
    .unwrap();
    let mut txn = fs.begin();
    fs.set_no_history(&mut txn, &file).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();

    let old = fs.open_at(&file, first).unwrap();
    assert_eq!(fs.read(None, &old, 0, 8).unwrap_err(), Error::NoHistory);
    assert_eq!(fs.versions(&old).unwrap_err(), Error::NoHistory);
    assert_eq!(fs.get_attr(None, &old, "user.note").unwrap().as_deref(), Some(&b"kept"[..]));
    assert_eq!(fs.stat(None, &old).unwrap().size, 5);
    assert_eq!(fs.read(None, &file, 0, 8).unwrap(), b"hi");
    assert_eq!(fs.versions(&file).unwrap().len(), 1);
    let mut txn = fs.begin();
    assert_eq!(fs.set_no_history(&mut txn, &file), Ok(()));
    sound(&mut fs).unwrap();
}

#[test]
fn dropping_a_snapshot_keeps_a_never_purge_version() {
    let mut fs = v2(2048);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| {
        let file = fs.create_file_flagged(txn, &root, "f", 12, FileFlags::NEVER_PURGE)?;
        fs.write(txn, &file, 0, &[1u8; 4096])?;
        Ok(file)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, txn| fs.write(txn, &file, 0, &[2u8; 4096])).unwrap();
    assert!(fs.drop_commit(first).is_ok());
    fs.checkpoint().unwrap();
    assert_eq!(fs.read(None, &file, 0, 4096).unwrap(), vec![2u8; 4096]);
    assert_eq!(fs.open_at(&file, first).unwrap_err(), Error::NotFound);
    sound(&mut fs).unwrap();
}

#[test]
fn version_1_refuses_set_no_history() {
    common::VERSION.set(1);
    let mut fs = fresh(512);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| fs.create_file(txn, &root, "f")).unwrap();
    let mut txn = fs.begin();
    assert_eq!(fs.set_no_history(&mut txn, &file).unwrap_err(), Error::InvalidArgument);
}

#[test]
fn convert_keeps_both_contents_and_the_label() {
    common::VERSION.set(1);
    let mut fs = fresh(2048);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| {
        let file = fs.create_file_with(txn, &root, "f", 12)?;
        let mut bytes = vec![1u8; 8192];
        bytes[4096..].fill(2);
        fs.write(txn, &file, 0, &bytes)?;
        Ok(file)
    })
    .unwrap();
    let first = fs.head();
    with(&mut fs, Durability::Durable, |fs, txn| fs.write(txn, &file, 0, &[9u8; 4096])).unwrap();
    fs.convert().unwrap();
    assert_eq!(fs.format_version(), 2);
    assert_eq!(Label::decode(&fs.device().image()[..BLOCK]).unwrap().version, 1);

    let old = fs.open_at(&file, first).unwrap();
    let mut expect = vec![1u8; 8192];
    expect[4096..].fill(2);
    assert_eq!(fs.read(None, &old, 0, 8192).unwrap(), expect);
    let mut now = vec![9u8; 4096];
    now.extend(std::iter::repeat_n(2, 4096));
    assert_eq!(fs.read(None, &file, 0, 8192).unwrap(), now);
    sound(&mut fs).unwrap();

    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(fs.format_version(), 2);
    sound(&mut fs).unwrap();
}

#[test]
fn convert_writes_nothing_when_the_new_trees_do_not_fit() {
    common::VERSION.set(1);
    let mut fs = fresh(256);
    let image = fs.device().image().to_vec();
    assert_eq!(fs.convert().unwrap_err(), Error::NoSpace);
    assert!(!fs.info().failed);
    assert_eq!(fs.device().image(), image.as_slice());
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(fs.format_version(), 1);
    sound(&mut fs).unwrap();
}

/// After a change of metadata alone the current version names the bytes of the
/// one before it. A change of bytes after that keeps those it does not write:
/// whatever changed the metadata, whether checkpoints came between, and
/// whether the file is small enough for its record.
#[test]
fn a_write_after_a_change_of_metadata_keeps_the_other_bytes() {
    let length = |small: bool| if small { 1500 } else { 6000 };
    for variant in 0..64 {
        let [small, link, first, between, truncate, marked] = [0, 1, 2, 3, 4, 5].map(|bit| variant & 1 << bit != 0);
        let how = |durable| if durable { Durability::Durable } else { Durability::Atomic };
        let mut fs = v2(2048);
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
        let mut fs = v2(2048);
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

/// The first write after a change of metadata takes over every chunk's item,
/// also within one checkpoint: the room for that is asked for, and a pool
/// without it says so and goes on.
#[test]
fn the_items_taken_over_after_a_change_of_metadata_are_admitted() {
    const CHUNKS: u64 = 10_000;
    let mut fs = v2(16 << 10);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| fs.create_file_with(txn, &root, "f", 12)).unwrap();
    for n in 0..CHUNKS / 2000 {
        with(&mut fs, Durability::Durable, |fs, txn| fs.write(txn, &file, n * 2000 * 4096, &vec![1; 2000 * 4096]))
            .unwrap();
    }
    let fill = with(&mut fs, Durability::Durable, |fs, txn| fs.create_file(txn, &root, "fill")).unwrap();
    let base = fs.into_device().into_image();
    // Fill levels at which the room not asked for was missing.
    let levels: &[u64] = if common::short() { &[11] } else { &[8, 11, 14] };
    for &level in levels {
        let mut fs = Fs::open(MemDevice::from_image(base.clone()), OpenOptions::default()).unwrap();
        let wanted = 790 + level * 20u64;
        let mut at = 0;
        while fs.info().free_blocks > wanted + 8 {
            let blocks = (fs.info().free_blocks - wanted).min(512);
            let piece = vec![2; blocks as usize * BLOCK];
            if with(&mut fs, Durability::Durable, |fs, txn| fs.write(txn, &fill, at, &piece)).is_err() {
                break;
            }
            at += piece.len() as u64;
        }
        fs.pin("head", fs.head()).unwrap();
        let attr = with(&mut fs, Durability::Atomic, |fs, txn| fs.set_attr(txn, &file, "user.a", Some(b"a")));
        let write = with(&mut fs, Durability::Atomic, |fs, txn| fs.write(txn, &file, 10, &[9; 5]));
        for result in [&attr, &write] {
            assert!(matches!(result, Ok(()) | Err(Error::NoSpace)), "level {level}: {result:?}");
        }
        fs.checkpoint().unwrap_or_else(|e| panic!("level {level}: {e:?}"));
        let got = fs.read(None, &file, 0, 4096).unwrap();
        let mut expect = vec![1; 4096];
        if write.is_ok() {
            expect[10..15].fill(9);
        }
        assert_eq!(got, expect, "level {level}");
        assert_eq!(fs.read(None, &file, (CHUNKS - 1) * 4096, 4096).unwrap(), vec![1; 4096], "level {level}");
        sound(&mut fs).unwrap_or_else(|e| panic!("level {level}: {e}"));
    }
}

/// A transaction changes the metadata of a file it wrote, after another's
/// commit: the bytes stay its own.
#[test]
fn bytes_stay_their_writers_when_another_commit_comes_between() {
    for written_later in [false, true] {
        let mut fs = v2(4096);
        let root = fs.root();
        if written_later {
            let mut first = fs.begin();
            fs.create_file(&mut first, &root, "b").unwrap();
            fs.commit(first, Durability::Atomic).unwrap();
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
        assert_eq!(fs.stat(None, &b).unwrap().size, if written_later { 5000 } else { 0 });
        sound(&mut fs);
    }
}
