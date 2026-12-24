//! The shell's commands on files (`docs/design-shell-files.md`): each opens a
//! session with the file service, does one thing and closes it, so that a
//! service that was restarted in between costs nothing. What the shell runs is
//! given neither the session nor the grant.

use core::fmt::Write;

use console::shell::{FileCommand, FileError, LINE, print_bytes};
use user::files::proto::{ROOT_HANDLE, kind, status};
use user::files::{Error, Session};
use user::wait_until;

/// Bytes of a file, or of a folder's names, taken at a time: more than the
/// longest name and what comes with it (257).
const PIECE: usize = 1024;

/// What a request that was refused, or that failed, comes to for who typed it.
/// For one that changes nothing.
fn said(error: Error) -> FileError {
    FileError::Said(match error {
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
        Error::Status(status::FULL) => "the file system is busy; try again",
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
fn said_of_change(error: Error) -> FileError {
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
            | status::READ_ONLY,
        ) => said(error),
        _ => FileError::Said("the file system failed: the change may or may not be on the disk"),
    }
}

/// The folder a path is in, and its last name.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn folder(session: &mut Session, txn: u64, path: &str) -> Result<u64, Error> {
    if path.is_empty() { Ok(ROOT_HANDLE) } else { session.lookup(ROOT_HANDLE, txn, path) }
}

/// Carries out `command` through `grant`, printing to `out`. `interrupt` is
/// signalled when Ctrl-C is pressed.
pub fn run(command: FileCommand<'_>, grant: u64, interrupt: u64, out: &mut impl Write) -> Result<(), FileError> {
    let mut session = Session::open(grant).map_err(|error| match error {
        // Nobody will ever receive: the root task gave up on it, or its disk.
        Error::Call(user::Error::Gone) => FileError::Said("the file system is gone"),
        Error::Status(status::FAILED) => FileError::Said("the disk's file system cannot be used"),
        error => said(error),
    })?;
    // Typed before this command: not for it.
    let _ = wait_until(interrupt, 0, 0);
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

fn list(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), FileError> {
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
                return Err(FileError::Said("interrupted"));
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
            return Err(FileError::Said("the file system's answer makes no sense"));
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

fn show(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), FileError> {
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
                return Err(FileError::Said("interrupted"));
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

/// The file holds the line and nothing else, or what it held before: one
/// transaction, on the disk when this says so.
fn write(session: &mut Session, path: &str, text: &str, out: &mut impl Write) -> Result<(), FileError> {
    let mut line = [0u8; LINE + 1];
    let len = text.len();
    line.get_mut(..len).ok_or(FileError::Said("too large"))?.copy_from_slice(text.as_bytes());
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

fn remove(session: &mut Session, path: &str, out: &mut impl Write) -> Result<(), FileError> {
    let (parent, name) = split(path);
    let dir = folder(session, 0, parent).map_err(said)?;
    session.remove(dir, 0, name, true).map_err(said_of_change)?;
    writeln!(out, "removed")?;
    Ok(())
}
