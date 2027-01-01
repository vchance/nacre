//! The shell's commands on files (`docs/design-shell-files.md`): each opens a
//! session with the file service, does one thing and closes it, so that a
//! service that was restarted in between costs nothing. What the shell runs is
//! given neither the session nor the grant.

use core::fmt::Write;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use console::shell::{Destination, ERROR, Failure, FileCommand, PLAIN, SHELLS, SHELLS_NAME, in_shells, INCOMING as PREFIX, LINE, RESERVED_NAME, Unmade, print_bytes, split_path as split, unmade};
use user::files::proto::{self, ROOT_HANDLE, kind, mark, status};
use user::files::{Error, Session};
use user::mapping::Spot;
use user::wait_until;

use super::stick::{PIECE as COPY_PIECE, PROGRESS_NS};

/// Bytes of a file, or of a folder's names, taken at a time: more than the
/// longest name and what comes with it (257).
const PIECE: usize = 1024;

/// What is said when the service's process ended under a command whose change
/// was not made.
const RESTARTED: &str = "the file system was restarted; try again";

/// What is said of a file that is not there.
pub(super) const NOT_THERE: &str = "no such file or folder";

/// What a request that was refused, or that failed, comes to for who typed it.
/// For one that changes nothing.
pub(super) fn said(error: Error) -> Failure {
    if error == Error::Status(status::NEVER_PURGE) {
        return Failure::Kept;
    }
    Failure::Said(match error {
        Error::Status(status::NO_HISTORY) => "it is marked to keep no versions",
        Error::Status(status::DENIED) => "not allowed",
        Error::Status(status::NOT_FOUND) => NOT_THERE,
        Error::Status(status::EXISTS) => "there is one of that name",
        Error::Status(status::NOT_DIR) => "a part of the path is not a folder",
        Error::Status(status::IS_DIR) => "that is a folder",
        Error::Status(status::NOT_EMPTY) => "the folder is not empty",
        Error::Status(status::BAD_NAME) => "not a name for a file",
        Error::Status(status::TOO_LARGE) => "too large",
        Error::Status(status::NO_SPACE) => "the disk is full",
        Error::Status(status::CONFLICT) => "another program changed it; try again",
        Error::Status(status::NEVER_PURGE) => "that file is never purged: not handed over to be written, as what a program wrote would be kept for good",
        Error::Status(status::FULL | status::LATER) => "the file system is busy; try again",
        Error::Status(status::READ_ONLY) => "the file system takes no writes",
        Error::Status(status::CORRUPT) => "what is on the disk is damaged",
        Error::Status(status::REMOVED) => "it was removed meanwhile",
        // The transaction is gone: with a pool that was opened again, or for
        // its age. `explained` finds out which.
        Error::Status(status::ABORTED) => unmade(Unmade::Aborted, false),
        Error::Status(_) => unmade(Unmade::Failed, false),
        Error::TooLarge => "too large",
        error if error.session_lost() => RESTARTED,
        _ => "the file system does not answer",
    })
}

/// The whole of the file at `path`, of at most `most` bytes and one more, by
/// which a longer one is seen; `None` where there is none.
pub fn read_whole(grant: u64, path: &str, most: usize) -> Result<Option<Vec<u8>>, Failure> {
    let mut session = open(grant)?;
    let done = (|| {
        let file = match session.lookup(ROOT_HANDLE, 0, path) {
            Ok(file) => file,
            Err(Error::Status(status::NOT_FOUND | status::NOT_DIR)) => return Ok(None),
            // It is there and does not read: as good as damaged.
            Err(Error::Status(status::CORRUPT)) => return Ok(Some(Vec::new())),
            Err(error) => return Err(said(error)),
        };
        let mut held = vec![0; most + 1];
        let mut got = 0;
        while got < held.len() {
            match session.read(file, 0, got as u64, &mut held[got..]) {
                Ok(0) => break,
                Ok(more) => got += more,
                Err(Error::Status(status::IS_DIR | status::CORRUPT)) => return Ok(Some(Vec::new())),
                Err(error) => return Err(said(error)),
            }
        }
        held.truncate(got);
        Ok(Some(held))
    })();
    let _ = session.close();
    done
}

/// Puts `bytes` in the file `name` of the folder `parent` of the top one,
/// which is made if it is not there: whole, or what was there stays.
pub fn replace(grant: u64, parent: &str, name: &str, bytes: &[u8]) -> Result<(), Failure> {
    replace_marked(grant, parent, name, bytes, 0)
}

/// [`replace`] for a file that is to keep no versions (`mark::NO_HISTORY`): one that is made again when it is lost.
pub fn replace_without_history(grant: u64, parent: &str, name: &str, bytes: &[u8]) -> Result<(), Failure> {
    replace_marked(grant, parent, name, bytes, mark::NO_HISTORY)
}

fn replace_marked(grant: u64, parent: &str, name: &str, bytes: &[u8], marks: u64) -> Result<(), Failure> {
    let mut session = open(grant)?;
    let made = match session.create(ROOT_HANDLE, 0, parent, kind::DIR, 0, true) {
        Ok(_) => Ok(()),
        Err(Error::Status(status::EXISTS)) => match is_dir(&mut session, parent) {
            Ok(false) => Err(Failure::Said(IN_THE_WAY)),
            _ => Ok(()),
        },
        Err(error) => Err(said_of_change(error)),
    };
    let _ = session.close();
    made?;
    let mut incoming = Incoming::start_marked(parent, name, grant, marks)?;
    for piece in bytes.chunks(COPY_PIECE) {
        if let Err(failure) = incoming.write(piece) {
            incoming.abandon();
            return Err(failure);
        }
    }
    incoming.finish()
}

/// Removes `name` from the folder `parent` of the top one, if it is there.
pub fn discard(grant: u64, parent: &str, name: &str) -> Result<(), Failure> {
    let mut session = open(grant)?;
    let done = folder(&mut session, 0, parent)
        .and_then(|dir| remove_if_there(&mut session, dir, 0, name))
        .map_err(said);
    let _ = session.close();
    done
}

/// Removes every file of the folder `parent` of the top one whose name `mine`
/// takes.
pub fn discard_all(grant: u64, parent: &str, mine: fn(&str) -> bool) -> Result<(), Failure> {
    discard_where(grant, parent, &mine)
}

