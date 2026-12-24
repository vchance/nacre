//! The shell's commands on files (`docs/design-shell-files.md`): each opens a
//! session with the file service, does one thing and closes it, so that a
//! service that was restarted in between costs nothing. What the shell runs is
//! given neither the session nor the grant.

use core::fmt::Write;

use console::shell::{Failure, FileCommand, LINE, print_bytes};
use user::files::proto::{ROOT_HANDLE, kind, status};
use user::files::{Error, Session};
use user::wait_until;

/// Bytes of a file, or of a folder's names, taken at a time: more than the
/// longest name and what comes with it (257).
const PIECE: usize = 1024;

/// What a request that was refused, or that failed, comes to for who typed it.
/// For one that changes nothing.
fn said(error: Error) -> Failure {
    Failure::Said(match error {
        Error::Status(status::DENIED) => "not allowed",
        Error::Status(status::NOT_FOUND) => "no such file or folder",
        Error::Status(status::EXISTS) => "there is one of that name",
        Error::Status(status::NOT_DIR) => "a part of the path is not a folder",
        Error::Status(status::IS_DIR) => "that is a folder",
        Error::Status(status::NOT_EMPTY) => "the folder is not empty",
        Error::Status(status::BAD_NAME) => "not a name for a file",
        Error::Status(status::TOO_LARGE) => "too large",
        Error::Status(status::NO_SPACE) => "the disk is full",
        Error::Status(status::CONFLICT) => "another program changed it; try again",
        Error::Status(status::FULL | status::LATER) => "the file system is busy; try again",
        Error::Status(status::READ_ONLY) => "the file system takes no writes",
        Error::Status(status::CORRUPT) => "what is on the disk is damaged",
        Error::Status(status::REMOVED) => "it was removed meanwhile",
        Error::Status(_) => "the file system failed",
        Error::TooLarge => "too large",
        error if error.session_lost() => "the file system was restarted; try again",
        _ => "the file system does not answer",
    })
}

/// The same for the request that makes a change durable: only an answer that
/// says the change was refused proves that it was not made.
fn said_of_change(error: Error) -> Failure {
    match error {
        Error::Status(
            status::DENIED
            | status::NOT_FOUND
            | status::EXISTS
            | status::NOT_DIR
            | status::IS_DIR
            | status::NOT_EMPTY
            | status::BAD_NAME
            | status::TOO_LARGE
            | status::NO_SPACE
            | status::CONFLICT
            | status::FULL
            | status::LATER
            | status::READ_ONLY,
        ) => said(error),
        _ => Failure::Said("the file system failed: the change may or may not be on the disk"),
    }
}

/// The folder a path is in, and its last name.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn folder(session: &mut Session, txn: u64, path: &str) -> Result<u64, Error> {
    if path.is_empty() { Ok(ROOT_HANDLE) } else { session.lookup(ROOT_HANDLE, txn, path) }
}

fn open(grant: u64) -> Result<Session, Failure> {
    Session::open(grant).map_err(|error| match error {
        // Nobody will ever receive: the root task gave up on it, or its disk.
        Error::Call(user::Error::Gone) => Failure::Said("the file system is gone"),
        Error::Status(status::FAILED) => Failure::Said("the disk's file system cannot be used"),
        error => said(error),
    })
}

/// Carries out `command` through `grant`, printing to `out`. `interrupt` is
/// signalled when Ctrl-C or the attention key is pressed.
pub fn run(command: FileCommand<'_>, grant: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    let mut session = open(grant)?;
    let mut stop = || wait_until(interrupt, 0, 0).is_ok();
    let done = match command {
        FileCommand::List(path) => list(&mut session, path, &mut stop, out),
        FileCommand::Show(path) => show(&mut session, path, &mut stop, out),
        FileCommand::Write(path, text) => write(&mut session, path, text, out),
        FileCommand::Remove(path) => remove(&mut session, path, out),
    };
    // Whatever was begun and not committed goes with the session.
    let _ = session.close();
    done
}

