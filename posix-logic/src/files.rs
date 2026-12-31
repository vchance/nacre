//! A C program's files and folders (`docs/design-posix.md` 8.1): descriptors,
//! and what `open`, `read`, `write`, `rename` and the rest do with the single
//! files the program was handed, which are memory, and with the folders and
//! files of its derived grant of the file service.
//!
//! The service is reached through [`Wire`], a request at a time, so that all
//! of this runs under test against the service's engine. **Nothing here is a
//! permission**: the service decides by handles what may be reached and what
//! changed. What is noted here is which handle to ask with, the `errno` C
//! expects, and what `fsync` asks about.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ffi::c_int;

use nacre_files::proto::{BUFFER, ROOTS, kind, listed, op, status};
use nacre_stick::client::{Client, Error as StickError, Link};
use nacre_stick::{Entry, Status};

use crate::errno::*;
use crate::notes;
use crate::path::{Bad, Full, below, same, towards, within};

/// The most descriptors open on files and folders at once.
pub const OPEN: usize = 16;

/// `fcntl.h` of picolibc.
pub const O_ACCMODE: c_int = 3;
/// Only to be written.
pub const O_WRONLY: c_int = 1;
/// Written and read.
pub const O_RDWR: c_int = 2;
/// Every write goes to the end.
pub const O_APPEND: c_int = 0x400;
/// Made if it is not there.
pub const O_CREAT: c_int = 0x40;
/// Cut to nothing.
pub const O_TRUNC: c_int = 0x200;
/// With `O_CREAT`: it must not be there.
pub const O_EXCL: c_int = 0x800;
/// It must be a folder.
pub const O_DIRECTORY: c_int = 0x20_0000;

/// Why a request was not answered as asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The service's answer, one of `proto::status`.
    Status(u32),
    /// The session is gone: what the request did is not known.
    Lost,
}

/// The longest between two askings of a stick's reader that says `Later`.
const LATER_STEP_NS: u64 = 20_000_000;

/// One session of the program's grant of folders, and what carries the calls
/// about a stick's.
pub trait Wire {
    /// The link to the stick's reader, with its buffer.
    type Stick: Link;
    /// A new one, for a session.
    fn stick(&mut self) -> Result<Self::Stick, Refused>;
    /// The time, in nanoseconds.
    fn clock(&mut self) -> u64;
    /// Lets `ns` pass, off the processor.
    fn wait(&mut self, ns: u64);
    /// Opens a session; whatever one there was is over. Its handles 1, 2 and
    /// so on are what was handed over.
    fn connect(&mut self) -> Result<(), Refused>;
    /// One request, with `input` in the session's buffer: the answer's words.
    fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Refused>;
    /// The first bytes of what the last answer left in the buffer.
    fn fetch(&mut self, into: &mut [u8]) -> Result<(), Refused>;
}

/// The `errno` for what the service says.
fn errno(refused: Refused) -> c_int {
    let Refused::Status(said) = refused else {
        return EIO;
    };
    match said {
        status::NOT_FOUND | status::REMOVED | status::BAD_NAME => ENOENT,
        status::NOT_DIR => ENOTDIR,
        status::IS_DIR => EISDIR,
        status::DENIED => EACCES,
        // A kept file (`keep`): not removed, replaced or moved.
        status::NEVER_PURGE => EPERM,
        status::EXISTS => EEXIST,
        status::NOT_EMPTY => ENOTEMPTY,
        status::NO_SPACE => ENOSPC,
        status::TOO_LARGE => EFBIG,
        status::READ_ONLY => EROFS,
        status::INVALID => EINVAL,
        status::LATER | status::CONFLICT => EAGAIN,
        status::FULL => EMFILE,
        _ => EIO,
    }
}

/// The `errno` of a change to a file's bytes, or of a transaction: its `FULL`
/// is not of handles.
fn again(error: c_int) -> c_int {
    if error == EMFILE { EAGAIN } else { error }
}

/// What `stat` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// A folder.
    pub folder: bool,
    /// Bytes in a file.
    pub bytes: u64,
    /// Names that hold it.
    pub links: u64,
    /// A number for what is at the path, never 0: two paths of one file have two.
    pub number: u64,
    /// What it was reached through may be written.
    pub write: bool,
}

fn info(path: &[u8], folder: bool, bytes: u64, links: u64, write: bool) -> Info {
    let number = path.iter().fold(0xcbf2_9ce4_8422_2325u64, |sum, &b| (sum ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)) | 1;
    Info { folder, bytes, links, number, write }
}

/// A folder or file of the grant: its path, resolved, and its handle there.
struct Root {
    path: Vec<u8>,
    handle: u64,
    /// Handed over to be written too.
    write: bool,
}

/// A single file that was handed over as memory.
struct Single<'m> {
    /// As it was handed over.
    name: &'m [u8],
    /// Resolved, for the folders above it.
    path: Vec<u8>,
    bytes: &'m [u8],
}

/// The service's side: the session and what was handed over through it.
struct Tree<W> {
    wire: W,
    roots: Vec<Root>,
    connected: bool,
    /// Which session it is: a handle of an earlier one names nothing.
    epoch: u32,
    /// The commit and generation of the last change, for `fsync`.
    last: Option<(u64, u64)>,
    /// The times that changes may have been lost. Each descriptor notes the
    /// count it has said (`fsync`).
    losses: u64,
}

/// An object found: its handle, whether that handle is to be released, and
/// what `stat` says of it.
struct Found {
    handle: u64,
    release: bool,
    folder: bool,
    bytes: u64,
    links: u64,
    write: bool,
}

enum Target {
    Real(Found),
    /// In a folder of a stick: which, and the path below it.
    Stick { root: usize, rest: String, folder: bool, bytes: u64 },
    /// A folder that is only on the way to what was handed over.
    Above,
}

/// The folder a name is to be changed in, open, and the name.
struct Place {
    epoch: u32,
    handle: u64,
    release: bool,
    name: String,
}

impl<W: Wire> Tree<W> {
    /// One request. A session that is gone is forgotten, so that the next open
    /// takes another; what was open stays an error.
    fn ask(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], c_int> {
        if !self.connected {
            self.wire.connect().map_err(|refused| match refused {
                Refused::Status(status::FULL) => ENFILE,
                _ => EIO,
            })?;
            self.connected = true;
            self.epoch += 1;
        }
        self.wire.request(label, words, input).map_err(|refused| {
            if matches!(refused, Refused::Lost | Refused::Status(status::NO_SESSION)) {
                self.connected = false;
            }
            errno(refused)
        })
    }

