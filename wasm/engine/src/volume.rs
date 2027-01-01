//! What the engine needs of the file service, for every WASI host of the runner (0.3 in [`crate::filesystem`], 0.1 in
//! [`crate::wasi1`]): one session as a [`Volume`], its errors, and the limits a run holds to. The program gives the volume; the
//! engine knows no file service.

use alloc::string::String;
use alloc::vec::Vec;

use crate::path::Refused;

/// The most descriptors a component holds open below its folders: a file service session has 32 handles, and the folders and what
/// a call needs for a moment come out of them too.
pub const MOST_OPEN: usize = 16;
/// The most bytes of one read or write passed to the service at once: a session's buffer.
pub const STEP: usize = 64 << 10;
/// Why something could not be done, in what the runner knows; each host says it to its guest in its own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
    Access,
    Busy,
    Exist,
    FileTooLarge,
    Invalid,
    Io,
    IsDirectory,
    NameTooLong,
    NoEntry,
    /// Too many descriptors open ([`MOST_OPEN`]).
    InsufficientMemory,
    InsufficientSpace,
    NotDirectory,
    NotEmpty,
    Unsupported,
    NotPermitted,
    ReadOnly,
    BadDescriptor,
}

pub(crate) const ALL: [Errno; 17] = [
    Errno::Access,
    Errno::Busy,
    Errno::Exist,
    Errno::FileTooLarge,
    Errno::Invalid,
    Errno::Io,
    Errno::IsDirectory,
    Errno::NameTooLong,
    Errno::NoEntry,
    Errno::InsufficientMemory,
    Errno::InsufficientSpace,
    Errno::NotDirectory,
    Errno::NotEmpty,
    Errno::Unsupported,
    Errno::NotPermitted,
    Errno::ReadOnly,
    Errno::BadDescriptor,
];

impl Errno {
    pub(crate) fn number(self) -> u32 {
        ALL.iter().position(|e| *e == self).map_or(0, |i| i as u32)
    }

    pub(crate) fn from_number(n: u32) -> Errno {
        ALL.get(n as usize).copied().unwrap_or(Errno::Io)
    }
}

impl From<Refused> for Errno {
    fn from(r: Refused) -> Errno {
        match r {
            Refused::Empty | Refused::Hidden => Errno::NoEntry,
            Refused::Leaves => Errno::NotPermitted,
            Refused::Odd => Errno::Invalid,
            Refused::TooLong => Errno::NameTooLong,
        }
    }
}

/// What the service says of an object.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub folder: bool,
    pub size: u64,
    pub links: u64,
    /// The commit that made the object: it tells two objects of one name apart, over time (`is-same-object`, `metadata-hash`).
    pub created: u64,
}

/// A name in a folder.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub folder: bool,
}

/// One session of the file service, as the engine needs it. Handles are the service's numbers; the caller gives each up with
/// [`Volume::release`] when it has done with it. A name is one name; a path is names joined by `/`, never with `..` in it.
pub trait Volume {
    /// The handle of what `path` names below `dir`: a new one, to be released.
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno>;
    fn stat(&mut self, handle: u64) -> Result<Stat, Errno>;
    /// Makes a file or a folder named `name` in `dir`: its new handle.
    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno>;
    /// Reads at most `into.len()` (at most [`STEP`]) bytes at `offset`; 0 at the end.
    fn read(&mut self, file: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno>;
    /// Writes all of `data` (at most [`STEP`] bytes) at `offset`.
    fn write(&mut self, file: u64, offset: u64, data: &[u8]) -> Result<(), Errno>;
    fn append(&mut self, file: u64, data: &[u8]) -> Result<(), Errno>;
    fn truncate(&mut self, file: u64, size: u64) -> Result<(), Errno>;
    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno>;
    fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno>;
    /// As [`Volume::rename`], over a **file** that has the new name: in one transaction, the old one is removed and the new one takes its
    /// name, whole or not at all. The caller has seen that both are files.
    fn rename_over(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno>;
    /// Some entries of `dir` after the name `after` (empty: from the start), room for `most` of them: the entries it could show, and the
    /// name to go on after, or `None` at the end. A name that is not text is passed over and not shown.
    fn list(&mut self, dir: u64, after: &[u8], most: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno>;
    /// Returns once every change made through this volume is on the drive, or says (`Errno::Io`) that one may have been lost.
    fn sync(&mut self) -> Result<(), Errno>;
    fn release(&mut self, handle: u64);
}

/// One folder given to the run: the name a component finds it under, its handle, and whether it may be written.
pub struct Root {
    pub name: String,
    pub handle: u64,
    pub write: bool,
}