fn list(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    let dir = folder(session, 0, path).map_err(said)?;
    let mut last = [0u8; 255];
    let mut last_len = 0;
    let mut any = false;
    loop {
        let mut names = [0u8; PIECE];
        let (bytes, more) = session.list_after(dir, 0, &last[..last_len], &mut names).map_err(said)?;
        let mut rest = &names[..bytes];
        let mut seen = false;
        // The last entry may be cut off: it comes again, after the one before.
        while let [entry, len, tail @ ..] = rest
            && let Some((name, next)) = tail.split_at_checked(usize::from(*len))
        {
            if stop() {
                return Err(Failure::Said("interrupted"));
            }
            write!(out, "  ")?;
            print_bytes(out, name, false)?;
            if u64::from(*entry) == kind::DIR {
                writeln!(out, "/")?;
            } else {
                match core::str::from_utf8(name).map_err(|_| Error::Status(status::BAD_NAME)).and_then(|name| size(session, dir, name)) {
                    Ok(size) => writeln!(out, "  {size} bytes")?,
                    // Another program removed it since.
                    Err(Error::Status(status::NOT_FOUND | status::REMOVED)) => writeln!(out, "  removed")?,
                    Err(error) => return Err(said(error)),
                }
            }
            last[..name.len()].copy_from_slice(name);
            last_len = name.len();
            (seen, any) = (true, true);
            rest = next;
        }
        if !more {
            break;
        }
        if !seen {
            return Err(Failure::Said("the file system's answer makes no sense"));
        }
    }
    if !any {
        writeln!(out, "nothing there")?;
    }
    Ok(())
}

fn size(session: &mut Session, dir: u64, name: &str) -> Result<u64, Error> {
    let handle = session.lookup(dir, 0, name)?;
    let stat = session.stat(handle, 0);
    session.release(handle)?;
    Ok(stat?.size)
}

fn show(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    let file = session.lookup(ROOT_HANDLE, 0, path).map_err(said)?;
    let mut offset = 0;
    let mut ended = true;
    loop {
        let mut piece = [0u8; PIECE];
        let got = session.read(file, 0, offset, &mut piece).map_err(said)?;
        if got == 0 {
            break;
        }
        // Short enough that Ctrl-C is heard while a long file goes by.
        for part in piece[..got].chunks(64) {
            if stop() {
                writeln!(out)?;
                return Err(Failure::Said("interrupted"));
            }
            print_bytes(out, part, true)?;
        }
        ended = piece[got - 1] == b'\n';
        offset += got as u64;
    }
    if !ended {
        writeln!(out)?;
    }
    Ok(())
}

/// What the name of a file that is not all there yet begins with. One that a
/// power cut left is replaced by the next of that name.
const PREFIX: &str = ".incoming-";
/// Bytes of one transaction, well below what the service takes
/// (`proto::TXN_BYTES`).
const TXN_BYTES: u64 = 512 << 10;

/// `PREFIX` and the name of a file.
struct Temporary([u8; 255], usize);

impl Temporary {
    fn of(name: &str) -> Option<Self> {
        let mut bytes = [0; 255];
        let len = PREFIX.len() + name.len();
        let (prefix, rest) = bytes.get_mut(..len)?.split_at_mut(PREFIX.len());
        prefix.copy_from_slice(PREFIX.as_bytes());
        rest.copy_from_slice(name.as_bytes());
        Some(Self(bytes, len))
    }

    fn name(&self) -> &str {
        core::str::from_utf8(&self.0[..self.1]).unwrap_or("")
    }
}

/// A new file that takes its place when all of it is there, or not at all. It
/// is written under another name, in as many transactions as it takes; the last
/// one, which is durable, removes the old file and gives this one its name.
pub struct Incoming<'a> {
    session: Session,
    grant: u64,
    path: &'a str,
    dir: u64,
    name: &'a str,
    temporary: Temporary,
    file: u64,
    txn: u64,
    pub written: u64,
    /// Bytes of `written` that are in `txn`.
    in_txn: u64,
}

