//! The shell's commands on a volume that is a USB stick
//! (`docs/design-one-kernel.md` 3.3, `docs/design-volumes.md` 7): `files`,
//! `show` and `copy` from it. Each is handed the session that was asked what
//! the stick is, does one thing and closes.
//! What a stick says is hostile: names are printed with `print_bytes`.
//!
//! A command that did not get to its end, refused or interrupted, leaves its
//! session without `CLOSE`: the buffer is taken back as it is dropped, and the
//! next `OPEN` takes the session's place.

use alloc::vec;
use core::fmt::Write;

use console::shell::{At, Destination, ERROR, Failure, PLAIN, Short, print_bytes, print_listed, split_path, typeable};
use user::stick::{Error, Seen, Session, Status, typed};
use user::mapping::Spot;
use user::{clock, wait_until};

use super::storage::{Incoming, PROGRAM_MOST, ProgramFile, TOO_MUCH, handed, held_with};

/// The most names one command prints.
const SHOWN: usize = 500;
/// How often a copy says how far it is.
pub const PROGRESS_NS: u64 = 2_000_000_000;
/// Bytes of a file that is copied, or of a stick's that is shown, at a time.
pub const PIECE: usize = 32 << 10;

/// What an error comes to for who typed the command.
fn said(error: Error) -> Failure {
    Failure::Said(error.say())
}

/// A stick that was not put away cleanly is said.
fn say_unclean(session: &Session, out: &mut impl Write) -> Result<(), Failure> {
    if !session.clean() {
        writeln!(out, "the stick was not put away cleanly")?;
    }
    Ok(())
}

/// What went wrong with something on the volume `prefix` (`NAME:`) names,
/// said with it (`docs/design-volumes.md` 7).
pub fn said_on(out: &mut impl Write, prefix: &str, failure: Failure) -> Failure {
    match failure {
        Failure::Said(why) if !prefix.is_empty() => match writeln!(out, "{ERROR}{prefix} {why}{PLAIN}") {
            Ok(()) => Failure::Reported,
            Err(_) => Failure::Print,
        },
        failure => failure,
    }
}

/// The path `typed` stands for.
fn named(path: &str) -> Result<alloc::string::String, Failure> {
    typed(path).ok_or(said(Error::Status(Status::BadName)))
}

/// Copies the file `from` of the stick called `called` to `to` of the grant
/// `files`: a file, which takes its place whole or not at all, as a fetched one
/// does (`super::storage::Incoming`). Ctrl-C is heard between the calls.
pub fn copy(
    mut session: Session,
    called: &str,
    from: At<'_>,
    to: Destination<'_>,
    files: u64,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), Failure> {
    say_unclean(&session, out)?;
    let stick = alloc::format!("{called}:");
    let source = named(from.path).map_err(|failure| said_on(out, &stick, failure))?;
    // Into a folder, the file keeps the name it was asked for by: not one that
    // could then not be typed, to read the file or to remove it.
    if to.into && !typeable(split_path(&source).1) {
        return Err(Failure::Said("that name cannot be typed here; give one: copy NAME:<file> <folder>/<name>"));
    }
    // Nothing is made on the disk before the stick's file is found.
    let size = session.file(source.as_bytes()).map_err(|error| said_on(out, &stick, said(error)))?;
    let pool = super::storage::prefix(files)?;
    let (folder, name) = to.place(&source);
    if wait_until(interrupt, 0, 0).is_ok() {
        return Err(Failure::Said("interrupted"));
    }
    let mut incoming = match Incoming::start_in(folder, name, files) {
        Err(Failure::Kept) => return Err(super::storage::say_kept(out, &pool, folder, name)),
        started => started.map_err(|failure| said_on(out, &pool, failure))?,
    };
    if let Err((failure, on_stick)) = take(&mut session, size, &mut incoming, interrupt, out) {
        incoming.abandon();
        return Err(said_on(out, if on_stick { &stick } else { &pool }, failure));
    }
    incoming.finish().map_err(|failure| said_on(out, &pool, failure))?;
    // Both ends are said, as a name may not have been typed.
    write!(out, "copied {size} bytes from {stick}")?;
    print_bytes(out, from.path.as_bytes(), false)?;
    write!(out, " to {pool}")?;
    if !folder.is_empty() {
        print_bytes(out, folder.as_bytes(), false)?;
        out.write_str("/")?;
    }
    print_bytes(out, name.as_bytes(), false)?;
    writeln!(out)?;
    let _ = session.close();
    Ok(())
}

