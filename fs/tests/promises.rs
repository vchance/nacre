//! What the file system promises, whatever its format: what was answered as
//! durable is there after any cut, and what was not answered is there whole or
//! not at all.
//!
//! Nothing here knows a block, a record or a sequence number: only files, and
//! drives that lose things. What is said here of a volume of one part passed, word
//! for word, on format version 1 too. **A new format or engine does not change
//! it.** A volume of several parts has to keep the same promises, whether each
//! part loses its own writes or all lie on one drive, and while a part joins.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, Durability, Error, FileFlags, FormatOptions, Fs, MemDevice, Moving, OpenOptions, Slice};

const BLOCK: usize = 4096;
const SECTOR: usize = 512;

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ x >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ x >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ x >> 31
}

/// In a pull request.
fn short() -> bool {
    std::env::var_os("NACRE_SHORT").is_some_and(|v| !v.is_empty())
}

/// What goes wrong, at one of the writes and flushes of an instance.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The machine stops there: a write is done or not, a flush gives up those
    /// of the cached writes that the mask says. Nothing answers after it.
    Stop { at: u64, done: bool, mask: u64 },
    /// The flush with this number fails and gives up all it had, and the drive
    /// is gone.
    Flush(u64),
}

/// A partition with a volatile cache. A write that a failed flush gave up is not
/// known to be on the medium, whatever later flushes say, and reads go on
/// showing it until it is written again.
#[derive(Clone, Default)]
struct Disk {
    medium: Vec<u8>,
    cache: BTreeMap<u64, Vec<u8>>,
    given_up: BTreeMap<u64, Vec<u8>>,
}

/// The partitions of a machine. A fault is at one of the writes and flushes of
/// all of them together, and nothing answers after it.
#[derive(Clone, Default)]
struct Drive {
    disks: Vec<Disk>,
    /// They lie on one drive: a flush of one is a flush of all, and one that
    /// fails may give up what any of them had. Otherwise each has its own.
    together: bool,
    fua: bool,
    fault: Option<Fault>,
    ops: u64,
    flushes: u64,
    gone: bool,
}

impl Drive {
    /// The disks that a flush of the one with number `n` is for.
    fn flushed_with(&mut self, n: usize) -> &mut [Disk] {
        if self.together { &mut self.disks } else { &mut self.disks[n..=n] }
    }

    /// The machine after the power went and came back, as [`Disk::after_power`]
    /// has it for each disk by itself.
    fn after_power(&self, dice: u64) -> Self {
        let own = |n: usize| if dice == 0 || n == 0 { dice } else { mix(dice ^ (n as u64) << 50) | 1 };
        let disks = self.disks.iter().enumerate().map(|(n, disk)| Disk { medium: disk.after_power(own(n)), ..Disk::default() });
        Self { disks: disks.collect(), together: self.together, fua: self.fua, ..Self::default() }
    }

    /// For a new instance, and what goes wrong in it.
    fn begin(&mut self, fault: Option<Fault>) {
        (self.fault, self.ops, self.flushes, self.gone) = (fault, 0, 0, false);
    }
}

impl Disk {
    fn give_up(&mut self, mask: u64) {
        for (n, (block, data)) in std::mem::take(&mut self.cache).into_iter().enumerate() {
            let to = if mask >> (n % 64) & 1 == 1 { &mut self.given_up } else { &mut self.cache };
            to.insert(block, data);
        }
    }

    /// The medium after the power went. Of each cached block everything is
    /// there, or nothing (`dice` 0), or some sectors. Of what a failed flush
    /// gave up some can have arrived all the same, but for `dice` 0.
    fn after_power(&self, dice: u64) -> Vec<u8> {
        let mut image = self.medium.clone();
        for (&block, data) in &self.given_up {
            if dice != 0 && mix(dice ^ block << 24 ^ 5) % 3 == 0 {
                image[block as usize * BLOCK..][..BLOCK].copy_from_slice(data);
            }
        }
        for (&block, data) in &self.cache {
            let one = mix(dice ^ block << 20);
            let sectors = match one % 3 {
                _ if dice == 0 => 0,
                0 => 0xff,
                1 => 0,
                _ => one >> 8,
            };
            for sector in (0..BLOCK / SECTOR).filter(|sector| sectors >> sector & 1 == 1) {
                let at = sector * SECTOR;
                image[block as usize * BLOCK + at..][..SECTOR].copy_from_slice(&data[at..at + SECTOR]);
            }
        }
        image
    }
}

/// The partition with number `n` of a machine.
struct Part<'a> {
    drive: &'a RefCell<Drive>,
    n: usize,
}

