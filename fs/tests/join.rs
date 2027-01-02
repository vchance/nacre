//! A pool of several parts, and partitions that join it
//! (`docs/filesystem-format.md` 2, 7.2 and 14.1): which are taken, what opens
//! when one is missing, old or a copy. Power cuts are in `promises.rs`, the
//! rings alone in `rings.rs`.

mod common;

use common::{fresh, options, pattern, sound, with};
use nacre_fs::format::{Geometry, Label, RootRecord, SLOTS, UNIT};
use nacre_fs::rings::Why;
use nacre_fs::*;

const BLOCK: usize = 4096;

/// Writes the whole content of `name`, which is made if it is not there.
fn put<D: BlockDevice>(fs: &mut Fs<D>, name: &str, data: &[u8]) -> Result<(), Error> {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| {
        let file = match fs.lookup(Some(t), &root, name) {
            Err(Error::NotFound) => fs.create_file(t, &root, name)?,
            found => found?,
        };
        fs.write(t, &file, 0, data)
    })
}

fn get<D: BlockDevice>(fs: &mut Fs<D>, name: &str) -> Result<Vec<u8>, Error> {
    let root = fs.root();
    let file = fs.lookup(None, &root, name)?;
    fs.read(None, &file, 0, 1 << 20)
}

fn join<D: BlockDevice>(fs: &mut Fs<D>, dev: D, id: u8) -> Result<[u8; 16], Error> {
    fs.set_smallest_part(256);
    fs.join(dev, [id; 16])
}

fn images(fs: Fs<MemDevice>) -> Vec<Vec<u8>> {
    fs.into_devices().into_iter().map(MemDevice::into_image).collect()
}

fn open(images: &[&Vec<u8>], read_only: bool) -> Result<Fs<MemDevice>, Error> {
    let devices = images.iter().map(|image| MemDevice::from_image((*image).clone())).collect();
    Fs::open_parts(devices, OpenOptions { read_only, ..OpenOptions::default() })
}

/// A device on which one block does not read, and no write is done once it is
/// told so.
struct Bad {
    inner: MemDevice,
    unread: Option<u64>,
    writes: Option<u64>,
}

impl Bad {
    fn of(inner: MemDevice) -> Self {
        Self { inner, unread: None, writes: None }
    }
}

impl BlockDevice for Bad {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let end = block + (buffer.len() / BLOCK) as u64;
        match self.unread {
            Some(bad) if (block..end).contains(&bad) => Err(DeviceError::Medium(bad)),
            _ => self.inner.read(block, buffer),
        }
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        match &mut self.writes {
            Some(0) => return Err(DeviceError::Gone),
            Some(left) => *left -= 1,
            None => {}
        }
        self.inner.write(block, data, fua)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush()
    }
}