/// The program file at `path` of the stick, read whole as one of the pool is
/// (`super::storage::read_program`).
pub fn read_program(session: Session, path: &str, interrupt: u64, at: Spot, out: &mut impl Write) -> Result<ProgramFile, Failure> {
    read_whole(session, path, interrupt, at, &super::storage::PROGRAM, PROGRAM_MOST, super::storage::HEADER, out)
}

/// As [`read_program`] reads a program: a shared library of at most `most`
/// bytes.
pub fn read_library(
    session: Session,
    path: &str,
    interrupt: u64,
    at: Spot,
    most: u64,
    words: &super::storage::Words,
    out: &mut impl Write,
) -> Result<ProgramFile, Failure> {
    read_whole(session, path, interrupt, at, words, most, 0, out)
}

fn read_whole(
    mut session: Session,
    path: &str,
    interrupt: u64,
    at: Spot,
    words: &super::storage::Words,
    most: u64,
    header: usize,
    out: &mut impl Write,
) -> Result<ProgramFile, Failure> {
    say_unclean(&session, out)?;
    let size = session.file(named(path)?.as_bytes()).map_err(said)?;
    if size == 0 {
        return Err(Failure::Said(words.empty));
    }
    if u64::from(size) > most {
        return Err(Failure::Said(words.large));
    }
    let bytes = size as usize;
    let (memory, into) = held_with(bytes, at, header)?;
    let mut got = 0;
    while got < bytes {
        let failure = if wait_until(interrupt, 0, 0).is_ok() {
            Failure::Said("interrupted")
        } else {
            match session.read(got as u32, &mut into[got..]) {
                Ok(0) => Failure::Said("the stick gave less than the file's size"),
                Ok(more) => {
                    got += more;
                    continue;
                }
                Err(error) => said(error),
            }
        };
        let _ = user::delete(memory);
        return Err(failure);
    }
    let _ = session.close();
    Ok(ProgramFile { memory, bytes, digest: Default::default() })
}

/// The file at `path` of the stick as `--read` hands it over
/// (`super::storage::handed`), of at most `most` bytes.
pub fn read_handed(mut session: Session, path: &str, interrupt: u64, at: Spot, most: u64, out: &mut impl Write) -> Result<ProgramFile, Failure> {
    say_unclean(&session, out)?;
    let size = session.file(named(path)?.as_bytes()).map_err(said)?;
    if u64::from(size) > most {
        return Err(Failure::Said(TOO_MUCH));
    }
    let file = handed(size as usize, at, |into| {
        let mut got = 0;
        while got < into.len() {
            if wait_until(interrupt, 0, 0).is_ok() {
                return Err(Failure::Said("interrupted"));
            }
            match session.read(got as u32, &mut into[got..]).map_err(said)? {
                0 => return Err(Failure::Said("the stick gave less than the file's size")),
                more => got += more,
            }
        }
        Ok(())
    })?;
    let _ = session.close();
    Ok(file)
}

/// Whether `path` of the stick is a folder; `false` also for nothing there,
/// which reading it as a file says.
pub fn is_folder(session: &mut Session, path: &str) -> Result<bool, Failure> {
    match session.list(named(path)?.as_bytes(), 0) {
        Ok(_) => Ok(true),
        Err(Error::Status(Status::NotFound)) => Ok(false),
        Err(error) => Err(said(error)),
    }
}

/// The most folders of one grant.
pub const FOLDERS: usize = user::stick::ROOTS;

