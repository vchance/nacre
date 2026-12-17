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
    let mut fs = fresh(512);
    let root = fs.root();
    let file = with(&mut fs, Durability::Durable, |fs, txn| fs.create_file(txn, &root, "f")).unwrap();
    let mut txn = fs.begin();
    assert_eq!(fs.set_no_history(&mut txn, &file).unwrap_err(), Error::InvalidArgument);
}

#[test]
fn convert_keeps_both_contents_and_the_label() {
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
    let mut fs = fresh(256);
    let image = fs.device().image().to_vec();
    assert_eq!(fs.convert().unwrap_err(), Error::NoSpace);
    assert!(!fs.info().failed);
    assert_eq!(fs.device().image(), image.as_slice());
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(fs.format_version(), 1);
    sound(&mut fs).unwrap();
}
