//! What files held before: `versions`, `show` of a version, `restore` and
//! `info` (`docs/design-shell-files.md` 5).
//!
//! A version is what a path named in a kept commit, and its number is that of
//! the commit, so it never comes to mean something else. A path is walked down
//! from the top folder of the commit, as it is today: what is below
//! [`SHELLS`](console::shell::SHELLS) now or was then is reached by no path
//! that does not begin with it, and such a path the parser refuses.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec;
use core::fmt::Write;

use console::date::Stamp;
use console::shell::{Failure, print_bytes, split_path as split};
use nacre_fs::format::TimeKind;
use user::files::proto::{self, Past, ROOT_HANDLE, kind, mark, status};
use user::files::{Error, Session};

use super::{Incoming, PREFIX, SHELLS, said, said_of_change};

const NO_VERSION: &str = "that version is not kept any more";
/// A folder that was removed has no names to list, and its files are not gone.
const IN_A_REMOVED_FOLDER: &str = "the files of a removed folder are kept but not listed: `folder` it again, then `restore <folder>/<name>`";
const NOT_THEN: &str = "there was no such file in that version";

/// Entries of one `PAST`.
const PAGE: usize = (proto::PAST_BATCH + 1) * proto::PAST_BYTES;

/// A run of kept commits in which a path named the same.
struct Version {
    entry: Past,
    /// What it names now.
    current: bool,
}

/// Asks for what was saved to be in a commit, so that it has its number. A
/// volume that takes no writes, or has no room for one, is looked at as it is:
/// answers whether it could be.
fn settle(session: &mut Session) -> Result<bool, Failure> {
    match session.sync() {
        Ok(_) => Ok(true),
        Err(Error::Status(status::READ_ONLY | status::NO_SPACE)) => Ok(false),
        Err(error) => Err(said_of_change(error)),
    }
}

const UNSAVED: &str = "the volume takes no writes now: changes not yet saved are not in the list";

/// Calls `each` with every version of `path`, the newest first, what it names
/// now among them. The service looks at a bounded number of commits at a time,
/// and Ctrl-C is heard in between.
fn versions_of(
    session: &mut Session,
    path: &str,
    stop: &mut dyn FnMut() -> bool,
    each: &mut dyn FnMut(&Version) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut page = vec![0; PAGE];
    let mut before = 0;
    let mut held: Option<Version> = None;
    loop {
        if stop() {
            return Err(Failure::Said("interrupted"));
        }
        let (bytes, next) = session.past(ROOT_HANDLE, before, path, &mut page).map_err(said)?;
        let mut rest = &page[..bytes];
        while let Some((entry, after)) = Past::first(rest) {
            rest = after;
            match held.as_mut().filter(|held| held.entry.same(&entry)) {
                Some(held) => held.entry = entry,
                None => {
                    if let Some(done) = held.replace(Version { entry, current: entry.commit == 0 }) {
                        each(&done)?;
                    }
                }
            }
        }
        if next == 0 {
            break;
        }
        if before != 0 && next >= before {
            return Err(Failure::Said("the file system's answer makes no sense"));
        }
        before = next;
    }
    match held {
        Some(last) => each(&last),
        None => Ok(()),
    }
}

/// When the version took its form: exactly, where the commit that holds it is
/// the one it was made in.
fn when(out: &mut (impl Write + ?Sized), entry: &Past) -> core::fmt::Result {
    match u64::try_from(entry.wall) {
        Ok(wall) if entry.commit == entry.changed => write!(out, "saved {}{}", Stamp(wall), mark_of(entry.clock)),
        Ok(wall) => write!(out, "there by {}{}", Stamp(wall), mark_of(entry.clock)),
        Err(_) => out.write_str("time not known"),
    }
}

/// What follows a time whose clock, as the commit's note says it (`TimeKind`), may have been wrong.
fn mark_of(clock: u8) -> &'static str {
    match TimeKind::of_number(clock).doubtful() {
        true => " (?)",
        false => "",
    }
}

/// Whether [`when`] prints a mark for this entry.
fn marked(entry: &Past) -> bool {
    entry.wall >= 0 && TimeKind::of_number(entry.clock).doubtful()
}

/// Under a list with a marked time.
const DOUBT: &str = "(?) by a clock that was not confirmed: it may be wrong";

fn line(out: &mut (impl Write + ?Sized), version: &Version) -> core::fmt::Result {
    let entry = &version.entry;
    match version.current {
        true => out.write_str("  now   ")?,
        false => write!(out, "  {:<6}", entry.commit)?,
    }
    match u64::from(entry.kind) {
        kind::DIR => out.write_str("  a folder")?,
        _ => write!(out, "  {} bytes", entry.size)?,
    }
    // What it names now may not be in a kept commit yet.
    if entry.commit != 0 {
        out.write_str("  ")?;
        when(out, entry)?;
    }
    writeln!(out)
}