/// Whether `path` is the whole stick.
pub fn is_root(path: &str) -> bool {
    named(path).is_ok_and(|path| path.trim_matches('/').is_empty())
}

/// Grants the folders at `paths` of the stick the session is on, under
/// `number`. On a failure the grant may be there all the same.
pub fn grant(mut session: Session, paths: &[&str], number: u64) -> Result<(), Failure> {
    let paths = paths.iter().map(|path| named(path)).collect::<Result<alloc::vec::Vec<_>, _>>()?;
    let paths = paths.iter().map(|path| path.as_bytes()).collect::<alloc::vec::Vec<_>>();
    session.grant(&paths, number).map_err(said)?;
    let _ = session.close();
    Ok(())
}

/// Prints the file at `path` of the stick.
pub fn show(mut session: Session, path: &str, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    say_unclean(&session, out)?;
    let size = session.file(named(path)?.as_bytes()).map_err(said)?;
    let mut piece = vec![0; PIECE];
    let (mut offset, mut ended) = (0, true);
    while offset < size {
        let got = session.read(offset, &mut piece).map_err(said)?;
        if got == 0 {
            return Err(Failure::Said("the stick gave less than the file's size"));
        }
        // Short enough that Ctrl-C is heard while a long file goes by.
        for part in piece[..got].chunks(64) {
            if wait_until(interrupt, 0, 0).is_ok() {
                writeln!(out)?;
                return Err(Failure::Said("interrupted"));
            }
            print_bytes(out, part, true)?;
        }
        ended = piece[got - 1] == b'\n';
        offset += got as u32;
    }
    if !ended {
        writeln!(out)?;
    }
    let _ = session.close();
    Ok(())
}

/// All `size` bytes of the open file into `incoming`; an error if any of them
/// did not come.
fn take(
    session: &mut Session,
    size: u32,
    incoming: &mut Incoming<'_>,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), (Failure, bool)> {
    // Not on the stack, which is small.
    let mut piece = vec![0; PIECE];
    let mut offset = 0;
    let mut said_at = clock();
    while offset < size {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err((Failure::Said("interrupted"), true));
        }
        let got = session.read(offset, &mut piece).map_err(|error| (said(error), true))?;
        // The client gives none before the end as an error; this is the rule
        // the file's name depends on, so it is said here too.
        if got == 0 {
            return Err((Failure::Said("the stick gave less than the file's size"), true));
        }
        incoming.write(&piece[..got]).map_err(|failure| (failure, false))?;
        offset += got as u32;
        if offset < size && clock().saturating_sub(said_at) >= PROGRESS_NS {
            said_at = clock();
            writeln!(out, "  {} of {} KiB", offset >> 10, size >> 10).map_err(|error| (error.into(), true))?;
        }
    }
    if incoming.written != u64::from(size) {
        return Err((Failure::Said("what was read is not the file's size"), true));
    }
    Ok(())
}

/// Lists `folder` of the stick called `called`. `interrupt` is signalled
/// when Ctrl-C or the attention key is pressed.
pub fn list(mut session: Session, called: &str, folder: &str, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    let stop = || wait_until(interrupt, 0, 0).is_ok();
    say_unclean(&session, out)?;
    // What a path typed after this listing begins with.
    let before = called.len() + 1 + folder.len();
    let folder = named(folder)?;
    let (mut from, mut shown) = (0, 0);
    let mut seen = Seen::default();
    loop {
        if stop() {
            return Err(Failure::Said("interrupted"));
        }
        let (entries, next) = session.list(folder.as_bytes(), from).map_err(said)?;
        for entry in &entries {
            if stop() {
                return Err(Failure::Said("interrupted"));
            }
            if shown == SHOWN {
                writeln!(out, "the list is cut here, after {SHOWN} names")?;
                let _ = session.close();
                return Ok(());
            }
            let like = seen.take(entry);
            let asks = match (like.taken, entry.findable) {
                (true, _) => Short::Taken,
                (false, true) => Short::Asks,
                (false, false) => Short::Untypable,
            };
            let long = entry.long_name();
            print_listed(out, entry.name(), long, entry.folder, entry.size, like.unsure, asks, before)?;
            shown += 1;
        }
        match next {
            Some(next) => from = next,
            None => break,
        }
    }
    if shown == 0 {
        writeln!(out, "nothing there")?;
    }
    let _ = session.close();
    Ok(())
}

