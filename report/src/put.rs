//! What `usbput` does with the files the shell saves to a stick
//! (`docs/design-stick-write.md`): its side of `SAVE`'s messages in
//! `nacre-stick`. It takes **one** save, for the shell alone, of one file or
//! several, one after another. It holds the whole of a file before anything on
//! the stick changes for it, and only ever adds files.
//!
//! The stick is hostile, and so is what the shell sends as far as its lengths
//! go. The buffer is the shell's memory: what is in it is copied once.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use nacre_fat::{Device, Error, Place, Volume, MAX_TRANSFER};
use nacre_stick::server::{facts, volume_status, Buffer};
use nacre_stick::{decode_files, op, save_name, Facts, Status, BUFFER, FACTS_MAX, FILES_MAX, MAX_SAVE, SAVE_IDLE_NS, SAVE_LAST_NS, VERSION};

use crate::save::{choose, inside, Disk, Why};

/// The badge of the shell's capability.
const SHELL: u64 = 0;

/// The save that was begun.
struct Save<B> {
    buffer: B,
    /// Each file's name, as [`save_name`] gives it, and its bytes.
    files: Vec<(String, usize)>,
    /// The one whose turn it is: those before it are on the stick.
    at: usize,
    /// Its bytes that have come.
    got: usize,
    /// What the volume was when the shell named it.
    facts: Facts,
}

/// Why something was not done, and of which file it is said, from 1; 0: of
/// none.
struct No(Status, u64);

impl From<Status> for No {
    fn from(status: Status) -> Self {
        No(status, 0)
    }
}

/// One `usbput`.
pub struct Put<'m, B> {
    /// Holds the file whose turn it is.
    memory: &'m mut [u8],
    /// The save's number, never 0.
    number: u64,
    save: Option<Save<B>>,
    /// When it started, in nanoseconds.
    began: u64,
    /// When the shell last went on with it.
    heard: u64,
    over: bool,
}

impl<'m, B: Buffer> Put<'m, B> {
    /// `memory` holds one file: one that does not fit, or is over
    /// [`MAX_SAVE`], is refused. `now` is the time, and the number of the save.
    pub fn new(memory: &'m mut [u8], now: u64) -> Self {
        Put { memory, number: now.max(1), save: None, began: now, heard: now, over: false }
    }

    /// The program was started at `began`, before it was ready for calls: its
    /// time runs from then.
    pub fn started(mut self, began: u64) -> Self {
        self.began = began;
        self
    }

    /// Whether this call's capability is a buffer to be mapped: the first
    /// `BEGIN`'s alone, as another would be mapped over the one in use.
    pub fn takes(&self, badge: u64, label: u32) -> bool {
        badge == SHELL && label == op::BEGIN && self.save.is_none() && !self.over
    }

    /// Whether this `usbput` has done what it was started for, or the shell
    /// does not go on: it is to end.
    pub fn over(&self, now: u64) -> bool {
        self.over || now.saturating_sub(self.heard) > SAVE_IDLE_NS
    }

    /// Answers one call: the status, and the words. `brought` is the buffer
    /// that came with it, if [`Put::takes`] said so and it could be mapped. `clock` tells
    /// the time, and is asked again when the work is done: a stick may take
    /// longer over a `BEGIN` than the shell may be silent.
    pub fn handle(
        &mut self,
        disk: &mut impl Disk,
        badge: u64,
        label: u32,
        words: [u64; 4],
        brought: Option<B>,
        clock: impl Fn() -> u64,
    ) -> (Status, [u64; 4]) {
        // A program's grant was of a `usbread`, and none is left.
        if badge != SHELL {
            return (Status::NoGrant, [0; 4]);
        }
        if self.over {
            return (Status::Switching, [0; 4]);
        }
        let late = clock().saturating_sub(self.began) > SAVE_LAST_NS;
        let done = match label {
            op::BEGIN => self.begin(disk, words, brought),
            // Those before it are on the stick; this one is not touched.
            op::PUT | op::COMMIT if late => Err(Status::OutOfTime.into()),
            op::PUT => self.put(words).map_err(No::from),
            op::COMMIT => self.commit(disk, words).map_err(No::from),
            op::QUIT => {
                self.over = true;
                Ok([0; 4])
            }
            // The calls `usbread` answers. They do not keep this one here.
            _ => return (Status::Switching, [0; 4]),
        };
        self.heard = clock();
        let answer = match done {
            Ok(words) => (Status::Ok, words),
            Err(No(status, which)) => {
                self.over = true;
                (status, [which, 0, 0, 0])
            }
        };
        if self.over {
            self.save = None;
        }
        answer
    }

