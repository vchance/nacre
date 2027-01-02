//! When a partition is formatted and when it is left alone
//! (`docs/design-files-on-disk.md` section 5). Every refusal is checked to
//! leave each byte of the partition as it was.

use std::cell::RefCell;
use std::rc::Rc;

use nacre_files::open::{Holds, Opened, Refusal, holds, may_format, open_pool, open_volume, partition_info, volume_of};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo, MemDevice};
use nacre_fs::format::{Geometry, Label, RootRecord};
use nacre_fs::{Durability, Error, FormatOptions, Fs, OpenOptions};

/// A partition whose bytes the test still holds after the pool has it.
#[derive(Clone)]
struct Disk(Rc<RefCell<MemDevice>>);

const BLOCKS: u64 = 512;

impl Disk {
    fn from_image(image: Vec<u8>) -> Self {
        Self(Rc::new(RefCell::new(MemDevice::from_image(image))))
    }
    fn blank() -> Self {
        Self::from_image(vec![0; BLOCKS as usize * BLOCK])
    }
    fn image(&self) -> Vec<u8> {
        let mut out = vec![0; self.0.borrow().info().blocks as usize * BLOCK];
        self.0.borrow_mut().read(0, &mut out).unwrap();
        out
    }
}

impl BlockDevice for Disk {
    fn info(&self) -> DeviceInfo {
        self.0.borrow().info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.0.borrow_mut().read(block, buffer)
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        self.0.borrow_mut().write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.0.borrow_mut().flush()
    }
}

fn options() -> Option<FormatOptions> {
    Some(FormatOptions { pool: [7; 16], ..FormatOptions::default() })
}

fn formatted() -> Disk {
    let disk = Disk::blank();
    let (_, how) = open_pool(disk.clone(), options()).unwrap();
    assert_eq!(how, Opened::Formatted);
    disk
}

/// `image` is refused with `why`, by the rule and by the open, and is not
/// written.
fn refused(image: Vec<u8>, why: Refusal) {
    let mut disk = Disk::from_image(image.clone());
    assert_eq!(may_format(true, &mut disk), Err(why));
    assert!(open_pool(disk.clone(), options()).is_err());
    assert!(disk.image() == image, "a refused partition was written");
}

fn blank_with(at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut image = vec![0; BLOCKS as usize * BLOCK];
    image[at..at + bytes.len()].copy_from_slice(bytes);
    image
}

/// The start of a FAT32 volume.
fn fat() -> Vec<u8> {
    let mut image = blank_with(0, b"\xeb\x58\x90NACRE   ");
    image[82..90].copy_from_slice(b"FAT32   ");
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    image
}

fn random() -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..BLOCKS as usize * BLOCK)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn a_blank_partition_is_formatted_and_then_opened() {
    let disk = formatted();
    let (fs, how) = open_pool(disk, options()).unwrap();
    assert_eq!(how, Opened::Existing);
    assert!(!fs.info().read_only);
}

#[test]
fn a_fat_volume_is_left_alone() {
    refused(fat(), Refusal::Foreign);
}

#[test]
fn random_bytes_are_left_alone() {
    refused(random(), Refusal::Foreign);
}

#[test]
fn data_without_a_label_is_left_alone_wherever_it_is() {
    let size = BLOCKS as usize * BLOCK;
    // In ring A (where btrfs keeps its superblock), in ring B, in the middle
    // of the data area, and in the last bytes before ring B.
    for at in [16 * BLOCK, size - 3 * BLOCK, 200 * BLOCK + 17] {
        let why = if at == 200 * BLOCK + 17 { Refusal::NotBlank } else { Refusal::Checkpointed };
        refused(blank_with(at, b"not ours"), why);
    }
}

#[test]
fn a_nacre_type_is_required() {
    let mut disk = Disk::blank();
    assert_eq!(may_format(false, &mut disk), Err(Refusal::NotOurs));
    assert!(matches!(open_pool(disk.clone(), None), Err(Refusal::NotOurs)));
    assert!(disk.image().iter().all(|&b| b == 0));
}

