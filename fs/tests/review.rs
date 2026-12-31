//! What a review asked to be shown.

use nacre_fs::{Durability, Error, FormatOptions, Fs, MemDevice, OpenOptions};

const BLOCK: usize = 4096;

fn pool(version: u32, blocks: u64) -> Vec<u8> {
    let options = FormatOptions { version, ..FormatOptions::default() };
    let mut fs = Fs::format(MemDevice::new(blocks), options).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    fs.create_file(&mut txn, &root, "f").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let image = fs.into_device().image().to_vec();
    image
}

/// The partition grew and the first label is gone: the second one is inside the
/// device, where the pool ends.
#[test]
fn the_second_label_is_found_on_a_device_larger_than_the_pool() {
    let mut image = pool(1, 1024);
    image.resize(3000 * BLOCK, 0);
    image[..BLOCK].fill(0);
    let fs = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default()).unwrap();
    assert_eq!(fs.info().blocks, 1024);
    // With no root of ours nothing is searched for.
    image[BLOCK..65 * BLOCK].fill(0);
    let opened = Fs::open(MemDevice::from_image(image), OpenOptions::default());
    assert!(matches!(opened.map(drop), Err(Error::NotFormatted)));
}

/// What the file service asks for.
#[test]
fn a_version_2_pool_is_refused_where_that_is_asked() {
    let image = pool(2, 1024);
    let refusing = OpenOptions { refuse_version_2: true, ..OpenOptions::default() };
    let opened = Fs::open(MemDevice::from_image(image.clone()), refusing);
    assert!(matches!(opened.map(drop), Err(Error::Version(2))));
    Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
}
