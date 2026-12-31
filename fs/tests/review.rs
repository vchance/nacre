//! What a review asked to be shown.

use std::cell::Cell;
use std::rc::Rc;

use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, Durability, Error, FormatOptions, Fs, MemDevice, OpenOptions};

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

/// What the file service asks for.
#[test]
fn a_version_2_pool_is_refused_where_that_is_asked() {
    let image = pool(2, 1024);
    let refusing = OpenOptions { refuse_version_2: true, ..OpenOptions::default() };
    let opened = Fs::open(MemDevice::from_image(image.clone()), refusing);
    assert!(matches!(opened.map(drop), Err(Error::Version(2))));
    Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
}

fn searching() -> OpenOptions {
    OpenOptions { search_for_label: true, ..OpenOptions::default() }
}

fn refused(opened: Result<Fs<impl BlockDevice>, Error>) -> Error {
    opened.map(drop).unwrap_err()
}

/// A pool of 1024 blocks on a device of 3000, its first label gone.
fn grown() -> Vec<u8> {
    let mut image = pool(1, 1024);
    image.resize(3000 * BLOCK, 0);
    image[..BLOCK].fill(0);
    image
}

/// Changes a field of a label block and hashes it again.
fn relabel(block: &mut [u8], at: usize, value: &[u8]) {
    block[at..at + value.len()].copy_from_slice(value);
    let hash: [u8; 32] = nacre_fs::blake3::hash(&block[..224]).into();
    block[224..256].copy_from_slice(&hash);
}

/// The partition grew and the first label is gone: the second one is inside the
/// device, where the pool ends.
#[test]
fn the_second_label_is_found_on_a_device_larger_than_the_pool() {
    let mut image = grown();
    let fs = Fs::open(MemDevice::from_image(image.clone()), searching()).unwrap();
    assert_eq!(fs.info().blocks, 1024);
    // Not unless asked.
    let opened = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default());
    assert!(matches!(refused(opened), Error::NotFormatted));
    // With no root of ours nothing is searched for.
    image[BLOCK..129 * BLOCK].fill(0);
    assert!(matches!(refused(Fs::open(MemDevice::from_image(image), searching())), Error::NotFormatted));
}

/// A block that looks like the label of a pool ending there, further up than
/// the real one: it has no second ring behind it.
#[test]
fn content_that_looks_like_a_label_is_not_taken_for_one() {
    let mut image = grown();
    let mut made = image[1023 * BLOCK..1024 * BLOCK].to_vec();
    relabel(&mut made, 56, &2501u64.to_le_bytes());
    image[2500 * BLOCK..2501 * BLOCK].copy_from_slice(&made);
    let fs = Fs::open(MemDevice::from_image(image), searching()).unwrap();
    assert_eq!(fs.info().blocks, 1024);
}

/// A label of a version not known here says the pool has moved on, wherever it
/// is found.
#[test]
fn a_label_of_an_unknown_version_is_not_passed_over() {
    let mut newer = grown()[1023 * BLOCK..1024 * BLOCK].to_vec();
    relabel(&mut newer, 8, &9u32.to_le_bytes());
    let version = |image: Vec<u8>| matches!(refused(Fs::open(MemDevice::from_image(image), searching())), Error::Version(9));
    // In the first place, in the last, and where only the search looks.
    for at in [0, 2999, 1023] {
        let mut image = grown();
        image[at * BLOCK..(at + 1) * BLOCK].copy_from_slice(&newer);
        assert!(version(image), "at {at}");
    }
    // Not passed over for an older one at the end.
    let mut image = pool(1, 1024);
    image[..BLOCK].copy_from_slice(&newer);
    assert!(version(image));
}

/// Answers `left` reads and then is gone; block `bad` does not read at all.
struct Faulty {
    device: MemDevice,
    left: u32,
    bad: u64,
    gone: Rc<Cell<u32>>,
    /// Once gone, a bad block and not an absent device.
    medium: bool,
}

impl BlockDevice for Faulty {
    fn info(&self) -> DeviceInfo {
        self.device.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        if self.left == 0 {
            self.gone.set(self.gone.get() + 1);
            return Err(if self.medium { DeviceError::Medium(block) } else { DeviceError::Gone });
        }
        self.left -= 1;
        if (block..block + (buffer.len() / BLOCK) as u64).contains(&self.bad) {
            return Err(DeviceError::Medium(self.bad));
        }
        self.device.read(block, buffer)
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        self.device.write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.device.flush()
    }
}

#[test]
fn the_search_ends_when_the_device_is_gone() {
    let gone = Rc::new(Cell::new(0));
    let device = Faulty { device: MemDevice::from_image(grown()), left: 80, bad: u64::MAX, gone: gone.clone(), medium: false };
    assert!(Fs::open(device, searching()).is_err());
    assert_eq!(gone.get(), 1);
}

/// A drive pulled out, as the host tool's device tells it: a bad block, every
/// time.
#[test]
fn the_search_ends_when_nothing_reads_any_more() {
    let gone = Rc::new(Cell::new(0));
    let device = Faulty { device: MemDevice::from_image(grown()), left: 80, bad: u64::MAX, gone: gone.clone(), medium: true };
    assert!(Fs::open(device, searching()).is_err());
    assert!((128..150).contains(&gone.get()), "{} reads after the end", gone.get());
}

/// An unreadable block of ring A, which holds no root that is needed, ends
/// nothing.
#[test]
fn a_bad_block_in_the_first_ring_does_not_end_the_search() {
    let device = Faulty { device: MemDevice::from_image(grown()), left: u32::MAX, bad: 40, gone: Rc::default(), medium: false };
    assert_eq!(Fs::open(device, searching()).unwrap().info().blocks, 1024);
}