/// As [`discard_all`], for any test of a name.
pub fn discard_where(grant: u64, parent: &str, mine: &dyn Fn(&str) -> bool) -> Result<(), Failure> {
    let mut session = open(grant)?;
    let done = (|| {
        let dir = match folder(&mut session, 0, parent) {
            Ok(dir) => dir,
            Err(Error::Status(status::NOT_FOUND)) => return Ok(()),
            Err(error) => return Err(said(error)),
        };
        let mut last = [0u8; 255];
        let mut last_len = 0;
        // Not on the stack, which is small.
        let mut entries = vec![0; PIECE];
        loop {
            let (bytes, more) = session.list_stat(dir, 0, &last[..last_len], &mut entries).map_err(said)?;
            let mut rest = &entries[..bytes];
            let mut found: Vec<String> = Vec::new();
            let mut seen = false;
            while let Some((entry, next)) = proto::listed(rest) {
                found.extend(core::str::from_utf8(entry.name).ok().filter(|name| mine(name)).map(String::from));
                last[..entry.name.len()].copy_from_slice(entry.name);
                last_len = entry.name.len();
                seen = true;
                rest = next;
            }
            for name in found {
                remove_if_there(&mut session, dir, 0, &name).map_err(said)?;
            }
            if !more || !seen {
                return Ok(());
            }
        }
    })();
    let _ = session.close();
    done
}

const IN_THE_WAY: &str = "a file is called .nacre: rename it";

fn is_dir(session: &mut Session, path: &str) -> Result<bool, Error> {
    let found = session.lookup(ROOT_HANDLE, 0, path)?;
    Ok(session.stat(found, 0)?.kind == kind::DIR)
}

/// Renames `name` of the folder `parent` of the top one to `aside`, over what
/// was there of that name.
pub fn put_aside(grant: u64, parent: &str, name: &str, aside: &str) -> Result<(), Failure> {
    let mut session = open(grant)?;
    let done = (|| {
        let dir = folder(&mut session, 0, parent).map_err(said)?;
        let txn = looked(&mut session)?;
        remove_if_there(&mut session, dir, txn, aside).map_err(said)?;
        session.rename(dir, name, dir, aside, txn, false).map_err(said)?;
        session.commit(txn, true).map(drop).map_err(said_of_change)
    })();
    let _ = session.close();
    done
}

/// `NAME:` of the pool behind `grant`, for what is said of it.
pub fn prefix(grant: u64) -> Result<String, Failure> {
    let mut session = open(grant)?;
    let prefix = super::volumes::prefix(&mut session, false);
    let _ = session.close();
    Ok(prefix)
}

/// The same for a service that may be a Pearl stick's.
pub fn prefix_of(grant: u64, stick: bool) -> Result<String, Failure> {
    let mut session = open(grant).map_err(|failure| if stick { stick_failure(failure) } else { failure })?;
    let prefix = super::volumes::prefix(&mut session, stick);
    let _ = session.close();
    Ok(prefix)
}

/// Says that the file `name` in `folder` of the volume `v` (`NAME:`) is kept,
/// and what to type; answers what is then left of the failure.
pub fn say_kept(out: &mut impl Write, v: &str, folder: &str, name: &str) -> Failure {
    let said = out
        .write_str(ERROR)
        .and_then(|()| full_name(out, v, folder, name))
        .and_then(|()| out.write_str(" is kept: `keep off "))
        .and_then(|()| full_name(out, v, folder, name))
        .and_then(|()| writeln!(out, "` first{PLAIN}"));
    match said {
        Ok(()) => Failure::Reported,
        Err(_) => Failure::Print,
    }
}

fn full_name(out: &mut impl Write, v: &str, folder: &str, name: &str) -> core::fmt::Result {
    out.write_str(v)?;
    if !folder.is_empty() {
        print_bytes(out, folder.as_bytes(), false)?;
        out.write_str("/")?;
    }
    print_bytes(out, name.as_bytes(), false)
}

/// Marks the file at `path` as one to keep, or takes the mark away.
fn keep(session: &mut Session, v: &str, path: &str, on: bool, out: &mut impl Write) -> Result<(), Failure> {
    let file = session.lookup(ROOT_HANDLE, 0, path).map_err(said)?;
    if session.stat(file, 0).map_err(said)?.kind != kind::FILE {
        return Err(Failure::Said("only a file can be kept"));
    }
    session.set_never_purge(file, 0, on, true).map_err(said_of_change)?;
    write!(out, "{v}")?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out, "{}", if on { " is kept" } else { " is no longer kept" })?;
    Ok(())
}

/// The words of `said` for a status.
fn said_why(status: u32) -> &'static str {
    match said(Error::Status(status)) {
        Failure::Said(why) => why,
        _ => "",
    }
}

/// Said when the last request of a change got no answer that proves it was refused.
pub const UNCERTAIN: &str = "the file system failed: the change may or may not be on the disk";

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
            | status::READ_ONLY
            | status::NEVER_PURGE
            | status::NO_HISTORY
            | status::ABORTED,
        ) => said(error),
        _ => Failure::Said(UNCERTAIN),
    }
}

/// What `said` comes to for a command of `session` that committed nothing the
/// user would see. A request that met the driver's end, or a failure of the
/// disk, is answered once the pool is open again, which the session's next
/// answer shows.
fn explained(session: &mut Session, failure: Failure) -> Failure {
    for why in [Unmade::Failed, Unmade::Aborted] {
        if failure == Failure::Said(unmade(why, false)) && session.info().is_ok() && session.reopened {
            return Failure::Said(unmade(why, true));
        }
    }
    failure
}

fn folder(session: &mut Session, txn: u64, path: &str) -> Result<u64, Error> {
    if path.is_empty() { Ok(ROOT_HANDLE) } else { session.lookup(ROOT_HANDLE, txn, path) }
}

pub(super) fn open(grant: u64) -> Result<Session, Failure> {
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
    run_in(command, grant, interrupt, out, false)
}

/// [`run`] on a Pearl stick's own file service: a failure of the service is the stick's (pulled out or failed), not the pool's.
pub fn run_on_stick(command: FileCommand<'_>, grant: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    run_in(command, grant, interrupt, out, true)
}