/// A volume that takes nothing more takes a partition, and then it does. Its
/// files, its versions and its name are what they were, and files of 1 MiB go
/// on both parts.
#[test]
fn a_full_volume_grows() {
    let mut fs = fresh(400);
    put(&mut fs, "kept", &pattern(1, 9000)).unwrap();
    let head = fs.head();
    fs.pin("then", head).unwrap();
    let mut made = 0;
    while put(&mut fs, &format!("f{made}"), &pattern(made, 30_000)).is_ok() {
        fs.pin(&format!("p{made}"), fs.head()).unwrap();
        fs.checkpoint().unwrap();
        made += 1;
    }
    assert!(made > 5 && !fs.info().failed, "{made}");
    let (before, newest, written) = (fs.info(), fs.head(), fs.written().total());
    assert_eq!(join(&mut fs, MemDevice::new(2000), 7), Ok([7; 16]));
    let info = fs.info();
    assert_eq!((info.blocks, info.data_blocks), (2400, before.data_blocks + 2000 - 130));
    assert_eq!((info.pool, fs.head(), fs.volume_name()), (before.pool, newest, "test"));
    // No file is touched: a few nodes of the pool's tree, and root records.
    assert!(fs.written().total() - written < 64 * BLOCK as u64, "{} bytes", fs.written().total() - written);
    sound(&mut fs).unwrap();

    put(&mut fs, "large", &pattern(99, 1 << 20)).unwrap();
    let second = fs.parts()[1].first;
    let (there, here): (Vec<_>, Vec<_>) = fs.live_runs().unwrap().into_iter().partition(|run| run.address >= second);
    assert!(there.len() > 5 && here.len() > 5, "{} and {}", here.len(), there.len());
    assert!(fs.scrub().unwrap().errors.is_empty());
    let all = images(fs);
    for order in [[0, 1], [1, 0]] {
        let mut fs = open(&order.map(|n| &all[n]), false).unwrap();
        sound(&mut fs).unwrap();
        assert_eq!(get(&mut fs, "large").unwrap(), pattern(99, 1 << 20));
        for n in 0..made {
            assert_eq!(get(&mut fs, &format!("f{n}")).unwrap(), pattern(n, 30_000));
        }
        let root = fs.root();
        let then = fs.open_at(&root, head).unwrap();
        let file = fs.lookup(None, &then, "kept").unwrap();
        assert_eq!(fs.read(None, &file, 0, 9000).unwrap(), pattern(1, 9000));
        put(&mut fs, "more", b"and more").unwrap();
        sound(&mut fs).unwrap();
    }
}

/// Four parts at most, and their addresses never touch.
#[test]
fn there_are_four_parts_at_most() {
    let mut fs = fresh(300);
    for n in 1..4 {
        join(&mut fs, MemDevice::new(256 + n), n as u8).unwrap();
        put(&mut fs, &format!("f{n}"), &pattern(n, 50_000)).unwrap();
    }
    assert!(matches!(join(&mut fs, MemDevice::new(300), 9), Err(Error::NotJoined(_))));
    let firsts: Vec<u64> = fs.parts().iter().map(|part| part.first).collect();
    assert_eq!(firsts, [UNIT, 2 * UNIT, 3 * UNIT, 4 * UNIT]);
    sound(&mut fs).unwrap();
    let all = images(fs);
    let mut fs = open(&[&all[2], &all[0], &all[3], &all[1]], false).unwrap();
    assert_eq!(get(&mut fs, "f3").unwrap(), pattern(3, 50_000));
    sound(&mut fs).unwrap();
    // Each of them is needed.
    for gone in 0..4 {
        let rest: Vec<_> = (0..4).filter(|&n| n != gone).map(|n| &all[n]).collect();
        for read_only in [false, true] {
            let id = Label::decode(&all[gone]).unwrap().part;
            assert_eq!(open(&rest, read_only).err(), Some(Error::MissingPart(id)));
        }
    }
}