impl<'a> Incoming<'a> {
    pub fn start(path: &'a str, grant: u64) -> Result<Self, Failure> {
        let mut session = open(grant)?;
        let (parent, name) = split(path);
        if name.starts_with(PREFIX) {
            return Err(Failure::Said("names that begin with .incoming- are for files on their way"));
        }
        let temporary = Temporary::of(name).ok_or(Failure::Said("too long a name"))?;
        let dir = folder(&mut session, 0, parent).map_err(said)?;
        // Said now, and not when all of it has come.
        match session.lookup(dir, 0, name).and_then(|file| session.stat(file, 0)) {
            Ok(stat) if stat.kind != kind::FILE => return Err(said(Error::Status(status::IS_DIR))),
            Ok(_) | Err(Error::Status(status::NOT_FOUND)) => {}
            Err(error) => return Err(said(error)),
        }
        let txn = session.begin().map_err(said)?;
        remove_if_there(&mut session, dir, txn, temporary.name()).map_err(said)?;
        let file = session.create(dir, txn, temporary.name(), kind::FILE, 0, false).map_err(said)?;
        Ok(Incoming { session, grant, path, dir, name, temporary, file, txn, written: 0, in_txn: 0 })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if self.in_txn + bytes.len() as u64 > TXN_BYTES {
            self.session.commit(self.txn, false).map_err(said)?;
            self.txn = self.session.begin().map_err(said)?;
            self.in_txn = 0;
        }
        self.session.write(self.file, self.txn, self.written, bytes, false).map_err(said)?;
        self.written += bytes.len() as u64;
        self.in_txn += bytes.len() as u64;
        Ok(())
    }

    /// All of it is there: it takes its place, on the disk when this returns.
    /// If it cannot, nothing of it stays.
    pub fn finish(mut self) -> Result<(), Failure> {
        match self.take_place() {
            Ok(()) => {
                let _ = self.session.close();
                Ok(())
            }
            Err(failure) => {
                self.abandon();
                Err(failure)
            }
        }
    }

    fn take_place(&mut self) -> Result<(), Failure> {
        let (session, dir, txn) = (&mut self.session, self.dir, self.txn);
        remove_if_there(session, dir, txn, self.name).map_err(said)?;
        session.rename(dir, self.temporary.name(), dir, self.name, txn, false).map_err(said)?;
        session.commit(txn, true).map(drop).map_err(said_of_change)
    }

    /// Not all of it came: nothing of it stays.
    pub fn abandon(mut self) {
        let _ = self.session.abort(self.txn);
        let removed = remove_if_there(&mut self.session, self.dir, 0, self.temporary.name());
        let _ = self.session.close();
        // The service was restarted under it: what was committed is there still.
        if removed.is_err_and(|error| error.session_lost())
            && let Ok(mut session) = open(self.grant)
        {
            if let Ok(dir) = folder(&mut session, 0, split(self.path).0) {
                let _ = remove_if_there(&mut session, dir, 0, self.temporary.name());
            }
            let _ = session.close();
        }
    }
}

/// Removes a file that may not be there.
fn remove_if_there(session: &mut Session, dir: u64, txn: u64, name: &str) -> Result<(), Error> {
    match session.remove(dir, txn, name, false) {
        Ok(_) | Err(Error::Status(status::NOT_FOUND)) => Ok(()),
        Err(error) => Err(error),
    }
}

/// The file holds the line and nothing else, or what it held before: one
/// transaction, on the disk when this says so.
fn write(session: &mut Session, path: &str, text: &str, out: &mut impl Write) -> Result<(), Failure> {
    let mut line = [0u8; LINE + 1];
    let len = text.len();
    line.get_mut(..len).ok_or(Failure::Said("too large"))?.copy_from_slice(text.as_bytes());
    line[len] = b'\n';
    let (parent, name) = split(path);
    let txn = session.begin().map_err(said)?;
    let dir = folder(session, txn, parent).map_err(said)?;
    let file = match session.lookup(dir, txn, name) {
        Ok(file) => {
            session.truncate(file, txn, 0, false).map_err(said)?;
            file
        }
        Err(Error::Status(status::NOT_FOUND)) => {
            session.create(dir, txn, name, kind::FILE, 0, false).map_err(said)?
        }
        Err(error) => return Err(said(error)),
    };
    session.write(file, txn, 0, &line[..=len], false).map_err(said)?;
    session.commit(txn, true).map_err(said_of_change)?;
    writeln!(out, "wrote {} bytes", len + 1)?;
    Ok(())
}

fn remove(session: &mut Session, path: &str, out: &mut impl Write) -> Result<(), Failure> {
    let (parent, name) = split(path);
    let dir = folder(session, 0, parent).map_err(said)?;
    session.remove(dir, 0, name, true).map_err(said_of_change)?;
    writeln!(out, "removed")?;
    Ok(())
}