/// What a failure of a Pearl stick's own file service says: that the stick is gone or failed. The service's words ("the file system failed",
/// "restarted") are about the pool.
pub fn stick_failure(failure: Failure) -> Failure {
    match failure {
        Failure::Said(why)
            if why == RESTARTED
                || why == unmade(Unmade::Failed, false)
                || why == unmade(Unmade::Failed, true)
                || why == NO_ANSWER
                || why == "the file system is gone"
                || why == "the disk's file system cannot be used" =>
        {
            Failure::Said(STICK_GONE_READING)
        }
        other => other,
    }
}

#[cfg(feature = "pearl-writes")]
const STICK_GONE_READING: &str = "the stick was pulled out or failed: plug it in again; what was written in its last seconds may be lost";
#[cfg(not(feature = "pearl-writes"))]
const STICK_GONE_READING: &str = "the stick was pulled out or failed: plug it in again to read it";
const NO_ANSWER: &str = "the file system does not answer";

fn run_in(command: FileCommand<'_>, grant: u64, interrupt: u64, out: &mut impl Write, stick: bool) -> Result<(), Failure> {
    let mut session = open(grant).map_err(|failure| if stick { stick_failure(failure) } else { failure })?;
    let mut stop = || wait_until(interrupt, 0, 0).is_ok();
    // Every message names the volume (`docs/design-volumes.md` 7).
    let v = super::volumes::prefix(&mut session, stick);
    // Asking for that took a call: nothing is changed after a Ctrl-C.
    if command.changes() && stop() {
        let _ = session.close();
        return Err(Failure::Said("interrupted"));
    }
    let done = match command {
        FileCommand::List(at) => list(&mut session, at.path, &mut stop, out),
        FileCommand::Show(at) => {
            let file = session.lookup(ROOT_HANDLE, 0, at.path).map_err(said);
            file.and_then(|file| show(&mut session, file, &mut stop, out))
        }
        FileCommand::ShowVersion(at, number) => {
            let file = past::then(&mut session, number, at.path);
            file.and_then(|file| show(&mut session, file, &mut stop, out))
        }
        FileCommand::Versions(at) => past::versions(&mut session, at.path, &mut stop, out),
        FileCommand::Restore(at, number) => past::restore(&mut session, at.path, number, &v, grant, stick, &mut stop, out),
        FileCommand::Info(at) => past::info(&mut session, at.path, &mut stop, out),
        FileCommand::Keep(at, on) => keep(&mut session, &v, at.path, on, out),
        FileCommand::Write(at, text) => write(&mut session, &v, at.path, text, out),
        FileCommand::Remove(at, is_folder) => remove(&mut session, &v, at.path, is_folder, out),
        FileCommand::Folder(at) => make_folder(&mut session, &v, at.path, out),
        FileCommand::Rename(from, is_folder, to) => rename(&mut session, &v, from.path, is_folder, to, out),
    }
    .map_err(|failure| explained(&mut session, failure))
    .map_err(|failure| if stick { stick_failure(failure) } else { failure });
    // Whatever was begun and not committed goes with the session.
    let _ = session.close();
    let called = v.strip_suffix(':').unwrap_or_default();
    match done {
        Err(Failure::Kept) => {
            let (FileCommand::Remove(at, _) | FileCommand::Restore(at, _)) = command else {
                return Err(Failure::Kept);
            };
            Err(say_kept(out, &v, "", at.path))
        }
        Err(Failure::Said(why)) if !called.is_empty() => {
            if why == said_why(status::READ_ONLY) {
                writeln!(out, "{ERROR}{called} is read-only: {why}{PLAIN}")?;
            } else {
                writeln!(out, "{ERROR}{called}: {why}{PLAIN}")?;
            }
            Err(Failure::Reported)
        }
        done => done,
    }
}