    /// Whether session `epoch` is still the one there is.
    fn alive(&self, epoch: u32) -> bool {
        self.connected && self.epoch == epoch
    }

    /// As [`Self::ask`], of a handle that session `epoch` gave.
    fn of(&mut self, epoch: u32, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], c_int> {
        if !self.alive(epoch) {
            return Err(EIO);
        }
        self.ask(label, words, input)
    }

    fn fetch(&mut self, into: &mut [u8]) -> Result<(), c_int> {
        self.wire.fetch(into).map_err(errno)
    }

    /// A change that was made, at this commit of this generation.
    fn landed(&mut self, words: [u64; 4]) {
        let landed = (words[2], words[3]);
        // The pool was opened again between two changes: the earlier one may
        // not be on the drive, and asking about the later one would not say.
        self.losses += u64::from(self.last.is_some_and(|before| before.1 != landed.1));
        self.last = Some(landed);
    }

    /// Makes a change of one request.
    fn change(&mut self, epoch: u32, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], c_int> {
        let answer = self.of(epoch, label, words, input);
        match answer {
            Ok(words) => self.landed(words),
            // The session went with the request in flight.
            Err(_) if !self.alive(epoch) => self.losses += 1,
            Err(_) => {}
        }
        answer
    }

    /// Returns once every change made so far is on the drive, or has been
    /// counted as one that may be lost.
    fn settle(&mut self) -> Result<(), c_int> {
        if let Some((commit, generation)) = self.last
            && let Err(error) = self.ask(op::SYNC, [generation, commit, 0, 0], &[])
        {
            if error != EIO {
                return Err(error);
            }
            self.last = None;
            self.losses += 1;
        }
        Ok(())
    }

    fn release(&mut self, epoch: u32, handle: u64) {
        let _ = self.of(epoch, op::RELEASE, [handle, 0, 0, 0], &[]);
    }

    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, c_int> {
        Ok(self.ask(op::LOOKUP, [dir, 0, path.len() as u64, 0], path.as_bytes())?[0])
    }

    /// Kind, size and links.
    fn stat(&mut self, epoch: u32, handle: u64) -> Result<(u64, u64, u64), c_int> {
        let [size, what, ..] = self.of(epoch, op::STAT, [handle, 0, 0, 0], &[])?;
        Ok((what & 0xff, size, what >> 32))
    }
}

/// Where a listing of a folder is.
struct Listing {
    /// The folder, if it is one of the service's: its session, its handle and
    /// whether that is to be released.
    real: Option<(u32, u64, bool)>,
    /// Or a stick's.
    stick: Option<StickList>,
    /// The next handed path to look at for a name on the way to it.
    above: usize,
    /// The entries last read of the service, and where the next one is.
    batch: Vec<u8>,
    at: usize,
    /// The last name read of the service.
    after: Vec<u8>,
    more: bool,
}

impl Listing {
    fn new(real: Option<(u32, u64, bool)>) -> Self {
        Listing { real, stick: None, above: 0, batch: Vec::new(), at: 0, after: Vec::new(), more: real.is_some() }
    }

    fn of_stick(root: usize, path: String) -> Self {
        Listing { stick: Some(StickList { root, path, entries: Vec::new(), at: 0, next: Some(0) }), ..Listing::new(None) }
    }
}

/// A folder of a stick that is listed: the piece last read, and where the
/// next one begins.
struct StickList {
    root: usize,
    path: String,
    entries: Vec<Entry>,
    at: usize,
    next: Option<u32>,
}

/// The folders of a stick, and the session they are read through.
struct Stick<L> {
    /// Their paths, resolved, in the order of the grant.
    roots: Vec<Vec<u8>>,
    client: Option<Client<L>>,
    /// The file the session has open: the folder and the path below it, and
    /// its size.
    open: Option<(usize, String, u64)>,
}

/// The `errno` for what the stick's reader says.
fn stick_errno(error: StickError) -> c_int {
    match error {
        StickError::Status(Status::NotFound | Status::BadName) => ENOENT,
        StickError::Status(Status::TooLarge) => EFBIG,
        StickError::Path => ENAMETOOLONG,
        _ => EIO,
    }
}

/// The name a listed entry of a stick is opened by, if C can have it: the
/// long one where there is one. A stick is not believed about names.
fn stick_name(entry: &Entry) -> Option<&[u8]> {
    let name = match entry.long_name() {
        Some(long) => long.as_bytes(),
        None if entry.findable => entry.name(),
        None => return None,
    };
    let usable = !matches!(name, b"" | b"." | b"..") && name.len() <= 255 && !name.iter().any(|&b| b == b'/' || b == 0);
    usable.then_some(name)
}

/// What a descriptor is open on.
enum What<'m> {
    /// A handed file, which is memory.
    Memory { bytes: &'m [u8], at: usize },
    /// A file of the grant: the session that gave the handle, and whether the
    /// handle is released at the end. `read`, `write` and `append` are what
    /// `open` was asked.
    File { epoch: u32, handle: u64, release: bool, at: u64, read: bool, write: bool, append: bool },
    /// A file of a stick's folder.
    StickFile { root: usize, path: String, size: u64, at: u64 },
    Folder(Listing),
}

/// What a descriptor is open on, and its resolved path.
struct Open<'m> {
    path: Vec<u8>,
    what: What<'m>,
    /// What it was reached through may be written.
    writable: bool,
    /// The file was removed while it was open: its hidden name, to be removed
    /// with the last descriptor on it.
    hidden: Option<Vec<u8>>,
    /// The losses `fsync` has said on this descriptor, or that were before
    /// anything it is open on was changed.
    seen: u64,
}

/// The most changed paths whose losses are remembered one by one.
const REMEMBERED: usize = 64;

/// The files of one program. A descriptor here counts from 0: C's first three
/// are the console's and are not these.
pub struct Files<'m, W: Wire> {
    tree: Tree<W>,
    stick: Stick<W::Stick>,
    singles: Vec<Single<'m>>,
    open: [Option<Open<'m>>; OPEN],
    /// What was changed and not yet synced: its path, and the losses counted
    /// when it was first changed. So a file closed and opened again is still
    /// told of a loss.
    unsynced: Vec<(Vec<u8>, u64)>,
    /// The earliest of those no longer remembered.
    forgotten: Option<u64>,
    /// The page the shell gave for the hidden names ([`notes`]).
    notes: Option<&'m mut [u8]>,
}

