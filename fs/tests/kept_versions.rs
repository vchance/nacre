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
        }
    }
}