#[test]
fn a_format_cut_before_its_first_checkpoint_is_redone() {
    let geometry = Geometry::new(BLOCKS).unwrap();
    for keep in [[true, true], [true, false], [false, true]] {
        let mut image = formatted().image();
        // Undo the checkpoint: empty the rings. Tree nodes stay, as a cut
        // during the first checkpoint would leave them.
        for ring in 0..2 {
            let at = geometry.slot(ring, 0) as usize * BLOCK;
            image[at..at + 64 * BLOCK].fill(0);
        }
        for (n, at) in geometry.labels().into_iter().enumerate() {
            if !keep[n] {
                image[at as usize * BLOCK..][..BLOCK].fill(0);
            }
        }
        let (_, how) = open_pool(Disk::from_image(image), options()).unwrap();
        assert_eq!(how, Opened::Formatted);
    }
}

#[test]
fn a_damaged_or_wrong_label_is_refused() {
    // A damaged label: the hash no longer matches.
    let mut image = blank_with(0, &formatted().image()[..BLOCK]);
    image[40] ^= 1;
    refused(image, Refusal::Foreign);
    // A label with other bytes in the rest of its block.
    let mut image = blank_with(0, &formatted().image()[..BLOCK]);
    image[1000] = 1;
    refused(image, Refusal::Foreign);
    // A label of a pool of another size.
    let label = Label::decode(&formatted().image()[..BLOCK]).unwrap();
    let other = Label { blocks: BLOCKS - 1, ..label };
    refused(blank_with(0, &other.encode()), Refusal::Foreign);
    // A valid label and one non-zero slot.
    let mut image = blank_with(0, &label.encode());
    image[5 * BLOCK] = 1;
    refused(image, Refusal::Checkpointed);
}

/// `image` with these blocks zeroed.
fn without(image: &[u8], blocks: impl IntoIterator<Item = u64>) -> Vec<u8> {
    let mut image = image.to_vec();
    for block in blocks {
        image[block as usize * BLOCK..][..BLOCK].fill(0);
    }
    image
}

#[test]
fn how_much_of_a_volume_a_partition_holds() {
    let geometry = Geometry::new(BLOCKS).unwrap();
    let [front, back] = geometry.labels();
    let ring = |n| geometry.slot(n, 0)..geometry.slot(n, 0) + 64;
    let whole = formatted().image();
    let larger = [whole.clone(), vec![0; 40 * BLOCK]].concat();
    // Written by a version not known here: its label, and only a root of it.
    let label = Label::decode(&whole[..BLOCK]).unwrap();
    let mut labelled = whole.clone();
    labelled[..BLOCK].copy_from_slice(&Label { version: 9, ..label }.encode());
    let slot = geometry.slot(0, 1) as usize * BLOCK;
    let root = RootRecord::decode(&whole[slot..][..BLOCK], true).unwrap().unwrap();
    let mut rooted = whole.clone();
    rooted[slot + BLOCK..][..BLOCK].copy_from_slice(&RootRecord { version: 9, sequence: 2, ..root }.encode());
    for (what, image, held) in [
        ("zeros", vec![0; BLOCKS as usize * BLOCK], Holds::Nothing),
        ("a FAT volume", fat(), Holds::Nothing),
        ("random bytes", random(), Holds::Nothing),
        ("too small for a volume", vec![0; 100 * BLOCK], Holds::Nothing),
        ("a volume", whole.clone(), Holds::Volume),
        ("its front label lost", without(&whole, [front]), Holds::Volume),
        ("its back label lost", without(&whole, [back]), Holds::Volume),
        ("one ring lost", without(&whole, ring(0)), Holds::Volume),
        ("the other ring lost", without(&whole, ring(1)), Holds::Volume),
        ("a label and a ring lost", without(&whole, ring(0).chain([front])), Holds::Volume),
        ("in a partition that grew", larger, Holds::Volume),
        ("a label of another version", labelled, Holds::Unknown),
        ("a root of another version", rooted, Holds::Unknown),
        ("both labels lost",without(&whole, [front, back]), Holds::Traces),
        ("a format that was cut", without(&whole, ring(0).chain(ring(1))), Holds::Traces),
    ] {
        let mut disk = Disk::from_image(image.clone());
        assert_eq!(holds(&mut disk), held, "{what}");
        assert!(disk.image() == image, "{what}: it was written");
    }
    // Any of them is taken before an empty one, and a whole volume that this
    // Nacre can open first.
    assert!(Holds::Volume > Holds::Unknown && Holds::Unknown > Holds::Traces);
    assert!(Holds::Traces > Holds::Unread && Holds::Unread > Holds::Nothing);
}

