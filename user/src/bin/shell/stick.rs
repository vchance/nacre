//! The shell's commands on a USB stick (`docs/design-one-kernel.md` 3.3):
//! `stick [folder]` and `copy <file on the stick> <file>`. Each opens a session
//! with `usbread`, does one thing and closes.
//! What a stick says is hostile: names are printed with `print_bytes`.
//!
//! A command that did not get to its end, refused or interrupted, leaves its
//! session without `CLOSE`: the buffer is taken back as it is dropped, and the
//! next `OPEN` takes the session's place.

use alloc::vec;
use core::fmt::Write;

use console::shell::{Destination, Failure, Short, print_bytes, print_listed, split_path, typeable};
use user::stick::{Error, Failed, Seen, Session, Status, typed};
use user::{clock, wait_until};

use super::storage::Incoming;

/// The most names one command prints.
const SHOWN: usize = 500;
/// How often a copy says how far it is.
const PROGRESS_NS: u64 = 2_000_000_000;
/// Bytes of the stick's file taken at a time.
const PIECE: usize = 32 << 10;

/// What an error comes to for who typed the command.
fn said(error: Error) -> Failure {
    Failure::Said(error.say())
}

/// A session on the stick through `endpoint`; a stick that was not put away
/// cleanly is said.
fn open(endpoint: u64, out: &mut impl Write) -> Result<Session, Failure> {
    let session = user::stick::open(endpoint).map_err(|error| match error {
        // Twice gone: nobody will ever receive there.
        Error::Call(Failed::Gone) => Failure::Said("USB is off"),
        error => said(error),
    })?;
    if !session.clean() {
        writeln!(out, "the stick was not put away cleanly")?;
    }
    Ok(session)
}

/// The path `typed` stands for.
fn named(path: &str) -> Result<alloc::string::String, Failure> {
    typed(path).ok_or(said(Error::Status(Status::BadName)))
}

/// Copies the file `from` of the stick to `to` of the grant `files`: a file,
/// which takes its place whole or not at all, as a fetched one does
/// (`super::storage::Incoming`). Ctrl-C is heard between the calls.
pub fn copy(
    from: &str,
    to: Destination<'_>,
    endpoint: u64,
    files: u64,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let source = named(from)?;
    // Into a folder, the file keeps the name it was asked for by: not one that
    // could then not be typed, to read the file or to remove it.
    if to.into && !typeable(split_path(&source).1) {
        return Err(Failure::Said("that name cannot be typed here; give one: copy <on stick> <folder>/<name>"));
    }
    let mut session = open(endpoint, out)?;
    // Nothing is made on the disk before the stick's file is found.
    let size = session.file(source.as_bytes()).map_err(said)?;
    let (folder, name) = to.place(&source);
    let mut incoming = Incoming::start_in(folder, name, files)?;
    if let Err(failure) = take(&mut session, size, &mut incoming, interrupt, out) {
        incoming.abandon();
        return Err(failure);
    }
    incoming.finish()?;
    write!(out, "copied {size} bytes")?;
    if to.into {
        // Where it went, as the name was not typed.
        let name = split_path(&source).1;
        out.write_str(" to ")?;
        if !to.path.is_empty() {
            print_bytes(out, to.path.as_bytes(), false)?;
            out.write_str("/")?;
        }
        print_bytes(out, name.as_bytes(), false)?;
    }
    writeln!(out)?;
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
) -> Result<(), Failure> {
    // Not on the stack, which is small.
    let mut piece = vec![0; PIECE];
    let mut offset = 0;
    let mut said_at = clock();
    while offset < size {
        if wait_until(interrupt, 0, 0).is_ok() {
            return Err(Failure::Said("interrupted"));
        }
        let got = session.read(offset, &mut piece).map_err(said)?;
        // The client gives none before the end as an error; this is the rule
        // the file's name depends on, so it is said here too.
        if got == 0 {
            return Err(Failure::Said("the stick gave less than the file's size"));
        }
        incoming.write(&piece[..got])?;
        offset += got as u32;
        if offset < size && clock().saturating_sub(said_at) >= PROGRESS_NS {
            said_at = clock();
            writeln!(out, "  {} of {} KiB", offset >> 10, size >> 10)?;
        }
    }
    if incoming.written != u64::from(size) {
        return Err(Failure::Said("what was read is not the file's size"));
    }
    Ok(())
}

/// Lists `folder` of the stick through `endpoint`. `interrupt` is signalled
/// when Ctrl-C or the attention key is pressed.
pub fn run(folder: &str, endpoint: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    let stop = || wait_until(interrupt, 0, 0).is_ok();
    let mut session = open(endpoint, out)?;
    // What a path typed after this listing begins with.
    let before = folder.len();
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