/// What is refused is left as it was, and so is the volume, which goes on.
#[test]
fn what_may_not_join_is_left_alone() {
    let mut fs = fresh(400);
    put(&mut fs, "f", &pattern(1, 20_000)).unwrap();
    let mut small = fresh(300);
    put(&mut small, "other", b"volume").unwrap();
    let other = small.into_device().into_image();
    join(&mut fs, MemDevice::new(300), 2).unwrap();
    put(&mut fs, "g", &pattern(2, 20_000)).unwrap();
    let all = images(fs);

    let geo = Geometry::new(300).unwrap();
    let label = |image: &mut Vec<u8>, change: &dyn Fn(&mut Label)| {
        let mut label = Label::decode(image).unwrap();
        change(&mut label);
        for at in geo.labels() {
            image[at as usize * BLOCK..][..BLOCK].copy_from_slice(&label.encode());
        }
    };
    let changed = |from: &Vec<u8>, change: &dyn Fn(&mut Vec<u8>)| {
        let mut image = from.clone();
        change(&mut image);
        image
    };
    let pool = options().pool;
    let refused = [
        ("too small", vec![0; 255 * BLOCK]),
        ("another volume", changed(&other, &|image| label(image, &|l| l.pool = [9; 16]))),
        ("a later version's", changed(&other, &|image| label(image, &|l| l.version = 9))),
        ("another volume without its labels", changed(&other, &|image| geo.labels().iter().for_each(|&at| image[at as usize * BLOCK..][..BLOCK].fill(0)))),
        ("another volume with torn labels", changed(&other, &|image| geo.labels().iter().for_each(|&at| image[at as usize * BLOCK + 20] ^= 1))),
        ("the part itself", all[1].clone()),
        // This volume's, and it has more than one root.
        ("a part that was", changed(&other, &|image| label(image, &|l| (l.pool, l.part) = (pool, [8; 16])))),
        ("a part of another size", changed(&other, &|image| label(image, &|l| (l.pool, l.part, l.blocks) = (pool, [8; 16], 290)))),
    ];
    for (what, image) in refused {
        let mut device = MemDevice::from_image(image.clone());
        // Through references, to look at it after.
        let mut devices = open(&[&all[0], &all[1]], false).unwrap().into_devices();
        let mut by = Fs::open_parts(devices.iter_mut().collect(), OpenOptions::default()).unwrap();
        by.set_smallest_part(256);
        let said = by.join(&mut device, [5; 16]);
        assert!(matches!(said, Err(Error::NotJoined(_))), "{what}: {said:?}");
        assert!(!by.info().failed && by.parts().len() == 2, "{what}");
        put(&mut by, "after", b"goes on").unwrap();
        sound(&mut by).unwrap();
        drop(by);
        assert!(device.image() == image, "{what}: written to");
    }

    // One that takes no writes, and one with a block that does not read.
    let both = || vec![Bad::of(MemDevice::from_image(all[0].clone())), Bad::of(MemDevice::from_image(all[1].clone()))];
    let mut fs = Fs::open_parts(both(), OpenOptions::default()).unwrap();
    assert!(matches!(join(&mut fs, Bad::of(MemDevice::new(300).read_only()), 5), Err(Error::NotJoined(_))));
    for block in [0, 1, 64, 300 - 65, 299] {
        let unread = Bad { unread: Some(block), ..Bad::of(MemDevice::new(300)) };
        assert!(matches!(join(&mut fs, unread, 5), Err(Error::NotJoined(_))), "{block}");
    }
    // An identifier that a part has, or none.
    for id in [0, 2] {
        assert_eq!(join(&mut fs, Bad::of(MemDevice::new(300)), id), Err(Error::InvalidArgument));
    }
    // One that stops before it is a part: the volume is not failed by it.
    for writes in [0, 1, 2, 5, 9, 11] {
        let stops = Bad { writes: Some(writes), ..Bad::of(MemDevice::new(300)) };
        assert_eq!(join(&mut fs, stops, 5), Err(Error::Device(DeviceError::Gone)), "{writes}");
        put(&mut fs, "after", &pattern(writes, 5000)).unwrap();
    }
    sound(&mut fs).unwrap();
    join(&mut fs, Bad::of(MemDevice::new(300)), 5).unwrap();
    sound(&mut fs).unwrap();
}