#[test]
fn the_label_and_the_root_must_be_of_one_volume() {
    // A root of another volume in the rings is not this label's.
    let other = Disk::blank();
    drop(open_pool(other.clone(), Some(FormatOptions { pool: [8; 16], ..FormatOptions::default() })).unwrap());
    let mut image = other.image();
    let label = formatted().image()[..BLOCK].to_vec();
    image[..BLOCK].copy_from_slice(&label);
    image[(BLOCKS as usize - 1) * BLOCK..].copy_from_slice(&label);
    assert_eq!(holds(&mut Disk::from_image(image)), Holds::Traces);
}

/// A partition of which these blocks do not read.
struct Bad(Disk, Vec<u64>);

impl BlockDevice for Bad {
    fn info(&self) -> DeviceInfo {
        self.0.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let end = block + (buffer.len() / BLOCK) as u64;
        match self.1.iter().find(|&&bad| (block..end).contains(&bad)) {
            Some(&bad) => Err(DeviceError::Medium(bad)),
            None => self.0.read(block, buffer),
        }
    }
    fn write(&mut self, _: u64, _: &[u8], _: bool) -> Result<(), DeviceError> {
        panic!("a partition that is looked at was written")
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        panic!("a partition that is looked at was flushed")
    }
}

#[test]
fn bad_blocks_do_not_hide_a_volume_nor_pass_for_an_empty_partition() {
    let geometry = Geometry::new(BLOCKS).unwrap();
    let [front, back] = geometry.labels();
    let (a, b) = (geometry.slot(0, 0), geometry.slot(1, 0));
    for (disk, bad, held) in [
        (formatted(), vec![front, a], Holds::Volume),
        (formatted(), vec![back, b], Holds::Volume),
        (formatted(), vec![a, b], Holds::Traces),
        (formatted(), vec![front, back], Holds::Traces),
        (formatted(), vec![front, back, a, b], Holds::Unread),
        (Disk::blank(), vec![a], Holds::Unread),
        (Disk::blank(), vec![], Holds::Nothing),
    ] {
        assert_eq!(holds(&mut Bad(disk, bad.clone())), held, "{bad:?}");
    }
}

#[test]
fn a_small_or_read_only_device_is_refused() {
    let mut small = Disk::from_image(vec![0; 100 * BLOCK]);
    assert_eq!(may_format(true, &mut small), Err(Refusal::TooSmall));
    let mut read_only = MemDevice::new(BLOCKS).read_only();
    assert_eq!(may_format(true, &mut read_only), Err(Refusal::ReadOnly));
}

#[test]
fn a_pool_whose_newest_root_does_not_read_opens_read_only_and_is_not_written() {
    let disk = formatted();
    let mut fs = Fs::open(disk.clone(), OpenOptions::default()).unwrap();
    let older = disk.image();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file(&mut txn, &root, "f").unwrap();
    fs.write(&mut txn, &file, 0, &vec![3; 100_000]).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    drop(fs);
    // Damage what the newest checkpoint wrote, but not its root record.
    let geometry = Geometry::new(BLOCKS).unwrap();
    let mut image = disk.image();
    for block in geometry.slot(0, 0) + 64..geometry.slot(1, 0) {
        let at = block as usize * BLOCK;
        if image[at..at + BLOCK] != older[at..at + BLOCK] {
            image[at..at + BLOCK].fill(0xee);
        }
    }
    let disk = Disk::from_image(image.clone());
    assert!(matches!(
        Fs::open(disk.clone(), OpenOptions::default()).map(drop),
        Err(Error::OlderRoot { .. })
    ));
    let (fs, how) = open_pool(disk.clone(), options()).unwrap();
    assert_eq!(how, Opened::OlderRoot);
    assert!(fs.info().read_only);
    drop(fs);
    assert!(disk.image() == image, "a read-only open wrote");
}

#[test]
fn the_cache_and_flush_of_the_device_decide_what_may_be_written() {
    // Write-through with no flush: durable as it is.
    let info = partition_info(BLOCKS, false, false, false);
    assert!(info.flush && !info.volatile_cache && !info.read_only);
    // A volatile cache: the flush is needed, and without it nothing is safe.
    assert!(partition_info(BLOCKS, true, true, false).flush);
    assert!(!partition_info(BLOCKS, true, false, false).flush);
    assert!(partition_info(BLOCKS, false, true, true).read_only);
}