impl BlockDevice for Part<'_> {
    fn info(&self) -> DeviceInfo {
        let drive = self.drive.borrow();
        let blocks = (drive.disks[self.n].medium.len() / BLOCK) as u64;
        DeviceInfo { blocks, fua: drive.fua, ..MemDevice::new(1).info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let drive = self.drive.borrow();
        if drive.gone {
            return Err(DeviceError::Gone);
        }
        let disk = &drive.disks[self.n];
        for (at, part) in (block..).zip(buffer.chunks_mut(BLOCK)) {
            match disk.cache.get(&at).or_else(|| disk.given_up.get(&at)) {
                Some(held) => part.copy_from_slice(held),
                None => part.copy_from_slice(&disk.medium[at as usize * BLOCK..][..BLOCK]),
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        let mut drive = self.drive.borrow_mut();
        if drive.gone {
            return Err(DeviceError::Gone);
        }
        let stop = match drive.fault {
            Some(Fault::Stop { at, done, .. }) if at == drive.ops => Some(done),
            _ => None,
        };
        drive.ops += 1;
        let disk = &mut drive.disks[self.n];
        if stop != Some(false) {
            for (at, part) in (block..).zip(data.chunks(BLOCK)) {
                disk.given_up.remove(&at);
                disk.cache.insert(at, part.to_vec());
            }
        }
        if stop.is_some() {
            drive.gone = true;
            return Err(DeviceError::Gone);
        }
        if fua {
            for (at, part) in (block..).zip(data.chunks(BLOCK)) {
                disk.cache.remove(&at);
                disk.medium[at as usize * BLOCK..][..BLOCK].copy_from_slice(part);
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        let mut drive = self.drive.borrow_mut();
        if drive.gone {
            return Err(DeviceError::Gone);
        }
        let mask = match drive.fault {
            Some(Fault::Stop { at, mask, .. }) if at == drive.ops => Some(mask),
            Some(Fault::Flush(n)) if n == drive.flushes => Some(u64::MAX),
            _ => None,
        };
        drive.ops += 1;
        drive.flushes += 1;
        if let Some(mask) = mask {
            drive.flushed_with(self.n).iter_mut().for_each(|disk| disk.give_up(mask));
            drive.gone = true;
            return Err(DeviceError::Timeout);
        }
        for disk in drive.flushed_with(self.n) {
            for (at, data) in std::mem::take(&mut disk.cache) {
                disk.medium[at as usize * BLOCK..][..BLOCK].copy_from_slice(&data);
            }
        }
        Ok(())
    }
}

/// Opens the volume with every partition there is. One of them may have nothing
/// to do with it, and then it is opened without that one.
fn open(drive: &RefCell<Drive>) -> Result<Fs<Part<'_>>, Error> {
    let all = drive.borrow().disks.len();
    let without = |one: usize| {
        let parts = (0..all).filter(|&n| n != one).map(|n| Part { drive, n }).collect();
        Fs::open_parts(parts, OpenOptions::default())
    };
    let mut opened = without(all);
    for one in (0..if all > 1 { all } else { 0 }).rev() {
        if !matches!(opened, Err(Error::NotFormatted)) {
            break;
        }
        opened = without(one);
    }
    opened
}

/// The partitions of a volume, by their blocks, and whether they lie on one
/// drive.
#[derive(Clone, Copy, Debug)]
struct Shape {
    sizes: &'static [u64],
    together: bool,
}

const ONE: Shape = Shape { sizes: &[448], together: false };
const TWO: Shape = Shape { sizes: &[300, 360], together: false };
const TWO_TOGETHER: Shape = Shape { together: true, ..TWO };
const THREE: Shape = Shape { sizes: &[280, 256, 300], together: false };
const SHAPES: [Shape; 4] = [ONE, TWO, TWO_TOGETHER, THREE];

/// An empty volume of such parts.
fn made(shape: Shape) -> Drive {
    let disks = shape.sizes.iter().map(|&blocks| Disk { medium: vec![0; blocks as usize * BLOCK], ..Disk::default() });
    let drive = RefCell::new(Drive { disks: disks.collect(), together: shape.together, ..Drive::default() });
    {
        let mut fs = Fs::format(Part { drive: &drive, n: 0 }, FormatOptions::default()).unwrap();
        fs.set_smallest_part(256);
        for n in 1..shape.sizes.len() {
            fs.join(Part { drive: &drive, n }, [n as u8; 16]).unwrap();
        }
    }
    drive.into_inner()
}

/// The files, and the byte that each is filled with.
const FILES: usize = 5;
type State = [u8; FILES];

fn state<D: BlockDevice>(fs: &mut Fs<D>) -> Result<State, String> {
    let root = fs.root();
    let mut state = [0; FILES];
    for (n, byte) in state.iter_mut().enumerate() {
        let file = fs.lookup(None, &root, &format!("f{n}")).map_err(|e| format!("f{n}: {e:?}"))?;
        let data = fs.read(None, &file, 0, 7 * BLOCK).map_err(|e| format!("f{n}: {e:?}"))?;
        if data.len() != 6 * BLOCK || data.iter().any(|&b| b != data[0]) {
            return Err(format!("f{n} is not what one write put there"));
        }
        *byte = data[0];
    }
    Ok(state)
}

/// Writes the files that the bits of `files` name, all in one commit.
fn write<D: BlockDevice>(fs: &mut Fs<D>, files: u64, byte: u8) -> Result<(), Error> {
    write_as(fs, files, byte, Durability::Durable)
}

fn write_as<D: BlockDevice>(fs: &mut Fs<D>, files: u64, byte: u8, durability: Durability) -> Result<(), Error> {
    let mut txn = fs.begin();
    let root = fs.root();
    for n in (0..FILES).filter(|n| files >> n & 1 == 1) {
        let file = fs.lookup(Some(&mut txn), &root, &format!("f{n}"))?;
        fs.write(&mut txn, &file, 0, &vec![byte; 6 * BLOCK])?;
    }
    fs.commit(txn, durability).map(drop)
}

fn sound<D: BlockDevice>(fs: &mut Fs<D>) -> Result<(), String> {
    let report = fs.check().map_err(|e| format!("{e:?}"))?;
    if report.ok() { Ok(()) } else { Err(format!("{:?}", report.errors)) }
}

/// Nothing is counted twice and nothing is forgotten, also between two
/// checkpoints.
fn adds_up<D: BlockDevice>(fs: &mut Fs<D>) -> Result<(), String> {
    let wrong = fs.blocks_add_up().map_err(|e| format!("{e:?}"))?;
    if wrong.is_empty() { Ok(()) } else { Err(format!("{wrong:?}")) }
}

/// The partitions, and what may be found on them.
#[derive(Clone)]
struct Kept {
    drive: Drive,
    /// What was last answered as durable, and whatever was tried since.
    allowed: BTreeSet<State>,
    /// How many partitions the volume was last answered to have; fewer are
    /// allowed by one while one is leaving.
    parts: usize,
    /// The one that is to leave.
    leaves: Option<[u8; 16]>,
    byte: u8,
}

/// `state`, with some of the files written anew.
fn rewritten(mut state: State, files: u64, byte: u8) -> State {
    state.iter_mut().enumerate().filter(|(n, _)| files >> n & 1 == 1).for_each(|(_, old)| *old = byte);
    state
}

impl Kept {
    /// A small volume that has been written until old versions had to go.
    fn new(shape: Shape, fua: bool) -> Self {
        let drive = RefCell::new(made(shape));
        {
            let mut fs = open(&drive).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            for n in 0..FILES {
                fs.create_file(&mut txn, &root, &format!("f{n}")).unwrap();
            }
            fs.commit(txn, Durability::Durable).unwrap();
            for byte in 1..=13 {
                write(&mut fs, 0b11111, byte).unwrap();
            }
        }
        let drive = Drive { fua, ..drive.into_inner() };
        assert!(drive.disks.iter().all(|disk| disk.cache.is_empty()));
        Self { drive, allowed: BTreeSet::from([[13; FILES]]), parts: shape.sizes.len(), leaves: None, byte: 13 }
    }

    /// Opens the volume and looks at it: everything that was answered is there.
    fn look<'a>(&self, drive: &'a RefCell<Drive>) -> Result<(Fs<Part<'a>>, State), String> {
        let mut fs = open(drive).map_err(|e| format!("does not open: {e:?}"))?;
        let found = state(&mut fs)?;
        if !self.allowed.contains(&found) {
            return Err(format!("found {found:?}, allowed {:?}", self.allowed));
        }
        let parts = fs.parts().len();
        let left = self.leaves.is_some_and(|id| fs.parts().iter().all(|part| part.id != id));
        if parts + usize::from(left) < self.parts {
            return Err(format!("{parts} partitions of {}", self.parts));
        }
        sound(&mut fs)?;
        Ok((fs, found))
    }

    /// Opens the volume, looks at it, and writes `files`, or for 0 asks that
    /// what it found be durable. Whether nothing went wrong.
    fn instance(&mut self, files: u64, fault: Option<Fault>) -> Result<bool, String> {
        self.run(fault, |kept, drive| {
            let (mut fs, found) = kept.look(drive)?;
            if drive.borrow().ops != 0 {
                return Err("an opening that was only read from wrote".into());
            }
            kept.byte = kept.byte % 250 + 1;
            let new = rewritten(found, files, kept.byte);
            kept.allowed.insert(new);
            match if files == 0 { fs.checkpoint().map(drop) } else { write(&mut fs, files, kept.byte) } {
                Ok(()) => {
                    (kept.parts, kept.allowed) = (fs.parts().len(), BTreeSet::from([new]));
                    Ok(true)
                }
                Err(_) if drive.borrow().gone => Ok(false),
                Err(e) => Err(format!("{e:?}")),
            }
        })
    }

    /// One instance on the partitions as they are, with what goes wrong in it.
    fn run<T>(&mut self, fault: Option<Fault>, does: impl FnOnce(&mut Self, &RefCell<Drive>) -> T) -> T {
        let drive = RefCell::new(std::mem::take(&mut self.drive));
        drive.borrow_mut().begin(fault);
        let out = does(self, &drive);
        self.drive = drive.into_inner();
        out
    }

    fn after_power(&self, dice: u64) -> Result<(), String> {
        let drive = RefCell::new(self.drive.after_power(dice));
        self.look(&drive).map(drop).map_err(|e| format!("after the power went ({dice:#x}): {e}"))
    }

    /// An instance in which the partition [`Self::leaves`] leaves, from wherever
    /// that has come to, and a program writes a file every few steps. It is
    /// given up after `stay` steps, if that is set: then the partition stays,
    /// if it still can. Whether nothing went wrong.
    fn moving(&mut self, fault: Option<Fault>, stay: Option<u64>) -> Result<bool, String> {
        self.run(fault, |kept, drive| {
            let (mut fs, mut found) = kept.look(drive)?;
            let Some(id) = kept.leaves else { return Ok(true) };
            let went = |e: Error| if drive.borrow().gone { Ok(false) } else { Err(format!("{e:?}")) };
            if fs.parts().iter().all(|part| part.id != id) {
                return Ok(true);
            }
            if fs.separation().is_none() {
                if let Err(e) = fs.separate(&id) {
                    return went(e);
                }
            }
            for n in 0u64.. {
                if stay == Some(n) {
                    match fs.stop_separating() {
                        Ok(()) => return Ok(true),
                        // Too late.
                        Err(Error::NotSeparated(_) | Error::NotFound) => {}
                        Err(e) => return went(e),
                    }
                }
                // A pin is taken away, or an old version: that changes the
                // volume's records in the middle, and nobody waits for it.
                if n % 3 == 0 {
                    let mut pins = fs.pins().map_err(|e| format!("{e:?}"))?;
                    pins.retain(|(name, _)| !name.starts_with("keep"));
                    let changed = if let Some((name, _)) = pins.get(pins.len() / 2) {
                        fs.unpin(name)
                    } else {
                        let old = fs.commits().map_err(|e| format!("{e:?}"))?[0].sequence;
                        fs.drop_commit(old).map(drop)
                    };
                    match changed {
                        Ok(()) | Err(Error::Pinned) => {}
                        Err(e) => return went(e),
                    }
                    adds_up(&mut fs).map_err(|e| format!("after the change before step {n}: {e}"))?;
                }
                // Before the first step too. Of the writes one in three is waited
                // for. Any of the others may be there after a cut, with all
                // before it, or not.
                if n % 2 == 1 {
                    let durable = n % 6 == 3;
                    kept.byte = kept.byte % 250 + 1;
                    let files = 1 << (n / 2 % FILES as u64);
                    let new = rewritten(found, files, kept.byte);
                    kept.allowed.insert(new);
                    match write_as(&mut fs, files, kept.byte, if durable { Durability::Durable } else { Durability::Atomic }) {
                        Ok(()) if durable => kept.allowed = BTreeSet::from([new]),
                        Ok(()) => {}
                        Err(e) => return went(e),
                    }
                    found = new;
                    if state(&mut fs)? != found {
                        return Err(format!("before step {n}: not what was written"));
                    }
                    adds_up(&mut fs).map_err(|e| format!("after the write before step {n}: {e}"))?;
                }
                match fs.move_some(Slice { blocks: 7, pieces: 4 }) {
                    Ok(Moving::More) => {}
                    Ok(Moving::Done) => break,
                    Ok(other) => {
                        assert!(other != Moving::NoRoom || !fs.unsaved(), "no room is said of a program's changes, which have theirs");
                        let room = fs.room_to_separate(&id);
                        let why = format!("{other:?} at step {n}: {:?}, {room:?}, {:?}, {:?}", fs.separation(), fs.parts(), fs.info());
                        let report = fs.check().map(|report| (report.free_blocks, report.waiting_blocks, report.moved_blocks, report.errors));
                        return Err(format!("{why}, {report:?}, {} commits", fs.commits().map_or(0, |commits| commits.len())));
                    }
                    Err(e) => return went(e),
                }
                adds_up(&mut fs).map_err(|e| format!("after step {n}: {e}"))?;
            }
            if fs.parts().iter().any(|part| part.id == id) {
                return Err("it is done, and the partition is still a part".into());
            }
            kept.parts = fs.parts().len();
            // From here on it does not come back.
            kept.leaves = None;
            Ok(true)
        })
    }

    /// A partition beside the volume, with something else in it.
    fn beside(mut self, blocks: u64) -> Self {
        let medium = (0..blocks * BLOCK as u64 / 8).flat_map(|n| mix(n).to_le_bytes()).collect();
        self.drive.disks.push(Disk { medium, ..Disk::default() });
        self
    }

    /// An instance that writes a file, makes the partition beside the volume a
    /// part of it, unless it is one, and then writes another. Whether nothing
    /// went wrong, or `None` if the partition was refused.
    fn joining(&mut self, fault: Option<Fault>) -> Result<Option<bool>, String> {
        self.run(fault, |kept, drive| {
            let (mut fs, found) = kept.look(drive)?;
            fs.set_smallest_part(256);
            let all = drive.borrow().disks.len();
            kept.byte = kept.byte % 200 + 2;
            let first = rewritten(found, 0b00101, kept.byte);
            let second = rewritten(first, 0b11010, kept.byte + 1);
            let went = |e: Error| if drive.borrow().gone { Ok(Some(false)) } else { Err(format!("{e:?}")) };
            // Not waited for: it goes to the medium before the joining does.
            kept.allowed.insert(first);
            if let Err(e) = write_as(&mut fs, 0b00101, kept.byte, Durability::Atomic) {
                return went(e);
            }
            if fs.parts().len() < all {
                let aside = fs.aside().first().and_then(|id| fs.take_aside(id));
                match fs.join(aside.unwrap_or(Part { drive, n: all - 1 }), [all as u8; 16]) {
                    Ok(_) => (kept.parts, kept.allowed) = (all, BTreeSet::from([first])),
                    // For this reason and no other.
                    Err(Error::NotJoined(why)) if why.contains("was a part of this volume") => return Ok(None),
                    Err(e) => return went(e),
                }
            }
            kept.allowed.insert(second);
            match write(&mut fs, 0b11010, kept.byte + 1) {
                Ok(()) => {
                    (kept.parts, kept.allowed) = (all, BTreeSet::from([second]));
                    Ok(Some(true))
                }
                Err(e) => went(e),
            }
        })
    }

    /// An instance that stops at each of its writes and flushes in turn; then
    /// the power goes, or another instance follows, and then it goes.
    fn stopped_anywhere(&self, files: u64) -> Result<u64, String> {
        let mut cuts = 0;
        for at in 0.. {
            let mut complete = false;
            for (done, mask) in [(true, u64::MAX), (false, 0), (true, mix(at))] {
                let mut run = self.clone();
                let context = |e| format!("files {files:#b}, stopped at {at} ({done}, {mask:#x}): {e}");
                complete = run.instance(files, Some(Fault::Stop { at, done, mask })).map_err(context)?;
                for dice in [0, mix(at) | 1, mix(at ^ 77) | 1] {
                    run.after_power(dice).map_err(context)?;
                }
                run.instance(0, None).map_err(context)?;
                run.after_power(0).map_err(context)?;
                run.instance(31, None).map_err(context)?;
                run.after_power(0).map_err(context)?;
                cuts += 5;
            }
            if complete {
                break;
            }
        }
        Ok(cuts)
    }
}

#[test]
fn what_was_answered_is_there_after_any_cut() {
    for shape in SHAPES {
        let mut cuts = 0;
        for fua in [false, true] {
            for files in [0, 1, 0b10110, 31] {
                // Of several parts a pull request takes one case each.
                if short() && shape.sizes.len() > 1 && (fua != shape.together || files != 0b10110) {
                    continue;
                }
                let kept = Kept::new(shape, fua);
                cuts += kept.stopped_anywhere(files).unwrap_or_else(|e| panic!("{shape:?}, FUA {fua}: {e}"));
            }
        }
        println!("{shape:?}: {cuts} cuts");
        assert!(cuts > 500, "{cuts}");
    }
}

/// Seventy instances in a row that each lose what one of their flushes had.
/// Which one is the same each time, or drawn.
fn lost_flushes(shape: Shape) {
    // Where each part is flushed by itself there are as many more of them.
    let flushes = 4 * shape.sizes.len() as u64;
    let mut lost = vec![0; flushes as usize + 1];
    for fua in [false, true] {
        for which in 0..=flushes {
            if short() && shape.sizes.len() > 1 && (fua || which > 2 && which != flushes) {
                continue;
            }
            let mut run = Kept::new(shape, fua);
            for n in 0..70 {
                let dice = mix(n ^ which << 32);
                let flush = if which == flushes { dice % flushes } else { which };
                let files = if dice >> 8 & 7 == 0 { 0 } else { (dice >> 16 & 31).max(1) };
                let context = |e| format!("{shape:?}, FUA {fua}, flush {which}, instance {n}: {e}");
                let complete = run.instance(files, Some(Fault::Flush(flush))).map_err(context).unwrap();
                lost[which as usize] += u64::from(!complete);
                run.after_power(0).map_err(context).unwrap();
                run.after_power(dice | 1).map_err(context).unwrap();
                if n >= 56 && n % if short() { 7 } else { 1 } == 0 {
                    run.stopped_anywhere(3).map_err(context).unwrap();
                }
            }
        }
    }
    println!("{shape:?}: instances that lost a flush, by which: {lost:?}");
    assert!(lost[0] >= 70 && lost[1] >= 70, "{lost:?}");
}

#[test]
fn what_was_answered_outlives_any_number_of_lost_flushes() {
    lost_flushes(ONE);
}

#[test]
fn and_so_it_does_on_two_partitions() {
    lost_flushes(TWO);
}

#[test]
fn and_on_two_partitions_of_one_drive() {
    lost_flushes(TWO_TOGETHER);
}

/// A partition joins a volume while a program writes. The machine stops at each
/// write and flush of that, and every file and the volume are there, with the
/// partition or without it: with it if that was answered. After it the joining
/// can be done, and so it can when it is stopped a second time.
#[test]
fn a_partition_joins_wherever_it_is_cut() {
    let (mut cuts, mut refused) = (0, 0);
    for (shape, fua) in [(ONE, false), (ONE, true), (Shape { together: true, ..ONE }, false), (TWO, false)] {
        if short() && (fua || shape.together) {
            continue;
        }
        let kept = Kept::new(shape, fua).beside(290);
        for at in 0.. {
            let mut complete = false;
            for (done, mask) in [(true, u64::MAX), (false, 0), (true, mix(at))] {
                let context = |e| format!("{shape:?}, FUA {fua}, stopped at {at} ({done}, {mask:#x}): {e}");
                let mut run = kept.clone();
                let stop = |at| Some(Fault::Stop { at, done, mask });
                complete = run.joining(stop(at)).map_err(context).unwrap() == Some(true);
                // The service starts again, and it is asked for once more.
                let mut again = run.clone();
                assert_eq!(again.joining(None).map_err(context).unwrap(), Some(true), "{}", context("refused".into()));
                again.after_power(0).map_err(context).unwrap();
                for dice in [0, mix(at) | 1, mix(at ^ 77) | 1] {
                    let mut cut = Kept { drive: run.drive.after_power(dice), ..run.clone() };
                    let context = |e| context(format!("after the power went ({dice:#x}): {e}"));
                    assert_eq!(cut.joining(None).map_err(context).unwrap(), Some(true), "{}", context("refused".into()));
                    cut.after_power(0).map_err(context).unwrap();
                    cuts += 1;
                }
                // Or it is stopped a second time.
                let step = if short() { 29 } else { 3 };
                for second in (at % step..).step_by(step as usize) {
                    let context = |e| context(format!("and again at {second}: {e}"));
                    let mut two = run.clone();
                    let what = two.joining(stop(second)).map_err(context).unwrap();
                    two.after_power(0).map_err(context).unwrap();
                    two.after_power(mix(second) | 1).map_err(context).unwrap();
                    // A partition that may have been a part is refused, where
                    // two flushes failed around the root that took it in.
                    let last = two.joining(None).map_err(context).unwrap();
                    refused += u64::from(last.is_none());
                    two.after_power(0).map_err(context).unwrap();
                    cuts += 3;
                    if what != Some(false) {
                        break;
                    }
                }
            }
            if complete {
                break;
            }
        }
    }
    println!("{cuts} cuts around a joining, {refused} refused");
    assert!(refused * 100 <= cuts, "{refused} refused of {cuts}");
    assert!(cuts > 1000, "{cuts}");
}

/// Every two openings of a volume of several parts in a row, each ended at each
/// of its writes and flushes: a write is done or not, a flush gives up all,
/// nothing or some, and after some of the first the power goes too. Then the
/// power goes, or a third opening says that what it found is durable, and it
/// goes after that. What was answered is there each time.
///
/// Whole this takes hours: of the ends of the first opening it takes each
/// `n`-th from `k` on, as `NACRE_FS_PART=k/n` says, and where that is not set a
/// few, and a few of the second.
fn two_openings(shape: Shape, fua: bool, files: [u64; 2]) {
    let part = std::env::var("NACRE_FS_PART").ok().map(|part| {
        let (k, n) = part.split_once('/').expect("NACRE_FS_PART is k/n");
        (k.parse().unwrap(), n.parse().unwrap())
    });
    let few = if short() { 53 } else { 19 };
    let ((k, n), step): ((u64, u64), u64) = part.map_or(((0, few), few), |part| (part, 1));
    assert!(k < n, "NACRE_FS_PART is {k}/{n}");
    // How an opening ends: whether the write is done, what the flush gives up,
    // and whether the power goes.
    let ends = |dice: u64| [(false, 0, false), (true, u64::MAX, false), (true, dice, false), (true, dice, true)];
    let ended = |from: &Kept, files: u64, at: u64, (done, mask, power): (bool, u64, bool)| -> Result<(Kept, bool), String> {
        let mut run = from.clone();
        let complete = run.instance(files, Some(Fault::Stop { at, done, mask }))?;
        if power {
            run.after_power(mask | 1)?;
            run.drive = run.drive.after_power(mask | 1);
        }
        Ok((run, complete))
    };
    let mut pairs = 0;
    for doubtful in [false, true] {
        let mut base = Kept::new(shape, fua);
        if doubtful {
            // After an opening whose last flush, that of its root, gave all up.
            let flushes = {
                let mut whole = base.clone();
                whole.instance(5, None).unwrap();
                whole.drive.flushes
            };
            assert!(!base.instance(5, Some(Fault::Flush(flushes - 1))).unwrap());
        }
        for end in 0..4 {
            for at in (k..).step_by(n as usize) {
                let first = ends(mix(at))[end];
                let context = |e: String| format!("{shape:?}, FUA {fua}, doubtful {doubtful}, files {files:?}, {first:?} at {at}: {e}");
                let (one, complete) = ended(&base, files[0], at, first).map_err(context).unwrap();
                for then in 0..4 {
                    for second in ((at + then as u64) % step..).step_by(step as usize) {
                        let then = ends(mix(second ^ at << 20))[then];
                        let context = |e: String| context(format!("{then:?} at {second}: {e}"));
                        let (mut two, last) = ended(&one, files[1], second, then).map_err(context).unwrap();
                        two.after_power(0).map_err(context).unwrap();
                        two.after_power(mix(second) | 1).map_err(context).unwrap();
                        assert!(two.instance(0, None).map_err(context).unwrap());
                        two.after_power(0).map_err(context).unwrap();
                        assert!(two.instance(31, None).map_err(context).unwrap());
                        two.after_power(0).map_err(context).unwrap();
                        pairs += 1;
                        if last {
                            break;
                        }
                    }
                }
                if complete {
                    break;
                }
            }
        }
    }
    println!("{pairs} pairs of openings: {shape:?}, FUA {fua}, files {files:?}, part {k}/{n}");
    assert!(pairs > 20, "{pairs}");
}

macro_rules! two_openings_of_several_parts {
    ($($name:ident: $files:expr;)*) => {
        mod two_openings_of_several_parts {
            $(mod $name {
                #[test]
                fn apart() { super::super::two_openings(super::super::TWO, false, $files); }
                #[test]
                fn together() { super::super::two_openings(super::super::TWO_TOGETHER, false, $files); }
                #[test]
                fn apart_fua() { super::super::two_openings(super::super::TWO, true, $files); }
            })*
        }
    };
}
two_openings_of_several_parts! {
    sync_sync: [0, 0];
    sync_write: [0, 3];
    write_sync: [9, 0];
    write_write: [3, 31];
}

/// Older versions go and new ones come until much lies on the partition with the
/// number `which`, and that one is to leave.
fn holding(base: &mut Kept, which: usize, pins: usize) {
    let (id, holds) = base.run(None, |kept, drive| {
        let mut fs = open(drive).unwrap();
        let id = fs.parts()[which].id;
        for _ in 0..60 {
            if fs.room_to_separate(&id).unwrap().holds > 70 {
                break;
            }
            let commits: Vec<u64> = fs.commits().unwrap().iter().map(|commit| commit.sequence).collect();
            for &commit in &commits[..commits.len().saturating_sub(4)] {
                fs.drop_commit(commit).unwrap();
            }
            kept.byte += 1;
            write(&mut fs, 31, kept.byte).unwrap();
        }
        // So that the volume's own records are in one block or in several, of
        // which a change leaves none as it is, or one, or most.
        let head = fs.head();
        for n in 0..pins {
            fs.pin(&format!("{n:0200}"), head).unwrap();
        }
        fs.checkpoint().unwrap();
        (id, fs.room_to_separate(&id).unwrap().holds)
    });
    assert!(holds > 70, "partition {which} holds {holds} blocks");
    base.allowed = BTreeSet::from([[base.byte; FILES]]);
    base.leaves = Some(id);
}

fn a_partition_leaves(shape: Shape, which: usize, fua: bool, pins: usize) {
    let mut base = Kept::new(shape, fua);
    holding(&mut base, which, pins);
    cut_anywhere(&base, &format!("{shape:?}, {which} leaves, FUA {fua}, {pins} pins"), None);
}

/// A partition leaves the volume while a program writes. The machine stops at
/// each write and flush of that, each partition losing its own writes or all on
/// one drive. Every file is there; then the move goes on to its end, or is
/// stopped a second time and then goes on, or the partition stays.
///
/// All of them, but for a pull request: there a few, and `also`.
fn cut_anywhere(base: &Kept, name: &str, also: Option<u64>) {
    let n: u64 = if short() { 59 } else { 1 };
    let (mut cuts, mut ops) = (0, 0);
    let mut done = base.clone();
    assert!(done.moving(None, None).unwrap());
    let all = done.drive.ops;
    for at in (0..all).step_by(n as usize).chain(also.filter(|_| short())) {
        for (written, mask) in [(true, u64::MAX), (false, 0), (true, mix(at))] {
            let context = |e: String| format!("{name}, stopped at {at} of {all} ({written}, {mask:#x}): {e}");
            let mut run = base.clone();
            assert!(!run.moving(Some(Fault::Stop { at, done: written, mask }), None).map_err(context).unwrap());
            let goes_on = |mut from: Kept, what: &str| {
                let context = |e: String| context(format!("{what}: {e}"));
                assert!(from.moving(None, None).map_err(context).unwrap());
                from.after_power(0).map_err(context).unwrap();
                // Every older version too has what it had.
                let lost = from.run(None, |_, drive| open(drive).unwrap().scrub().unwrap().errors);
                assert!(lost.is_empty(), "{}", context(format!("{lost:?}")));
                assert!(from.instance(31, None).map_err(context).unwrap());
                from.after_power(0).map_err(context).unwrap();
                from.drive.ops
            };
            ops += goes_on(run.clone(), "started again");
            for dice in [0, mix(at) | 1] {
                let cut = Kept { drive: run.drive.after_power(dice), ..run.clone() };
                goes_on(cut.clone(), "after the power went");
                // Stopped again on the way, and then it goes on.
                let second = mix(at ^ dice ^ 5) % (all - at + 60);
                let mut two = cut.clone();
                let stop = Fault::Stop { at: second, done: mix(second) & 1 == 1, mask: mix(second ^ 9) };
                let complete = two.moving(Some(stop), None).map_err(|e| context(format!("and again at {second}: {e}"))).unwrap();
                two.after_power(mix(second) | 1).map_err(context).unwrap();
                if !complete {
                    goes_on(two, "stopped twice");
                }
                // Or the partition stays, if it is not too late.
                let mut stays = cut;
                stays.moving(None, Some(mix(at) % 20)).map_err(context).unwrap();
                stays.after_power(0).map_err(context).unwrap();
                goes_on(stays, "after it stayed");
                cuts += 6;
            }
        }
    }
    println!("{cuts} cuts in a move of {all} writes and flushes, {ops} after them: {name}, each {n}th");
    assert!(cuts > 100, "{cuts}");
}

mod a_partition_leaves_wherever_it_is_cut {
    use super::*;
    const FIRST: Shape = Shape { sizes: &[300, 1500], together: false };
    const SECOND: Shape = Shape { sizes: &[900, 400], together: false };

    #[test]
    fn the_first() {
        a_partition_leaves(FIRST, 0, false, 70);
    }
    #[test]
    fn the_first_of_one_drive() {
        a_partition_leaves(Shape { together: true, ..FIRST }, 0, false, 100);
    }
    #[test]
    fn the_second_fua() {
        a_partition_leaves(SECOND, 1, true, 150);
    }
    #[test]
    fn one_of_three() {
        a_partition_leaves(Shape { sizes: &[500, 300, 1200], together: false }, 1, false, 45);
    }
    /// What the one that leaves holds was moved there from another that has left,
    /// so that the same blocks are moved twice.
    #[test]
    fn the_second_after_the_first() {
        let mut base = Kept::new(Shape { sizes: &[300, 800], together: false }, false);
        holding(&mut base, 0, 0);
        // What it holds is not given up meanwhile.
        base.run(None, |_, drive| {
            let mut fs = open(drive).unwrap();
            for commit in fs.commits().unwrap() {
                fs.pin(&format!("keep{}", commit.sequence), commit.sequence).unwrap();
            }
            fs.checkpoint().unwrap();
        });
        assert!(base.moving(None, None).unwrap());
        base.drive.disks.remove(0);
        base.drive.disks.push(Disk { medium: vec![0; 1500 * BLOCK], ..Disk::default() });
        assert_eq!(base.joining(None).unwrap(), Some(true));
        let moved = base.run(None, |_, drive| {
            let mut fs = open(drive).unwrap();
            let first = fs.parts()[0];
            (fs.check().unwrap().moved_blocks, first.id, first.held)
        });
        assert!(moved.0 > 30 && moved.2 == 0, "{moved:?}");
        base.leaves = Some(moved.1);
        // Where the last steps, on a full volume, once took a program's change
        // for a lack of room.
        cut_anywhere(&base, "twice", Some(178));
    }
}

/// The names there are, and the first byte of each file.
type Names = BTreeMap<String, u8>;

fn names<D: BlockDevice>(fs: &mut Fs<D>) -> Names {
    let root = fs.root();
    let entries = fs.list(None, &root, None, 1000).unwrap();
    let mut found = Names::new();
    for entry in entries {
        let file = fs.lookup(None, &root, &entry.name).unwrap();
        found.insert(entry.name, fs.read(None, &file, 0, 1).unwrap()[0]);
    }
    found
}

/// Files made, rewritten, renamed and removed, in commits that do not wait for
/// the drive, with a `SYNC` now and then. After any cut there is one of the
/// states that the program went through, whole, and none from before the last
/// `SYNC` that was answered: never a later commit without an earlier one.
#[test]
fn commits_come_back_in_their_order() {
    in_their_order(ONE);
}

#[test]
fn commits_to_two_partitions_come_back_in_their_order() {
    in_their_order(TWO);
}

fn in_their_order(shape: Shape) {
    let fresh = made(shape);
    let mut cuts = 0;
    for seed in 0..if short() { 3 } else { 12u64 } {
        let mut complete = false;
        let mut at = 0;
        while !complete {
            let (done, mask) = (mix(at) & 1 == 0, mix(at ^ seed << 40));
            let drive = RefCell::new(Drive { fua: seed % 2 == 1, ..fresh.clone() });
            drive.borrow_mut().begin(Some(Fault::Stop { at, done, mask }));
            let mut states = vec![Names::new()];
            let mut durable = 0;
            {
                let mut fs = open(&drive).unwrap();
                let root = fs.root();
                complete = true;
                for n in 0..40u64 {
                    let dice = mix(seed << 32 ^ n);
                    let mut now = states.last().unwrap().clone();
                    let (one, other) = (format!("n{}", dice >> 8 & 7), format!("n{}", dice >> 12 & 7));
                    let mut txn = fs.begin();
                    let did = match dice % 4 {
                        0 if now.contains_key(&one) => {
                            now.remove(&one);
                            fs.remove(&mut txn, &root, &one)
                        }
                        1 if now.contains_key(&one) && !now.contains_key(&other) => {
                            let byte = now.remove(&one).unwrap();
                            now.insert(other.clone(), byte);
                            fs.rename(&mut txn, &root, &one, &root, &other)
                        }
                        _ => {
                            let file = if now.contains_key(&one) {
                                fs.lookup(Some(&mut txn), &root, &one)
                            } else {
                                fs.create_file(&mut txn, &root, &one)
                            };
                            now.insert(one, n as u8 + 1);
                            file.and_then(|file| fs.write(&mut txn, &file, 0, &vec![n as u8 + 1; 3000]))
                        }
                    };
                    // It may land although the answer does not come.
                    states.push(now);
                    let did = did.and_then(|()| fs.commit(txn, Durability::Atomic));
                    let did = did.and_then(|_| if dice >> 20 & 3 == 0 { fs.checkpoint().map(|_| true) } else { Ok(false) });
                    match did {
                        Ok(true) => durable = states.len() - 1,
                        Ok(false) => {}
                        Err(e) => {
                            assert!(drive.borrow().gone, "{e:?}");
                            complete = false;
                            break;
                        }
                    }
                }
            }
            for dice in [0, mix(at ^ 9) | 1, mix(at ^ 99) | 1] {
                let after = RefCell::new(drive.borrow().after_power(dice));
                let mut fs = open(&after).unwrap();
                let found = names(&mut fs);
                assert!(states[durable..].contains(&found), "seed {seed}, stopped at {at}, {dice:#x}: {found:?} after state {durable}");
                sound(&mut fs).unwrap();
                cuts += 1;
            }
            at += 1;
        }
    }
    println!("{shape:?}: {cuts} cuts among names");
    assert!(cuts > 300, "{cuts}");
}

/// A version of a file marked never to be purged is there when the volume is
/// full and everything else that is old had to go.
#[test]
fn a_full_volume_keeps_every_version_of_a_file_that_must_be_kept() {
    SHAPES.into_iter().for_each(full);
}

fn full(shape: Shape) {
    let drive = RefCell::new(made(shape));
    let mut fs = open(&drive).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let deed = fs.create_file_flagged(&mut txn, &root, "deed", 12, FileFlags::NEVER_PURGE).unwrap();
    fs.write(&mut txn, &deed, 0, &[1; 5000]).unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    for byte in 2..=4 {
        let mut txn = fs.begin();
        fs.write(&mut txn, &deed, 0, &[byte; 5000]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
    }
    let mut made = 0;
    for n in 0..4000 {
        let mut txn = fs.begin();
        let file = fs.create_file(&mut txn, &root, &format!("other{n}")).unwrap();
        fs.write(&mut txn, &file, 0, &[9; 4000]).unwrap();
        if fs.commit(txn, Durability::Durable).is_err() {
            break;
        }
        made += 1;
    }
    assert!(made > 20 && !fs.info().failed, "{shape:?}: {made}");
    drop(fs);
    let mut fs = open(&drive).unwrap();
    let mut kept = BTreeSet::new();
    for commit in fs.versions(&deed).unwrap().iter().filter_map(|version| version.commit) {
        let then = fs.open_at(&root, commit).unwrap();
        let file = fs.lookup(None, &then, "deed").unwrap();
        let data = fs.read(None, &file, 0, 6000).unwrap();
        assert!(data.len() == 5000 && data.iter().all(|&byte| byte == data[0]));
        kept.insert(data[0]);
    }
    assert_eq!(kept, BTreeSet::from([1, 2, 3, 4]));
}

/// A pinned version stays as it was, however much is written after it and
/// wherever that is cut.
#[test]
fn a_pinned_version_outlives_what_comes_after_it() {
    SHAPES.into_iter().for_each(pinned);
}

fn pinned(shape: Shape) {
    let mut base = Kept::new(shape, false);
    let pinned = base.run(None, |_, drive| {
        let mut fs = open(drive).unwrap();
        let head = fs.head();
        fs.pin("keep", head).unwrap();
        fs.checkpoint().unwrap();
        head
    });
    let still_there = |drive: Drive| {
        let drive = RefCell::new(drive);
        let mut fs = open(&drive).unwrap();
        assert!(fs.pins().unwrap().contains(&("keep".into(), pinned)));
        let root = fs.root();
        let then = fs.open_at(&root, pinned).unwrap();
        for n in 0..FILES {
            let file = fs.lookup(None, &then, &format!("f{n}")).unwrap();
            assert_eq!(fs.read(None, &file, 0, 7 * BLOCK).unwrap(), [13; 6 * BLOCK]);
        }
    };
    for at in 0..150 {
        let dice = mix(at);
        let fault = Fault::Stop { at: dice % 50, done: dice >> 8 & 1 == 1, mask: dice };
        base.instance((dice >> 16 & 31).max(1), Some(fault)).unwrap_or_else(|e| panic!("{shape:?}, instance {at}: {e}"));
        still_there(base.drive.after_power(0));
        still_there(base.drive.after_power(dice | 1));
    }
}