fn list(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    let dir = folder(session, 0, path).map_err(said)?;
    if dir != ROOT_HANDLE && session.stat(dir, 0).map_err(said)?.kind != kind::DIR {
        return Err(Failure::Said("that is not a folder"));
    }
    let mut last = [0u8; 255];
    let mut last_len = 0;
    let mut any = false;
    // Not on the stack, which is small.
    let mut entries = vec![0; COPY_PIECE];
    loop {
        let (bytes, more) = session.list_stat(dir, 0, &last[..last_len], &mut entries).map_err(said)?;
        let mut rest = &entries[..bytes];
        let mut seen = false;
        while let Some((entry, next)) = proto::listed(rest) {
            if stop() {
                return Err(Failure::Said("interrupted"));
            }
            write!(out, "  ")?;
            print_bytes(out, entry.name, false)?;
            if u64::from(entry.kind) == kind::DIR {
                writeln!(out, "/")?;
            } else {
                match entry.state {
                    // Changed since it was made: nothing more is asked for it.
                    status::OK if entry.changed > entry.created => writeln!(out, "  {} bytes *", entry.size)?,
                    status::OK => writeln!(out, "  {} bytes", entry.size)?,
                    status::NOT_FOUND | status::REMOVED => writeln!(out, "  removed")?,
                    refused => return Err(said(Error::Status(refused))),
                }
            }
            let name = entry.name;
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

fn show(session: &mut Session, file: u64, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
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

/// A name that [`PREFIX`] begins is that of a file which is not all there yet.
/// One that a power cut left is replaced by the next of that name, so nothing
/// else is to be given one.
const RESERVED: Failure = Failure::Said(RESERVED_NAME);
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

#[path = "storage/past.rs"]
mod past;

/// Test only, in `full-crash`: a file holds `END.BLK!` in a block at which the
/// disk's driver ends when it writes it (`user/src/bin/block.rs`). After the
/// commit of that piece the shell waits for the end, so that it lands where a
/// commit that is not durable yet is lost and the next transaction is not begun.
/// `SLOW.ONE` in a file has it wait after the first commit too, which the
/// service then makes durable: what is lost later leaves a hole behind it.
#[cfg(feature = "usb-crash-test")]
mod test {
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

    static MARKED: AtomicBool = AtomicBool::new(false);
    static SLOW: AtomicBool = AtomicBool::new(false);
    /// Longer than the service takes to make a checkpoint of its own.
    const WAIT_NS: u64 = 8_000_000_000;

    pub fn wrote(bytes: &[u8]) {
        if bytes.windows(8).any(|w| w == b"END.BLK!") {
            MARKED.store(true, Relaxed);
        }
        if bytes.windows(8).any(|w| w == b"SLOW.ONE") {
            SLOW.store(true, Relaxed);
        }
    }

    pub fn committed() {
        let marked = MARKED.swap(false, Relaxed);
        if (SLOW.swap(false, Relaxed) || marked)
            && let Ok(never) = user::create_notification(user::BUDGET)
        {
            let _ = user::wait_until(never, 1, user::clock() + WAIT_NS);
            let _ = user::delete(never);
        }
    }
}

/// A new file that takes its place when all of it is there, or not at all. It
/// is written under another name, in as many transactions as it takes; the last
/// one, which is durable, removes the old file and gives this one its name.
pub struct Incoming<'a> {
    session: Session,
    grant: u64,
    /// The path of the folder it goes into.
    parent: &'a str,
    dir: u64,
    name: &'a str,
    temporary: Temporary,
    file: u64,
    txn: u64,
    pub written: u64,
    /// `NAME:` of the volume, for what is said of it.
    prefix: String,
    /// Bytes of `written` that are in `txn`.
    in_txn: u64,
}

impl<'a> Incoming<'a> {
    pub fn start(path: &'a str, grant: u64) -> Result<Self, Failure> {
        let (parent, name) = split(path);
        Self::start_in(parent, name, grant)
    }

    /// The same, as `name` in the folder `parent`.
    pub fn start_in(parent: &'a str, name: &'a str, grant: u64) -> Result<Self, Failure> {
        Self::start_marked(parent, name, grant, 0)
    }

    /// The same, for a file that is to have the marks `marks`.
    pub fn start_marked(parent: &'a str, name: &'a str, grant: u64, marks: u64) -> Result<Self, Failure> {
        Self::start_on(parent, name, grant, marks, false)
    }

    /// The same on a service that is a Pearl stick's when `stick`: what it says of itself is then the stick's, and is not kept as the pool's.
    pub fn start_on(parent: &'a str, name: &'a str, grant: u64, marks: u64, stick: bool) -> Result<Self, Failure> {
        let mut session = open(grant)?;
        let prefix = super::volumes::prefix(&mut session, stick);
        match Self::begin(&mut session, parent, name, marks) {
            Ok((dir, temporary, file, txn)) => {
                Ok(Incoming { session, grant, parent, dir, name, temporary, file, txn, written: 0, prefix, in_txn: 0 })
            }
            // The service has few sessions, and nothing else closes this one.
            Err(failure) => {
                let failure = explained(&mut session, failure);
                let _ = session.close();
                Err(failure)
            }
        }
    }

    /// The first transaction, with the file under its other name in it. Answers
    /// the folder, the other name, the file and the transaction.
    fn begin(session: &mut Session, parent: &str, name: &str, mut marks: u64) -> Result<(u64, Temporary, u64, u64), Failure> {
        if name.starts_with(PREFIX) {
            return Err(RESERVED);
        }
        // The folder, which the parser cannot see where a name was not typed.
        if parent.is_empty() && name == SHELLS {
            return Err(Failure::Said(SHELLS_NAME));
        }
        let temporary = Temporary::of(name).ok_or(Failure::Said("too long a name"))?;
        let dir = folder(session, 0, parent).map_err(said)?;
        // Said now, and not when all of it has come.
        match session.lookup(dir, 0, name).and_then(|file| session.stat(file, 0)) {
            Ok(stat) if stat.kind != kind::FILE => return Err(said(Error::Status(status::IS_DIR))),
            // Said before anything comes, and nothing kept is replaced.
            Ok(stat) if stat.marks & mark::NEVER_PURGE != 0 => return Err(Failure::Kept),
            // What replaces a file that keeps no versions keeps none either.
            Ok(stat) => marks |= stat.marks & mark::NO_HISTORY,
            Err(Error::Status(status::NOT_FOUND)) => {}
            Err(error) => return Err(said(error)),
        }
        let txn = session.begin().map_err(said)?;
        // Nothing has been committed yet: an opening before this one took nothing.
        session.reopened = false;
        remove_if_there(session, dir, txn, temporary.name()).map_err(said)?;
        let file = session.create(dir, txn, temporary.name(), kind::FILE, marks, false).map_err(said)?;
        Ok((dir, temporary, file, txn))
    }

    /// `NAME:` of the volume it goes to.
    pub fn prefix(&self) -> String {
        self.prefix.clone()
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.put(bytes).map_err(|failure| explained(&mut self.session, failure))
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if self.in_txn + bytes.len() as u64 > TXN_BYTES {
            self.session.commit(self.txn, false).map_err(said)?;
            #[cfg(feature = "usb-crash-test")]
            test::committed();
            self.txn = self.session.begin().map_err(said)?;
            self.in_txn = 0;
            // The commits before are not durable. A pool opened again since
            // the first may have lost some, and this transaction would go on
            // past the hole. One opened from here on takes this transaction
            // with it, so neither it nor the last, which names the file, can.
            if self.session.reopened {
                return Err(Failure::Said(unmade(Unmade::Failed, true)));
            }
        }
        self.session.write(self.file, self.txn, self.written, bytes, false).map_err(said)?;
        self.written += bytes.len() as u64;
        self.in_txn += bytes.len() as u64;
        #[cfg(feature = "usb-crash-test")]
        test::wrote(bytes);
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
                let failure = explained(&mut self.session, failure);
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
        // A service that did not answer is not asked again: that would be the
        // same wait over. What is left has the name that the next write of
        // this file removes.
        let silent = self.session.silent;
        let _ = self.session.close();
        // The service was restarted under it: what was committed is there still.
        if !silent
            && removed.is_err_and(|error| error.session_lost())
            && let Ok(mut session) = open(self.grant)
        {
            if let Ok(dir) = folder(&mut session, 0, self.parent) {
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
fn write(session: &mut Session, v: &str, path: &str, text: &str, out: &mut impl Write) -> Result<(), Failure> {
    let mut line = [0u8; LINE + 1];
    let len = text.len();
    line.get_mut(..len).ok_or(Failure::Said("too large"))?.copy_from_slice(text.as_bytes());
    line[len] = b'\n';
    let (parent, name) = split(path);
    let txn = session.begin().map_err(said)?;
    // Only an opening from here on can take this transaction.
    session.reopened = false;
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
    // The name is said, so that a slip in typing it is seen.
    write!(out, "wrote {} bytes to {v}", len + 1)?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out)?;
    Ok(())
}

/// Refuses a path that was typed with a `/` at its end, `name` in `dir`, and
/// is a file.
fn must_be_folder(session: &mut Session, dir: u64, txn: u64, name: &str) -> Result<(), Failure> {
    let found = session.lookup(dir, txn, name).map_err(said)?;
    if session.stat(found, txn).map_err(said)?.kind != kind::DIR {
        return Err(Failure::Said("that is not a folder"));
    }
    Ok(())
}

/// A transaction for a change that follows a look, so that it is made to what
/// was looked at.
fn looked(session: &mut Session) -> Result<u64, Failure> {
    let txn = session.begin().map_err(said)?;
    // Only an opening from here on can take this transaction.
    session.reopened = false;
    Ok(txn)
}

/// With `is_folder`, only a folder is removed: it is looked at and removed in
/// one transaction. Without, one request.
fn remove(session: &mut Session, v: &str, path: &str, is_folder: bool, out: &mut impl Write) -> Result<(), Failure> {
    let (parent, name) = split(path);
    let txn = if is_folder { looked(session)? } else { 0 };
    let dir = folder(session, txn, parent).map_err(said)?;
    if is_folder {
        must_be_folder(session, dir, txn, name)?;
        session.remove(dir, txn, name, false).map_err(said)?;
        session.commit(txn, true).map_err(said_of_change)?;
    } else {
        session.remove(dir, 0, name, true).map_err(said_of_change)?;
    }
    write!(out, "removed {v}")?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out)?;
    Ok(())
}

/// A folder, where there is nothing of its name: one request, which the
/// service refuses otherwise, on the disk when this says so.
fn make_folder(session: &mut Session, v: &str, path: &str, out: &mut impl Write) -> Result<(), Failure> {
    let (parent, name) = split(path);
    if name.starts_with(PREFIX) {
        return Err(RESERVED);
    }
    let bad = Failure::Said("not a name for a folder");
    let dir = folder(session, 0, parent).map_err(|error| if error == Error::Status(status::BAD_NAME) { bad } else { said(error) })?;
    session
        .create(dir, 0, name, kind::DIR, 0, true)
        .map_err(|error| if error == Error::Status(status::BAD_NAME) { bad } else { said_of_change(error) })?;
    write!(out, "made the folder {v}")?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out)?;
    Ok(())
}

/// What `rename` says of a refusal: the names may be a folder's.
fn said_of_names(error: Error, otherwise: fn(Error) -> Failure) -> Failure {
    match error {
        Error::Status(status::BAD_NAME) => Failure::Said("not a name for a file or folder"),
        error => otherwise(error),
    }
}

/// Whether `name` in `dir` is a folder, for what is then said of it. Nothing
/// is changed after this look.
fn is_a_folder(session: &mut Session, dir: u64, name: &str) -> bool {
    session.lookup(dir, 0, name).and_then(|found| session.stat(found, 0)).is_ok_and(|stat| stat.kind == kind::DIR)
}

/// One request, so the name is the old one or the new one. The service looks
/// for the new name and takes it in the same request, and replaces nothing.
/// With `is_folder`, a `/` ended the old path: the look at it and the request
/// are one transaction.
fn rename(session: &mut Session, v: &str, from: &str, is_folder: bool, to: Destination<'_>, out: &mut impl Write) -> Result<(), Failure> {
    // The parser lets the shell's folder's name through, for a file of it.
    if from == SHELLS && is_dir(session, from).map_err(said)? {
        return Err(Failure::Said(SHELLS_NAME));
    }
    let (parent, name) = split(from);
    let (to_parent, to_name) = to.place(from);
    if to_name.starts_with(PREFIX) {
        return Err(RESERVED);
    }
    if in_shells(to_parent, to_name) {
        return Err(Failure::Said(SHELLS_NAME));
    }
    let txn = if is_folder { looked(session)? } else { 0 };
    let dir = folder(session, txn, parent).map_err(|error| said_of_names(error, said))?;
    let to_dir = folder(session, txn, to_parent).map_err(|error| said_of_names(error, said))?;
    if is_folder {
        must_be_folder(session, dir, txn, name)?;
    }
    if let Err(error) = session.rename(dir, name, to_dir, to_name, txn, !is_folder) {
        return Err(match error {
            // The one thing the service finds invalid in a request made like this.
            Error::Status(status::INVALID) => Failure::Said("a folder cannot be moved into itself"),
            Error::Status(status::EXISTS) if !to.into && (parent, name) != (to_parent, to_name) && is_a_folder(session, to_dir, to_name) => {
                Failure::Said("there is a folder of that name; to move into it, end it with /")
            }
            error => said_of_names(error, if is_folder { said } else { said_of_change }),
        });
    }
    if is_folder {
        session.commit(txn, true).map_err(said_of_change)?;
    }
    write!(out, "renamed {v}")?;
    print_bytes(out, from.as_bytes(), false)?;
    write!(out, " to {v}")?;
    if !to_parent.is_empty() {
        print_bytes(out, to_parent.as_bytes(), false)?;
        out.write_str("/")?;
    }
    print_bytes(out, to_name.as_bytes(), false)?;
    writeln!(out)?;
    Ok(())
}

/// The largest program file the shell reads. It is held in the shell's memory,
/// while the program's own budget is taken from the same.
pub const PROGRAM_MOST: u64 = 8 << 20;
/// The most bytes of a program's libraries, all together.
pub const LIBRARY_MOST: u64 = 4 << 20;
/// The most bytes of the files `--read` hands over, all together.
pub const HANDED_MOST: u64 = 4 << 20;

/// A program file, read whole into a memory object of the shell's own that is
/// mapped at `at`: no change to the file reaches a program that runs, and
/// what is read goes back as soon as the capability is deleted.
pub struct ProgramFile {
    /// To be deleted when the program has been started.
    pub memory: u64,
    pub bytes: usize,
    /// The SHA-256 of a library, once somebody has asked: hashed once a
    /// start (`super::library::digest`).
    pub digest: core::cell::OnceCell<[u8; 32]>,
}

/// A memory object for a program file of `bytes` bytes, mapped at `at`: the
/// capability and its bytes.
pub fn held(bytes: usize, at: Spot) -> Result<(u64, &'static mut [u8]), Failure> {
    held_with(bytes, at, 0)
}

/// What a program file has before its bytes, so that the same object can be handed over as a file (`start::kind::FILE`): its length, 8
/// bytes. A file read as a program has it; a library does not.
pub const HEADER: usize = 8;

/// As [`held`], with `header` bytes before the file's (0, or [`HEADER`], in which the length is written): the object's first bytes are
/// those, and what is given back is the file's part.
pub fn held_with(bytes: usize, at: Spot, header: usize) -> Result<(u64, &'static mut [u8]), Failure> {
    let no_room = |_| Failure::Said("no room to read it");
    // A read is never given more than its spot holds, whatever limit its caller took: a mapping past its spot ends the shell.
    if header.checked_add(bytes).is_none_or(|all| all > at.size()) {
        return Err(Failure::Said("too large to read here"));
    }
    let memory = user::allocate((header + bytes).div_ceil(4096)).map_err(no_room)?;
    if let Err(error) = user::map(memory, at.at(header + bytes)) {
        let _ = user::delete(memory);
        return Err(no_room(error));
    }
    // SAFETY: the object, of at least `header + bytes` bytes, was just mapped writable
    // at `at`, where nothing else of this program's is, and nothing but what
    // fills it touches it until it is given out; the shell reads one program
    // at a time, and deletes the capability before the next.
    let into = unsafe {
        if header == HEADER {
            (at.here() as *mut u64).write((bytes as u64).to_le());
        }
        core::slice::from_raw_parts_mut((at.here() + header) as *mut u8, bytes)
    };
    Ok((memory, into))
}

/// What a failure of the file service of a stick that is read from says when the stick is gone or failed: the service's own words ("the file
/// system failed", "restarted") are about the pool.
const STICK_GONE: &str = "the stick was pulled out or failed: nothing was copied; plug it in again and copy again";

fn said_of_source(error: Error, stick: bool) -> Failure {
    // Asked of the error, not of its words: `said` gives "the file system failed" for every status it has no words for.
    if stick && (error.session_lost() || matches!(error, Error::Status(status::FAILED))) {
        return Failure::Said(STICK_GONE);
    }
    said(error)
}

/// Copies the file at `from` of the file service behind `source` to `to` on the one behind `grant`, whole, or what was there stays. They
/// are one service for a copy within the pool, and two for a copy from a Pearl stick (`source` is its grant, `grant` the pool's): the
/// rules that keep a file from being its own copy are for one service alone.
pub fn copy(from: &str, to: Destination<'_>, source: u64, grant: u64, to_stick: bool, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    let one_service = source == grant;
    // Which of the two services is a Pearl stick's (never both): a failure of it is said as the stick's.
    let from_stick = !one_service && !to_stick;
    // The destination's name is asked for before the source is opened: a failure of it leaves nothing open.
    let pool = if one_service { None } else { Some(prefix_of(grant, to_stick)?) };
    let mut source_session = open(source).map_err(|failure| if from_stick { stick_failure(failure) } else { failure })?;
    let v_from = super::volumes::prefix(&mut source_session, from_stick);
    let mut source = source_session;
    let v = pool.unwrap_or_else(|| v_from.clone());
    // Who a failure is said for: the source until the first thing is asked of the destination.
    let mut on_source = true;
    let done = (|| {
        let file = source.lookup(ROOT_HANDLE, 0, from).map_err(|error| said_of_source(error, from_stick))?;
        let stat = source.stat(file, 0).map_err(|error| said_of_source(error, from_stick))?;
        if stat.kind != kind::FILE {
            return Err(Failure::Said("that is not a file"));
        }
        let (folder, name) = to.place(from);
        let (parent, own) = split(from);
        if one_service && (folder, name) == (parent, own) {
            return Err(Failure::Said("that is the file itself"));
        }
        // It would be taken away to make room for what is copied.
        if one_service && folder == parent && own.strip_prefix(PREFIX) == Some(name) {
            return Err(RESERVED);
        }
        // Asking what the pool is and looking the file up took calls: nothing
        // is made after a Ctrl-C.
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted"));
        }
        on_source = false;
        let mut incoming = match Incoming::start_on(folder, name, grant, stat.marks & mark::NO_HISTORY, to_stick) {
            Err(Failure::Kept) => return Err(say_kept(out, &v, folder, name)),
            started => started?,
        };
        // Not on the stack, which is small.
        let mut piece = vec![0; COPY_PIECE];
        let mut offset = 0;
        let mut said_at = user::clock();
        while offset < stat.size {
            let failed = if wait_until(interrupt, 0, 0).is_ok() {
                Failure::Said("interrupted")
            } else {
                on_source = true;
                match source.read(file, 0, offset, &mut piece) {
                    Ok(0) => Failure::Said("the file is shorter than it said"),
                    Ok(got) => match { on_source = false; incoming.write(&piece[..got]) } {
                        Ok(()) => {
                            offset += got as u64;
                            if offset < stat.size && user::clock().saturating_sub(said_at) >= PROGRESS_NS {
                                said_at = user::clock();
                                if let Err(error) = writeln!(out, "  {} of {} KiB", offset >> 10, stat.size >> 10) {
                                    incoming.abandon();
                                    return Err(error.into());
                                }
                            }
                            continue;
                        }
                        Err(failure) => failure,
                    },
                    Err(error) => said_of_source(error, from_stick),
                }
            };
            incoming.abandon();
            return Err(failed);
        }
        incoming.finish()?;
        write!(out, "copied {offset} bytes from {v_from}")?;
        print_bytes(out, from.as_bytes(), false)?;
        write!(out, " to {v}")?;
        if !folder.is_empty() {
            print_bytes(out, folder.as_bytes(), false)?;
            out.write_str("/")?;
        }
        print_bytes(out, name.as_bytes(), false)?;
        writeln!(out)?;
        Ok(())
    })();
    let _ = source.close();
    done.map_err(|failure| {
        // What the destination said, when it is a stick's service, is the stick's.
        let failure = if to_stick && !on_source { stick_failure(failure) } else { failure };
        super::stick::said_on(out, if on_source { &v_from } else { &v }, failure)
    })
}

/// The pool, whose files are saved to a stick, read a piece at a time.
#[cfg(feature = "stick-save")]
pub struct Source {
    session: Session,
    /// What the pool is called, for messages.
    pub pool: String,
}

/// A file as it was found: the same one if its size is, and the commit of the
/// pool that last changed it. Within one commit only its size tells.
#[cfg(feature = "stick-save")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Found {
    pub size: u64,
    changed: u64,
}

#[cfg(feature = "stick-save")]
impl Source {
    pub fn open(grant: u64) -> Result<Source, Failure> {
        let mut session = open(grant)?;
        let pool = super::volumes::prefix(&mut session, false);
        Ok(Source { session, pool })
    }

    /// The file at `path`, held until [`Source::release`].
    pub fn hold(&mut self, path: &str) -> Result<(u64, Found), Failure> {
        let file = self.session.lookup(ROOT_HANDLE, 0, path).map_err(said)?;
        let found = self.look(file);
        if found.is_err() {
            self.release(file);
        }
        found.map(|found| (file, found))
    }

    /// What the file is now.
    pub fn look(&mut self, file: u64) -> Result<Found, Failure> {
        let stat = self.session.stat(file, 0).map_err(said)?;
        if stat.kind != kind::FILE {
            return Err(Failure::Said("that is not a file"));
        }
        Ok(Found { size: stat.size, changed: stat.changed })
    }

    pub fn release(&mut self, file: u64) {
        let _ = self.session.release(file);
    }

    /// The bytes from `offset`, as many as `into` holds; short only as an error.
    pub fn read(&mut self, file: u64, offset: u64, into: &mut [u8]) -> Result<(), Failure> {
        let mut got = 0;
        while got < into.len() {
            match self.session.read(file, 0, offset + got as u64, &mut into[got..]).map_err(said)? {
                0 => return Err(Failure::Said("the file is shorter than it said")),
                more => got += more,
            }
        }
        Ok(())
    }

    pub fn close(self) {
        let _ = self.session.close();
    }
}

/// Reads the file at `path` of the grant `grant`. Ctrl-C is heard between the
/// pieces. It only reads.
pub fn read_program(path: &str, grant: u64, interrupt: u64, at: Spot) -> Result<ProgramFile, Failure> {
    let mut session = open(grant)?;
    // A program has the length before it, which makes the object a file to hand over: the program is `HEADER` bytes into the spot.
    let read = take_program(&mut session, path.trim_matches('/'), interrupt, at, &PROGRAM, PROGRAM_MOST, HEADER);
    let _ = session.close();
    read
}

/// What is said of a file read to be handed over whole as `--input`: an empty one is allowed.
pub(super) const INPUT: Words = Words { not_a_file: "that is not a file", empty: "", large: "too large an input: 4 MiB at most" };

/// Reads the file at `path`, of at most `most` bytes (an empty one too), for `--input`: with the length before it, as a program's file
/// is, so that the object can be handed over as a file.
pub fn read_input(path: &str, grant: u64, interrupt: u64, at: Spot, most: u64) -> Result<ProgramFile, Failure> {
    let mut session = open(grant)?;
    let read = take_program(&mut session, path.trim_matches('/'), interrupt, at, &INPUT, most, HEADER);
    let _ = session.close();
    read
}

/// Reads the file at `path`, a shared library of at most `most` bytes, as
/// [`read_program`] reads a program.
pub fn read_library(
    path: &str,
    grant: u64,
    interrupt: u64,
    at: Spot,
    most: u64,
    words: &Words,
) -> Result<ProgramFile, Failure> {
    let mut session = open(grant)?;
    let read = take_program(&mut session, path.trim_matches('/'), interrupt, at, words, most, 0);
    let _ = session.close();
    read
}

/// What is said of a file that is to be run, or to be a library, and cannot.
pub(super) struct Words {
    pub not_a_file: &'static str,
    pub empty: &'static str,
    pub large: &'static str,
}

pub(super) const PROGRAM: Words = Words {
    not_a_file: "that is not a file",
    empty: "not a program: the file is empty",
    large: "too large a program: 8 MiB at most",
};

/// Of one of the system's, which nobody typed.
pub(super) const SHIPPED_LIBRARY: Words = Words {
    not_a_file: "that is not a file",
    empty: "the file is empty",
    large: "larger than the room for libraries: 4 MiB at most, all together",
};

/// The three things said of a file that cannot be a program (`PROGRAM`), for those who tell a bad file from a failing disk.
pub(super) const PROGRAM_WORDS: [&str; 3] = [PROGRAM.not_a_file, PROGRAM.empty, PROGRAM.large];

pub(super) const LIBRARY: Words = Words {
    not_a_file: "--lib takes a file",
    empty: "--lib takes a shared library: the file is empty",
    large: "too much for --lib: 4 MiB at most, all libraries together",
};

/// Of a file `library` is given.
pub(super) const ADDED: Words = Words {
    not_a_file: "that is not a file",
    empty: "not a shared library: the file is empty",
    large: "too large a library: 4 MiB at most",
};

/// Of one the list hands a program.
pub(super) const LISTED: Words = Words {
    not_a_file: "that is not a file",
    empty: "the file is empty",
    large: "too much for the libraries: 4 MiB at most, all together",
};

/// A derived grant of the folders and files at `paths`, each to be read or,
/// where it says so, written too, in their order, storing `mebibytes` at most
/// (`docs/filesystem-service.md` 3.1): the capability a program opens its
/// session with, and the grant's number, for [`ungrant`].
pub fn grant(paths: &[(alloc::string::String, bool)], mebibytes: u64, grant: u64) -> Result<(u64, u64), Failure> {
    let mut session = open(grant)?;
    let made = (|| {
        let mut roots = alloc::vec::Vec::new();
        for (path, write) in paths {
            let handle = folder(&mut session, 0, path).map_err(said)?;
            roots.push((handle, if *write { WRITING } else { READING }));
        }
        session.derive(&roots, mebibytes).map_err(said)
    })();
    let _ = session.close();
    made
}

/// What a file made at `path` of the pool would meet, before anything is made: `Ok(true)` if a file is there that it would replace,
/// `Ok(false)` if none is, and otherwise why not: a name that may not be made, a folder missing or at the name, a file that is kept. With
/// `blocks` of 4 KiB not 0, also that the pool has that many free.
pub fn target(grant: u64, path: &str, blocks: u64) -> Result<bool, Failure> {
    let (parent, name) = split(path);
    if name.starts_with(PREFIX) {
        return Err(RESERVED);
    }
    // The shell's own folder, whatever way the path was spelt: this looks at the resolved one, here and at the write.
    if in_shells(parent, name) {
        return Err(Failure::Said(SHELLS_NAME));
    }
    Temporary::of(name).ok_or(Failure::Said("too long a name"))?;
    let mut session = open(grant)?;
    let found = (|| {
        let dir = folder(&mut session, 0, parent).map_err(said)?;
        let there = match session.lookup(dir, 0, name).and_then(|file| session.stat(file, 0)) {
            Ok(stat) if stat.kind != kind::FILE => return Err(said(Error::Status(status::IS_DIR))),
            Ok(stat) if stat.marks & mark::NEVER_PURGE != 0 => return Err(Failure::Kept),
            Ok(_) => true,
            Err(Error::Status(status::NOT_FOUND)) => false,
            Err(error) => return Err(said(error)),
        };
        if blocks != 0 && session.info().map_err(said)?[2] < blocks {
            return Err(Failure::Said("the pool has less room than the output may take"));
        }
        Ok(there)
    })();
    let _ = session.close();
    found
}

/// The blocks of 4 KiB that are free on the pool.
pub fn free_blocks(grant: u64) -> Result<u64, Failure> {
    let mut session = open(grant)?;
    let info = session.info().map_err(said);
    let _ = session.close();
    Ok(info?[2])
}

/// How long the shell waits for the file service over what an ended program
/// left: past it, the files stay, and the grant is taken away later.
const SWEEP_NS: u64 = 1_000_000_000;

/// Removes the files that a program held open under a hidden name and noted
/// (`nacre_posix::notes`), through `capability`, the program's own grant: so
/// nothing goes that the program could not have removed itself. `page` is the
/// program's to write, and `writable` says which folders of the grant were
/// handed over to be written.
pub fn sweep(capability: u64, page: &[u8], writable: &[bool]) {
    let noted = nacre_posix::notes::read(page, writable);
    if noted.is_empty() {
        return;
    }
    // The session the program left open makes way for this one.
    let Ok(mut session) = Session::open_by(capability, user::clock() + SWEEP_NS) else { return };
    for note in noted {
        // The handle of the n-th folder of a grant is n + 1.
        let root = note.root as u64 + 1;
        let Ok(found) = session.lookup(root, 0, note.path) else { continue };
        let file = session.stat(found, 0).is_ok_and(|stat| stat.kind == kind::FILE);
        let _ = session.release(found);
        if !file {
            continue;
        }
        let parent = match note.folder {
            "" => Ok(root),
            folder => session.lookup(root, 0, folder),
        };
        let Ok(parent) = parent else { continue };
        let _ = session.remove(parent, 0, note.name, false);
        if parent != root {
            let _ = session.release(parent);
        }
    }
    let _ = session.close();
}

/// Takes the derived grant of `number` away, and any session of it. `false`
/// if that could not be asked for now: all places of the service are taken, or
/// its driver is being replaced.
pub fn ungrant(number: u64, grant: u64) -> bool {
    let Ok(mut session) = Session::open_by(grant, user::clock() + SWEEP_NS) else { return false };
    // One that the service does not know is gone already.
    let gone = matches!(session.underive(number), Ok(()) | Err(Error::Status(status::NOT_FOUND)));
    let _ = session.close();
    gone
}

/// Read, look up and list: what `--read` gives below a folder, or of a file.
/// The file service's rights (`nacre_fs::Rights`).
pub const READING: u64 = 0b1_1001;
/// And write, append, create and remove: what `--write` gives. No history, no
/// mapping, no grant and no administration.
pub const WRITING: u64 = user::files::proto::GIVEN as u64;

pub const TOO_MUCH: &str = "too much for --read: 4 MiB at most, all files together";

/// The object `--read` hands over for a file of a stick, of `bytes` bytes, which `fill`
/// reads: its length, 8 bytes, and then them.
pub fn handed(bytes: usize, at: Spot, fill: impl FnOnce(&mut [u8]) -> Result<(), Failure>) -> Result<ProgramFile, Failure> {
    const HEADER: usize = 8;
    let no_room = |_| Failure::Said("no room to read it");
    let memory = user::allocate((HEADER + bytes).div_ceil(4096)).map_err(no_room)?;
    let through = match user::derive(memory, user::rights::READ | user::rights::WRITE, 0) {
        Ok(through) => through,
        Err(error) => {
            let _ = user::delete(memory);
            return Err(no_room(error));
        }
    };
    let filled = user::map(through, at.at(HEADER + bytes)).map_err(no_room).and_then(|()| {
        // SAFETY: the object, of at least this many bytes, was just mapped
        // writable at `at`, where nothing else of this program's is.
        let into = unsafe { core::slice::from_raw_parts_mut(at.here() as *mut u8, HEADER + bytes) };
        into[..HEADER].copy_from_slice(&(bytes as u64).to_le_bytes());
        fill(&mut into[HEADER..])
    });
    // The mapping goes with the capability it was made through.
    let _ = user::delete(through);
    match filled {
        Ok(()) => Ok(ProgramFile { memory, bytes, digest: Default::default() }),
        Err(failure) => {
            let _ = user::delete(memory);
            Err(failure)
        }
    }
}

/// Reads the whole of `file` into `into`, which has its size. Ctrl-C is heard
/// between the pieces.
fn fill(session: &mut Session, file: u64, interrupt: u64, into: &mut [u8]) -> Result<(), Failure> {
    let mut got = 0;
    while got < into.len() {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted"));
        }
        match session.read(file, 0, got as u64, &mut into[got..]) {
            Ok(0) => return Err(Failure::Said("the file is shorter than it said")),
            Ok(more) => got += more,
            Err(error) => return Err(said(error)),
        }
    }
    Ok(())
}

fn take_program(
    session: &mut Session,
    path: &str,
    interrupt: u64,
    at: Spot,
    words: &Words,
    most: u64,
    header: usize,
) -> Result<ProgramFile, Failure> {
    let file = session.lookup(ROOT_HANDLE, 0, path).map_err(said)?;
    let stat = session.stat(file, 0).map_err(said)?;
    if stat.kind != kind::FILE {
        return Err(Failure::Said(words.not_a_file));
    }
    if stat.size == 0 && !words.empty.is_empty() {
        return Err(Failure::Said(words.empty));
    }
    // The limit is the caller's, but never more than the spot has room for (after the header): the size is refused before anything is
    // mapped.
    let most = most.min(at.size().saturating_sub(header) as u64);
    if stat.size > most {
        return Err(Failure::Said(words.large));
    }
    let bytes = stat.size as usize;
    let (memory, into) = held_with(bytes, at, header)?;
    if let Err(failure) = fill(session, file, interrupt, into) {
        let _ = user::delete(memory);
        return Err(failure);
    }
    Ok(ProgramFile { memory, bytes, digest: Default::default() })
}
