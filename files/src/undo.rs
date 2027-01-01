//! What a run changed, and putting it back (`docs/design-run-undo.md` 3
//! and 4): the walk over two commits and the steps of the undo. The shell
//! drives it over its session, and the tests over the service itself.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::changes::{self, Filter, IN_TXN, ONLY, Side};
use crate::proto::{BUFFER, DURABLE, ROOT_HANDLE, kind, mark, op, status};

/// The most renames, moves and objects moved in that are held: past it a run
/// is listed and not undone.
pub const MOVES_MOST: usize = 1024;
/// The most bytes of folders' paths that are held while they wait to be
/// looked at, or to be removed.
pub const HELD_MOST: usize = 256 << 10;
/// What a held path takes beside its bytes.
const HELD_EACH: usize = 64;
/// The start of the names on their way in: neither listed nor undone.
pub const HIDDEN: &str = ".nacre-";
/// The names a ring of files passes through, inside one transaction.
const PASSING: &str = ".nacre-undo-";
/// The shell's own folder, where a file is written before it takes its
/// place: nothing half written is ever in a folder of the person's, whenever
/// the machine stops.
pub const SHELF: &str = ".nacre";
/// The start of the names there. What is left of a stopped undo is removed by
/// the next.
pub const SHELVED: &str = "undo-";
/// No status of the service's: the caller's link uses it for a request that got no answer.
pub const UNANSWERED: u32 = u32::MAX;

/// What an `OPEN_AT` of an earlier state that failed comes to: the state is gone, unless nothing was heard.
fn unopened(status: u32) -> Failed {
    if status == UNANSWERED { Failed::Status(status) } else { Failed::Dropped }
}
/// Blocks kept free beside what is to be written back.
const ROOM_SPARE: u64 = 512;

/// One session of the file service.
pub trait Link {
    /// One request. Of an answer that carries bytes, `length` is the word
    /// that says how many: they are left in `out`. `Err`: the status.
    fn call(&mut self, label: u32, words: [u64; 4], input: &[u8], length: Option<usize>, out: &mut Vec<u8>) -> Result<[u64; 4], u32>;
    /// Whether the person asked to stop.
    fn stop(&mut self) -> bool;
    /// The most bytes of folders' paths to hold.
    fn room(&self) -> usize {
        HELD_MOST
    }
}

/// Why nothing more could be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    /// A commit of the run is not kept any more.
    Dropped,
    /// The pool was opened again: the numbers may name other commits.
    Reopened,
    /// A handed folder is not the one at its name that it was.
    FolderMoved,
    /// More renames and moves than are held.
    TooManyMoves,
    /// More folders than are held.
    TooManyFolders,
    /// No room to write what is to be brought back.
    NoRoom,
    /// Who else wrote is not known.
    Unknown,
    /// A file has the name of the shell's folder, [`SHELF`].
    NoShelf,
    /// The person asked to stop.
    Stopped,
    /// The service answered this.
    Status(u32),
}

/// A handed path that was to be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// The folder, from the top of the volume; of a handed file, the folder
    /// it is in.
    pub folder: String,
    /// The name of a handed file.
    pub file: Option<String>,
}

/// A run as the shell remembers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    /// The commit before it.
    pub before: u64,
    /// The commit after it.
    pub after: u64,
    /// The generation both numbers are of.
    pub generation: u64,
    /// What it was handed to write.
    pub roots: Vec<Root>,
    /// What others changed meanwhile; `None` where that is not known.
    pub others: Option<Box<Filter>>,
}

/// What happened to one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// The same object with another content.
    Changed,
    /// Another, new, file at the name of one that is gone.
    Replaced,
    /// Renamed or moved.
    Renamed,
    /// Gone.
    Removed,
    /// New.
    Made,
    /// Moved to the handed folders from elsewhere.
    MovedIn,
}

/// Why a change is left as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Something else may have made it.
    Others,
    /// Changed since the run ended.
    ChangedSince,
    /// Its place is taken.
    Taken,
    /// A file that is kept.
    Kept,
    /// A file that keeps no versions.
    NoHistory,
    /// Too large to remove or replace in one transaction.
    TooLarge,
    /// A folder that holds other things.
    NotEmpty,
    /// It came from outside what was handed over.
    MovedIn,
    /// Not removed, because something could not be brought back.
    NotBroughtBack,
}

/// What became of one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Put back; in a plan: will be.
    Done,
    /// As before the run already.
    Already,
    /// Left as it is.
    Left(Why),
}

/// One change, and in an undo what became of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// What the run did.
    pub what: What,
    /// A folder.
    pub folder: bool,
    /// The path before, or, of what was made or moved in, after; from the top.
    pub path: String,
    /// Where it went, of a rename.
    pub to: Option<String>,
    /// Its content changed too, of a rename.
    pub edited: bool,
    /// Something else may have made it.
    pub others: bool,
    /// Of an undo.
    pub outcome: Outcome,
}

/// A name at one side of the comparison.
#[derive(Clone, Debug)]
struct Place {
    /// The path of the name, from the top.
    path: String,
    /// The object of the folder it is in.
    folder: u64,
    side: Side,
}

/// An object made before the run that is where it was not.
#[derive(Clone, Debug)]
struct Arrival {
    to: Place,
    /// Where it was, if it was in what was handed.
    from: Option<Place>,
    /// It is where it was again (folders).
    back: bool,
}

type Arrivals = BTreeMap<u64, Arrival>;

/// What the walk finds.
enum Found {
    /// The same file at the same name, with another stamp.
    Changed(Place, Place),
    /// An object is not at its name any more; what has the name now.
    Left(Place, Option<Place>),
    /// A name holds an object made after the first commit; what had the name.
    Made(Place, Option<Place>),
}

/// A change, once what arrived is known.
enum Change {
    Changed(Place, Place),
    Replaced(Place, Place),
    Removed(Place),
    Made(Place),
}

fn is_dir(side: Side) -> bool {
    u64::from(side.kind) == kind::DIR
}

/// Whether `over`, made after the first commit, replaced the file `was`.
fn replaced(was: &Place, over: &Place, before: u64, arrivals: &Arrivals) -> bool {
    !is_dir(was.side) && !is_dir(over.side) && over.side.created > before && !arrivals.contains_key(&was.side.object)
}

