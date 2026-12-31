//! What `usbput` does with a file the shell saves to a stick
//! (`docs/design-stick-write.md`): its side of `SAVE`'s messages in
//! `nacre-stick`. It takes **one** save, for the shell alone, holds the whole
//! file before anything on the stick changes, and only ever adds a file.
//!
//! The stick is hostile, and so is what the shell sends as far as its lengths
//! go. The buffer is the shell's memory: what is in it is copied once.

use alloc::string::String;
use alloc::vec;

use nacre_fat::{Device, Error, Place, Volume, MAX_TRANSFER};
use nacre_stick::server::{facts, volume_status, Buffer};
use nacre_stick::{op, save_name, Facts, Status, BUFFER, FACTS_MAX, MAX_SAVE, NAME_MAX, SAVE_IDLE_NS, VERSION};

use crate::save::{choose, inside, Disk, Why};

/// The badge of the shell's capability.
const SHELL: u64 = 0;

/// The save that was begun.
struct Save<B> {
    buffer: B,
    /// As [`save_name`] gives it.
    name: String,
    size: usize,
    /// Bytes that have come.
    got: usize,
    /// What the volume was when the shell named it.
    facts: Facts,
}

/// One `usbput`.
pub struct Put<'m, B> {
    /// Holds the file.
    memory: &'m mut [u8],
    /// The save's number, never 0.
    number: u64,
    save: Option<Save<B>>,
    /// When the shell last went on with it, in nanoseconds.
    heard: u64,
    over: bool,
}

impl<'m, B: Buffer> Put<'m, B> {
    /// `memory` holds the file: one that does not fit, or is over
    /// [`MAX_SAVE`], is refused. `now` is the time, and the number of the save.
    pub fn new(memory: &'m mut [u8], now: u64) -> Self {
        Put { memory, number: now.max(1), save: None, heard: now, over: false }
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
    /// the time, and is asked when the work is done: a stick may take longer
    /// over a `BEGIN` than the shell may be silent.
    pub fn handle(
        &mut self,
        disk: &mut impl Disk,
        badge: u64,
        label: u32,
        words: [u64; 4],
        brought: Option<B>,
        clock: impl FnOnce() -> u64,
    ) -> (Status, [u64; 4]) {
        // A program's grant was of a `usbread`, and none is left.
        if badge != SHELL {
            return (Status::NoGrant, [0; 4]);
        }
        if self.over {
            return (Status::Switching, [0; 4]);
        }
        let done = match label {
            op::BEGIN => self.begin(disk, words, brought),
            op::PUT => self.put(words),
            op::COMMIT => {
                let done = self.commit(disk, words);
                self.over = true;
                done
            }
            op::QUIT => {
                self.over = true;
                Ok([0; 4])
            }
            // The calls `usbread` answers. They do not keep this one here.
            _ => return (Status::Switching, [0; 4]),
        };
        self.heard = clock();
        match done {
            Ok(words) => (Status::Ok, words),
            Err(status) => {
                self.over = true;
                (status, [0; 4])
            }
        }
    }

    fn begin(&mut self, disk: &mut impl Disk, words: [u64; 4], brought: Option<B>) -> Result<[u64; 4], Status> {
        let [version, size, name, told] = words;
        if version != VERSION || self.save.is_some() || name > NAME_MAX as u64 || told > FACTS_MAX as u64 {
            return Err(Status::Invalid);
        }
        if size > MAX_SAVE.min(self.memory.len()) as u64 {
            return Err(Status::TooLong);
        }
        let mut buffer = brought.ok_or(Status::BadBuffer)?;
        let mut held = [0; NAME_MAX + FACTS_MAX];
        let held = &mut held[..(name + told) as usize];
        buffer.copy_in(held).map_err(|()| Status::BadBuffer)?;
        let (name, told) = held.split_at(name as usize);
        let name = core::str::from_utf8(name).ok().and_then(save_name).ok_or(Status::BadName)?;
        let facts = Facts::decode(told).ok_or(Status::Invalid)?;
        let place = look(disk, &facts)?;
        // Said before the file is sent. `create` looks again, at long names too.
        match Volume::open_at(&mut *disk, place).and_then(|mut volume| volume.size(&[name.as_str()])) {
            Ok(_) => return Err(Status::Exists),
            Err(Error::NotFound) => {}
            Err(error) => return Err(status(error.into())),
        }
        self.save = Some(Save { buffer, name, size: size as usize, got: 0, facts });
        Ok([self.number, 0, 0, 0])
    }

    fn put(&mut self, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let [number, offset, bytes, _] = words;
        let save = self.save.as_mut().filter(|_| number == self.number).ok_or(Status::NoSession)?;
        if offset != save.got as u64 || bytes == 0 || bytes > BUFFER.min(save.size - save.got) as u64 {
            return Err(Status::Invalid);
        }
        let end = save.got + bytes as usize;
        save.buffer.copy_in(&mut self.memory[save.got..end]).map_err(|()| Status::BadBuffer)?;
        save.got = end;
        Ok([end as u64, 0, 0, 0])
    }

    fn commit(&mut self, disk: &mut impl Disk, words: [u64; 4]) -> Result<[u64; 4], Status> {
        let save = self.save.take().filter(|_| words[0] == self.number).ok_or(Status::NoSession)?;
        if save.got != save.size || words[1] != save.size as u64 {
            return Err(Status::Invalid);
        }
        let data = &self.memory[..save.size];
        let place = look(disk, &save.facts)?;
        inside(disk, place, |disk| write(disk, place, &save.name, data)).map_err(status)?;
        Ok([save.size as u64, 0, 0, 0])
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