/// How long the shell waits for `usbread` and `usbput` to change places: a
/// little longer than the root task takes to give it up.
#[cfg(feature = "stick-save")]
pub const SWITCH_NS: u64 = 75_000_000_000;
/// After this the root task has heard that `usbread` makes way: "no stick" is
/// then said of this save, and not of the time before it.
#[cfg(feature = "stick-save")]
const HEARD_NS: u64 = 5_000_000_000;

/// How long a save waits that comes too soon after others: a little longer than
/// the minute it is told.
#[cfg(feature = "stick-save")]
const SOON_NS: u64 = 65_000_000_000;

/// Waits a moment before the stick is asked again: `false` once it is `until`,
/// or after a Ctrl-C.
#[cfg(feature = "stick-save")]
pub fn pause(interrupt: u64, until: u64) -> bool {
    let now = clock();
    wait_until(interrupt, 0, now.saturating_add(200_000_000)).is_err() && now < until
}

/// The marker's name is said here and in `help`, where a person learns what
/// the stick needs.
#[cfg(feature = "stick-save")]
const UNMARKED: &str = "no file is saved to this stick: it has no NACRE.RPT. On another computer make an empty file \
    of that name in its top folder, then try again";

/// The files of one save: each its path in the pool, and its name on the stick.
#[cfg(feature = "stick-save")]
pub type Files<'a> = [(&'a str, alloc::string::String)];

/// How far a save came.
#[cfg(feature = "stick-save")]
#[derive(Default)]
struct Progress {
    /// The stick's reader has made way.
    switched: bool,
    /// So many of the files are on the stick, flushed and read back.
    copied: usize,
    /// The next one may be there or not, which was said.
    unsure: bool,
}

/// Says why the pool's file `path` is not copied.
#[cfg(feature = "stick-save")]
fn said_of(out: &mut impl Write, pool: &str, path: &str, failure: Failure) -> Failure {
    let Failure::Said(why) = failure else {
        return failure;
    };
    let said = write!(out, "{ERROR}{pool}")
        .and_then(|()| print_bytes(out, path.as_bytes(), false))
        .and_then(|()| writeln!(out, ": {why}{PLAIN}"));
    if said.is_ok() { Failure::Reported } else { Failure::Print }
}

/// Saves the pool's `files` to the top folder of the stick called `called`, each
/// as a new file, one after another (`docs/design-stick-write.md`). **"copied"
/// is said only of a file that was flushed and read back.** The first failure
/// ends it; of several files it is then said which are on the stick and which
/// are not. Returns also whether the stick's reader has made way, so that it
/// comes back with another number.
#[cfg(feature = "stick-save")]
pub fn save(
    session: Session,
    called: &str,
    files: &Files<'_>,
    grant: u64,
    interrupt: u64,
    out: &mut impl Write,
) -> (Result<(), Failure>, bool) {
    let stick = alloc::format!("{called}:");
    // Everything that can be said without a change of readers.
    if !session.marked() {
        return (Err(said_on(out, &stick, Failure::Said(UNMARKED))), false);
    }
    if !session.clean() {
        return (Err(said_on(out, &stick, said(Error::Status(Status::NeedsCheck)))), false);
    }
    let mut source = match super::storage::Source::open(grant) {
        Ok(source) => source,
        Err(failure) => return (Err(failure), false),
    };
    let mut progress = Progress::default();
    let mut done = send(session, &stick, &mut source, files, &mut progress, interrupt, out);
    source.close();
    if files.len() > 1
        && let Err(failure) = done
    {
        let failure = said_on(out, &stick, failure);
        let left = progress.copied + usize::from(progress.unsure);
        let named = names(out, "copied to", &stick, &files[..progress.copied]);
        done = Err(match named.and_then(|()| names(out, "not copied to", &stick, &files[left..])) {
            Ok(()) => failure,
            Err(_) => Failure::Print,
        });
    }
    (done, progress.switched)
}

