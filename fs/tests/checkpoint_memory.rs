//! A checkpoint that writes its changed nodes early
//! (`docs/design-checkpoint-memory.md`).

use nacre_fs::{Durability, FaultDevice, FormatOptions, Fs, MemDevice, OpenOptions};

const BLOCKS: u64 = 16 << 10;
const CHUNKS: u64 = 3000;

/// A file of 4 KiB chunks with every second one written again and no history:
/// some 1,500 free runs.
fn image() -> Vec<u8> {
    let mut fs = Fs::format(MemDevice::new(BLOCKS), FormatOptions::default()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    for n in 0..CHUNKS {
        fs.write(&mut txn, &file, n << 12, &[1; 4096]).unwrap();
    }
    fs.commit(txn, Durability::Durable).unwrap();
    let mut txn = fs.begin();
    for n in 0..CHUNKS / 2 {
        fs.write(&mut txn, &file, (2 * n) << 12, &[2; 4096]).unwrap();
    }
    fs.commit(txn, Durability::Durable).unwrap();
    for commit in fs.commits().unwrap() {
        if commit.sequence != fs.head() {
            fs.drop_commit(commit.sequence).unwrap();
        }
    }
    for n in 0..5 {
        let mut txn = fs.begin();
        fs.create_file(&mut txn, &root, &format!("t{n}")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    fs.into_device().image().to_vec()
}

/// A change that takes blocks all over the free map, made durable.
fn change(fs: &mut Fs<FaultDevice>) -> Result<(), nacre_fs::Error> {
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.lookup(Some(&mut txn), &root, "f")?;
    for n in 0..CHUNKS / 4 {
        fs.write(&mut txn, &file, (4 * n + 1) << 12, &[3; 4096])?;
    }
    fs.commit(txn, Durability::Durable).map(drop)
}

fn opened(image: &[u8]) -> Fs<FaultDevice> {
    let mut fs = Fs::open(FaultDevice::from_image(image.to_vec()), OpenOptions::default()).unwrap();
    fs.set_spill_nodes(1);
    fs
}

fn sound(image: &[u8]) -> u8 {
    let mut fs = Fs::open(MemDevice::from_image(image.to_vec()), OpenOptions::default()).unwrap();
    let report = fs.check().unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let root = fs.root();
    let file = fs.lookup(None, &root, "f").unwrap();
    let at = fs.read(None, &file, 1 << 12, 1).unwrap()[0];
    for n in [5u64, 1001, 2997] {
        assert_eq!(fs.read(None, &file, n << 12, 1).unwrap()[0], at, "half of a change");
    }
    at
}

#[test]
fn a_write_that_fails_at_any_point_leaves_the_pool_sound() {
    let image = image();
    let mut fs = opened(&image);
    let before = fs.written().flushes;
    change(&mut fs).unwrap();
    let flushes = fs.written().flushes - before;
    assert_eq!(fs.device().overlaps, 0);
    let writes = fs.device().counts.writes;
    assert!(flushes > 3, "nothing was written early: {flushes} flushes");
    assert_eq!(sound(fs.device().image()), 3);

    for after in 0..writes {
        let mut fs = opened(&image);
        fs.device_mut().fail_writes_after = Some(after);
        if change(&mut fs).is_ok() {
            continue;
        }
        sound(fs.device().image());
    }
}