pub fn versions(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    // So that what was just saved has its number.
    if !settle(session)? {
        writeln!(out, "{UNSAVED}")?;
    }
    let folder = match path.is_empty() {
        true => Some(ROOT_HANDLE),
        false => match session.lookup(ROOT_HANDLE, 0, path).and_then(|found| Ok((found, session.stat(found, 0)?))) {
            Ok((found, stat)) => (stat.kind == kind::DIR).then_some(found),
            Err(Error::Status(status::NOT_FOUND | status::NOT_DIR)) => None,
            Err(error) => return Err(said(error)),
        },
    };
    if let Some(folder) = folder {
        return gone(session, folder, path, stop, out);
    }
    let (mut any, mut now, mut folder, mut doubt) = (false, false, false, false);
    versions_of(session, path, stop, &mut |version| {
        if !any {
            out.write_str("versions of ")?;
            print_bytes(out, path.as_bytes(), false)?;
            writeln!(out)?;
        }
        if !any && !version.current {
            writeln!(out, "  it is not there now")?;
        }
        any = true;
        now |= version.current;
        folder |= u64::from(version.entry.kind) == kind::DIR;
        doubt |= version.entry.commit != 0 && marked(&version.entry);
        line(out, version).map_err(Failure::from)
    })?;
    if !any {
        return Err(Failure::Said("no such file, now or in any kept version"));
    }
    if folder && !now {
        writeln!(out, "{IN_A_REMOVED_FOLDER}")?;
    }
    if doubt {
        writeln!(out, "{DOUBT}")?;
    }
    Ok(())
}

/// The most gone names one `versions` keeps, so as to say each once: the
/// shell's memory is small and the history is not.
const GONE_MOST: usize = 4096;

/// The names that were in the folder and are not.
fn gone(session: &mut Session, folder: u64, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    let mut page = vec![0; proto::BUFFER];
    let (mut cursor, mut after) = (0, String::new());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let (mut folders, mut doubt) = (false, false);
    loop {
        if stop() {
            return Err(Failure::Said("interrupted"));
        }
        let (bytes, next) = session.gone(folder, cursor, after.as_bytes(), &mut page).map_err(said)?;
        let mut rest = &page[..bytes];
        let mut last = "";
        while let Some(((commit, size, what, name, wall, clock), more)) = proto::gone(rest) {
            rest = more;
            let Ok(name) = core::str::from_utf8(name) else { continue };
            last = name;
            // A file that was on its way in, and the shell's own.
            if commit == 0 || name.starts_with(PREFIX) || path.is_empty() && name == SHELLS || seen.contains(name) {
                continue;
            }
            if seen.len() == GONE_MOST {
                writeln!(out, "and more: only the first {GONE_MOST} names found are listed")?;
                if folders {
                    writeln!(out, "{IN_A_REMOVED_FOLDER}")?;
                }
                if doubt {
                    writeln!(out, "{DOUBT}")?;
                }
                return Ok(());
            }
            if seen.is_empty() {
                writeln!(out, "no longer there; `versions <name>` lists what a name held")?;
            }
            seen.insert(name.into());
            out.write_str("  ")?;
            print_bytes(out, name.as_bytes(), false)?;
            match u64::from(what) {
                kind::DIR => {
                    folders = true;
                    write!(out, "/  a folder, last in {commit}")?;
                }
                _ => write!(out, "  {size} bytes, last in {commit}")?,
            }
            // When the newest kept commit that has the name was made.
            if wall != 0 {
                write!(out, ", there by {}{}", Stamp(wall), mark_of(clock))?;
                doubt |= TimeKind::of_number(clock).doubtful();
            }
            writeln!(out)?;
        }
        if next == 0 {
            break;
        }
        after = if next & proto::GONE_CUT == 0 { String::new() } else { last.into() };
        cursor = next;
    }
    if folders {
        writeln!(out, "{IN_A_REMOVED_FOLDER}")?;
    }
    if seen.is_empty() {
        writeln!(out, "no name has gone from there in the kept versions")?;
    }
    if doubt {
        writeln!(out, "{DOUBT}")?;
    }
    Ok(())
}

