//! `parts` and `join` (`docs/design-strands.md` 7.5): which partitions the pool
//! is made of, and what is done with each, asked of the file service; and which
//! the drive has beside them, asked of the root task
//! (`nacre_supervise::strand`). One of those is made a part of the pool after
//! the person has typed its size.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::{Display, Formatter, Write};

use console::shell::Failure;
use nacre_fs::device::BLOCK;
use nacre_fs::format::Geometry;
use nacre_supervise::strand::{self, Joined, Kind, Line};
use user::files::proto::{PART_BYTES, PartLine};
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

pub fn run(sources: Sources, out: &mut impl Write) -> Result<(), Failure> {
    let pool = pool(sources)?;
    let lines = lines();
    writeln!(out, "{}   {}, {} free", pool.name, blocks(pool.data), blocks(pool.free))?;
    for part in &pool.parts {
        let number = part.place.and_then(|place| lines.iter().find(|line| line.kind == Kind::Volume && line.number != 0 && line.bytes().0 == place));
        match (number, part.place) {
            (Some(line), _) => write!(out, "  partition {}", line.number)?,
            (None, Some(place)) => write!(out, "  partition at {}", Size(place))?,
            (None, None) => write!(out, "  partition")?,
        }
        write!(out, "   {}   ", blocks(part.blocks))?;
        match part.state {
            0 => writeln!(out, "was once meant for this volume and is not part of it")?,
            1 => writeln!(out, "in use")?,
            2 => writeln!(out, "leaving: {} still to move", blocks(part.left))?,
            3 => writeln!(out, "leaving: empty")?,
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
}