/// `what` was done with these files, by their names on the stick.
#[cfg(feature = "stick-save")]
fn names(out: &mut impl Write, what: &str, stick: &str, files: &Files<'_>) -> core::fmt::Result {
    if files.is_empty() {
        return Ok(());
    }
    write!(out, "{what} {stick}")?;
    for (_, name) in files {
        write!(out, " {name}")?;
    }
    writeln!(out)
}

#[cfg(feature = "stick-save")]
fn send(
    mut session: Session,
    stick: &str,
    source: &mut super::storage::Source,
    files: &Files<'_>,
    progress: &mut Progress,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), Failure> {
    use super::waiting::{What, for_answer};
    use user::stick::{MAX_SAVE, NotSaved, Saving};

    const NOTHING: Failure = Failure::Said("interrupted; nothing was written to the stick");
    let pool = source.pool.clone();
    // All of them are looked at before the stick is switched.
    let mut founds = vec![];
    let mut list = vec![];
    for (path, name) in files {
        let (file, found) = source.hold(path).map_err(|failure| said_of(out, &pool, path, failure))?;
        source.release(file);
        let Some(size) = u32::try_from(found.size).ok().filter(|&size| size as usize <= MAX_SAVE) else {
            return Err(said_of(out, &pool, path, said(Error::Status(Status::TooLong))));
        };
        founds.push(found);
        list.push((name.as_str(), size));
    }
    if wait_until(interrupt, 0, 0).is_ok() {
        return Err(NOTHING);
    }
    // A stick can be saved to twice in a minute. The next save waits here, with
    // the reader where it is.
    let mut soon = None;
    let facts = loop {
        match for_answer(What::Stick, || session.save()) {
            Ok(facts) => break facts,
            Err((Error::Status(Status::TooOften), minutes)) => {
                if minutes == 1 && soon.is_none() {
                    writeln!(out, "{stick} was just saved to: waiting up to a minute before it is again; Ctrl-C stops")?;
                }
                let until = *soon.get_or_insert(clock().saturating_add(SOON_NS));
                if minutes == 1 && pause(interrupt, until) {
                    continue;
                }
                // `pause` has taken the Ctrl-C: before its time it ends for nothing else.
                if minutes == 1 && clock() < until {
                    return Err(NOTHING);
                }
                let s = if minutes == 1 { "" } else { "s" };
                writeln!(out, "{ERROR}{stick} too many saves in a short time: try again in {minutes} minute{s}{PLAIN}")?;
                return Err(Failure::Reported);
            }
            Err((Error::Status(Status::NotMarked), _)) => return Err(said_on(out, stick, Failure::Said(UNMARKED))),
            Err((error, _)) => return Err(said_on(out, stick, said(error))),
        }
    };
    progress.switched = true;
    // `usbread` loses its copy of the buffer before there is another.
    drop(session);
    // Its own endpoint and memory: the reader has neither.
    let link = user::stick::link(user::stick::wiring::SHELL_SAVE)
        .map_err(|_| Failure::Said("no memory to send the file with; nothing was written to the stick"))?;
    let began = clock();
    let until = began.saturating_add(SWITCH_NS);
    let (mut stopped, mut heard) = (false, false);
    let begun = for_answer(What::Switch, || {
        Saving::begin(link, &list, &facts, &mut |why| {
            // `usbread` answers first and tells the root task then. Once that
            // has heard, "no stick" is said of a stick that is gone.
            heard |= why == Error::Status(Status::Switching) || clock().saturating_sub(began) > HEARD_NS;
            if heard && why == Error::Status(Status::NoStick) {
                return false;
            }
            let on = pause(interrupt, until);
            stopped = !on && clock() < until;
            on
        })
    });
    let mut saving = match begun {
        Ok(saving) => saving,
        Err(_) if stopped => return Err(NOTHING),
        Err((error, which)) => {
            let of = which.map_or(alloc::string::String::from(stick), |at| alloc::format!("{stick}{}:", list[at].0));
            return Err(said_on(out, &of, said(error)));
        }
    };
    for (at, ((path, name), found)) in files.iter().zip(&founds).enumerate() {
        let sent = send_one(&mut saving, stick, source, path, found, interrupt, out);
        match sent {
            Ok(()) => {}
            // `usbput` ended the save itself, or it is ended here.
            Err((failure, over)) => {
                if !over {
                    saving.quit();
                }
                return Err(match failure {
                    Failure::Said(_) if at == 0 => NOTHING,
                    Failure::Said(why) => said_on(out, stick, Failure::Said(why)),
                    failure => failure,
                });
            }
        }
        if at == 0 {
            writeln!(out, "writing to {stick} leave the stick in")?;
        }
        match for_answer(What::Stick, || saving.commit()) {
            Ok(()) => {}
            Err(NotSaved::No(error)) => return Err(said_on(out, stick, said(error))),
            Err(NotSaved::Unsure(error)) => {
                progress.unsure = true;
                writeln!(out, "{ERROR}{stick} NOT CONFIRMED: {name} may be there or not: {}", error.say())?;
                writeln!(out, "look at the stick on another computer before it is used again{PLAIN}")?;
                return Err(Failure::Reported);
            }
        }
        progress.copied += 1;
        write!(out, "copied {} bytes from {pool}", found.size)?;
        print_bytes(out, path.as_bytes(), false)?;
        writeln!(out, " to {stick}{name}")?;
        // "copied" is not yet the word to pull the stick at.
        let left = files.len() - progress.copied;
        if left > 0 {
            writeln!(out, "{stick} {left} more to write: leave the stick in")?;
        }
    }
    Ok(())
}