/// What a joining that was cut leaves on the partition: each is taken when it is
/// asked for again, also out of the hands of the opening that found it.
#[test]
fn a_joining_that_was_cut_is_done_again() {
    let mut fs = fresh(400);
    put(&mut fs, "f", b"text").unwrap();
    let only = fs.into_device().into_image();
    let pool = options().pool;
    let geo = Geometry::new(300).unwrap();
    let labelled = |which: &[usize]| {
        let mut image = vec![0; 300 * BLOCK];
        let mut label = Label::decode(&only).unwrap();
        (label.part, label.blocks) = ([8; 16], 300);
        assert_eq!(label.pool, pool);
        for &n in which {
            image[geo.labels()[n] as usize * BLOCK..][..BLOCK].copy_from_slice(&label.encode());
        }
        image
    };
    let torn = |mut image: Vec<u8>| {
        image[3000] ^= 1;
        image
    };
    // The root of the joining itself, in one ring, and not on the other part.
    let mut rooted = labelled(&[0, 1]);
    let mut root = (0..SLOTS)
        .filter_map(|slot| RootRecord::decode(&only[Geometry::new(400).unwrap().slot(0, slot) as usize * BLOCK..], true).ok().flatten())
        .max_by_key(|root| root.sequence)
        .unwrap();
    root.sequence += 1;
    root.next_first = 3 * UNIT;
    let second = format::PartEntry { id: [8; 16], first: 2 * UNIT, blocks: 170, held: 0, state: format::PartState::InUse };
    root.parts = format::PartTable::of(&[root.parts[0], second]).unwrap();
    rooted[geo.slot(1, root.sequence % SLOTS) as usize * BLOCK..][..BLOCK].copy_from_slice(&root.encode());

    for (what, image, kept) in [
        ("both labels", labelled(&[0, 1]), true),
        ("the first", labelled(&[0]), true),
        ("the second", labelled(&[1]), true),
        ("a torn one", torn(labelled(&[0])), false),
        ("a torn one and a good one", torn(labelled(&[0, 1])), true),
        ("a root that never counted", rooted, true),
    ] {
        // One that takes no writes keeps the volume from none, unless a record
        // says that it is a part.
        if kept {
            let devices = vec![MemDevice::from_image(image.clone()).read_only(), MemDevice::from_image(only.clone())];
            let mut fs = Fs::open_parts(devices, OpenOptions::default()).unwrap();
            assert_eq!(fs.info().read_only, what == "a root that never counted", "{what}");
            if !fs.info().read_only {
                put(&mut fs, "g", b"without it").unwrap();
            }
        }
        // Found by the opening, if it has a label.
        if kept {
            let mut fs = open(&[&image, &only], false).unwrap();
            assert_eq!((fs.parts().len(), fs.aside()), (1, vec![[8; 16]]), "{what}");
            assert_eq!(join(&mut fs, MemDevice::new(300), 8), Err(Error::InvalidArgument), "{what}: two with one identifier");
            put(&mut fs, "g", b"without it").unwrap();
            let device = fs.take_aside(&[8; 16]).unwrap();
            assert!(device.image() == image, "{what}: written to");
            assert_eq!(join(&mut fs, device, 3), Ok([8; 16]), "{what}");
            put(&mut fs, "h", &pattern(3, 90_000)).unwrap();
            sound(&mut fs).unwrap();
            let all = images(fs);
            let mut fs = open(&[&all[0], &all[1]], false).unwrap();
            assert_eq!((get(&mut fs, "g").unwrap(), get(&mut fs, "h").unwrap()), (b"without it".to_vec(), pattern(3, 90_000)));
        }
        let mut fs = open(&[&only], false).unwrap();
        assert_eq!(join(&mut fs, MemDevice::from_image(image), 3), Ok([if kept { 8 } else { 3 }; 16]), "{what}");
        sound(&mut fs).unwrap();
    }
}

