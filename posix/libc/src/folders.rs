//! What was handed over by path: the folders and files of the file service,
//! reached through the one session of the program's grant, and the paths of
//! all that was handed over, which is what there is to see above them
//! (`docs/design-posix.md` 8.1).

use alloc::vec::Vec;
use core::ffi::c_int;

use nacre_posix::path::{Full, towards, within};
use user::files::proto::{ROOTS, kind, status};
use user::files::{Error, Session, Stat};

use crate::error;

/// A folder or file of the grant: its path, resolved, and its handle there.
struct Root {
    path: Vec<u8>,
    handle: u64,
}

pub struct Folders {
    /// The capability a session is opened through.
    grant: u64,
    roots: Vec<Root>,
    session: Option<Session>,
    /// Which session it is: a handle of an earlier one names nothing.
    pub epoch: u32,
    /// The paths of the single files handed over, resolved.
    pub files: Vec<Vec<u8>>,
}

/// An object found: its handle, whether that handle is to be released, and
/// what `stat` says of it.
pub struct Found {
    pub handle: u64,
    pub release: bool,
    pub stat: Stat,
}

pub enum Target {
    Real(Found),
    /// A folder that is only on the way to what was handed over.
    Above,
}

/// The `errno` for what the service says.
fn errno(error: Error) -> c_int {
    let Error::Status(said) = error else {
        return error::EIO;
    };
    match said {
        status::NOT_FOUND | status::REMOVED | status::BAD_NAME => error::ENOENT,
        status::NOT_DIR => error::ENOTDIR,
        status::IS_DIR => error::EISDIR,
        status::DENIED => error::EACCES,
        status::FULL => error::EMFILE,
        status::TOO_LARGE => error::EFBIG,
        _ => error::EIO,
    }
}

impl Folders {
    pub const fn new() -> Self {
        Folders { grant: 0, roots: Vec::new(), session: None, epoch: 0, files: Vec::new() }
    }

    /// The `n`-th path of the grant `grant`, in the order of the start block,
    /// which is the order of its handles. A path this library cannot read is
    /// kept, so that the ones after it keep their numbers.
    pub fn add(&mut self, grant: u64, path: &[u8]) {
        if self.roots.len() < ROOTS {
            self.grant = grant;
            let path = Full::of(path).map_or_else(|_| alloc::vec![0], |full| full.bytes().to_vec());
            let handle = self.roots.len() as u64 + 1;
            self.roots.push(Root { path, handle });
        }
    }

    fn session(&mut self) -> Result<&mut Session, c_int> {
        if self.session.is_none() {
            let session = Session::open(self.grant).map_err(|error| match error {
                Error::Status(status::FULL) => error::ENFILE,
                _ => error::EIO,
            })?;
            self.session = Some(session);
            self.epoch += 1;
        }
        self.session.as_mut().ok_or(error::EIO)
    }

    /// One thing asked of the service. A session that is gone is forgotten,
    /// so that the next open takes another; what was open stays an error.
    pub fn ask<T>(&mut self, what: impl FnOnce(&mut Session) -> Result<T, Error>) -> Result<T, c_int> {
        let session = self.session()?;
        match what(session) {
            Ok(value) => Ok(value),
            Err(error) => {
                if error.session_lost() || matches!(error, Error::Status(status::NO_SESSION)) {
                    self.session = None;
                }
                Err(errno(error))
            }
        }
    }

    /// As [`Self::ask`], of a handle that session `epoch` gave.
    pub fn of<T>(&mut self, epoch: u32, what: impl FnOnce(&mut Session) -> Result<T, Error>) -> Result<T, c_int> {
        if self.session.is_none() || self.epoch != epoch {
            return Err(error::EIO);
        }
        self.ask(what)
    }

    pub fn release(&mut self, epoch: u32, handle: u64) {
        let _ = self.of(epoch, |session| session.release(handle));
    }

    /// The paths of all that was handed over.
    pub fn handed(&self) -> impl Iterator<Item = &[u8]> {
        self.roots.iter().map(|r| r.path.as_slice()).chain(self.files.iter().map(Vec::as_slice))
    }

    /// Whether `name` in the folder at `path` is a file that was handed over.
    /// One the service cannot be asked about counts as a folder.
    fn is_file(&mut self, path: &[u8], name: &[u8]) -> bool {
        let here = |handed: &[u8]| nacre_posix::path::below(handed, path) == Some(name);
        if self.files.iter().any(|f| here(f)) {
            return true;
        }
        let Some(handle) = self.roots.iter().find(|r| here(&r.path)).map(|r| r.handle) else {
            return false;
        };
        self.ask(|session| session.stat(handle, 0)).is_ok_and(|stat| stat.kind == kind::FILE)
    }