/// Sends the pool's file at `path`, which was `found` before the save began and
/// is to be the same still. Nothing of it is written yet. An error is said,
/// but for a Ctrl-C, and comes with whether `usbput` has ended the save.
#[cfg(feature = "stick-save")]
fn send_one(
    saving: &mut user::stick::Saving<user::stick::Shared>,
    stick: &str,
    source: &mut super::storage::Source,
    path: &str,
    found: &super::storage::Found,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), (Failure, bool)> {
    const CHANGED: Failure = Failure::Said("it was changed after the copy had begun");
    let pool = source.pool.clone();
    let (file, now) = source.hold(path).map_err(|failure| (said_of(out, &pool, path, failure), false))?;
    // Not on the stack, which is small.
    let mut piece = vec![0; PIECE];
    let mut offset = 0;
    let mut sent = if now == *found { Ok(()) } else { Err((said_of(out, &pool, path, CHANGED), false)) };
    while sent.is_ok() && offset < found.size {
        let bytes = piece.len().min((found.size - offset) as usize);
        let piece = &mut piece[..bytes];
        sent = if wait_until(interrupt, 0, 0).is_ok() {
            Err((Failure::Said("interrupted"), false))
        } else if let Err(failure) = source.read(file, offset, piece) {
            Err((said_of(out, &pool, path, failure), false))
        } else {
            saving.put(piece).map_err(|error| (said_on(out, stick, said(error)), true))
        };
        offset += bytes as u64;
    }
    // What was read is of one state of the file, or nothing is written.
    if sent.is_ok() {
        sent = match source.look(file) {
            Ok(now) if now == *found => Ok(()),
            Ok(_) => Err((said_of(out, &pool, path, CHANGED), false)),
            Err(failure) => Err((said_of(out, &pool, path, failure), false)),
        };
    }
    if sent.is_ok() && wait_until(interrupt, 0, 0).is_ok() {
        sent = Err((Failure::Said("interrupted"), false));
    }
    source.release(file);
    sent
}