/// A part put back to every earlier state of it, beside every state of the
/// other: what opens for writing is a whole earlier volume, no more than one
/// checkpoint back; anything else is only read, and nothing is ever misread.
#[test]
fn every_old_state_of_a_part_beside_every_state_of_the_other() {
    let mut fs = fresh(330);
    join(&mut fs, MemDevice::new(300), 2).unwrap();
    // What the file holds at each root, and both parts.
    let mut states: Vec<(u64, Vec<u8>, Vec<Vec<u8>>)> = Vec::new();
    for n in 0..if common::short() { 24 } else { 75 } {
        // In a node, or in chunks.
        let data = pattern(n, [300, 3000, 60_000][n as usize % 3]);
        put(&mut fs, "f", &data).unwrap();
        states.push((fs.info().sequence, data, fs.devices().map(|device| device.image().to_vec()).collect()));
    }
    let (mut opened, mut near, mut only_read, mut nothing) = (0, 0, 0, 0);
    for (first, _, images) in &states {
        for (second, _, others) in &states {
            near += u64::from(first.abs_diff(*second) <= 1);
            let parts = [&images[0], &others[1]];
            let read = |fs: &mut Fs<MemDevice>| {
                let (sequence, data) = (fs.info().sequence, get(fs, "f"));
                // Its chunks may be gone; they are not shown as anything else.
                // (A root in between was made to find room, and holds what the
                // one before it did.)
                let then = states.iter().rfind(|state| state.0 <= sequence).unwrap();
                match data {
                    Ok(data) => assert!(data.starts_with(&then.1), "{first} and {second}: misread at {sequence}"),
                    Err(Error::Mismatch(_)) => assert!(fs.info().read_only),
                    Err(e) => panic!("{first} and {second}: {e:?}"),
                }
                sequence
            };
            match open(&parts, false) {
                Ok(mut fs) => {
                    assert!(first.abs_diff(*second) <= 1, "{first} and {second} opened");
                    assert_eq!(read(&mut fs), *first.min(second));
                    sound(&mut fs).unwrap();
                    assert!(fs.scrub().unwrap().errors.is_empty());
                    put(&mut fs, "f", b"goes on").unwrap();
                    sound(&mut fs).unwrap();
                    opened += 1;
                }
                Err(error) => {
                    assert!(first.abs_diff(*second) > 1, "{first} and {second}: {error:?}");
                    assert!(matches!(error, Error::Unsure(Why::Newer | Why::NoneComplete)), "{first} and {second}: {error:?}");
                    match open(&parts, true) {
                        Ok(mut fs) => {
                            read(&mut fs);
                            only_read += 1;
                        }
                        Err(_) => nothing += 1,
                    }
                }
            }
        }
    }
    println!("{opened} open for writing, {only_read} only to read, {nothing} not at all");
    assert!(opened == near && near > states.len() as u64 && only_read > 0);
}

/// A part that is not here: right after the joining the volume can be read as it
/// was before, and a checkpoint later nothing opens. Never for writing.
#[test]
fn a_part_that_is_missing() {
    let mut fs = fresh(400);
    put(&mut fs, "f", b"before").unwrap();
    let before = fs.info().sequence;
    join(&mut fs, MemDevice::new(300), 2).unwrap();
    let all: Vec<Vec<u8>> = fs.devices().map(|device| device.image().to_vec()).collect();
    let first = Label::decode(&all[0]).unwrap().part;
    assert_eq!(open(&[&all[0]], false).err(), Some(Error::MissingPart([2; 16])));
    let mut left = open(&[&all[0]], true).unwrap();
    assert_eq!((left.info().sequence, left.info().missing_part), (before, Some([2; 16])));
    assert_eq!(get(&mut left, "f").unwrap(), b"before");
    assert_eq!(put(&mut left, "f", b"no"), Err(Error::ReadOnly));
    for read_only in [false, true] {
        assert_eq!(open(&[&all[1]], read_only).err(), Some(Error::MissingPart(first)));
        assert_eq!(open(&[&all[0], &all[1], &all[1]], read_only).err(), Some(Error::CopiedPart));
        assert_eq!(open(&[&all[0], &all[1]], read_only).unwrap().info().missing_part, None);
    }
    put(&mut fs, "f", b"after").unwrap();
    let all = images(fs);
    for read_only in [false, true] {
        assert_eq!(open(&[&all[0]], read_only).err(), Some(Error::MissingPart([2; 16])));
        assert_eq!(open(&[&all[1]], read_only).err(), Some(Error::MissingPart(first)));
    }
    // A partition of another volume is no part of this one.
    let other = Fs::format(MemDevice::new(300), FormatOptions { pool: [4; 16], ..options() }).unwrap().into_device().into_image();
    assert_eq!(open(&[&all[0], &all[1], &other], false).err(), Some(Error::InvalidArgument));
}
