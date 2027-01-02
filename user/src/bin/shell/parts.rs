//! `parts`, `join` and `separate` (`docs/design-strands.md` 7.5): which partitions the pool
//! is made of, and what is done with each, asked of the file service; and which
//! the drive has beside them, asked of the root task
//! (`nacre_supervise::strand`). One of those is made a part of the pool after
//! the person has typed its size; and a part leaves it after a yes.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::{Display, Formatter, Write};

use console::shell::{Failure, Separate};
use nacre_files::service::{Progress, Separated};
use nacre_fs::device::BLOCK;
use nacre_fs::separate::REASONS as WHY_NOT;
use nacre_fs::format::Geometry;
use nacre_supervise::strand::{self, Joined, Kind, Leaving, Line};
use nacre_linker::list::printable;
use user::files::proto::{BUFFER, PART_BYTES, PartLine, take_lost, unread};
use user::link::shell::{PARTS, PARTS_SIGNAL};
use user::{Error, Message, call, clock, signal};

use super::storage;
use super::volumes::{self, Sources};
use super::waiting::{self, What};
use super::Jobs;

/// The most partitions that are printed: as many as the service can be given.
const MOST: usize = user::files::wiring::PARTS_MOST;
/// How long the root task may take to say a line of its list. It may be starting
/// a driver; then the partitions are shown without their numbers.
const LIST_NS: u64 = 5_000_000_000;
/// And over a joining: the file service's answer, and four calls to the driver,
/// each of which may be slow.
const JOIN_NS: u64 = nacre_files::attach::JOIN_ANSWER_NS + 4 * nacre_blk::DRIVER_CALL_WAIT_NS;
/// How often it is said that the names of what is lost are still looked for.
const LOOKING_NS: u64 = 10_000_000_000;

/// A size as people say it, in tenths, never more than it is.
struct Size(u64);

impl Display for Size {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        let (shift, unit) = if self.0 >= 1 << 30 { (30, "GiB") } else { (20, "MiB") };
        let tenths = u128::from(self.0) * 10 >> shift;
        write!(f, "{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

/// So many blocks of the format, as a size.
fn blocks(count: u64) -> Size {
    Size(count.saturating_mul(BLOCK as u64))
}

/// What the file service says of the pool.
struct Pool {
    name: String,
    parts: Vec<PartLine>,
    free: u64,
    data: u64,
}

fn pool(sources: Sources) -> Result<Pool, Failure> {
    let Some(grant) = sources.files else {
        return Err(Failure::Said("there is no file system"));
    };
    if sources.off {
        return Err(Failure::Said(volumes::OFF));
    }
    let named = volumes::pool_named(grant);
    let mut held = [0; MOST * PART_BYTES];
    let (count, free, data) = waiting::for_answer(What::Files, || {
        let mut session = storage::open(grant)?;
        let asked = (|| -> Result<(usize, u64, u64), Failure> {
            let [bytes, free, data, _] = session.parts().map_err(storage::said)?;
            let bytes = usize::try_from(bytes).ok().filter(|&bytes| bytes <= held.len() && bytes % PART_BYTES == 0);
            let bytes = bytes.ok_or(Failure::Said("the file system's answer makes no sense"))?;
            session.fetch(&mut held[..bytes]).map_err(storage::said)?;
            Ok((bytes / PART_BYTES, free, data))
        })();
        let _ = session.close();
        asked
    })?;
    let name = named.and_then(|named| console::volume::name(&[named], 0)).map_or_else(|| "the pool".to_string(), |name| name.to_string());
    let parts = held.as_chunks::<PART_BYTES>().0[..count].iter().map(PartLine::decode).collect();
    Ok(Pool { name, parts, free, data })
}

/// Calls the root task, after the signal that it is called.
fn ask_root(label: u32, words: [u64; 4], patience: u64) -> Result<Message, Error> {
    signal(PARTS_SIGNAL)?;
    call(PARTS, &Message::new(label, words), 0, clock().saturating_add(patience))
}

/// The partitions of the drive that the root task knows: as many as it said.
fn lines() -> Vec<Line> {
    let mut lines = Vec::new();
    for at in 0..(MOST + nacre_store::free::FREE_MOST) as u64 {
        let said = ask_root(strand::op::LIST, [at, 0, 0, 0], LIST_NS);
        match said.ok().filter(|said| said.label == strand::LINE).and_then(|said| Line::of(said.words)) {
            Some(line) => lines.push(line),
            None => break,
        }
    }
    lines
}

/// How a move stands, after "leaving: ".
fn leaving(out: &mut impl Write, left: u64, Progress { seconds, no_room, unread }: Progress) -> core::fmt::Result {
    if left == 0 {
        write!(out, "everything is moved, and the copies are compared")?;
    } else {
        write!(out, "{} still to move", blocks(left))?;
    }
    match seconds {
        _ if no_room => write!(out, ". It waits: there are no free blocks to move to. Remove files, or join a partition")?,
        Some(seconds @ 0..60) => write!(out, ", about {seconds} s")?,
        Some(seconds) => write!(out, ", about {} minutes", seconds.div_ceil(60))?,
        None => {}
    }
    if unread != 0 {
        write!(out, ". {unread} blocks do not read: it waits for them at the end")?;
    }
    writeln!(out)
}

/// The root task's line of a partition of the pool, if it has a number for it.
fn line_of<'a>(lines: &'a [Line], part: &PartLine) -> Option<&'a Line> {
    let place = part.place?;
    lines.iter().find(|line| line.kind == Kind::Volume && line.number != 0 && line.bytes().0 == place)
}