/// What `found` is; nothing for what is told elsewhere: a rename, by the
/// arrivals, and the old half of a replaced file, by the new.
fn classify(found: Found, before: u64, arrivals: &Arrivals) -> Option<Change> {
    match found {
        Found::Changed(was, is) => Some(Change::Changed(was, is)),
        Found::Left(was, over) => {
            if arrivals.contains_key(&was.side.object) || over.is_some_and(|over| replaced(&was, &over, before, arrivals)) {
                return None;
            }
            Some(Change::Removed(was))
        }
        Found::Made(is, over) => Some(match over {
            Some(was) if replaced(&was, &is, before, arrivals) => Change::Replaced(was, is),
            _ => Change::Made(is),
        }),
    }
}

fn join(folder: &str, name: &str) -> String {
    match folder.is_empty() {
        true => String::from(name),
        false => format!("{folder}/{name}"),
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// `path` with the folder `from` at its start read as `to`, if it is there.
fn under(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

/// Where a path as it was in the second commit is now: under the folders that
/// were put back.
fn now_of_after(path: &str, arrivals: &Arrivals) -> String {
    arrivals
        .values()
        .filter(|arrival| arrival.back && is_dir(arrival.to.side))
        .filter_map(|arrival| {
            let from = &arrival.from.as_ref()?.path;
            under(path, &arrival.to.path, from).map(|now| (arrival.to.path.len(), now))
        })
        .max_by_key(|(length, _)| *length)
        .map_or_else(|| String::from(path), |(_, now)| now)
}

/// Where a path as it was in the first commit is now: a folder that was moved
/// and is not back takes it along.
fn now_of_before(path: &str, arrivals: &Arrivals) -> String {
    let moved = arrivals
        .values()
        .filter(|arrival| !arrival.back && is_dir(arrival.to.side))
        .filter_map(|arrival| {
            let from = &arrival.from.as_ref()?.path;
            // The folder itself is at its old name if something else is there.
            let below = under(path, from, &arrival.to.path)?;
            (path.len() > from.len()).then_some((from.len(), below))
        })
        .max_by_key(|(length, _)| *length);
    match moved {
        Some((_, after)) => now_of_after(&after, arrivals),
        None => String::from(path),
    }
}

/// One answer of `COMPARE`.
struct Page {
    folder_was: u64,
    folder_is: u64,
    entries: Vec<(String, Option<Side>, Option<Side>)>,
    last: String,
    more: bool,
}

/// What a name must hold now for a step to act on it.
#[derive(Clone, Copy)]
enum Expect {
    Nothing,
    /// This file, with this stamp.
    File(Side),
}

struct Engine<'a, L: Link> {
    link: &'a mut L,
    run: &'a Run,
    out: Vec<u8>,
}

impl<L: Link> Engine<'_, L> {
    fn call(&mut self, label: u32, words: [u64; 4], input: &[u8], length: Option<usize>) -> Result<[u64; 4], u32> {
        self.link.call(label, words, input, length, &mut self.out)
    }

    fn stopped(&mut self) -> Result<(), Failed> {
        match self.link.stop() {
            true => Err(Failed::Stopped),
            false => Ok(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn page(&mut self, a: u64, b: u64, path_a: Option<&str>, path_b: Option<&str>, name: &str, flags: u64) -> Result<Page, Failed> {
        let lengths = changes::lengths(path_a, path_b, name) | flags;
        let input = [path_a.unwrap_or(""), path_b.unwrap_or(""), name].concat();
        let words = self.call(op::COMPARE, [ROOT_HANDLE, a, b, lengths], input.as_bytes(), Some(1)).map_err(|status| match status {
            // A commit that is not kept; a path that is not there is an answer.
            status::NOT_FOUND | status::DROPPED => Failed::Dropped,
            status => Failed::Status(status),
        })?;
        if words[3] != self.run.generation {
            return Err(Failed::Reopened);
        }
        let bad = Failed::Status(status::INVALID);
        let answer = changes::answer(&self.out).ok_or(bad)?;
        let mut rest = answer.entries;
        let mut entries = Vec::new();
        while let Some((entry, next)) = changes::entry(rest) {
            entries.push((String::from(core::str::from_utf8(entry.name).map_err(|_| bad)?), entry.was, entry.is));
            rest = next;
        }
        let last = String::from(core::str::from_utf8(answer.last).map_err(|_| bad)?);
        Ok(Page { folder_was: answer.folder_was, folder_is: answer.folder_is, entries, last, more: words[2] != 0 })
    }

    /// What `path` names now, read in the transaction `txn` if it is not 0.
    fn now(&mut self, path: &str, txn: u64) -> Result<Option<Side>, Failed> {
        let (folder, name) = split(path);
        let flags = if txn == 0 { ONLY } else { ONLY | IN_TXN };
        let page = self.page(self.run.before, txn, None, Some(folder), name, flags)?;
        Ok(page.entries.first().and_then(|entry| entry.2))
    }

    /// What `path` named in the commit.
    fn then(&mut self, commit: u64, path: &str) -> Result<Option<Side>, Failed> {
        let (folder, name) = split(path);
        let page = self.page(commit, 0, Some(folder), None, name, ONLY)?;
        Ok(page.entries.first().and_then(|entry| entry.1))
    }

    /// The handed folders are what they were, at their names.
    fn roots(&mut self) -> Result<(), Failed> {
        let run = self.run;
        for root in &run.roots {
            let path = Some(root.folder.as_str());
            let ran = self.page(run.before, run.after, path, path, "", 0)?;
            let now = self.page(run.before, 0, None, path, "", 0)?;
            if ran.folder_was == 0 || ran.folder_was != ran.folder_is || now.folder_is != ran.folder_is {
                return Err(Failed::FolderMoved);
            }
        }
        Ok(())
    }

    /// Calls `each` with what differs, folder by folder. Folders are paired by
    /// object, and what arrived is noted in `arrivals`.
    fn walk(&mut self, arrivals: &mut Arrivals, each: &mut dyn FnMut(&mut Self, &mut Arrivals, Found) -> Result<(), Failed>) -> Result<(), Failed> {
        let run = self.run;
        for root in &run.roots {
            let only = root.file.as_deref();
            let mut queue = VecDeque::new();
            // Folders that left their place, until it is known where they are.
            let mut left: Vec<(u64, String)> = Vec::new();
            // The bytes of what the two hold.
            let mut held = 0;
            let hold = |held: &mut usize, paths: [Option<&String>; 2], room: usize| {
                *held += paths.iter().flatten().map(|path| path.len()).sum::<usize>() + HELD_EACH;
                if *held > room { Err(Failed::TooManyFolders) } else { Ok(()) }
            };
            let of = |paths: [Option<&String>; 2]| paths.iter().flatten().map(|path| path.len()).sum::<usize>() + HELD_EACH;
            queue.push_back((Some(root.folder.clone()), Some(root.folder.clone())));
            hold(&mut held, [Some(&root.folder), Some(&root.folder)], usize::MAX)?;
            loop {
                let Some((before, after)) = queue.pop_front() else {
                    match left.iter().position(|(object, _)| arrivals.contains_key(object)) {
                        Some(at) => {
                            let (object, path) = left.swap_remove(at);
                            let to = arrivals.get(&object).map(|arrival| arrival.to.path.clone());
                            hold(&mut held, [to.as_ref(), None], self.link.room())?;
                            queue.push_back((Some(path), to));
                        }
                        None => match left.pop() {
                            Some((_, path)) => queue.push_back((Some(path), None)),
                            None => break,
                        },
                    }
                    continue;
                };
                held = held.saturating_sub(of([before.as_ref(), after.as_ref()]));
                let mut name = String::from(only.unwrap_or(""));
                loop {
                    self.stopped()?;
                    let flags = if only.is_some() { ONLY } else { 0 };
                    let page = self.page(run.before, run.after, before.as_deref(), after.as_deref(), &name, flags)?;
                    for (entry, was, is) in &page.entries {
                        if entry.starts_with(HIDDEN) {
                            continue;
                        }
                        let place = |folder: &Option<String>, object: u64, side: &Option<Side>| {
                            Some(Place { path: join(folder.as_deref()?, entry), folder: object, side: (*side)? })
                        };
                        let was = place(&before, page.folder_was, was);
                        let is = place(&after, page.folder_is, is);
                        if let (Some(was), Some(is)) = (&was, &is)
                            && was.side.object == is.side.object
                        {
                            if is_dir(was.side) {
                                hold(&mut held, [Some(&was.path), Some(&is.path)], self.link.room())?;
                                queue.push_back((Some(was.path.clone()), Some(is.path.clone())));
                            } else if was.side.changed != is.side.changed {
                                each(self, arrivals, Found::Changed(was.clone(), is.clone()))?;
                            }
                            continue;
                        }
                        if let Some(is) = &is {
                            if is.side.created <= run.before {
                                if !arrivals.contains_key(&is.side.object) {
                                    if arrivals.len() == MOVES_MOST {
                                        return Err(Failed::TooManyMoves);
                                    }
                                    arrivals.insert(is.side.object, Arrival { to: is.clone(), from: None, back: false });
                                }
                            } else {
                                if is_dir(is.side) {
                                    hold(&mut held, [Some(&is.path), None], self.link.room())?;
                                    queue.push_back((None, Some(is.path.clone())));
                                }
                                each(self, arrivals, Found::Made(is.clone(), was.clone()))?;
                            }
                        }
                        if let Some(was) = was {
                            if is_dir(was.side) {
                                hold(&mut held, [Some(&was.path), None], self.link.room())?;
                                left.push((was.side.object, was.path.clone()));
                            }
                            each(self, arrivals, Found::Left(was, is))?;
                        }
                    }
                    if !page.more {
                        break;
                    }
                    name = page.last;
                }
            }
        }
        Ok(())
    }

    /// What arrived, and from where: the walk once to see what, and once more
    /// to see from where.
    fn arrivals(&mut self) -> Result<Arrivals, Failed> {
        let mut arrivals = Arrivals::new();
        self.walk(&mut arrivals, &mut |_, _, _| Ok(()))?;
        self.walk(&mut arrivals, &mut |_, arrivals, found| {
            if let Found::Left(was, _) = found
                && let Some(arrival) = arrivals.get_mut(&was.side.object)
            {
                arrival.from = Some(was);
            }
            Ok(())
        })?;
        Ok(arrivals)
    }

    /// Calls `each` with every change, renames and what moved in last.
    fn changes(&mut self, arrivals: &mut Arrivals, each: &mut dyn FnMut(&mut Self, &mut Arrivals, Change) -> Result<(), Failed>) -> Result<(), Failed> {
        let before = self.run.before;
        self.walk(arrivals, &mut |engine, arrivals, found| match classify(found, before, arrivals) {
            Some(change) => each(engine, arrivals, change),
            None => Ok(()),
        })
    }

    fn others(&self, places: &[&Place]) -> bool {
        let Some(filter) = &self.run.others else { return false };
        places.iter().any(|place| {
            filter.may(changes::object_key(place.side.object)) || filter.may(changes::name_key(place.folder, split(&place.path).1.as_bytes()))
        })
    }

    fn line(&self, what: What, places: &[&Place], outcome: Outcome) -> Line {
        let first = places[0];
        Line {
            what,
            folder: is_dir(first.side),
            path: first.path.clone(),
            to: None,
            edited: false,
            others: self.others(places),
            outcome,
        }
    }

    fn line_of(&self, change: &Change, outcome: Outcome) -> Line {
        match change {
            Change::Changed(was, is) => self.line(What::Changed, &[was, is], outcome),
            Change::Replaced(was, is) => self.line(What::Replaced, &[was, is], outcome),
            Change::Removed(was) => self.line(What::Removed, &[was], outcome),
            Change::Made(is) => self.line(What::Made, &[is], outcome),
        }
    }

    fn arrival_line(&self, arrival: &Arrival, outcome: Outcome) -> Line {
        match &arrival.from {
            Some(from) => {
                let mut line = self.line(What::Renamed, &[from, &arrival.to], outcome);
                line.to = Some(arrival.to.path.clone());
                line.edited = !line.folder && from.side.changed != arrival.to.side.changed;
                line
            }
            None => self.line(What::MovedIn, &[&arrival.to], outcome),
        }
    }

    fn release(&mut self, handle: u64) {
        if handle != ROOT_HANDLE {
            let _ = self.call(op::RELEASE, [handle, 0, 0, 0], &[], None);
        }
    }

    fn lookup(&mut self, from: u64, path: &str) -> Result<u64, u32> {
        if path.is_empty() {
            return Ok(from);
        }
        Ok(self.call(op::LOOKUP, [from, 0, path.len() as u64, 0], path.as_bytes(), None)?[0])
    }

    fn create(&mut self, dir: u64, name: &str, what: u64, marks: u64) -> Result<u64, u32> {
        Ok(self.call(op::CREATE, [dir, 0, name.len() as u64, what | marks << 8], name.as_bytes(), None)?[0])
    }

    fn remove(&mut self, dir: u64, txn: u64, name: &str) -> Result<(), u32> {
        self.call(op::REMOVE, [dir, txn, name.len() as u64, 0], name.as_bytes(), None).map(drop)
    }

    fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str, txn: u64) -> Result<(), u32> {
        let lengths = name.len() as u64 | (new_name.len() as u64) << 32;
        let both = [name.as_bytes(), new_name.as_bytes()].concat();
        self.call(op::RENAME, [from, txn, to, lengths], &both, None).map(drop)
    }

    /// Runs `act` in a transaction of its own, on the disk when this answers.
    /// A name that changed since the transaction looked at it fails it.
    fn transaction(&mut self, act: impl FnOnce(&mut Self, u64) -> Result<Outcome, Failed>) -> Result<Outcome, Failed> {
        let txn = self.call(op::BEGIN, [0; 4], &[], None).map_err(Failed::Status)?[0];
        let done = act(self, txn).and_then(|outcome| match outcome {
            Outcome::Done => self.call(op::COMMIT | DURABLE, [txn, 0, 0, 0], &[], None).map(|_| outcome).map_err(Failed::Status),
            outcome => Ok(outcome),
        });
        if !matches!(done, Ok(Outcome::Done)) {
            let _ = self.call(op::ABORT, [txn, 0, 0, 0], &[], None);
        }
        match done {
            Err(Failed::Status(status::CONFLICT | status::ABORTED)) => Ok(Outcome::Left(Why::ChangedSince)),
            Err(Failed::Status(status::FULL | status::TOO_LARGE)) => Ok(Outcome::Left(Why::TooLarge)),
            Err(Failed::Status(status::EXISTS)) => Ok(Outcome::Left(Why::Taken)),
            Err(Failed::Status(status::NOT_EMPTY)) => Ok(Outcome::Left(Why::NotEmpty)),
            Err(Failed::Status(status::NEVER_PURGE)) => Ok(Outcome::Left(Why::Kept)),
            Err(Failed::Status(status::NO_SPACE)) => Err(Failed::NoRoom),
            done => done,
        }
    }

    /// Whether the file `now` names holds what `before` named in the first
    /// commit.
    fn same_content(&mut self, before: &str, now: &str) -> Result<bool, Failed> {
        let (Some(old), Some(new)) = (self.then(self.run.before, before)?, self.now(now, 0)?) else { return Ok(false) };
        if is_dir(old) || is_dir(new) || old.size != new.size || old.marks & mark::NO_HISTORY as u8 != 0 {
            return Ok(false);
        }
        let top = self.call(op::OPEN_AT, [ROOT_HANDLE, self.run.before, 0, 0], &[], None).map_err(unopened)?[0];
        let first = self.lookup(top, before);
        self.release(top);
        let first = first.map_err(Failed::Status)?;
        let second = match self.lookup(ROOT_HANDLE, now) {
            Ok(second) => second,
            Err(status) => {
                self.release(first);
                return Err(Failed::Status(status));
            }
        };
        let mut offset = 0;
        let same = loop {
            if offset >= old.size {
                break Ok(true);
            }
            let read = |engine: &mut Self, file| engine.call(op::READ, [file, 0, offset, BUFFER as u64], &[], Some(0)).map(|_| core::mem::take(&mut engine.out));
            match (read(self, first), read(self, second)) {
                (Ok(x), Ok(y)) if x == y && !x.is_empty() => offset += x.len() as u64,
                (Ok(_), Ok(_)) => break Ok(false),
                (Err(status), _) | (_, Err(status)) => break Err(Failed::Status(status)),
            }
        };
        self.release(first);
        self.release(second);
        same
    }

    /// Writes what `source` named in the first commit into the new file
    /// `into`.
    fn copy(&mut self, source: &str, size: u64, into: u64) -> Result<(), Failed> {
        let top = self.call(op::OPEN_AT, [ROOT_HANDLE, self.run.before, 0, 0], &[], None).map_err(unopened)?[0];
        let from = self.lookup(top, source);
        self.release(top);
        let from = from.map_err(Failed::Status)?;
        let mut offset = 0;
        let done = loop {
            if let Err(stopped) = self.stopped() {
                break Err(stopped);
            }
            if let Err(status) = self.call(op::READ, [from, 0, offset, BUFFER as u64], &[], Some(0)) {
                break Err(Failed::Status(status));
            }
            let piece = core::mem::take(&mut self.out);
            if piece.is_empty() {
                // A shortened file never takes the place of a whole one.
                break if offset == size { Ok(()) } else { Err(Failed::Status(status::FAILED)) };
            }
            if let Err(status) = self.call(op::WRITE, [into, 0, offset, piece.len() as u64], &piece, None) {
                break Err(Failed::Status(status));
            }
            offset += piece.len() as u64;
        };
        self.release(from);
        done
    }

    /// What `path` names now against what a step expects of it.
    fn holds(&mut self, path: &str, expect: Expect, txn: u64) -> Result<bool, Failed> {
        let now = self.now(path, txn)?;
        Ok(match (expect, now) {
            (Expect::Nothing, None) => true,
            (Expect::File(side), Some(now)) => now.object == side.object && now.changed == side.changed,
            _ => false,
        })
    }

    /// The folder files are written in, made if it is not there.
    fn shelf(&mut self) -> Result<u64, Failed> {
        match self.lookup(ROOT_HANDLE, SHELF) {
            Err(status::NOT_FOUND) => self.create(ROOT_HANDLE, SHELF, kind::DIR, 0).map_err(refused),
            found => found.map_err(Failed::Status),
        }
    }

    /// Removes what a stopped undo left there, unless `dry`: then only sees
    /// that the folder can be one.
    fn sweep(&mut self, dry: bool) -> Result<(), Failed> {
        let shelf = match self.lookup(ROOT_HANDLE, SHELF) {
            Err(status::NOT_FOUND) => return Ok(()),
            found => found.map_err(Failed::Status)?,
        };
        let mut after = Vec::new();
        let mut names = Vec::new();
        loop {
            let words = self.call(op::LIST, [shelf, 0, after.len() as u64, 0], &after, Some(1)).map_err(|status| {
                if status == status::NOT_DIR { Failed::NoShelf } else { Failed::Status(status) }
            })?;
            let mut rest = &self.out[..];
            while let [_, length, more @ ..] = rest {
                let Some((name, next)) = more.split_at_checked(usize::from(*length)) else { break };
                after = name.to_vec();
                if let Ok(name) = core::str::from_utf8(name)
                    && name.starts_with(SHELVED)
                {
                    names.push(String::from(name));
                }
                rest = next;
            }
            if words[2] == 0 {
                break;
            }
        }
        for name in names.into_iter().filter(|_| !dry) {
            let _ = self.remove(shelf, 0, &name);
        }
        self.release(shelf);
        Ok(())
    }

    /// Puts what `was` held in the first commit at `target`, in place of what
    /// `expect` says is there.
    fn restore(&mut self, was: &Place, target: &str, expect: Expect, dry: bool) -> Result<Outcome, Failed> {
        if was.side.marks & mark::NO_HISTORY as u8 != 0 {
            return Ok(Outcome::Left(Why::NoHistory));
        }
        let now = self.now(target, 0)?;
        if now.is_some_and(|now| now.marks & mark::NEVER_PURGE as u8 != 0) {
            return Ok(Outcome::Left(Why::Kept));
        }
        if !self.holds(target, expect, 0)? {
            return Ok(match self.same_content(&was.path, target)? {
                true => Outcome::Already,
                false => Outcome::Left(if matches!(expect, Expect::Nothing) { Why::Taken } else { Why::ChangedSince }),
            });
        }
        // What is replaced is in no commit if it keeps no versions.
        if now.is_some_and(|now| now.marks & mark::NO_HISTORY as u8 != 0) {
            return Ok(Outcome::Left(Why::NoHistory));
        }
        if dry {
            return Ok(Outcome::Done);
        }
        let (folder, name) = split(target);
        let temporary = format!("{SHELVED}{}", was.side.object);
        let dir = match self.lookup(ROOT_HANDLE, folder) {
            Ok(dir) => dir,
            Err(status::NOT_FOUND | status::NOT_DIR) => return Ok(Outcome::Left(Why::Taken)),
            Err(status) => return Err(Failed::Status(status)),
        };
        let shelf = match self.shelf() {
            Ok(shelf) => shelf,
            Err(failed) => {
                self.release(dir);
                return Err(failed);
            }
        };
        // One left by an undo that was stopped.
        let _ = self.remove(shelf, 0, &temporary);
        let done = self.create(shelf, &temporary, kind::FILE, 0).map_err(refused).and_then(|file| {
            let copied = self.copy(&was.path, was.side.size, file);
            self.release(file);
            copied?;
            self.transaction(|engine, txn| {
                if !engine.holds(target, expect, txn)? {
                    return Ok(Outcome::Left(Why::ChangedSince));
                }
                if matches!(expect, Expect::File(_)) {
                    engine.remove(dir, txn, name).map_err(Failed::Status)?;
                }
                engine.rename(shelf, &temporary, dir, name, txn).map_err(Failed::Status)?;
                Ok(Outcome::Done)
            })
        });
        if !matches!(done, Ok(Outcome::Done)) {
            let _ = self.remove(shelf, 0, &temporary);
        }
        self.release(shelf);
        self.release(dir);
        done.map_err(|failed| match failed {
            Failed::Status(status::NO_SPACE) => Failed::NoRoom,
            failed => failed,
        })
    }

    /// Removes the made file or empty folder at `path` that is `side`.
    fn unmake(&mut self, path: &str, side: Side, dry: bool) -> Result<Outcome, Failed> {
        if side.marks & mark::NEVER_PURGE as u8 != 0 {
            return Ok(Outcome::Left(Why::Kept));
        }
        // What is gone would be gone for good.
        if side.marks & mark::NO_HISTORY as u8 != 0 {
            return Ok(Outcome::Left(Why::NoHistory));
        }
        let same = move |now: Side| now.object == side.object && (is_dir(side) || now.changed == side.changed);
        match self.now(path, 0)? {
            None => return Ok(Outcome::Already),
            Some(now) if now.marks & mark::NEVER_PURGE as u8 != 0 => return Ok(Outcome::Left(Why::Kept)),
            Some(now) if !same(now) => return Ok(Outcome::Left(Why::ChangedSince)),
            Some(_) => {}
        }
        if dry {
            return Ok(Outcome::Done);
        }
        let (folder, name) = split(path);
        let dir = self.lookup(ROOT_HANDLE, folder).map_err(Failed::Status)?;
        let done = self.transaction(|engine, txn| {
            if !engine.now(path, txn)?.is_some_and(same) {
                return Ok(Outcome::Left(Why::ChangedSince));
            }
            engine.remove(dir, txn, name).map_err(Failed::Status)?;
            Ok(Outcome::Done)
        });
        self.release(dir);
        done
    }

    /// Makes the removed folder `was` again where its path is now.
    fn remake(&mut self, path: &str, dry: bool) -> Result<Outcome, Failed> {
        match self.now(path, 0)? {
            // Any folder there counts: its files go into it.
            Some(now) if is_dir(now) => return Ok(Outcome::Already),
            Some(_) => return Ok(Outcome::Left(Why::Taken)),
            None => {}
        }
        if dry {
            return Ok(Outcome::Done);
        }
        let (folder, name) = split(path);
        let dir = match self.lookup(ROOT_HANDLE, folder) {
            Ok(dir) => dir,
            Err(status::NOT_FOUND | status::NOT_DIR) => return Ok(Outcome::Left(Why::Taken)),
            Err(status) => return Err(Failed::Status(status)),
        };
        let done = self.call(op::CREATE | DURABLE, [dir, 0, name.len() as u64, kind::DIR], name.as_bytes(), None);
        self.release(dir);
        match done {
            Ok(words) => {
                self.release(words[0]);
                Ok(Outcome::Done)
            }
            Err(status::EXISTS) => Ok(Outcome::Left(Why::Taken)),
            Err(status) => Err(refused(status)),
        }
    }

    /// Whether the moved folder `arrival`, at `current`, holds only what it
    /// held when the run ended or before it.
    fn untouched(&mut self, arrival: &Arrival, current: &str) -> Result<bool, Failed> {
        let run = self.run;
        let from = arrival.from.as_ref().map_or("", |from| from.path.as_str());
        // Below it: where it was after the run, where that was before, and now.
        let mut folders = Vec::from([(arrival.to.path.clone(), Some(String::from(from)), String::from(current))]);
        let mut held = 0;
        while let Some((after, before, now)) = folders.pop() {
            let mut name = String::new();
            loop {
                self.stopped()?;
                let page = self.page(run.after, 0, Some(&after), Some(&now), &name, 0)?;
                if page.folder_is == 0 {
                    return Ok(false);
                }
                for (entry, was, is) in &page.entries {
                    if entry.starts_with(HIDDEN) {
                        continue;
                    }
                    let old = before.as_deref().map(|before| join(before, entry));
                    match (was, is) {
                        (Some(was), Some(is)) if was.object == is.object && is_dir(*was) => {
                            // Counted as it grows, which is more than is held.
                            held += after.len() + now.len() + HELD_EACH;
                            if held > self.link.room() {
                                return Err(Failed::TooManyFolders);
                            }
                            folders.push((join(&after, entry), old, join(&now, entry)));
                        }
                        // Anything else differs: it may be only what is back already.
                        _ => {
                            let first = match &old {
                                Some(old) => self.then(run.before, old)?,
                                None => None,
                            };
                            let back = match (first, is) {
                                (None, None) => true,
                                (Some(first), Some(is)) => {
                                    (first.object == is.object && first.changed == is.changed)
                                        || (is_dir(first) && is_dir(*is))
                                        || self.same_content(old.as_deref().unwrap_or(""), &join(&now, entry))?
                                }
                                _ => false,
                            };
                            if !back {
                                return Ok(false);
                            }
                        }
                    }
                }
                if !page.more {
                    break;
                }
                name = page.last;
            }
        }
        Ok(true)
    }

    /// Renames what arrived back where it was. `None`: its old name is taken by
    /// something that may yet move. `gone`: what a plan takes to have moved.
    fn move_back(&mut self, arrivals: &Arrivals, object: u64, gone: &BTreeSet<u64>, dry: bool) -> Result<Option<Outcome>, Failed> {
        let Some(arrival) = arrivals.get(&object) else { return Ok(Some(Outcome::Already)) };
        let Some(from) = &arrival.from else { return Ok(Some(Outcome::Left(Why::MovedIn))) };
        let to = &arrival.to;
        let folder = is_dir(to.side);
        let current = now_of_after(&to.path, arrivals);
        let target = old_name(&from.path, arrivals);
        if self.others(&[from, to]) {
            return Ok(Some(Outcome::Left(Why::Others)));
        }
        let is_it = |now: Side| now.object == object && (folder || now.changed == to.side.changed);
        if !self.now(&current, 0)?.is_some_and(is_it) {
            let there = self.now(&target, 0)?;
            let back = there.is_some_and(|there| there.object == object) || !folder && self.same_content(&from.path, &target)?;
            return Ok(Some(if back { Outcome::Already } else { Outcome::Left(Why::ChangedSince) }));
        }
        if folder && !self.untouched(arrival, &current)? {
            return Ok(Some(Outcome::Left(Why::ChangedSince)));
        }
        // What is in the way: a file the run made is removed with the rename.
        let mut blocker = None;
        if let Some(there) = self.now(&target, 0)?
            && !(dry && gone.contains(&there.object))
        {
            let made = !is_dir(there) && there.created > self.run.before && there.created <= self.run.after && there.changed <= self.run.after;
            let noted = self.run.others.as_ref().is_some_and(|others| others.may(changes::object_key(there.object)));
            if !made || noted || there.marks & (mark::NEVER_PURGE | mark::NO_HISTORY) as u8 != 0 {
                return Ok(None);
            }
            // Only where the run left it: one renamed here since is a
            // person's doing, which the stamp does not show.
            if !self.then(self.run.after, &after_name(&target, arrivals))?.is_some_and(|left| left.object == there.object) {
                return Ok(Some(Outcome::Left(Why::Taken)));
            }
            blocker = Some(there);
        }
        if dry {
            return Ok(Some(Outcome::Done));
        }
        let (from_parent, from_name) = split(&current);
        let (to_parent, to_name) = split(&target);
        // The folder it goes to may be one the run removed.
        if !to_parent.is_empty() && self.now(to_parent, 0)?.is_none() {
            self.ensure(to_parent)?;
        }
        let source = self.lookup(ROOT_HANDLE, from_parent).map_err(Failed::Status)?;
        let into = match self.lookup(ROOT_HANDLE, to_parent) {
            Ok(into) => into,
            Err(status::NOT_FOUND | status::NOT_DIR) => {
                self.release(source);
                return Ok(Some(Outcome::Left(Why::Taken)));
            }
            Err(status) => {
                self.release(source);
                return Err(Failed::Status(status));
            }
        };
        let done = self.transaction(|engine, txn| {
            if !engine.now(&current, txn)?.is_some_and(is_it) {
                return Ok(Outcome::Left(Why::ChangedSince));
            }
            let there = engine.now(&target, txn)?;
            if there.map(|there| (there.object, there.changed)) != blocker.map(|there| (there.object, there.changed)) {
                return Ok(Outcome::Left(Why::ChangedSince));
            }
            if blocker.is_some() {
                engine.remove(into, txn, to_name).map_err(Failed::Status)?;
            }
            engine.rename(source, from_name, into, to_name, txn).map_err(Failed::Status)?;
            Ok(Outcome::Done)
        });
        self.release(source);
        self.release(into);
        done.map(Some)
    }

    /// Makes the folders of `path` that the first commit had and that are
    /// missing.
    fn ensure(&mut self, path: &str) -> Result<(), Failed> {
        let mut start = 0;
        loop {
            let end = path[start..].find('/').map_or(path.len(), |at| start + at);
            let part = &path[..end];
            if self.now(part, 0)?.is_none() && self.then(self.run.before, part)?.is_some_and(is_dir) {
                self.remake(part, false)?;
            }
            if end == path.len() {
                return Ok(());
            }
            start = end + 1;
        }
    }

    /// What is at the old name of what arrived.
    fn occupant(&mut self, arrivals: &Arrivals, object: u64) -> Result<Option<u64>, Failed> {
        let Some(from) = arrivals.get(&object).and_then(|arrival| arrival.from.as_ref()) else { return Ok(None) };
        Ok(self.now(&old_name(&from.path, arrivals), 0)?.map(|side| side.object))
    }

    /// Files that only wait for each other's names, renamed in one change:
    /// through hidden names, so that every one stays the object it is and is
    /// at a name at every moment.
    fn exchange(&mut self, arrivals: &Arrivals, cycle: &[u64]) -> Result<Outcome, Failed> {
        let mut steps = Vec::new();
        let mut handles = Vec::new();
        let mut taken = false;
        for &object in cycle {
            let Some(arrival) = arrivals.get(&object) else { continue };
            let Some(from) = &arrival.from else { continue };
            let current = now_of_after(&arrival.to.path, arrivals);
            let target = old_name(&from.path, arrivals);
            let mut folder = |engine: &mut Self, path: &str| match engine.lookup(ROOT_HANDLE, split(path).0) {
                Ok(handle) => {
                    handles.push(handle);
                    Ok(Some(handle))
                }
                Err(status::NOT_FOUND | status::NOT_DIR) => Ok(None),
                Err(status) => Err(Failed::Status(status)),
            };
            match (folder(self, &current)?, folder(self, &target)?) {
                (Some(source), Some(into)) => steps.push((object, arrival.to.side.changed, current, target, source, into)),
                _ => taken = true,
            }
        }
        let done = match taken {
            true => Ok(Outcome::Left(Why::Taken)),
            false => self.transaction(|engine, txn| {
                for (object, changed, current, _, source, _) in &steps {
                    if !engine.now(current, txn)?.is_some_and(|now| now.object == *object && now.changed == *changed) {
                        return Ok(Outcome::Left(Why::ChangedSince));
                    }
                    let hidden = format!("{PASSING}{object}");
                    engine.rename(*source, split(current).1, *source, &hidden, txn).map_err(Failed::Status)?;
                }
                for (object, _, _, target, source, into) in &steps {
                    let hidden = format!("{PASSING}{object}");
                    engine.rename(*source, &hidden, *into, split(target).1, txn).map_err(Failed::Status)?;
                }
                Ok(Outcome::Done)
            }),
        };
        for handle in handles {
            self.release(handle);
        }
        done
    }

    /// Renames back what arrived and is a folder, or is not, in whatever order
    /// frees the old names; then what only waits for each other.
    fn moves(&mut self, arrivals: &mut Arrivals, folders: bool, dry: bool, report: &mut dyn FnMut(Line), left: &mut bool) -> Result<(), Failed> {
        let mut waiting: Vec<u64> = arrivals
            .iter()
            .filter(|(_, arrival)| is_dir(arrival.to.side) == folders)
            .map(|(&object, _)| object)
            .collect();
        // A folder before what is moved within it.
        waiting.sort_by_key(|object| arrivals[object].from.as_ref().map_or(0, |from| from.path.len()));
        // What a plan takes to have moved out of the way.
        let mut gone = BTreeSet::new();
        let mut told = |engine: &Self, arrivals: &mut Arrivals, object: u64, outcome: Outcome| {
            *left |= matches!(outcome, Outcome::Left(_));
            report(engine.arrival_line(&arrivals[&object], outcome));
            if !dry
                && matches!(outcome, Outcome::Done | Outcome::Already)
                && let Some(arrival) = arrivals.get_mut(&object)
            {
                arrival.back = true;
            }
        };
        loop {
            let mut still = Vec::new();
            let before = waiting.len();
            for object in waiting {
                self.stopped()?;
                let Some(outcome) = self.move_back(arrivals, object, &gone, dry)? else {
                    still.push(object);
                    continue;
                };
                if dry && outcome == Outcome::Done {
                    gone.insert(object);
                }
                told(self, arrivals, object, outcome);
            }
            waiting = still;
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
        // Each waits for another: a ring of files is exchanged at once. One
        // that waits for anything that does not wait itself stays.
        while let Some(&first) = waiting.first() {
            self.stopped()?;
            let mut ring = Vec::from([first]);
            let closed = loop {
                let last = ring[ring.len() - 1];
                match self.occupant(arrivals, last)? {
                    Some(there) if there == first => break true,
                    Some(there) if waiting.contains(&there) => match ring.iter().position(|&seen| seen == there) {
                        // A ring further on: what leads into it stays, and the
                        // ring has its turn.
                        Some(at) => {
                            ring.truncate(at);
                            break false;
                        }
                        None => ring.push(there),
                    },
                    // Everything up to here waits for what stays.
                    _ => break false,
                }
            };
            let outcome = match closed && !folders {
                true if dry => Outcome::Done,
                true => self.exchange(arrivals, &ring)?,
                false => Outcome::Left(Why::Taken),
            };
            waiting.retain(|object| !ring.contains(object));
            for object in ring {
                told(self, arrivals, object, outcome);
            }
        }
        Ok(())
    }
}

/// Where the name `path` of the first commit is now.
fn old_name(path: &str, arrivals: &Arrivals) -> String {
    let (parent, name) = split(path);
    match parent.is_empty() {
        true => String::from(name),
        false => join(&now_of_before(parent, arrivals), name),
    }
}

/// Where what is at `path` now was in the second commit: under the folders
/// that were put back.
fn after_name(path: &str, arrivals: &Arrivals) -> String {
    arrivals
        .values()
        .filter(|arrival| arrival.back && is_dir(arrival.to.side))
        .filter_map(|arrival| {
            let from = &arrival.from.as_ref()?.path;
            under(path, from, &arrival.to.path).filter(|_| path.len() > from.len()).map(|then| (from.len(), then))
        })
        .max_by_key(|(length, _)| *length)
        .map_or_else(|| String::from(path), |(_, then)| then)
}

fn refused(status: u32) -> Failed {
    match status {
        status::NO_SPACE => Failed::NoRoom,
        status => Failed::Status(status),
    }
}

fn engine<'a, L: Link>(link: &'a mut L, run: &'a Run) -> Engine<'a, L> {
    Engine { link, run, out: Vec::new() }
}

/// Calls `report` with every change of `run`.
pub fn list<L: Link>(link: &mut L, run: &Run, report: &mut dyn FnMut(Line)) -> Result<(), Failed> {
    let mut engine = engine(link, run);
    engine.roots()?;
    let mut arrivals = engine.arrivals()?;
    engine.changes(&mut arrivals, &mut |engine, _, change| {
        report(engine.line_of(&change, Outcome::Done));
        Ok(())
    })?;
    for arrival in arrivals.values() {
        report(engine.arrival_line(arrival, Outcome::Done));
    }
    Ok(())
}

/// Puts back what `run` changed, or with `dry` says what it would do. Calls
/// `report` with every change and what became of it.
///
/// Each file is a transaction of its own that looks at what it replaces: a
/// stop leaves every file whole, and the same call again does the rest.
pub fn undo<L: Link>(link: &mut L, run: &Run, dry: bool, report: &mut dyn FnMut(Line)) -> Result<(), Failed> {
    if run.others.is_none() {
        return Err(Failed::Unknown);
    }
    let mut engine = engine(link, run);
    engine.roots()?;
    // Both commits, before anything is changed.
    for commit in [run.before, run.after] {
        let top = engine.call(op::OPEN_AT, [ROOT_HANDLE, commit, 0, 0], &[], None).map_err(unopened)?[0];
        engine.release(top);
    }
    // Before the room is counted.
    engine.sweep(dry)?;
    let mut arrivals = engine.arrivals()?;
    let blocks = |side: Side| side.size.div_ceil(4096) + 1;
    let (mut bytes, mut held) = (0, 0);
    engine.changes(&mut arrivals, &mut |engine, _, change| {
        bytes += match change {
            // The folders the run made are all held until the end.
            Change::Made(is) if is_dir(is.side) => {
                held += is.path.len() + HELD_EACH;
                if held > engine.link.room() {
                    return Err(Failed::TooManyFolders);
                }
                0
            }
            Change::Changed(was, _) | Change::Replaced(was, _) | Change::Removed(was) if !is_dir(was.side) => blocks(was.side),
            _ => 0,
        };
        Ok(())
    })?;
    bytes += arrivals
        .values()
        .filter_map(|arrival| {
            let from = arrival.from.as_ref()?;
            (!is_dir(from.side) && from.side.changed != arrival.to.side.changed).then(|| blocks(from.side))
        })
        .sum::<u64>();
    let free = engine.call(op::INFO, [0; 4], &[], None).map_err(Failed::Status)?[2];
    if bytes != 0 && free < bytes + ROOM_SPARE {
        return Err(Failed::NoRoom);
    }
    // Something that was to be brought back was not: nothing the run made is
    // removed then.
    let mut left = false;
    // Folders, so that what is in them is where it was.
    engine.moves(&mut arrivals, true, dry, report, &mut left)?;
    // Removed folders, a parent before what is in it.
    engine.changes(&mut arrivals, &mut |engine, arrivals, change| {
        let Change::Removed(was) = &change else { return Ok(()) };
        if !is_dir(was.side) {
            return Ok(());
        }
        let outcome = match engine.others(&[was]) {
            true => Outcome::Left(Why::Others),
            false => engine.remake(&now_of_before(&was.path, arrivals), dry)?,
        };
        left |= matches!(outcome, Outcome::Left(_));
        report(engine.line_of(&change, outcome));
        Ok(())
    })?;
    // Files back to their names.
    engine.moves(&mut arrivals, false, dry, report, &mut left)?;
    // The old contents.
    engine.changes(&mut arrivals, &mut |engine, arrivals, change| {
        let outcome = match &change {
            Change::Changed(was, is) | Change::Replaced(was, is) => match engine.others(&[was, is]) {
                true => Outcome::Left(Why::Others),
                false => engine.restore(was, &now_of_after(&is.path, arrivals), Expect::File(is.side), dry)?,
            },
            Change::Removed(was) if !is_dir(was.side) => match engine.others(&[was]) {
                true => Outcome::Left(Why::Others),
                false => engine.restore(was, &now_of_before(&was.path, arrivals), Expect::Nothing, dry)?,
            },
            _ => return Ok(()),
        };
        left |= matches!(outcome, Outcome::Left(_));
        report(engine.line_of(&change, outcome));
        Ok(())
    })?;
    // The content of what was renamed and changed, now that it is back.
    let edited: Vec<Arrival> = arrivals
        .values()
        .filter(|arrival| !is_dir(arrival.to.side) && (arrival.back || dry))
        .filter(|arrival| arrival.from.as_ref().is_some_and(|from| from.side.changed != arrival.to.side.changed))
        .cloned()
        .collect();
    for arrival in edited {
        let Some(from) = &arrival.from else { continue };
        if engine.others(&[from, &arrival.to]) {
            continue;
        }
        let target = now_of_before(&from.path, &arrivals);
        let outcome = match dry {
            true => Outcome::Done,
            false => engine.restore(from, &target, Expect::File(arrival.to.side), false)?,
        };
        if let Outcome::Left(_) = outcome {
            left = true;
            report(engine.arrival_line(&arrival, outcome));
        }
    }
    // What the run made, last.
    let mut folders = Vec::new();
    engine.changes(&mut arrivals, &mut |engine, arrivals, change| {
        let Change::Made(is) = &change else { return Ok(()) };
        if is_dir(is.side) {
            folders.push(is.clone());
            return Ok(());
        }
        let path = now_of_after(&is.path, arrivals);
        // A file that was in the way of a rename back went with it.
        let gone = engine.now(&path, 0)?.is_some_and(|there| arrivals.get(&there.object).is_some_and(|arrival| arrival.back));
        let outcome = if gone {
            Outcome::Already
        } else if engine.others(&[is]) {
            Outcome::Left(Why::Others)
        } else if left {
            Outcome::Left(Why::NotBroughtBack)
        } else {
            engine.unmake(&path, is.side, dry)?
        };
        report(engine.line_of(&change, outcome));
        Ok(())
    })?;
    // Deepest first. In a plan a folder is taken to be empty by then.
    folders.sort_by_key(|is| core::cmp::Reverse(is.path.len()));
    for is in folders {
        engine.stopped()?;
        let outcome = if engine.others(&[&is]) {
            Outcome::Left(Why::Others)
        } else {
            engine.unmake(&now_of_after(&is.path, &arrivals), is.side, dry)?
        };
        report(engine.line_of(&Change::Made(is), outcome));
    }
    Ok(())
}