    fn begin(&mut self, disk: &mut impl Disk, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], No> {
        let [version, count, list, told] = words;
        if version != VERSION || self.save.is_some() || list > FILES_MAX as u64 || told > FACTS_MAX as u64 {
            return Err(Status::Invalid.into());
        }
        let mut buffer = brought.ok_or(Status::BadBuffer)?;
        let mut held = vec![0; (list + told) as usize];
        buffer.copy_in(&mut held).map_err(|()| Status::BadBuffer)?;
        let (list, told) = held.split_at(list as usize);
        let mut files: Vec<(String, usize)> = Vec::new();
        for (name, size) in decode_files(list, count).ok_or(Status::Invalid)? {
            let no = |status| No(status, files.len() as u64 + 1);
            let name = core::str::from_utf8(name).ok().and_then(save_name).ok_or(no(Status::BadName))?;
            if size as usize > MAX_SAVE.min(self.memory.len()) {
                return Err(no(Status::TooLong));
            }
            if files.iter().any(|(other, _)| *other == name) {
                return Err(no(Status::Twice));
            }
            files.push((name, size as usize));
        }
        let facts = Facts::decode(told).ok_or(Status::Invalid)?;
        let place = look(disk, &facts)?;
        // Said of all before anything is sent or written. `create` looks again.
        let mut volume = Volume::open_at(&mut *disk, place).map_err(|error| status(error.into()))?;
        for (at, (name, _)) in files.iter().enumerate() {
            volume.can_create(&[name.as_str()]).map_err(|error| No(status(error.into()), at as u64 + 1))?;
        }
        let sizes: Vec<u32> = files.iter().map(|&(_, size)| size as u32).collect();
        volume.room_for(&sizes).map_err(|error| status(error.into()))?;
        self.save = Some(Save { buffer, files, at: 0, got: 0, facts });
        Ok([self.number, 0, 0, 0])
    }

    fn put(&mut self, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let [number, offset, bytes, which] = words;
        let save = self.save.as_mut().filter(|_| number == self.number).ok_or(Status::NoSession)?;
        let size = save.files[save.at].1;
        if which != save.at as u64 || offset != save.got as u64 || bytes == 0 || bytes > BUFFER.min(size - save.got) as u64 {
            return Err(Status::Invalid);
        }
        let end = save.got + bytes as usize;
        save.buffer.copy_in(&mut self.memory[save.got..end]).map_err(|()| Status::BadBuffer)?;
        save.got = end;
        Ok([end as u64, 0, 0, 0])
    }

    fn commit(&mut self, disk: &mut impl Disk, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let [number, bytes, which, _] = words;
        let save = self.save.as_mut().filter(|_| number == self.number).ok_or(Status::NoSession)?;
        let (name, size) = &save.files[save.at];
        let size = *size;
        if which != save.at as u64 || save.got != size || bytes != size as u64 {
            return Err(Status::Invalid);
        }
        let data = &self.memory[..size];
        let place = look(disk, &save.facts)?;
        inside(disk, place, |disk| write(disk, place, name, data)).map_err(status)?;
        (save.at, save.got) = (save.at + 1, 0);
        self.over = save.at == save.files.len();
        Ok([size as u64, 0, 0, 0])
    }
}

/// The volume to write, by the rules of [`choose`], if it is the one with
/// these `told` facts. Nothing is written.
fn look(disk: &mut impl Disk, told: &Facts) -> Result<Place, Status> {
    let place = choose(disk).map_err(status)?;
    let found = Volume::open_at(&mut *disk, place).and_then(|mut volume| facts(&mut volume)).map_err(|error| status(error.into()))?;
    if found != *told {
        return Err(Status::Changed);
    }
    Ok(place)
}

fn write(disk: &mut impl Device, place: Place, name: &str, data: &[u8]) -> Result<(), Why> {
    // `create` and nothing else: it replaces no file, writes no volume that is
    // not clean, and returns after its last flush.
    Volume::open_at(&mut *disk, place)?.create(&[name], data)?;
    // From here the file is written: whatever is wrong is said of it. Opened
    // again, so that what is compared comes from the disk.
    match same(disk, place, name, data) {
        Ok(true) => Ok(()),
        Ok(false) => Err(crate::Status::Mismatch.into()),
        Err(error @ Error::Device) => Err(error.into()),
        Err(error) => Err(Why { status: crate::Status::Mismatch, volume: Some(error) }),
    }
}

/// Whether the file `name` holds `data`, a piece at a time: there is no room
/// for it twice.
fn same(disk: &mut impl Device, place: Place, name: &str, data: &[u8]) -> Result<bool, Error> {
    let mut volume = Volume::open_at(disk, place)?;
    let file = volume.open_file(&[name])?;
    if file.size() as usize != data.len() {
        return Ok(false);
    }
    let mut piece = vec![0; MAX_TRANSFER];
    let mut at = 0;
    while at < data.len() {
        let got = volume.read_at(&file, at as u32, &mut piece)?;
        if got == 0 || data.get(at..at + got) != Some(&piece[..got]) {
            return Ok(false);
        }
        at += got;
    }
    Ok(true)
}

/// What the shell is told.
fn status(why: Why) -> Status {
    match why.status {
        crate::Status::Several => Status::Several,
        crate::Status::NeedsCheck => Status::NeedsCheck,
        crate::Status::Full => Status::Full,
        crate::Status::ReadOnly => Status::WriteProtected,
        crate::Status::Mismatch => Status::Mismatch,
        crate::Status::NoFlush => Status::NoFlush,
        crate::Status::BootStick => Status::BootStick,
        crate::Status::Broken => Status::Broken,
        crate::Status::Failed => Status::Failed,
        _ => match why.volume {
            None => Status::NotMarked,
            Some(Error::Exists) => Status::Exists,
            Some(error) => volume_status(error),
        },
    }
}