pub fn run(sources: Sources, out: &mut impl Write) -> Result<(), Failure> {
    let pool = pool(sources)?;
    let lines = lines();
    writeln!(out, "{}   {}, {} free", pool.name, blocks(pool.data), blocks(pool.free))?;
    for part in &pool.parts {
        match (line_of(&lines, part), part.place) {
            (Some(line), _) => write!(out, "  partition {}", line.number)?,
            (None, Some(place)) => write!(out, "  partition at {}", Size(place))?,
            (None, None) => write!(out, "  partition")?,
        }
        write!(out, "   {}   ", blocks(part.blocks))?;
        match part.state {
            0 => writeln!(out, "was once meant for this volume and is not part of it")?,
            1 => writeln!(out, "in use")?,
            2 => {
                write!(out, "leaving: ")?;
                leaving(out, part.left, part.progress)?;
            }
            3 => writeln!(out, "leaving: it is empty, and is taken out")?,
            _ => writeln!(out, "has left")?,
        }
    }
    let mut free = lines.iter().filter(|line| line.kind == Kind::Free).peekable();
    if free.peek().is_some() {
        writeln!(out, "Not used:")?;
    }
    for line in free {
        writeln!(out, "  partition {}   {}   in no volume that this Nacre knows", line.number, Size(line.bytes().1))?;
    }
    Ok(())
}

/// What came of a change, in words; whether it is done.
fn said(out: &mut impl Write, answer: Leaving, done: &str) -> Result<bool, core::fmt::Error> {
    match answer {
        Leaving::Said([what, more]) => match Separated::of([what, more, 0, 0]) {
            Separated::Done => return writeln!(out, "{done}").map(|()| true),
            Separated::Missing(missing) => writeln!(out, "the others have too little room: {} are missing. Nothing was changed", blocks(missing))?,
            Separated::Refused(why) => writeln!(out, "not done: {}. Nothing was changed", WHY_NOT.get(why).copied().unwrap_or("the file system does not say why"))?,
            Separated::NotFound => writeln!(out, "no such partition is leaving, or in the pool (type parts). Nothing was changed")?,
            Separated::ReadOnly => writeln!(out, "not done: the pool takes no writes")?,
            Separated::Failed => writeln!(out, "the file system failed in it: type parts to see what the partition is now")?,
        },
        Leaving::NotPart => writeln!(out, "that partition is not the pool's any more (type parts). Nothing was changed")?,
        Leaving::NotNow => writeln!(out, "not done: the file system or the drive is being started again. Try again")?,
        Leaving::Room(_) | Leaving::Unknown => writeln!(out, "it is not known whether it was done: type parts")?,
    }
    Ok(false)
}