/// A volume of two partitions, each written to.
fn of_two() -> (Vec<Vec<u8>>, [u8; 16]) {
    let mut fs = Fs::format(MemDevice::new(400), options().unwrap()).unwrap();
    fs.set_smallest_part(256);
    fs.join(MemDevice::new(300), [7; 16]).unwrap();
    let joined: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    assert_eq!(joined.len(), 2);
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file(&mut txn, &root, "f").unwrap();
    fs.write(&mut txn, &file, 0, &[5; 300_000]).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    let pool = fs.info().pool;
    (joined.into_iter().chain(fs.into_devices().into_iter().map(MemDevice::into_image)).collect(), pool)
}

/// Its partitions say which volume they are of; it opens with both, in any
/// order, and is never formatted; and what is said where one is missing.
#[test]
fn a_volume_of_two_partitions() {
    let (images, pool) = of_two();
    let device = |n: usize| MemDevice::from_image(images[n].clone());
    for n in 0..4 {
        assert_eq!(volume_of(&mut device(n)), Some(pool));
        assert_eq!(holds(&mut device(n)), Holds::Volume);
    }
    assert_eq!(volume_of(&mut MemDevice::new(300)), None);
    // By its second label, if the first is gone.
    let mut first_gone = images[2].clone();
    first_gone[..BLOCK].fill(0);
    assert_eq!(volume_of(&mut MemDevice::from_image(first_gone)), Some(pool));

    for order in [[2, 3], [3, 2]] {
        let (mut fs, how) = open_volume(order.map(device).into(), options()).unwrap();
        assert_eq!((how, fs.parts().len()), (Opened::Existing, 2));
        let root = fs.root();
        let file = fs.lookup(None, &root, "f").unwrap();
        assert_eq!(fs.read(None, &file, 0, 400_000).unwrap(), [5; 300_000]);
    }
    for (n, other) in [(2, [7; 16]), (3, nacre_fs::format::first_part(&pool))] {
        let why = open_volume(vec![device(n)], options()).err();
        assert_eq!(why, Some(Refusal::Pool(Error::MissingPart(other))));
        assert!(format!("{}", why.unwrap()).contains("missing"));
    }
    let twice = open_volume(vec![device(2), device(3), device(3)], options()).err();
    assert_eq!(twice, Some(Refusal::Pool(Error::CopiedPart)));
    // Right after the joining it can be read as it was before.
    let (fs, how) = open_volume(vec![device(0)], options()).unwrap();
    assert!(how == Opened::BeforeJoining && fs.info().read_only);
    // Two that are blank are never formatted.
    let blank = open_volume(vec![MemDevice::new(300), MemDevice::new(300)], options()).err();
    assert_eq!(blank, Some(Refusal::Pool(Error::NotFormatted)));
}

/// A service that is started again while a partition joins, or just after one
/// has left, is given that one too, and it may have no label yet, or still that of
/// what was in it, or none any more (`docs/design-strands.md` 7.3): the volume opens without it. One that is a
/// part is missed as ever, whatever is given in its place.
#[test]
fn a_partition_that_was_only_to_join_is_left_out() {
    let (images, pool) = of_two();
    let device = |n: usize| MemDevice::from_image(images[n].clone());
    let blank = || MemDevice::new(300);
    let other = || Fs::format(MemDevice::new(300), nacre_fs::FormatOptions { pool: [3; 16], ..options().unwrap() }).unwrap().into_devices().remove(0);
    for stranger in [blank as fn() -> MemDevice, other] {
        let (fs, how) = open_volume(vec![device(2), device(3), stranger()], options()).unwrap();
        assert_eq!((how, fs.parts().len(), fs.info().pool), (Opened::Existing, 2, pool));
        // And nothing of it was held, so that nothing can be written to it.
        assert_eq!(fs.devices().count(), 2);
        let missing = open_volume(vec![device(2), stranger()], options()).err();
        assert_eq!(missing, Some(Refusal::Pool(Error::MissingPart([7; 16]))));
    }
    // The first of them may be the one that left.
    let (fs, how) = open_volume(vec![blank(), device(2), device(3)], options()).unwrap();
    assert_eq!((how, fs.parts().len(), fs.info().pool, fs.devices().count()), (Opened::Existing, 2, pool, 2));
}
