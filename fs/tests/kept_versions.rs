//! Marking a file kept, clearing the mark and giving up history right after,
//! on format 2, with the power cut at every point: no version is ever left
//! as a record without its content, which `check` names.

use nacre_fs::device::{Fate, crash_image};
use nacre_fs::{Durability, FaultDevice, FileFlags, FormatOptions, Fs, MemDevice, OpenOptions};

#[test]
fn mark_clear_and_give_up_under_power_cuts() {
    let options = FormatOptions { version: 2, ..FormatOptions::default() };
    let formatted = Fs::format(MemDevice::new(1024), options).unwrap().into_device().image().to_vec();
    let mut fs = Fs::open(FaultDevice::from_image(formatted.clone()), OpenOptions::default()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NONE).unwrap();
    fs.write(&mut txn, &file, 0, &[1; 8192]).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let written = fs.head();
    let mark = |fs: &mut Fs<FaultDevice>, on| {
        let mut txn = fs.begin();
        fs.set_never_purge(&mut txn, &file, on).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.head()
    };
    let marked = mark(&mut fs, true);
    let mut txn = fs.begin();
    fs.write(&mut txn, &file, 0, &[2; 4096]).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let rewritten = fs.head();
    fs.drop_commit(marked).unwrap();
    fs.checkpoint().unwrap();
    mark(&mut fs, false);
    fs.drop_commit(written).unwrap();
    fs.checkpoint().unwrap();

    let device = fs.device();
    let log = device.log();
    let fates: [fn(usize) -> Fate; 4] =
        [|_| Fate::Lost, |_| Fate::Kept, |at| Fate::Prefix(1 + at % 7), |at| Fate::Mixed(at as u64)];
    for cut in 0..=log.len() {
        for fate in fates {
            let image = crash_image(&formatted, log, cut, &mut |at| fate(at));
            let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
            let report = fs.check().unwrap();
            assert!(report.ok(), "cut {cut}: {:?}", report.errors);
            // Nothing a listed commit names is gone.
            let root = fs.root();
            for commit in fs.commits().unwrap() {
                let dir = fs.open_at(&root, commit.sequence).unwrap();
                let Ok(file) = fs.lookup(None, &dir, "f") else { continue };
                let bytes = fs.read(None, &file, 0, 8192).unwrap();
                if bytes.is_empty() {
                    continue;
                }
                let first = if commit.sequence >= rewritten { 2 } else { 1 };
                assert!(bytes[..4096] == [first; 4096] && bytes[4096..] == [1; 4096], "cut {cut}: commit {}", commit.sequence);
            }
        }
    }
}

/// The attributes of a file made without history, as a kept commit names them,
/// after they have changed: as in format 1.
#[test]
fn a_file_without_history_keeps_the_attributes_a_commit_names() {
    let read = |version| {
        let options = FormatOptions { version, ..FormatOptions::default() };
        let mut fs = Fs::format(MemDevice::new(1024), options).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NO_HISTORY).unwrap();
        fs.set_attr(&mut txn, &file, "user.a", Some(b"first")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let kept = fs.head();
        let mut txn = fs.begin();
        fs.set_attr(&mut txn, &file, "user.a", Some(b"second")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let dir = fs.open_at(&root, kept).unwrap();
        let found = fs.lookup(None, &dir, "f").and_then(|file| fs.get_attr(None, &file, "user.a"));
        println!("format {version}: {found:?}");
        found
    };
    let (one, two) = (read(1), read(2));
    assert_eq!(one, Ok(Some(b"first".to_vec())));
    assert_eq!(two, one);
}