impl Jobs {
    /// `join NAME NUMBER`. What is joined is the partition that was shown: the
    /// root task is told its number, its start and its size, and compares all
    /// three with what it knows.
    pub(super) fn join_partition(&mut self, typed: &str, number: u32) -> Result<(), Failure> {
        let interrupts = self.interrupts()?;
        let pool = pool(self.sources())?;
        if !pool.name.eq_ignore_ascii_case(typed) {
            writeln!(self, "{typed}: is not the pool, which is {}: only a partition of its drive can join, and only the pool", pool.name)?;
            return Err(Failure::Reported);
        }
        let lines = lines();
        let Some(line) = lines.iter().find(|line| line.kind == Kind::Free && line.number == number) else {
            if lines.iter().any(|line| line.kind == Kind::Volume && line.number == number) {
                return Err(Failure::Number("that partition is the pool's already: partition", number));
            }
            return Err(Failure::Number("no partition that may join has that number (type parts): partition", number));
        };
        let (_, bytes) = line.bytes();
        let size = Size(bytes).to_string();
        let more = Geometry::new(bytes / BLOCK as u64).map_or(0, |part| part.data_blocks());
        let name = &pool.name;
        writeln!(self, "Partition {number}, {size}, becomes part of {name}, which then has {}.", blocks(pool.data.saturating_add(more)))?;
        writeln!(self, "What is in partition {number} now is LOST. No file of {name} is changed.")?;
        writeln!(self, "From then on all its partitions are needed: if one is deleted by another system, all files are lost.")?;
        let question = format!("Type the size of partition {number}, {size}, then JOIN: ");
        if !self.ask(&question, format!("{size} JOIN\n").as_bytes(), interrupts)? {
            writeln!(self, "nothing was changed")?;
            return Ok(());
        }
        let said = waiting::for_answer(What::Files, || ask_root(strand::op::JOIN, [u64::from(line.number), line.start, line.blocks, 0], JOIN_NS));
        let joined = match said {
            Ok(said) => Joined::of(said.label, said.words[0]),
            // It has not come to this task, which ends nothing and starts nothing by itself.
            Err(Error::NoCapability) => Joined::NotNow,
            Err(_) => Joined::Unknown,
        };
        match joined {
            Joined::Done => writeln!(self, "partition {number} is part of {name}")?,
            Joined::Refused(why) => {
                let why = nacre_fs::join::REASONS.get(why as usize).copied().unwrap_or("the file system does not say why");
                writeln!(self, "not joined: {why}. Nothing was changed")?;
            }
            Joined::NotFree => writeln!(self, "not joined: partition {number} is not one that may join any more (type parts). Nothing was changed")?,
            Joined::ReadOnly => writeln!(self, "not joined: the drive or the pool takes no writes. Nothing was changed")?,
            Joined::NotNow => writeln!(self, "not joined: the file system or the drive is being started again. Nothing was changed: try again")?,
            Joined::Failed => writeln!(self, "not joined: the partition or the file system failed. {name} is as it was; what was in partition {number} may be gone")?,
            Joined::Unknown => writeln!(self, "it is NOT KNOWN whether partition {number} is part of {name} now: type parts. If it is not in use there, try again after the next start")?,
        }
        if joined == Joined::Done { Ok(()) } else { Err(Failure::Reported) }
    }

    /// Says each file and version that is lost with the blocks that do not read.
    /// Without an error the list was whole: only then may the person be asked to
    /// give them up, and only those, for which the mark stands that this gives. It
    /// may take long on a large pool, and Ctrl-C ends it.
    fn name_lost(&mut self) -> Result<u64, Failure> {
        let grant = self.sources().files.ok_or(Failure::Said("there is no file system"))?;
        let odd = || Failure::Said("the file system's answer makes no sense");
        let mut session = storage::open(grant)?;
        let (mut what, mut count, mut quiet_since) = (unread::BEGIN, 0u64, clock());
        let mut page = Vec::new();
        let mut listed = None;
        let mark = loop {
            self.unstopped()?;
            let [bytes, state, mark, _] = waiting::for_answer(What::Files, || session.unread(what)).map_err(storage::said)?;
            let reopened = core::mem::take(&mut session.reopened);
            if what != unread::BEGIN && (reopened || listed != Some(mark)) {
                writeln!(self, "the blocks that do not read are others now: the list begins anew")?;
                (what, count) = (unread::BEGIN, 0);
                continue;
            }
            listed = Some(mark);
            if state == unread::LOOKING {
                what = unread::ON;
                if clock().saturating_sub(quiet_since) > LOOKING_NS {
                    writeln!(self, "still looking for the files that have them (Ctrl-C ends it)")?;
                    quiet_since = clock();
                }
                continue;
            }
            page.clear();
            page.resize(usize::try_from(bytes).ok().filter(|&bytes| bytes <= BUFFER).ok_or_else(odd)?, 0);
            session.fetch(&mut page).map_err(storage::said)?;
            let mut left = &page[..];
            while !left.is_empty() {
                let (lost, rest) = take_lost(left).ok_or_else(odd)?;
                left = rest;
                count += 1;
                match (&lost.path, lost.now) {
                    (Some(path), true) => writeln!(self, "  {}", printable(path))?,
                    (Some(path), false) => writeln!(self, "  {}, only old versions of it", printable(path))?,
                    (None, true) => writeln!(self, "  files or folders whose names do not read either")?,
                    (None, false) => writeln!(self, "  old versions whose names do not read either")?,
                }
            }
            quiet_since = clock();
            match state {
                unread::LAST => break mark,
                unread::PAGE => what = unread::NEXT,
                _ => return Err(odd()),
            }
        };
        if count == 0 {
            writeln!(self, "  no file and no old version")?;
        }
        Ok(mark)
    }

