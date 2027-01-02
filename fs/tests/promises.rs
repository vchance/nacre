//! What the file system promises, whatever its format: what was answered as
//! durable is there after any cut, and what was not answered is there whole or
//! not at all.
//!
//! Nothing here knows a block, a record or a sequence number: only files, and a
//! drive that loses things. The same file passed on format version 1. **A new
//! format or engine does not change it.**

use std::collections::{BTreeMap, BTreeSet};

use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, Durability, Error, FileFlags, FormatOptions, Fs, MemDevice, OpenOptions};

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

/// A drive with a volatile cache. A write that a failed flush gave up is not
/// known to be on the medium, whatever later flushes say, and reads go on
/// showing it until it is written again.
#[derive(Clone, Default)]
struct Drive {
    medium: Vec<u8>,
    cache: BTreeMap<u64, Vec<u8>>,
    given_up: BTreeMap<u64, Vec<u8>>,
    fua: bool,
    fault: Option<Fault>,
    ops: u64,
    flushes: u64,
    gone: bool,
}

impl Drive {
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

impl BlockDevice for Drive {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { fua: self.fua, ..MemDevice::new((self.medium.len() / BLOCK) as u64).info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        for (at, part) in (block..).zip(buffer.chunks_mut(BLOCK)) {
            match self.cache.get(&at).or_else(|| self.given_up.get(&at)) {
                Some(held) => part.copy_from_slice(held),
                None => part.copy_from_slice(&self.medium[at as usize * BLOCK..][..BLOCK]),
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        let stop = match self.fault {
            Some(Fault::Stop { at, done, .. }) if at == self.ops => Some(done),
            _ => None,
        };
        self.ops += 1;
        if stop != Some(false) {
            for (at, part) in (block..).zip(data.chunks(BLOCK)) {
                self.given_up.remove(&at);
                self.cache.insert(at, part.to_vec());
            }
        }
        if stop.is_some() {
            self.gone = true;
            return Err(DeviceError::Gone);
        }
        if fua {
            for (at, part) in (block..).zip(data.chunks(BLOCK)) {
                self.cache.remove(&at);
                self.medium[at as usize * BLOCK..][..BLOCK].copy_from_slice(part);
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        if self.gone {
            return Err(DeviceError::Gone);
        }
        let mask = match self.fault {
            Some(Fault::Stop { at, mask, .. }) if at == self.ops => Some(mask),
            Some(Fault::Flush(n)) if n == self.flushes => Some(u64::MAX),
            _ => None,
        };
        self.ops += 1;
        self.flushes += 1;
        if let Some(mask) = mask {
            self.give_up(mask);
            self.gone = true;
            return Err(DeviceError::Timeout);
        }
        for (at, data) in std::mem::take(&mut self.cache) {
            self.medium[at as usize * BLOCK..][..BLOCK].copy_from_slice(&data);
        }
        Ok(())
    }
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
    let mut txn = fs.begin();
    let root = fs.root();
    for n in (0..FILES).filter(|n| files >> n & 1 == 1) {
        let file = fs.lookup(Some(&mut txn), &root, &format!("f{n}"))?;
        fs.write(&mut txn, &file, 0, &vec![byte; 6 * BLOCK])?;
    }
    fs.commit(txn, Durability::Durable).map(drop)
}

fn sound<D: BlockDevice>(fs: &mut Fs<D>) -> Result<(), String> {
    let report = fs.check().map_err(|e| format!("{e:?}"))?;
    if report.ok() { Ok(()) } else { Err(format!("{:?}", report.errors)) }
}

/// A drive, and what may be found on it.
#[derive(Clone)]
struct Kept {
    drive: Drive,
    /// What was last answered as durable, and whatever was tried since.
    allowed: BTreeSet<State>,
    byte: u8,
}

impl Kept {
    /// A small volume that has been written until old versions had to go.
    fn new(fua: bool) -> Self {
        let mut fs = Fs::format(MemDevice::new(448), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        for n in 0..FILES {
            fs.create_file(&mut txn, &root, &format!("f{n}")).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
        for byte in 1..=13 {
            write(&mut fs, 0b11111, byte).unwrap();
        }
        let medium = fs.into_device().image().to_vec();
        Self { drive: Drive { medium, fua, ..Drive::default() }, allowed: BTreeSet::from([[13; FILES]]), byte: 13 }
    }

    /// Opens the volume, looks at it, and writes `files`, or for 0 asks that
    /// what it found be durable. Whether nothing went wrong.
    fn instance(&mut self, files: u64, fault: Option<Fault>) -> Result<bool, String> {
        let drive = &mut self.drive;
        (drive.fault, drive.ops, drive.flushes, drive.gone) = (fault, 0, 0, false);
        let mut fs = Fs::open(&mut self.drive, OpenOptions::default()).map_err(|e| format!("does not open: {e:?}"))?;
        let found = state(&mut fs)?;
        if !self.allowed.contains(&found) {
            return Err(format!("found {found:?}, allowed {:?}", self.allowed));
        }
        sound(&mut fs)?;
        if fs.device().ops != 0 {
            return Err("an opening that was only read from wrote".into());
        }
        self.byte = self.byte % 250 + 1;
        let mut new = found;
        for (_, byte) in new.iter_mut().enumerate().filter(|(n, _)| files >> n & 1 == 1) {
            *byte = self.byte;
        }
        self.allowed.insert(new);
        match if files == 0 { fs.checkpoint().map(drop) } else { write(&mut fs, files, self.byte) } {
            Ok(()) => {
                self.allowed = BTreeSet::from([new]);
                Ok(true)
            }
            Err(_) if fs.device().gone => Ok(false),
            Err(e) => Err(format!("{e:?}")),
        }
    }

    fn after_power(&self, dice: u64) -> Result<(), String> {
        let context = |e| format!("after the power went ({dice:#x}): {e}");
        let opened = Fs::open(MemDevice::from_image(self.drive.after_power(dice)), OpenOptions::default());
        let mut fs = opened.map_err(|e| context(format!("does not open: {e:?}")))?;
        let found = state(&mut fs).map_err(context)?;
        if !self.allowed.contains(&found) {
            return Err(context(format!("found {found:?}, allowed {:?}", self.allowed)));
        }
        sound(&mut fs).map_err(context)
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
    let mut cuts = 0;
    for fua in [false, true] {
        for files in [0, 1, 0b10110, 31] {
            cuts += Kept::new(fua).stopped_anywhere(files).unwrap_or_else(|e| panic!("FUA {fua}: {e}"));
        }
    }
    println!("{cuts} cuts");
    assert!(cuts > 500, "{cuts}");
}

/// Seventy instances in a row that each lose what one of their flushes had.
/// Which one is the same each time, or drawn.
#[test]
fn what_was_answered_outlives_any_number_of_lost_flushes() {
    let mut lost = [0; 5];
    for fua in [false, true] {
        for which in 0..5 {
            let mut run = Kept::new(fua);
            for n in 0..70 {
                let dice = mix(n ^ which << 32);
                let flush = if which == 4 { dice % 4 } else { which };
                let files = if dice >> 8 & 7 == 0 { 0 } else { (dice >> 16 & 31).max(1) };
                let context = |e| format!("FUA {fua}, flush {which}, instance {n}: {e}");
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
    println!("instances that lost a flush, by which: {lost:?}");
    assert!(lost[0] >= 70 && lost[1] >= 70, "{lost:?}");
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
    let fresh = Fs::format(MemDevice::new(448), FormatOptions::default()).unwrap().into_device().image().to_vec();
    let mut cuts = 0;
    for seed in 0..if short() { 3 } else { 12u64 } {
        let mut complete = false;
        let mut at = 0;
        while !complete {
            let (done, mask) = (mix(at) & 1 == 0, mix(at ^ seed << 40));
            let fault = Some(Fault::Stop { at, done, mask });
            let mut drive = Drive { medium: fresh.clone(), fua: seed % 2 == 1, fault, ..Drive::default() };
            let mut states = vec![Names::new()];
            let mut durable = 0;
            {
                let mut fs = Fs::open(&mut drive, OpenOptions::default()).unwrap();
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
                            assert!(fs.device().gone, "{e:?}");
                            complete = false;
                            break;
                        }
                    }
                }
            }
            for dice in [0, mix(at ^ 9) | 1, mix(at ^ 99) | 1] {
                let mut fs = Fs::open(MemDevice::from_image(drive.after_power(dice)), OpenOptions::default()).unwrap();
                let found = names(&mut fs);
                assert!(states[durable..].contains(&found), "seed {seed}, stopped at {at}, {dice:#x}: {found:?} after state {durable}");
                sound(&mut fs).unwrap();
                cuts += 1;
            }
            at += 1;
        }
    }
    println!("{cuts} cuts among names");
    assert!(cuts > 300, "{cuts}");
}

/// A version of a file marked never to be purged is there when the volume is
/// full and everything else that is old had to go.
#[test]
fn a_full_volume_keeps_every_version_of_a_file_that_must_be_kept() {
    let mut fs = Fs::format(MemDevice::new(448), FormatOptions::default()).unwrap();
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
    assert!(made > 20 && !fs.info().failed, "{made}");
    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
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
    let mut base = Kept::new(false);
    let pinned = {
        let mut fs = Fs::open(&mut base.drive, OpenOptions::default()).unwrap();
        let head = fs.head();
        fs.pin("keep", head).unwrap();
        fs.checkpoint().unwrap();
        head
    };
    let still_there = |image: Vec<u8>| {
        let mut fs = Fs::open(MemDevice::from_image(image), OpenOptions::default()).unwrap();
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
        base.instance((dice >> 16 & 31).max(1), Some(fault)).unwrap_or_else(|e| panic!("instance {at}: {e}"));
        still_there(base.drive.after_power(0));
        still_there(base.drive.after_power(dice | 1));
    }
}