    /// What `path`, resolved, is: in what was handed over, above it, or
    /// nothing.
    pub fn find(&mut self, path: &[u8]) -> Result<Target, c_int> {
        let above = self.handed().any(|root| towards(path, root).is_some());
        let missing = |error| match error {
            error::ENOENT if above => Ok(Target::Above),
            error => Err(error),
        };
        let Some((i, rest)) = within(path, self.roots.iter().map(|r| r.path.as_slice())) else {
            return if above { Ok(Target::Above) } else { Err(error::ENOENT) };
        };
        let root = self.roots[i].handle;
        let (handle, release) = if rest.is_empty() {
            (root, false)
        } else {
            let Ok(rest) = core::str::from_utf8(rest) else {
                return missing(error::ENOENT);
            };
            match self.ask(|session| session.lookup(root, 0, rest)) {
                Ok(handle) => (handle, true),
                Err(error) => return missing(error),
            }
        };
        match self.ask(|session| session.stat(handle, 0)) {
            Ok(stat) => Ok(Target::Real(Found { handle, release, stat })),
            Err(error) => {
                if release {
                    self.release(self.epoch, handle);
                }
                missing(error)
            }
        }
    }
}

/// Where a listing of a folder is.
pub struct Listing {
    /// The folder, if it is one of the service's: its session, its handle and
    /// whether that is to be released.
    pub real: Option<(u32, u64, bool)>,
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
    pub fn new(real: Option<(u32, u64, bool)>) -> Self {
        Listing { real, above: 0, batch: Vec::new(), at: 0, after: Vec::new(), more: real.is_some() }
    }

    pub fn rewind(&mut self) {
        *self = Listing::new(self.real);
    }

    /// The next name of the folder at `path`, into `name`: its length and
    /// whether it is a folder. `None` at the end.
    pub fn next(&mut self, path: &[u8], folders: &mut Folders, name: &mut [u8; 255]) -> Result<Option<(usize, bool)>, c_int> {
        // The names on the way to what was handed over, each once.
        loop {
            let i = self.above;
            // Copied: the folders are asked about the name below.
            let Some(root) = folders.handed().nth(i).map(<[u8]>::to_vec) else { break };
            self.above += 1;
            let Some(next) = towards(path, &root) else { continue };
            if folders.handed().take(i).any(|before| towards(path, before) == Some(next)) {
                continue;
            }
            let n = next.len().min(name.len());
            name[..n].copy_from_slice(&next[..n]);
            // What was handed over itself, and no folder on the way to it, may
            // be a file.
            let folder = !folders.is_file(path, &name[..n]);
            return Ok(Some((n, folder)));
        }
        let Some((epoch, handle, _)) = self.real else {
            return Ok(None);
        };
        loop {
            if let Some((what, entry)) = entry(&self.batch, self.at) {
                self.at += 2 + entry.len();
                self.after.clear();
                self.after.extend_from_slice(entry);
                // Said already, as a name on the way.
                if folders.handed().any(|root| towards(path, root) == Some(entry)) {
                    continue;
                }
                name[..entry.len()].copy_from_slice(entry);
                return Ok(Some((entry.len(), what == kind::DIR)));
            }
            if !self.more {
                return Ok(None);
            }
            self.fill(folders, epoch, handle)?;
        }
    }

    /// The entries after the last one read, as the service has them. With
    /// [`entry`], the one place that knows how a list is asked for.
    fn fill(&mut self, folders: &mut Folders, epoch: u32, handle: u64) -> Result<(), c_int> {
        let mut batch = alloc::vec![0; 4096];
        let after = core::mem::take(&mut self.after);
        let (bytes, more) = folders.of(epoch, |session| session.list_after(handle, 0, &after, &mut batch))?;
        self.after = after;
        batch.truncate(bytes);
        (self.batch, self.at, self.more) = (batch, 0, more && bytes != 0);
        Ok(())
    }
}

/// The entry at `at` of a list's bytes, if the whole of it is there: its kind
/// and its name. It takes two bytes and the name's.
fn entry(batch: &[u8], at: usize) -> Option<(u64, &[u8])> {
    let &[what, length] = batch.get(at..at + 2)? else { return None };
    Some((u64::from(what), batch.get(at + 2..at + 2 + usize::from(length))?))
}