    /// `separate NAME ...`. Before it begins the person is told what moves, what
    /// room is left for programs until it has ended, and that old versions may go
    /// sooner.
    pub(super) fn separate_partition(&mut self, typed: &str, what: Separate) -> Result<(), Failure> {
        let interrupts = self.interrupts()?;
        let pool = pool(self.sources())?;
        if !pool.name.eq_ignore_ascii_case(typed) {
            writeln!(self, "{typed}: is not the pool, which is {}: only the pool has partitions that can leave", pool.name)?;
            return Err(Failure::Reported);
        }
        let lines = lines();
        // What the pool has of each, and its line.
        let here: Vec<(&PartLine, &Line)> = pool.parts.iter().filter(|part| part.state != 0).filter_map(|part| Some((part, line_of(&lines, part)?))).collect();
        let found = match what {
            Separate::Part(number) | Separate::GiveUp(number) => here.iter().find(|(_, line)| line.number == number).ok_or(Failure::Number("the pool has no partition of that number (type parts): partition", number))?,
            Separate::Stop => here.iter().find(|(part, _)| part.state != 1).ok_or(Failure::Said("no partition is leaving the pool"))?,
        };
        let &(part, &line) = found;
        let number = line.number;
        let name = &pool.name;
        let mut shown = 0;
        let ask = |label: u32, shown: u64| {
            let words = [u64::from(number), line.start, line.blocks, shown];
            match waiting::for_answer(What::Files, || ask_root(label, words, JOIN_NS)) {
                Ok(said) => Leaving::of(said.label, said.words),
                Err(Error::NoCapability) => Leaving::NotNow,
                Err(_) => Leaving::Unknown,
            }
        };
        let (label, done) = match what {
            Separate::Stop => (strand::op::STOP, format!("partition {number} stays part of {name}. What was moved stays where it is now")),
            Separate::GiveUp(_) => {
                if part.progress.unread == 0 {
                    return Err(Failure::Number("no block was found that does not read, or not yet: partition", number));
                }
                if part.left != part.progress.unread {
                    return Err(Failure::Said("everything else is moved first, and more may be found that does not read (type parts)"));
                }
                writeln!(self, "{} blocks of partition {number} do not read. They are in:", part.progress.unread)?;
                shown = self.name_lost()?;
                writeln!(self, "These stay, and give an error where such a block was.")?;
                if !self.ask("These blocks are then given up for good. Type GIVE UP: ", b"GIVE UP\n", interrupts)? {
                    writeln!(self, "nothing was changed")?;
                    return Ok(());
                }
                (strand::op::GIVE_UP, format!("they are given up, and partition {number} goes on leaving"))
            }
            Separate::Part(_) => {
                let [holds, free, missing, for_programs] = match ask(strand::op::ROOM, 0) {
                    Leaving::Room(words) => words,
                    other => {
                        said(self, other, "")?;
                        return Err(Failure::Reported);
                    }
                };
                if here.len() < 2 {
                    return Err(Failure::Said(WHY_NOT[1]));
                }
                if here.iter().any(|(part, _)| part.state != 1) {
                    return Err(Failure::Said(WHY_NOT[0]));
                }
                if missing != 0 {
                    writeln!(self, "Partition {number} holds {}, old versions included, and the others have {} free: {} are missing. Nothing was changed.", blocks(holds), blocks(free), blocks(missing))?;
                    return Err(Failure::Reported);
                }
                writeln!(self, "{} move from partition {number} to the others, which have {} free.", blocks(holds), blocks(free))?;
                writeln!(self, "Everything goes on meanwhile. Programs have {} until it is done: if they fill that, old versions go sooner.", blocks(for_programs))?;
                writeln!(self, "parts says how far it is. Stop it with: separate {name} stop")?;
                if !self.ask("Type yes to begin: ", b"yes\n", interrupts)? {
                    writeln!(self, "nothing was changed")?;
                    return Ok(());
                }
                (strand::op::BEGIN, format!("partition {number} is leaving {name}"))
            }
        };
        let answer = ask(label, shown);
        if said(self, answer, &done)? { Ok(()) } else { Err(Failure::Reported) }
    }
}