/// What `path` names from the top.
fn resolved(path: &[u8]) -> Result<Full, c_int> {
    Full::of(path).map_err(|bad| match bad {
        Bad::Long => ENAMETOOLONG,
        Bad::Empty | Bad::Above => ENOENT,
    })
}

fn hidden_name(n: u32) -> String {
    format!(".unlinked-{n}")
}

impl<'m, W: Wire> Files<'m, W> {
    /// Nothing handed over yet; `wire` is not used before something is.
    pub const fn new(wire: W) -> Self {
        let tree = Tree { wire, roots: Vec::new(), connected: false, epoch: 0, last: None, losses: 0 };
        let stick = Stick { roots: Vec::new(), client: None, open: None };
        Files { tree, stick, singles: Vec::new(), open: [const { None }; OPEN], unsynced: Vec::new(), forgotten: None, notes: None }
    }

    /// The page in which hidden files are noted.
    pub fn set_notes(&mut self, page: &'m mut [u8]) {
        self.notes = Some(page);
    }

    /// The page as it is, for the tests.
    pub fn notes(&self) -> &[u8] {
        self.notes.as_deref().unwrap_or_default()
    }

    /// Notes the hidden file at `path`, resolved, or takes its note away.
    fn set_note(&mut self, path: &[u8], there: bool) {
        let Some((root, rest)) = within(path, self.tree.roots.iter().map(|r| r.path.as_slice())) else { return };
        let Some(page) = self.notes.as_deref_mut() else { return };
        match there {
            true => notes::note(page, root, rest),
            false => notes::unnote(page, root, rest),
        }
    }

    /// Takes away the notes of the hidden files at `from`, below it or at
    /// `to`, before a change to those names: which they were.
    fn unnote_below(&mut self, from: &[u8], to: &[u8]) -> Vec<Vec<u8>> {
        let touched = |h: &&Vec<u8>| below(h, from).is_some() || h.as_slice() == to;
        let hidden: Vec<Vec<u8>> = self.open.iter().flatten().filter_map(|o| o.hidden.as_ref()).filter(touched).cloned().collect();
        for path in &hidden {
            self.set_note(path, false);
        }
        hidden
    }

    /// The next folder of the grant of a stick's, in the order of the start
    /// block, which is the order the reader has them in.
    pub fn add_stick_root(&mut self, path: &[u8]) {
        if self.stick.roots.len() < nacre_stick::ROOTS {
            let path = Full::of(path).map_or_else(|_| alloc::vec![0], |full| full.bytes().to_vec());
            self.stick.roots.push(path);
        }
    }

    /// One thing asked of the stick's reader: again while it is busy, on a
    /// new session if the last is over.
    fn on_stick<T>(&mut self, what: impl Fn(&mut Client<W::Stick>) -> Result<T, StickError>) -> Result<T, c_int> {
        if self.stick.client.is_none() {
            let link = self.tree.wire.stick().map_err(errno)?;
            self.stick.client = Some(Client::attach(link).map_err(stick_errno)?);
            self.stick.open = None;
        }
        // By time: the reader's pause is as long as the request before took.
        let until = self.tree.wire.clock().saturating_add(nacre_stick::LATER_WAIT_NS);
        let mut pause = nacre_stick::PAUSE_NS;
        while self.tree.wire.clock() < until {
            let client = self.stick.client.as_mut().ok_or(EIO)?;
            match what(client) {
                Ok(value) => return Ok(value),
                Err(StickError::Status(Status::Later)) => {
                    self.tree.wire.wait(pause);
                    pause = (pause * 2).min(LATER_STEP_NS);
                }
                Err(error) => {
                    // The session is over, or the reader is another one.
                    if matches!(error, StickError::Call(_) | StickError::Status(Status::NoSession | Status::BadBuffer)) {
                        self.stick.client = None;
                    }
                    return Err(stick_errno(error));
                }
            }
        }
        Err(EIO)
    }

    /// Makes the file at `path` below the folder `root` the session's open
    /// one: its size.
    fn stick_file(&mut self, root: usize, path: &str) -> Result<u64, c_int> {
        if let Some((at, open, size)) = &self.stick.open
            && self.stick.client.is_some()
            && (*at, open.as_str()) == (root, path)
        {
            return Ok(*size);
        }
        self.stick.open = None;
        let size = u64::from(self.on_stick(|client| {
            client.below(root as u64);
            client.file(path.as_bytes())
        })?);
        self.stick.open = Some((root, path.to_string(), size));
        Ok(size)
    }

    /// What `rest` below the stick's folder `root` is.
    fn find_on_stick(&mut self, root: usize, rest: &[u8]) -> Result<Target, c_int> {
        let rest = core::str::from_utf8(rest).map_err(|_| ENOENT)?.to_string();
        let found = |folder, bytes, rest| Target::Stick { root, rest, folder, bytes };
        if rest.is_empty() {
            return Ok(found(true, 0, rest));
        }
        match self.stick_file(root, &rest) {
            Ok(bytes) => Ok(found(false, bytes, rest)),
            Err(ENOENT) => {
                self.on_stick(|client| {
                    client.below(root as u64);
                    client.list(rest.as_bytes(), 0).map(drop)
                })?;
                Ok(found(true, 0, rest))
            }
            Err(error) => Err(error),
        }
    }

    /// The count a descriptor opened on `path` starts at.
    fn said_of(&self, path: &[u8]) -> u64 {
        match self.unsynced.iter().find(|u| u.0 == path) {
            Some(&(_, since)) => since,
            None => self.forgotten.map_or(self.tree.losses, |since| since.min(self.tree.losses)),
        }
    }

    /// `path` was changed.
    fn touched(&mut self, path: &[u8]) {
        self.touched_since(path, self.tree.losses);
    }

    /// `path` was changed by what began when `since` losses were counted: one
    /// counted during it is a loss of it.
    fn touched_since(&mut self, path: &[u8], since: u64) {
        if self.unsynced.iter().any(|u| u.0 == path) {
            return;
        }
        if self.unsynced.len() == REMEMBERED {
            let (_, since) = self.unsynced.remove(0);
            self.forgotten = Some(self.forgotten.map_or(since, |before| before.min(since)));
        }
        self.unsynced.push((path.to_vec(), since));
    }

    /// A name in the folder above `path` was changed.
    fn touched_above(&mut self, path: &[u8]) {
        let parent = path.iter().rposition(|&b| b == b'/').map_or(0, |at| at);
        self.touched(&path[..parent]);
    }

    /// The service's side of it.
    pub fn wire(&mut self) -> &mut W {
        &mut self.tree.wire
    }