/// The file at `path` as the commit `number` has it.
pub fn then(session: &mut Session, number: u64, path: &str) -> Result<u64, Failure> {
    let top = session.open_at(ROOT_HANDLE, number).map_err(|error| match error {
        Error::Status(status::NOT_FOUND) => Failure::Said(NO_VERSION),
        error => said(error),
    })?;
    let file = session.lookup(top, 0, path).map_err(|error| match error {
        Error::Status(status::NOT_FOUND | status::NOT_DIR) => Failure::Said(NOT_THEN),
        error => said(error),
    })?;
    if session.stat(file, 0).map_err(said)?.kind != kind::FILE {
        return Err(Failure::Said("that is not a file"));
    }
    Ok(file)
}

/// The number of the newest version of a file that is not there now.
fn newest(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool) -> Result<u64, Failure> {
    settle(session)?;
    match session.lookup(ROOT_HANDLE, 0, path) {
        Ok(_) => return Err(Failure::Said("it is there: say which version, as `versions` lists them")),
        Err(Error::Status(status::NOT_FOUND | status::NOT_DIR)) => {}
        Err(error) => return Err(said(error)),
    }
    let mut page = vec![0; PAGE];
    let mut before = 0;
    loop {
        if stop() {
            return Err(Failure::Said("interrupted"));
        }
        let (bytes, next) = session.past(ROOT_HANDLE, before, path, &mut page).map_err(said)?;
        if let Some((entry, _)) = Past::first(&page[..bytes]) {
            return Ok(entry.commit);
        }
        if next == 0 || before != 0 && next >= before {
            return Err(Failure::Said("no kept version of it"));
        }
        before = next;
    }
}

/// Brings a version back as what the file holds now: written beside it and put
/// in its place by one durable transaction, as `copy` does, so a power cut
/// leaves the old or the new. What it replaces stays among the versions.
#[allow(clippy::too_many_arguments)]
pub fn restore(
    session: &mut Session,
    path: &str,
    number: Option<u64>,
    v: &str,
    grant: u64,
    stick: bool,
    stop: &mut dyn FnMut() -> bool,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let number = match number {
        Some(number) => number,
        None => newest(session, path, stop)?,
    };
    let file = then(session, number, path)?;
    let size = session.stat(file, 0).map_err(said)?.size;
    let (parent, name) = split(path);
    let mut incoming = Incoming::start_on(parent, name, grant, 0, stick)?;
    // Not on the stack, which is small.
    let mut piece = vec![0; super::COPY_PIECE];
    let mut offset = 0;
    while offset < size {
        let failed = if stop() {
            Failure::Said("interrupted")
        } else {
            match session.read(file, 0, offset, &mut piece) {
                Ok(0) => Failure::Said("the file is shorter than it said"),
                Ok(got) => match incoming.write(&piece[..got]) {
                    Ok(()) => {
                        offset += got as u64;
                        continue;
                    }
                    Err(failure) => failure,
                },
                Err(error) => said(error),
            }
        };
        incoming.abandon();
        return Err(failed);
    }
    incoming.finish()?;
    write!(out, "restored {v}")?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out, " as it was in {number}, {offset} bytes")?;
    Ok(())
}

pub fn info(session: &mut Session, path: &str, stop: &mut dyn FnMut() -> bool, out: &mut impl Write) -> Result<(), Failure> {
    if !settle(session)? {
        writeln!(out, "{UNSAVED}")?;
    }
    let file = session.lookup(ROOT_HANDLE, 0, path).map_err(said)?;
    let stat = session.stat(file, 0).map_err(said)?;
    print_bytes(out, path.as_bytes(), false)?;
    writeln!(out)?;
    if stat.kind == kind::DIR {
        writeln!(out, "  a folder")?;
        return Ok(());
    }
    writeln!(out, "  {} bytes", stat.size)?;
    if stat.marks & mark::NEVER_PURGE != 0 {
        writeln!(out, "  kept: not removed or replaced, and every version held, until `keep off`")?;
    }
    if stat.marks & mark::NO_HISTORY != 0 {
        writeln!(out, "  marked to keep no versions")?;
        return Ok(());
    }
    let mut earlier = 0u64;
    let mut oldest = None;
    let mut now = None;
    versions_of(session, path, stop, &mut |version| {
        if version.current {
            now = Some(version.entry);
        } else {
            earlier += 1;
            oldest = Some(version.entry);
        }
        Ok(())
    })?;
    let mut doubt = false;
    for (what, entry) in [("this version", now), ("the oldest kept", oldest)] {
        if let Some(entry) = entry.filter(|entry| entry.commit != 0) {
            write!(out, "  {what}: ")?;
            when(out, &entry)?;
            writeln!(out)?;
            doubt |= marked(&entry);
        }
    }
    writeln!(out, "  earlier versions kept: {earlier}")?;
    if doubt {
        writeln!(out, "{DOUBT}")?;
    }
    Ok(())
}