    /// The next path of the grant, in the order of the start block, which is
    /// the order of its handles. A path this cannot read is kept, so that the
    /// ones after it keep their numbers.
    pub fn add_root(&mut self, path: &[u8], write: bool) {
        if self.tree.roots.len() < ROOTS {
            let path = Full::of(path).map_or_else(|_| alloc::vec![0], |full| full.bytes().to_vec());
            let handle = self.tree.roots.len() as u64 + 1;
            self.tree.roots.push(Root { path, handle, write });
        }
    }

    /// A single file that was handed over, as memory.
    pub fn add_file(&mut self, name: &'m [u8], bytes: &'m [u8]) {
        if let Ok(full) = Full::of(name) {
            self.singles.push(Single { name, path: full.bytes().to_vec(), bytes });
        }
    }

    /// The handed file `path` names, if it names one.
    fn single(&self, path: &[u8]) -> Option<&'m [u8]> {
        self.singles.iter().find(|s| same(path, s.name)).map(|s| s.bytes)
    }

    /// The paths of all that was handed over.
    fn handed(&self) -> impl Iterator<Item = &[u8]> {
        let folders = self.tree.roots.iter().map(|r| r.path.as_slice()).chain(self.stick.roots.iter().map(Vec::as_slice));
        folders.chain(self.singles.iter().map(|s| s.path.as_slice()))
    }

    /// What `path`, resolved, is: in what was handed over, above it, or
    /// nothing.
    fn find(&mut self, path: &[u8]) -> Result<Target, c_int> {
        let above = self.handed().any(|root| towards(path, root).is_some());
        let missing = |error| match error {
            ENOENT if above => Ok(Target::Above),
            error => Err(error),
        };
        if let Some((root, rest)) = within(path, self.stick.roots.iter().map(Vec::as_slice)) {
            let rest = rest.to_vec();
            return match self.find_on_stick(root, &rest) {
                Err(error) => missing(error),
                found => found,
            };
        }
        let Some((i, rest)) = within(path, self.tree.roots.iter().map(|r| r.path.as_slice())) else {
            return if above { Ok(Target::Above) } else { Err(ENOENT) };
        };
        let (root, write) = (self.tree.roots[i].handle, self.tree.roots[i].write);
        let (handle, release) = if rest.is_empty() {
            (root, false)
        } else {
            let Ok(rest) = core::str::from_utf8(rest) else {
                return missing(ENOENT);
            };
            match self.tree.lookup(root, rest) {
                Ok(handle) => (handle, true),
                Err(error) => return missing(error),
            }
        };
        // Of the session that answered the lookup, or of the one there is.
        let answered = self.tree.ask(op::STAT, [handle, 0, 0, 0], &[]);
        match answered {
            Ok([bytes, what, ..]) => Ok(Target::Real(Found { handle, release, folder: what & 0xff == kind::DIR, bytes, links: what >> 32, write })),
            Err(error) => {
                if release {
                    self.tree.release(self.tree.epoch, handle);
                }
                missing(error)
            }
        }
    }

    fn drop_found(&mut self, found: &Found) {
        if found.release {
            self.tree.release(self.tree.epoch, found.handle);
        }
    }

    /// The folder `full` is a name in. `EROFS` where the folder was not handed
    /// over to be written, or is only on the way to what was.
    fn place(&mut self, full: &Full) -> Result<Place, c_int> {
        let bytes = full.bytes();
        let (parent, name) = bytes.split_at(bytes.iter().rposition(|&b| b == b'/').unwrap_or(0));
        let name = name.strip_prefix(b"/").unwrap_or(name);
        if name.is_empty() {
            return Err(EROFS);
        }
        let Ok(name) = core::str::from_utf8(name) else {
            return Err(EINVAL);
        };
        match self.find(parent)? {
            Target::Real(found) => {
                let refused = match (found.folder, found.write) {
                    (false, _) => Some(ENOTDIR),
                    (true, false) => Some(EROFS),
                    (true, true) => None,
                };
                if let Some(error) = refused {
                    self.drop_found(&found);
                    return Err(error);
                }
                Ok(Place { epoch: self.tree.epoch, handle: found.handle, release: found.release, name: name.to_string() })
            }
            Target::Stick { folder, .. } => Err(if folder { EROFS } else { ENOTDIR }),
            // `full` is on the way to what was handed over, or is it: it is
            // there, and its folder was not handed over.
            Target::Above if self.handed().any(|h| h == bytes || towards(bytes, h).is_some()) => Err(EROFS),
            Target::Above => Err(ENOENT),
        }
    }

    fn leave(&mut self, place: Place) {
        if place.release {
            self.tree.release(place.epoch, place.handle);
        }
    }

    /// Makes a file or a folder there (`kind::FILE` or `kind::DIR`): its
    /// handle.
    fn make(&mut self, place: &Place, what: u64) -> Result<u64, c_int> {
        let name = place.name.as_bytes();
        Ok(self.tree.change(place.epoch, op::CREATE, [place.handle, 0, name.len() as u64, what], name)?[0])
    }

    /// What the name is: `kind::FILE`, `kind::DIR`, or `None` for no such name.
    fn kind_at(&mut self, place: &Place) -> Result<Option<u64>, c_int> {
        let name = place.name.as_bytes();
        let handle = match self.tree.of(place.epoch, op::LOOKUP, [place.handle, 0, name.len() as u64, 0], name) {
            Ok([handle, ..]) => handle,
            Err(ENOENT) => return Ok(None),
            Err(error) => return Err(error),
        };
        let stat = self.tree.stat(place.epoch, handle);
        self.tree.release(place.epoch, handle);
        stat.map(|(what, ..)| Some(what))
    }

    fn remove_at(&mut self, place: &Place) -> Result<(), c_int> {
        let name = place.name.as_bytes();
        self.tree.change(place.epoch, op::REMOVE, [place.handle, 0, name.len() as u64, 0], name).map(drop)
    }

    fn rename_in(&mut self, epoch: u32, txn: u64, from: (u64, &str), to: (u64, &str)) -> Result<[u64; 4], c_int> {
        let names = [from.1.as_bytes(), to.1.as_bytes()].concat();
        let lengths = from.1.len() as u64 | (to.1.len() as u64) << 32;
        self.tree.of(epoch, op::RENAME, [from.0, txn, to.0, lengths], &names)
    }

    /// Renames the file there to a name nothing has, for one that is removed
    /// while the program holds it open: that name.
    fn hide(&mut self, place: &Place) -> Result<String, c_int> {
        for n in 0..1000 {
            let hidden = hidden_name(n);
            match self.rename_in(place.epoch, 0, (place.handle, &place.name), (place.handle, &hidden)) {
                Ok(words) => {
                    self.tree.landed(words);
                    return Ok(hidden);
                }
                Err(EEXIST) => {}
                Err(error) => return Err(error),
            }
        }
        Err(EEXIST)
    }

    /// Moves the name of `from` to that of `to`. What `to` names already is
    /// removed in the same transaction, or with `keep` renamed to a hidden
    /// name, which is answered: the change is whole or not made.
    fn move_over(&mut self, from: &Place, to: &Place, there: bool, keep: bool) -> Result<Option<String>, c_int> {
        if !there {
            let words = self.rename_in(from.epoch, 0, (from.handle, &from.name), (to.handle, &to.name))?;
            self.tree.landed(words);
            return Ok(None);
        }
        let (mut n, mut tries) = (0, 0);
        loop {
            let aside = keep.then(|| hidden_name(n));
            let txn = self.tree.of(from.epoch, op::BEGIN, [0; 4], &[]).map_err(again)?[0];
            let done = match &aside {
                Some(aside) => self.rename_in(from.epoch, txn, (to.handle, &to.name), (to.handle, aside)),
                None => {
                    let name = to.name.as_bytes();
                    self.tree.of(to.epoch, op::REMOVE, [to.handle, txn, name.len() as u64, 0], name)
                }
            }
            .and_then(|_| self.rename_in(from.epoch, txn, (from.handle, &from.name), (to.handle, &to.name)))
            .and_then(|_| self.tree.of(from.epoch, op::COMMIT, [txn, 0, 0, 0], &[]));
            match done {
                Ok(words) => {
                    self.tree.landed(words);
                    return Ok(aside);
                }
                Err(error) => {
                    let _ = self.tree.of(from.epoch, op::ABORT, [txn, 0, 0, 0], &[]);
                    match error {
                        EEXIST if keep && n < 1000 => n += 1,
                        // Another's change to the same folder: again.
                        EAGAIN if tries < 3 => tries += 1,
                        error => {
                            if !self.tree.alive(from.epoch) {
                                self.tree.losses += 1;
                            }
                            return Err(again(error));
                        }
                    }
                }
            }
        }
    }

    /// What is at `path`, opened with `flags`, and whether what it was reached
    /// through may be written. A change where nothing may be changed is told
    /// `EROFS`, and `ENOENT` where nothing was handed over.
    fn look(&mut self, path: &[u8], full: &Full, flags: c_int, new: &mut bool) -> Result<(What<'m>, bool), c_int> {
        let writes = flags & O_ACCMODE != 0 || flags & O_TRUNC != 0;
        let file = |epoch, handle, release| What::File {
            epoch,
            handle,
            release,
            at: 0,
            read: flags & O_ACCMODE != O_WRONLY,
            write: flags & O_ACCMODE != 0,
            append: flags & O_APPEND != 0,
        };
        if let Some(bytes) = self.single(path) {
            return match () {
                _ if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL => Err(EEXIST),
                _ if writes => Err(EROFS),
                _ if flags & O_DIRECTORY != 0 => Err(ENOTDIR),
                _ => Ok((What::Memory { bytes, at: 0 }, false)),
            };
        }
        let target = match self.find(full.bytes()) {
            Ok(target) => target,
            Err(ENOENT) if flags & O_CREAT != 0 => {
                if full.folder || flags & O_DIRECTORY != 0 {
                    return Err(EISDIR);
                }
                let place = self.place(full)?;
                let made = self.make(&place, kind::FILE);
                let epoch = self.tree.epoch;
                self.leave(place);
                let made = made?;
                *new = true;
                return Ok((file(epoch, made, true), true));
            }
            Err(error) => return Err(error),
        };
        let (folder, found) = match target {
            Target::Stick { root, rest, folder, bytes } => {
                return match () {
                    _ if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL => Err(EEXIST),
                    _ if folder && (writes || flags & O_CREAT != 0) => Err(EISDIR),
                    _ if !folder && (full.folder || flags & O_DIRECTORY != 0) => Err(ENOTDIR),
                    _ if writes => Err(EROFS),
                    _ if folder => Ok((What::Folder(Listing::of_stick(root, rest)), false)),
                    _ => Ok((What::StickFile { root, path: rest, size: bytes, at: 0 }, false)),
                };
            }
            Target::Above => (true, None),
            Target::Real(found) => (found.folder, Some(found)),
        };
        let writable = found.as_ref().is_some_and(|f| f.write);
        let refused = if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            Some(EEXIST)
        } else if folder && (writes || flags & O_CREAT != 0) {
            Some(EISDIR)
        } else if !folder && (full.folder || flags & O_DIRECTORY != 0) {
            Some(ENOTDIR)
        } else if writes && !writable {
            Some(EROFS)
        } else {
            None
        };
        let epoch = self.tree.epoch;
        let refused = refused.or_else(|| {
            let handle = found.as_ref().filter(|_| flags & O_TRUNC != 0)?.handle;
            self.tree.change(epoch, op::TRUNCATE, [handle, 0, 0, 0], &[]).err().map(again)
        });
        if let Some(error) = refused {
            if let Some(found) = &found {
                self.drop_found(found);
            }
            return Err(error);
        }
        let what = match found {
            Some(found) if !folder => file(epoch, found.handle, found.release),
            found => What::Folder(Listing::new(found.map(|f| (epoch, f.handle, f.release)))),
        };
        Ok((what, writable))
    }

    /// `open`.
    pub fn open(&mut self, path: &[u8], flags: c_int) -> Result<usize, c_int> {
        let full = resolved(path)?;
        let Some(i) = self.open.iter().position(Option::is_none) else {
            return Err(EMFILE);
        };
        let (before, mut made) = (self.tree.losses, false);
        let (what, writable) = self.look(path, &full, flags, &mut made)?;
        let seen = if made {
            // A file this made: nothing of it was lost before.
            self.unsynced.retain(|u| u.0 != full.bytes());
            before
        } else {
            self.said_of(full.bytes())
        };
        if flags & (O_CREAT | O_TRUNC) != 0 {
            self.touched_since(full.bytes(), before);
            self.touched_above(full.bytes());
        }
        self.open[i] = Some(Open { path: full.bytes().to_vec(), what, writable, hidden: None, seen });
        Ok(i)
    }

    /// `close`. Also removes the file it was the last to hold if that was
    /// removed while it was open.
    pub fn close(&mut self, fd: usize) -> Result<(), c_int> {
        let open = self.open.get_mut(fd).and_then(Option::take).ok_or(EBADF)?;
        if let What::File { epoch, handle, release: true, .. } | What::Folder(Listing { real: Some((epoch, handle, true)), .. }) = open.what {
            self.tree.release(epoch, handle);
        }
        let Some(hidden) = open.hidden else { return Ok(()) };
        if self.open.iter().flatten().any(|o| o.hidden.as_ref() == Some(&hidden)) {
            return Ok(());
        }
        let Ok(full) = Full::of(&hidden) else { return Ok(()) };
        if let Ok(place) = self.place(&full) {
            // The note goes first: once the name is free another may take it.
            self.set_note(&hidden, false);
            let _ = self.remove_at(&place);
            self.leave(place);
        }
        Ok(())
    }

    /// Closes all, for the end of the program.
    pub fn close_all(&mut self) {
        for fd in 0..OPEN {
            let _ = self.close(fd);
        }
    }

    fn opened(&mut self, fd: usize) -> Result<&mut Open<'m>, c_int> {
        self.open.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)
    }

    /// Whether `fd` is a descriptor.
    pub fn is_open(&self, fd: usize) -> bool {
        self.open.get(fd).is_some_and(Option::is_some)
    }

    /// `read`.
    pub fn read(&mut self, fd: usize, into: &mut [u8]) -> Result<usize, c_int> {
        if let Some(Some(Open { what: What::StickFile { root, path, at, .. }, .. })) = self.open.get(fd) {
            let (root, path, at) = (*root, path.clone(), *at);
            return self.read_stick(fd, root, &path, at, into);
        }
        let open = self.open.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
        match &mut open.what {
            What::Memory { bytes, at } => {
                let rest = bytes.get(*at..).unwrap_or_default();
                let n = into.len().min(rest.len());
                into[..n].copy_from_slice(&rest[..n]);
                *at += n;
                Ok(n)
            }
            What::File { read: false, .. } => Err(EBADF),
            What::File { epoch, handle, at, .. } => {
                let asked = into.len().min(BUFFER);
                let got = (self.tree.of(*epoch, op::READ, [*handle, 0, *at, asked as u64], &[])?[0] as usize).min(asked);
                self.tree.fetch(&mut into[..got])?;
                *at += got as u64;
                Ok(got)
            }
            What::StickFile { .. } => Err(EIO),
            What::Folder(_) => Err(EISDIR),
        }
    }

    fn read_stick(&mut self, fd: usize, root: usize, path: &str, at: u64, into: &mut [u8]) -> Result<usize, c_int> {
        let size = self.stick_file(root, path)?;
        let mut got = 0;
        if let Ok(offset) = u32::try_from(at)
            && at < size
            && !into.is_empty()
        {
            // The client holds the reader to the size it said.
            let piece = core::cell::RefCell::new(alloc::vec![0; into.len().min(BUFFER)]);
            let count = self.on_stick(|client| client.read(offset, &mut piece.borrow_mut()))?;
            into[..count].copy_from_slice(&piece.borrow()[..count]);
            got = count;
        }
        if let Some(Some(Open { what: What::StickFile { at: position, .. }, .. })) = self.open.get_mut(fd) {
            *position = at + got as u64;
        }
        Ok(got)
    }

    /// `write`: as much as one request carries at a time, each of them whole
    /// or not at all, so that a full drive leaves what was written before. No
    /// transaction: each is a commit of the service's.
    pub fn write(&mut self, fd: usize, from: &[u8]) -> Result<usize, c_int> {
        let open = self.open.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
        let What::File { epoch, handle, at, write: true, append, .. } = &mut open.what else {
            return Err(EBADF);
        };
        let mut done = 0;
        let mut failed = None;
        let before = self.tree.losses;
        for part in from.chunks(BUFFER) {
            let length = part.len() as u64;
            let wrote = match *append {
                true => self.tree.change(*epoch, op::APPEND, [*handle, 0, 0, length], part).map(|words| words[0]),
                false => self.tree.change(*epoch, op::WRITE, [*handle, 0, *at, length], part).map(|_| *at),
            };
            match wrote {
                Ok(offset) => {
                    *at = offset + length;
                    done += part.len();
                }
                Err(error) => {
                    failed = (done == 0).then(|| again(error));
                    break;
                }
            }
        }
        let path = open.path.clone();
        self.touched_since(&path, before);
        match failed {
            Some(error) => Err(error),
            None => Ok(done),
        }
    }

    /// `lseek`, to at most C's largest `off_t`.
    pub fn seek(&mut self, fd: usize, offset: i64, whence: c_int) -> Result<u64, c_int> {
        let open = self.open.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
        let (position, size) = match &open.what {
            What::Memory { bytes, at } => (*at as u64, bytes.len() as u64),
            &What::File { epoch, handle, at, .. } => (at, if whence == 2 { self.tree.stat(epoch, handle)?.1 } else { 0 }),
            &What::StickFile { size, at, .. } => (at, size),
            What::Folder(_) => return Err(EISDIR),
        };
        let from = match whence {
            0 => 0,
            1 => position,
            2 => size,
            _ => return Err(EINVAL),
        };
        let to = from.checked_add_signed(offset).filter(|&to| to <= i64::MAX as u64).ok_or(EINVAL)?;
        match &mut open.what {
            What::Memory { at, .. } => *at = to as usize,
            What::File { at, .. } | What::StickFile { at, .. } => *at = to,
            What::Folder(_) => {}
        }
        Ok(to)
    }

    /// `stat`.
    pub fn stat(&mut self, path: &[u8]) -> Result<Info, c_int> {
        let full = resolved(path)?;
        if let Some(bytes) = self.single(path) {
            return Ok(info(full.bytes(), false, bytes.len() as u64, 1, false));
        }
        match self.find(full.bytes())? {
            Target::Above => Ok(info(full.bytes(), true, 0, 1, false)),
            Target::Stick { folder, bytes, .. } => {
                if full.folder && !folder {
                    return Err(ENOTDIR);
                }
                Ok(info(full.bytes(), folder, bytes, 1, false))
            }
            Target::Real(found) => {
                self.drop_found(&found);
                if full.folder && !found.folder {
                    return Err(ENOTDIR);
                }
                Ok(info(full.bytes(), found.folder, found.bytes, found.links, found.write))
            }
        }
    }

    /// `fstat`.
    pub fn fstat(&mut self, fd: usize) -> Result<Info, c_int> {
        let open = self.open.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
        Ok(match &open.what {
            What::Memory { bytes, .. } => info(&open.path, false, bytes.len() as u64, 1, false),
            What::Folder(_) => info(&open.path, true, 0, 1, open.writable),
            &What::StickFile { size, .. } => info(&open.path, false, size, 1, false),
            &What::File { epoch, handle, .. } => {
                let (_, size, links) = self.tree.stat(epoch, handle)?;
                info(&open.path, false, size, links, open.writable)
            }
        })
    }

    /// `access`: `mode` is C's, 4 to read, 2 to write and 1 to search.
    pub fn access(&mut self, path: &[u8], mode: c_int) -> Result<(), c_int> {
        let found = self.stat(path)?;
        match mode {
            _ if mode & 2 != 0 && !found.write => Err(EROFS),
            _ if mode & 1 != 0 && !found.folder => Err(EACCES),
            _ => Ok(()),
        }
    }

    /// The next name of the folder `fd`, into `name`: its length and whether
    /// it is a folder. `None` at the end.
    pub fn read_folder(&mut self, fd: usize, name: &mut [u8; 255]) -> Result<Option<(usize, bool)>, c_int> {
        let Some(Some(Open { path, what: What::Folder(listing), .. })) = self.open.get_mut(fd) else {
            return Err(EBADF);
        };
        // The names on the way to what was handed over, each once.
        let handed = |roots: &[Root], sticks: &[Vec<u8>], singles: &[Single<'_>], i: usize| {
            roots.iter().map(|r| &r.path).chain(sticks).chain(singles.iter().map(|s| &s.path)).nth(i).cloned()
        };
        while let Some(root) = handed(&self.tree.roots, &self.stick.roots, &self.singles, listing.above) {
            let i = listing.above;
            listing.above += 1;
            let Some(next) = towards(path, &root) else { continue };
            let said = |before| handed(&self.tree.roots, &self.stick.roots, &self.singles, before);
            if (0..i).any(|before| said(before).is_some_and(|b| towards(path, &b) == Some(next))) {
                continue;
            }
            let n = next.len().min(name.len());
            name[..n].copy_from_slice(&next[..n]);
            // What was handed over itself, and no folder on the way to it, may
            // be a file. One the service cannot be asked about counts as a
            // folder.
            let here = |handed: &[u8]| below(handed, path) == Some(next);
            let folder = if self.singles.iter().any(|s| here(&s.path)) {
                false
            } else if let Some(handle) = self.tree.roots.iter().find(|r| here(&r.path)).map(|r| r.handle) {
                !self.tree.ask(op::STAT, [handle, 0, 0, 0], &[]).is_ok_and(|words| words[1] & 0xff == kind::FILE)
            } else {
                true
            };
            return Ok(Some((n, folder)));
        }
        if listing.stick.is_some() {
            return self.read_stick_folder(fd, name);
        }
        let Some((epoch, handle, _)) = listing.real else {
            return Ok(None);
        };
        loop {
            // A whole entry, or none.
            let rest = listing.batch.get(listing.at..).unwrap_or_default();
            if let Some((entry, after)) = listed(rest) {
                listing.at += rest.len() - after.len();
                listing.after.clear();
                listing.after.extend_from_slice(entry.name);
                // Said already, as a name on the way.
                let said = self.tree.roots.iter().map(|r| &r.path).chain(self.singles.iter().map(|s| &s.path));
                if said.into_iter().any(|root| towards(path, root) == Some(entry.name)) {
                    continue;
                }
                name[..entry.name.len()].copy_from_slice(entry.name);
                return Ok(Some((entry.name.len(), u64::from(entry.kind) == kind::DIR)));
            }
            if !listing.more {
                return Ok(None);
            }
            // The entries after the last one read.
            const ROOM: usize = 4096;
            let words = self.tree.of(epoch, op::LIST_STAT, [handle, 0, listing.after.len() as u64, ROOM as u64], &listing.after)?;
            let bytes = (words[1] as usize).min(ROOM);
            listing.batch.resize(bytes, 0);
            self.tree.fetch(&mut listing.batch)?;
            (listing.at, listing.more) = (0, words[2] != 0 && bytes != 0);
        }
    }

    /// The next name of the stick's folder open on `fd`.
    fn read_stick_folder(&mut self, fd: usize, name: &mut [u8; 255]) -> Result<Option<(usize, bool)>, c_int> {
        // Out of the descriptor while the reader is asked.
        let Some(Some(Open { what: What::Folder(listing), .. })) = self.open.get_mut(fd) else {
            return Err(EBADF);
        };
        let mut list = listing.stick.take().ok_or(EBADF)?;
        let found = loop {
            if let Some(entry) = list.entries.get(list.at) {
                list.at += 1;
                let Some(found) = stick_name(entry) else { continue };
                name[..found.len()].copy_from_slice(found);
                break Ok(Some((found.len(), entry.folder)));
            }
            let Some(from) = list.next else { break Ok(None) };
            let (root, path) = (list.root, list.path.clone());
            match self.on_stick(|client| {
                client.below(root as u64);
                client.list(path.as_bytes(), from)
            }) {
                Ok((entries, next)) => (list.entries, list.at, list.next) = (entries, 0, next),
                Err(error) => break Err(error),
            }
        };
        if let Some(Some(Open { what: What::Folder(listing), .. })) = self.open.get_mut(fd) {
            listing.stick = Some(list);
        }
        found
    }

    /// `rewinddir`.
    pub fn rewind(&mut self, fd: usize) -> Result<(), c_int> {
        match &mut self.opened(fd)?.what {
            What::Folder(listing) => {
                *listing = match &listing.stick {
                    Some(list) => Listing::of_stick(list.root, list.path.clone()),
                    None => Listing::new(listing.real),
                };
                Ok(())
            }
            _ => Err(EBADF),
        }
    }

    /// `fsync`: it asks about all the program has changed, whichever
    /// descriptor made the changes. A loss is `EIO` once on each descriptor
    /// that was open, or is on a path changed before it and not synced since.
    pub fn sync(&mut self, fd: usize) -> Result<(), c_int> {
        self.opened(fd)?;
        let before = self.tree.losses;
        self.tree.settle()?;
        let losses = self.tree.losses;
        if losses == before {
            // All that was changed since the last loss is on the drive.
            self.unsynced.retain(|u| u.1 < losses);
            self.forgotten = self.forgotten.filter(|&since| since < losses);
        }
        let open = self.opened(fd)?;
        let lost = open.seen < losses;
        open.seen = losses;
        let path = open.path.clone();
        self.unsynced.retain(|u| u.0 != path);
        if lost { Err(EIO) } else { Ok(()) }
    }

    /// `ftruncate`.
    pub fn truncate(&mut self, fd: usize, size: i64) -> Result<(), c_int> {
        let &What::File { epoch, handle, write: true, .. } = &self.opened(fd)?.what else {
            return Err(EBADF);
        };
        let size = u64::try_from(size).map_err(|_| EINVAL)?;
        let before = self.tree.losses;
        let cut = self.tree.change(epoch, op::TRUNCATE, [handle, 0, size, 0], &[]).map(drop).map_err(again);
        let path = self.opened(fd)?.path.clone();
        self.touched_since(&path, before);
        cut
    }

    /// Whether a descriptor holds the file at `path` open.
    fn held(&self, path: &[u8]) -> bool {
        self.open.iter().flatten().any(|o| o.hidden.is_none() && matches!(o.what, What::File { .. }) && o.path == path)
    }

    /// The descriptors on `path` hold a file that is now `name` beside it, and
    /// is removed with them.
    fn hidden_now(&mut self, path: &[u8], name: &str) {
        let folder = &path[..path.iter().rposition(|&b| b == b'/').map_or(0, |at| at + 1)];
        let hidden = [folder, name.as_bytes()].concat();
        let mut held = false;
        for open in self.open.iter_mut().flatten() {
            if open.hidden.is_none() && open.path == path {
                open.hidden = Some(hidden.clone());
                held = true;
            }
        }
        // Noted only now that the name is this program's.
        if held {
            self.set_note(&hidden, true);
        }
    }

    /// The path C gave for a change to names, resolved. What was handed over
    /// as a single file is not changed.
    fn changed(&self, path: &[u8]) -> Result<Full, c_int> {
        let full = resolved(path)?;
        match self.single(path) {
            Some(_) => Err(EROFS),
            None => Ok(full),
        }
    }

    /// `unlink` with `folder` false, `rmdir` with it true, `remove` with
    /// neither said.
    pub fn remove(&mut self, path: &[u8], folder: Option<bool>) -> Result<(), c_int> {
        let full = self.changed(path)?;
        let place = self.place(&full)?;
        let removed = (|| {
            let is_folder = self.kind_at(&place)?.ok_or(ENOENT)? == kind::DIR;
            match folder {
                Some(false) if is_folder => return Err(EISDIR),
                Some(true) if !is_folder => return Err(ENOTDIR),
                _ if full.folder && !is_folder => return Err(ENOTDIR),
                _ => {}
            }
            if !is_folder && self.held(full.bytes()) {
                let name = self.hide(&place)?;
                self.hidden_now(full.bytes(), &name);
                return Ok(());
            }
            // The program may remove a hidden file by its name: the note goes
            // first, so that it is not of what takes the name next.
            self.set_note(full.bytes(), false);
            self.remove_at(&place)
        })();
        self.leave(place);
        if removed.is_ok() {
            self.unsynced.retain(|u| u.0 != full.bytes());
            self.touched_above(full.bytes());
        }
        removed
    }

    /// `mkdir`.
    pub fn make_folder(&mut self, path: &[u8]) -> Result<(), c_int> {
        let full = self.changed(path)?;
        match self.find(full.bytes()) {
            Ok(Target::Real(found)) => {
                self.drop_found(&found);
                return Err(EEXIST);
            }
            Ok(Target::Above | Target::Stick { .. }) => return Err(EEXIST),
            Err(ENOENT) => {}
            Err(error) => return Err(error),
        }
        let place = self.place(&full)?;
        let made = self.make(&place, kind::DIR);
        if let Ok(handle) = made {
            self.tree.release(self.tree.epoch, handle);
        }
        self.leave(place);
        if made.is_ok() {
            self.touched_above(full.bytes());
        }
        made.map(drop)
    }

    /// `rename`: whole or not at all, also over what has the new name already.
    pub fn rename(&mut self, from: &[u8], to: &[u8]) -> Result<(), c_int> {
        let (from, to) = (self.changed(from)?, self.changed(to)?);
        let source = self.place(&from)?;
        let done = self.moved(&source, &from, &to);
        self.leave(source);
        done
    }

    fn moved(&mut self, source: &Place, from: &Full, to: &Full) -> Result<(), c_int> {
        let folder = self.kind_at(source)?.ok_or(ENOENT)? == kind::DIR;
        if !folder && (from.folder || to.folder) {
            return Err(ENOTDIR);
        }
        if from.bytes() == to.bytes() {
            return Ok(());
        }
        if folder && below(to.bytes(), from.bytes()).is_some() {
            return Err(EINVAL);
        }
        let target = self.place(to)?;
        let moved = (|| {
            let there = self.kind_at(&target)?;
            match there {
                Some(kind::DIR) if !folder => return Err(EISDIR),
                Some(kind::FILE) if folder => return Err(ENOTDIR),
                _ => {}
            }
            let keep = there == Some(kind::FILE) && self.held(to.bytes());
            let noted = self.unnote_below(from.bytes(), to.bytes());
            let done = self.move_over(source, &target, there.is_some(), keep);
            if done.is_err() {
                for path in &noted {
                    self.set_note(path, true);
                }
            }
            if let Some(name) = done? {
                self.hidden_now(to.bytes(), &name);
            }
            // What was open below the old name is below the new one, and what
            // was changed there.
            let renamed = |path: &mut Vec<u8>| {
                let Some(rest) = below(path, from.bytes()) else { return };
                let mut now = to.bytes().to_vec();
                if !rest.is_empty() {
                    now.push(b'/');
                    now.extend_from_slice(rest);
                }
                *path = now;
            };
            for open in self.open.iter_mut().flatten() {
                let paths = [open.hidden.is_none().then_some(&mut open.path), open.hidden.as_mut()];
                paths.into_iter().flatten().for_each(renamed);
            }
            // Those that went with a folder, under where they are now.
            let carried: Vec<Vec<u8>> = noted
                .iter()
                .filter_map(|path| below(path, from.bytes()).filter(|rest| !rest.is_empty()).map(|rest| [to.bytes(), b"/", rest].concat()))
                .collect();
            for path in carried {
                self.set_note(&path, true);
            }
            // A rename can itself be lost: both names keep what was noted.
            let moved: Vec<Vec<u8>> = self.unsynced.iter().filter(|u| below(&u.0, from.bytes()).is_some()).map(|u| u.0.clone()).collect();
            for mut path in moved {
                renamed(&mut path);
                self.touched(&path);
            }
            self.touched_above(from.bytes());
            self.touched_above(to.bytes());
            Ok(())
        })();
        self.leave(target);
        moved
    }
}
