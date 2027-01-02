//! Power cuts and failed flushes around an opening (`docs/filesystem-format.md`
//! 7.5), for pools of one to three parts.
//!
//! What is run is `nacre_fs::rings` and nothing else of the store: records that
//! hold a number, the parts they name and a mark of their own. Beside it stands
//! what somebody was told: the last root whose writing, or whose take-over,
//! returned without an error.
//!
//! Each part has a [`Disk`] of its own, which tells apart what is on the medium
//! and what reads show. After a flush that failed, each write it covered is
//! shown, or its old content is, or noise; it is on the medium or not; and a
//! flush that succeeds later says nothing of it. Parts on one drive share its
//! flush, so a failure gives up the writes of all of them, or of one. At a power
//! cut every block with writes in doubt holds its old content, that of any of
//! them, or noise.
//!
//! An opening must find a root that counts, for writing: the last one that was
//! told of or the next, and none whose blocks another instance has written over.
//!
//! The same is run with take-overs that are wrong, each in one way ([`Way`]).
//! Every one must be found out, or this finds nothing.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::format::{Geometry, SLOTS};
use nacre_fs::rings::{self, Look, Part, PartId, Record, Slot, Verdict, Why};

const BLOCKS: u64 = 256;

fn geometry() -> Geometry {
    Geometry::new(BLOCKS).unwrap()
}

/// A root record: its number, which of the records of that number it is, and
/// the parts it names, one bit each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Root {
    sequence: u64,
    which: u64,
    parts: u8,
}

fn id(part: usize) -> PartId {
    [part as u8 + 1; 16]
}

impl Record for Root {
    fn sequence(&self) -> u64 {
        self.sequence
    }
    fn named(&self) -> Vec<PartId> {
        (0..8).filter(|&part| self.has(part)).map(id).collect()
    }
}

const MAGIC: u64 = 0x524f_4f54;

impl Root {
    fn has(&self, part: usize) -> bool {
        self.parts >> part & 1 == 1
    }
    fn block(&self) -> Vec<u8> {
        let mut out = vec![0; BLOCK];
        for (at, word) in [MAGIC, self.sequence, self.which, self.parts.into()].into_iter().enumerate() {
            out[8 * at..8 * at + 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
    fn read(block: &[u8]) -> Slot<Root> {
        let word = |at: usize| u64::from_le_bytes(block[8 * at..8 * at + 8].try_into().unwrap());
        match word(0) {
            MAGIC => Slot::Record(Root { sequence: word(1), which: word(2), parts: word(3) as u8 }),
            _ => Slot::Other,
        }
    }
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// What a block holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Held {
    Zeros,
    Torn,
    Root(Root),
}

impl Held {
    fn of(block: &[u8]) -> Self {
        match Root::read(block) {
            Slot::Record(root) => Held::Root(root),
            _ if block.iter().all(|&byte| byte == 0) => Held::Zeros,
            _ => Held::Torn,
        }
    }
    fn put(self, into: &mut [u8]) {
        match self {
            Held::Zeros => into.fill(0),
            Held::Torn => into.fill(0xa5),
            Held::Root(root) => into.copy_from_slice(&root.block()),
        }
    }
}

/// What reads show of a write that was given up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Shown {
    New,
    Old,
    Torn,
}

/// A write that no successful flush has covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Write {
    block: u64,
    held: Held,
    /// A flush after it failed: no later one says anything of it.
    given_up: bool,
    shown: Shown,
}

/// What a ring held before the run began, the same for all worlds of one search.
#[derive(Clone, Default)]
struct Base(Rc<BTreeMap<u64, Held>>);

impl std::fmt::Debug for Base {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} old roots", self.0.len() / 2)
    }
}

impl PartialEq for Base {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Base {}
impl Hash for Base {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

/// One part's disk. Blocks that are nowhere here are zeros.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Disk {
    base: Base,
    /// The medium, where it is not as the base says.
    medium: BTreeMap<u64, Held>,
    waiting: Vec<Write>,
    /// Blocks that do not read until they are written.
    bad: BTreeSet<u64>,
}

impl Disk {
    fn old(&self, block: u64) -> Held {
        self.medium.get(&block).or_else(|| self.base.0.get(&block)).copied().unwrap_or(Held::Zeros)
    }

    fn shows(&self, block: u64) -> Held {
        for write in self.waiting.iter().rev().filter(|write| write.block == block) {
            match write.shown {
                Shown::New => return write.held,
                Shown::Torn => return Held::Torn,
                Shown::Old => {}
            }
        }
        self.old(block)
    }

    fn settle(&mut self, block: u64, held: Held) {
        if self.base.0.get(&block).copied().unwrap_or(Held::Zeros) == held {
            self.medium.remove(&block);
        } else {
            self.medium.insert(block, held);
        }
    }

    /// A write that is on the medium, and with it nothing older of its block.
    fn covered(&mut self, write: Write) {
        self.waiting.retain(|older| older.block != write.block);
        self.settle(write.block, write.held);
    }

    /// A flush that succeeds covers what was written since the last failure.
    fn flushed(&mut self) {
        for write in std::mem::take(&mut self.waiting) {
            if write.given_up {
                self.waiting.push(write);
            } else {
                self.covered(write);
            }
        }
    }

    /// A flush that fails.
    fn fail(&mut self, part: usize, shows: Shows) {
        for (n, write) in self.waiting.iter_mut().filter(|write| !write.given_up).enumerate() {
            write.given_up = true;
            write.shown = shows.of(part, n);
        }
    }

    /// What reads show of the writes given up may be another thing after the
    /// next start.
    fn show_again(&mut self, seed: u64) {
        for (n, write) in self.waiting.iter_mut().filter(|write| write.given_up).enumerate() {
            write.shown = Shows(SEEDED + mix(seed) % 1024).of(0, n);
        }
    }

    /// For each block in doubt, what it may hold after a power cut: first its
    /// old content, last that of the newest write, and noise.
    fn doubts(&self) -> BTreeMap<u64, Vec<Held>> {
        let mut out: BTreeMap<u64, Vec<Held>> = BTreeMap::new();
        for write in &self.waiting {
            let may = out.entry(write.block).or_insert_with(|| vec![self.old(write.block), Held::Torn]);
            may.push(write.held);
        }
        out
    }
}

/// Which of the writes given up by one failure are shown, by part and by their
/// order: two of one record are for ring A and ring B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shows(u64);

/// The patterns below this are those of [`Shows::of`]; the others are seeds.
const SEEDED: u64 = 9;

impl Shows {
    fn of(self, part: usize, n: usize) -> Shown {
        let new = |yes: bool| if yes { Shown::New } else { Shown::Old };
        match self.0 {
            0 => Shown::New,
            1 => Shown::Old,
            2 => Shown::Torn,
            3 => new(n % 2 == 0),
            4 => new(n % 2 == 1),
            5 => new(part == 0),
            6 => new(part != 0),
            7 if n % 2 == 0 => Shown::Torn,
            7 => Shown::New,
            8 if part == 0 => Shown::Torn,
            8 => Shown::New,
            seed => [Shown::New, Shown::Old, Shown::Torn][mix(seed ^ (part as u64) << 32 ^ (n as u64) << 40) as usize % 3],
        }
    }
}

/// How one run of an instance ends early: at which flush of any part, counted
/// from 0, and how. With `FUA` each write counts as one, too.
#[derive(Clone, Copy, Debug)]
struct Stop {
    at: usize,
    how: How,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// The power goes before the flush is done.
    Cut,
    /// The flush fails, and the writes of this part are given up.
    Fail(Shows),
    /// The flush of the one drive that all parts lie on fails.
    FailAll(Shows),
}

/// What the parts' disks share during one run.
#[derive(Default)]
struct Course {
    fua: bool,
    stop: Option<Stop>,
    events: usize,
    stopped: bool,
    /// A block that was written twice with no flush between.
    twice: Option<u64>,
}

impl Course {
    /// Counts an event. `Some` if the run ends at it.
    fn event(&mut self) -> Option<How> {
        let at = self.events;
        self.events += 1;
        let how = self.stop.filter(|stop| stop.at == at).map(|stop| stop.how);
        self.stopped |= how.is_some();
        how
    }
}

struct Drive {
    part: usize,
    disk: Disk,
    course: Rc<RefCell<Course>>,
}

impl BlockDevice for Drive {
    fn info(&self) -> DeviceInfo {
        let fua = self.course.borrow().fua;
        DeviceInfo { blocks: BLOCKS, atomic_bytes: 512, volatile_cache: true, flush: true, fua, read_only: false }
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let end = block + (buffer.len() / BLOCK) as u64;
        if let Some(&bad) = self.disk.bad.range(block..end).next() {
            return Err(DeviceError::Medium(bad));
        }
        buffer.fill(0);
        for (n, into) in buffer.chunks_mut(BLOCK).enumerate() {
            match self.disk.shows(block + n as u64) {
                Held::Zeros => {}
                held => held.put(into),
            }
        }
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        let mut course = self.course.borrow_mut();
        for (n, data) in data.chunks(BLOCK).enumerate() {
            if course.stopped {
                return Err(DeviceError::Gone);
            }
            let block = block + n as u64;
            self.disk.bad.remove(&block);
            if self.disk.waiting.iter().any(|write| write.block == block && !write.given_up) {
                course.twice.get_or_insert(block);
            }
            let mut write = Write { block, held: Held::of(data), given_up: false, shown: Shown::New };
            if !(fua && course.fua) {
                self.disk.waiting.push(write);
                continue;
            }
            match course.event() {
                None => self.disk.covered(write),
                Some(how) => {
                    if let How::Fail(shows) | How::FailAll(shows) = how {
                        write.given_up = true;
                        write.shown = shows.of(self.part, n);
                    }
                    self.disk.waiting.push(write);
                    return Err(DeviceError::Gone);
                }
            }
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        let mut course = self.course.borrow_mut();
        if course.stopped {
            return Err(DeviceError::Gone);
        }
        match course.event() {
            None => {
                self.disk.flushed();
                Ok(())
            }
            Some(how) => {
                if let How::Fail(shows) = how {
                    self.disk.fail(self.part, shows);
                }
                Err(DeviceError::Gone)
            }
        }
    }
}

/// Which take-over is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// The store's.
    Right,
    /// The first draft's: the root again in its own slot, and zeros in the next,
    /// one ring after the other.
    OwnSlot,
    /// The spare in a slot that only does not show the newest root.
    NotNewestAlone,
    /// Without the first flush.
    NoFirstFlush,
    /// Nothing is cleared.
    NoZeros,
    /// Only the next root's own slot is cleared.
    NextZeroAlone,
    /// The spare and the zeros under one flush.
    OneFlush,
    /// What format version 1 did, on one part: no take-over, but a root of the
    /// instance's own under the next number, ring A first and then ring B
    /// (`docs/filesystem-format.md` at `2002ee88`, section 7).
    Version1,
}

fn take_over(way: Way, parts: &mut [Part<'_, Drive>], found: &Look<Root>, at: usize) -> Result<(), DeviceError> {
    let root = found.records()[at];
    let slot_of = |on: u64| (root.sequence + on) % SLOTS;
    let flush = |parts: &mut [Part<'_, Drive>]| parts.iter_mut().filter(|part| root.names(&part.id)).try_for_each(|part| part.dev.flush());
    let write = |parts: &mut [Part<'_, Drive>], rings: &[usize], slots: &[u64], held: Held| -> Result<(), DeviceError> {
        let mut block = vec![0; BLOCK];
        held.put(&mut block);
        for part in parts.iter_mut().filter(|part| root.names(&part.id)) {
            for &ring in rings {
                slots.iter().try_for_each(|&slot| part.dev.write(part.geometry.slot(ring, slot), &block, false))?;
            }
        }
        Ok(())
    };
    let spare = found.spare(at);
    let cleared: Vec<u64> = (1..=9).map(slot_of).filter(|&slot| slot != spare).collect();
    let both = [0, 1];
    match way {
        Way::Right => return rings::take_over(parts, &root, &root.block(), spare),
        Way::OwnSlot => {
            flush(parts)?;
            for ring in both {
                write(parts, &[ring], &[slot_of(0)], Held::Root(root))?;
                write(parts, &[ring], &[slot_of(1)], Held::Zeros)?;
                flush(parts)?;
            }
            return Ok(());
        }
        Way::NotNewestAlone => {
            let shows = |parts: &[Part<'_, Drive>], slot: u64| {
                parts.iter().any(|part| both.iter().any(|&ring| part.dev.disk.shows(part.geometry.slot(ring, slot)) == Held::Root(root)))
            };
            let spare = (2..=8).map(slot_of).find(|&slot| !shows(&*parts, slot));
            return rings::take_over(parts, &root, &root.block(), spare.unwrap_or(slot_of(2)));
        }
        Way::NoFirstFlush => {}
        Way::NoZeros | Way::NextZeroAlone | Way::OneFlush => flush(parts)?,
        Way::Version1 => unreachable!("it has no take-over"),
    }
    write(parts, &both, &[spare], Held::Root(root))?;
    if way != Way::OneFlush {
        flush(parts)?;
    }
    match way {
        Way::NoZeros => return Ok(()),
        Way::NextZeroAlone => write(parts, &both, &[slot_of(1)], Held::Zeros)?,
        _ => write(parts, &both, &cleared, Held::Zeros)?,
    }
    flush(parts)
}

/// A pool between two runs, and what is known of it beside its disks.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World {
    fua: bool,
    disks: Vec<Disk>,
    /// The last root that somebody was told is safe.
    told: Root,
    /// Roots whose blocks were written over: none of them may be opened at.
    harmed: BTreeSet<Root>,
    /// Every root that was ever begun, and is still anywhere.
    made: BTreeSet<Root>,
}

/// What an instance does after its take-over.
#[derive(Clone, Copy, Debug)]
enum Act {
    /// The next root, which names the same parts.
    Root,
    /// The next root, which names this part too, whose rings are zeroed before;
    /// or no more, if the last one did. One part always stays.
    Change(usize),
}

/// What a run came to.
struct Done {
    /// Flushes, and with `FUA` writes.
    events: usize,
    /// The take-over was completed.
    took_over: bool,
}

impl World {
    /// A pool of the parts in `named`, with `of` parts here, whose root
    /// `sequence` is safe. Its rings are full of the roots before.
    fn new(of: usize, named: u8, sequence: u64) -> Self {
        let told = Root { sequence, which: 0, parts: named };
        let mut base = BTreeMap::new();
        for sequence in sequence.saturating_sub(SLOTS - 1).max(1)..=sequence {
            for ring in 0..2 {
                base.insert(geometry().slot(ring, sequence % SLOTS), Held::Root(Root { sequence, ..told }));
            }
        }
        let base = Base(Rc::new(base));
        let disk = |part| if told.has(part) { Disk { base: base.clone(), ..Disk::default() } } else { Disk::default() };
        Self { fua: false, disks: (0..of).map(disk).collect(), told, harmed: BTreeSet::new(), made: BTreeSet::from([told]) }
    }

    /// One opening for writing, which takes over and does `acts`, or stops at
    /// `stop`. Answers what it came to, or what is wrong with what it found.
    fn run(&mut self, way: Way, acts: &[Act], stop: Option<Stop>) -> Result<Done, Lost> {
        let course = Rc::new(RefCell::new(Course { fua: self.fua, stop, ..Course::default() }));
        let disks = self.disks.iter_mut().enumerate();
        let mut drives: Vec<Drive> =
            disks.map(|(part, disk)| Drive { part, disk: std::mem::take(disk), course: course.clone() }).collect();
        let done = self.instance(way, acts, &mut drives);
        self.disks = drives.into_iter().map(|drive| drive.disk).collect();
        let course = course.borrow();
        if let (true, Some(Stop { how: How::FailAll(shows), .. })) = (course.stopped, stop) {
            for (part, disk) in self.disks.iter_mut().enumerate() {
                disk.fail(part, shows);
            }
        }
        let took_over = done?;
        match course.twice {
            Some(block) => Err(Lost::Twice(block)),
            None => Ok(Done { events: course.events, took_over }),
        }
    }

    fn instance(&mut self, way: Way, acts: &[Act], drives: &mut [Drive]) -> Result<bool, Lost> {
        let geometry = geometry();
        let mut parts: Vec<Part<'_, Drive>> =
            drives.iter_mut().enumerate().map(|(part, dev)| Part { id: id(part), dev, geometry }).collect();
        let found = rings::look(&mut parts, &mut Root::read);
        let at = match found.verdict() {
            Verdict::Opens(at) => at,
            other => return Err(Lost::Verdict(other)),
        };
        let mut root = found.records()[at];
        if root != self.told && root.sequence <= self.told.sequence {
            return Err(Lost::Told { told: self.told, found: root });
        }
        // Version 1 may lose any number of roots in a row, and says so.
        if root.sequence > self.told.sequence + 1 && way != Way::Version1 {
            return Err(Lost::Ahead { told: self.told, found: root });
        }
        if self.harmed.contains(&root) {
            return Err(Lost::Harmed(root));
        }
        if way == Way::Version1 {
            // The trees of its own first root are written before that root is,
            // where the one it opened at says free.
            if parts[0].dev.flush().is_err() {
                return Ok(false);
            }
            self.harmed.extend(self.made.iter().filter(|other| other.sequence > root.sequence));
            root = self.next_root(root, root.parts);
            for ring in 0..2 {
                let block = geometry.slot(ring, root.sequence % SLOTS);
                let written = parts[0].dev.write(block, &root.block(), false).and_then(|()| parts[0].dev.flush());
                if written.is_err() {
                    return Ok(false);
                }
            }
        } else if take_over(way, &mut parts, &found, at).is_err() {
            return Ok(false);
        }
        self.told = root;
        // From here on it writes to blocks that this root calls free, and a
        // newer one that was never finished may have named them.
        self.harmed.extend(self.made.iter().filter(|other| other.sequence > root.sequence));
        for act in acts {
            let named = match *act {
                Act::Change(part) if root.parts != 1 << part => root.parts ^ 1 << part,
                _ => root.parts,
            };
            for part in (0..parts.len()).filter(|part| named >> part & 1 == 1 && !root.has(*part)) {
                // A joining zeroes the rings of a part that no root names, and
                // flushes it first: another instance may have begun to.
                let zeros = vec![0; SLOTS as usize * BLOCK];
                let dev = &mut *parts[part].dev;
                let mut zero = || {
                    dev.flush()?;
                    dev.write(geometry.slot(0, 0), &zeros, false)?;
                    dev.write(geometry.slot(1, 0), &zeros, false)?;
                    dev.flush()
                };
                if zero().is_err() {
                    return Ok(true);
                }
            }
            root = self.next_root(root, named);
            if rings::write_root(&mut parts, &root, &root.block()).is_err() {
                return Ok(true);
            }
            self.told = root;
        }
        Ok(true)
    }

    /// A root after `root`, unlike every other one of its number that is left
    /// anywhere.
    fn next_root(&mut self, root: Root, parts: u8) -> Root {
        let sequence = root.sequence + 1;
        let others = self.made.iter().filter(|other| other.sequence == sequence);
        let which = others.map(|other| other.which + 1).max().unwrap_or(0);
        let next = Root { sequence, which, parts };
        self.made.insert(next);
        next
    }

    /// What is still of interest, so that worlds that will go the same way are
    /// one: roots that no disk holds and nobody was told of are forgotten.
    fn trim(&mut self) {
        let mut held = BTreeSet::from([self.told]);
        for disk in &self.disks {
            let all = disk.medium.values().chain(disk.waiting.iter().map(|write| &write.held));
            held.extend(all.filter_map(|held| if let Held::Root(root) = held { Some(*root) } else { None }));
        }
        self.harmed.retain(|root| held.contains(root));
        self.made.retain(|root| held.contains(root));
    }

    /// One world that a power cut can leave: all old, all torn, all arrived,
    /// what was given up one way and what was in flight another, or each block
    /// by itself.
    fn cut_once(&mut self, seed: u64) {
        for (part, disk) in self.disks.iter_mut().enumerate() {
            let doubts = disk.doubts();
            let waiting = std::mem::take(&mut disk.waiting);
            for (block, may) in doubts {
                let given_up = waiting.iter().filter(|write| write.block == block).all(|write| write.given_up);
                let way = match seed % 8 {
                    way @ 0..=2 => way,
                    3 | 4 => mix(seed ^ u64::from(given_up)) % 3,
                    5 => mix(seed ^ u64::from(given_up) ^ (part as u64) << 8) % 3,
                    _ => mix(seed ^ block << 8 ^ part as u64) % may.len() as u64,
                };
                let one = match seed % 8 {
                    0..=5 if way == 2 => may.len() - 1,
                    _ => way as usize,
                };
                disk.settle(block, may[one]);
            }
        }
    }

    /// The worlds a power cut can leave. Of the blocks that may hold a root which
    /// still matters, or held one, every mixture when they are at most `most`;
    /// the others, where old roots are cleared, go together. When there are more:
    /// every mixture of old, torn and arrived by part and by whether the blocks
    /// were given up before or are in flight; with one part also by ring; each
    /// block alone another way than the rest; and some at random.
    fn cut(&self, most: usize, seed: u64) -> Vec<World> {
        struct Doubt {
            part: usize,
            block: u64,
            may: Vec<Held>,
            group: usize,
            matters: bool,
        }
        let mut doubts = Vec::new();
        for (part, disk) in self.disks.iter().enumerate() {
            for (block, may) in disk.doubts() {
                let given_up = disk.waiting.iter().filter(|write| write.block == block).all(|write| write.given_up);
                let ring = usize::from(block > SLOTS);
                let place = if self.disks.len() == 1 { ring } else { part };
                let matters = may.iter().any(|held| matches!(held, Held::Root(root) if root.sequence + 1 >= self.told.sequence));
                doubts.push(Doubt { part, block, may, group: 2 * place + usize::from(given_up), matters });
            }
        }
        let all = |size: fn(&Doubt) -> usize| doubts.iter().try_fold(1usize, |all, doubt| all.checked_mul(size(doubt)).filter(|&all| all <= most));
        let mut chosen: Vec<Vec<usize>> = Vec::new();
        if let Some(count) = all(|doubt| if doubt.matters { doubt.may.len() } else { 1 }) {
            for rest in 0..3 {
                for mut n in 0..count {
                    let one = |doubt: &Doubt| {
                        if !doubt.matters {
                            return [0, 1, doubt.may.len() - 1][rest];
                        }
                        let at = n % doubt.may.len();
                        n /= doubt.may.len();
                        at
                    };
                    chosen.push(doubts.iter().map(one).collect());
                }
            }
        } else {
            let groups = 1 + doubts.iter().map(|doubt| doubt.group).max().unwrap_or(0);
            for n in 0..3usize.pow(groups as u32) {
                chosen.push(doubts.iter().map(|doubt| [0, 1, doubt.may.len() - 1][n / 3usize.pow(doubt.group as u32) % 3]).collect());
            }
            for base in 0..3 {
                let base: Vec<usize> = doubts.iter().map(|doubt| [0, 1, doubt.may.len() - 1][base]).collect();
                for (at, doubt) in doubts.iter().enumerate().filter(|(_, doubt)| doubt.matters) {
                    chosen.extend((0..doubt.may.len()).map(|one| {
                        let mut choice = base.clone();
                        choice[at] = one;
                        choice
                    }));
                }
            }
            for n in 0..8 {
                let one = |(at, doubt): (usize, &Doubt)| mix(seed ^ n << 32 ^ at as u64) as usize % doubt.may.len();
                chosen.push(doubts.iter().enumerate().map(one).collect());
            }
        }
        chosen.sort();
        chosen.dedup();
        chosen
            .into_iter()
            .map(|choice| {
                let mut world = self.clone();
                for disk in &mut world.disks {
                    disk.waiting.clear();
                }
                for (doubt, one) in doubts.iter().zip(choice) {
                    world.disks[doubt.part].settle(doubt.block, doubt.may[one]);
                }
                world
            })
            .collect()
    }
}

/// What an opening must never find.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    /// The pool does not open for writing.
    Verdict(Verdict),
    /// It opens before what somebody was told is safe.
    Told { told: Root, found: Root },
    /// It opens at a root two or more after that.
    Ahead { told: Root, found: Root },
    /// It opens at a root whose blocks were written over.
    Harmed(Root),
    /// The instance wrote a block twice with no flush between.
    Twice(u64),
}

/// How far a search goes.
#[derive(Clone, Copy)]
struct Reach {
    /// Openings that are stopped, one after another.
    stops: usize,
    /// Flushes fail, too, in these ways.
    failures: &'static [Shows],
    /// Mixtures tried whole up to this many.
    most: usize,
}

const ALL_SHOWS: [Shows; 9] = [Shows(0), Shows(1), Shows(2), Shows(3), Shows(4), Shows(5), Shows(6), Shows(7), Shows(8)];
/// All shown, none, torn in one ring, one part only.
const SOME_SHOWS: [Shows; 4] = [Shows(0), Shows(1), Shows(7), Shows(5)];

/// Every way to stop one opening after another, from `world`. Answers how many
/// openings were run, or the first loss.
fn search(way: Way, world: World, acts: &[Act], reach: Reach) -> Result<u64, String> {
    let mut openings = 0;
    let mut run = |world: &World, stop: Option<Stop>| {
        openings += 1;
        let mut next = world.clone();
        let done = next.run(way, acts, stop).map_err(|lost| format!("{lost:?} with {stop:?} after {openings} openings, from {world:?}"))?;
        Ok::<_, String>((next, done))
    };
    let mut worlds = vec![world];
    for round in 0..=reach.stops {
        let mut next = Vec::new();
        let mut seen = HashSet::new();
        for world in &worlds {
            let (whole, done) = run(world, None)?;
            if round == reach.stops {
                continue;
            }
            let mut keep = |mut world: World| {
                world.trim();
                if seen.insert(world.clone()) {
                    next.push(world);
                }
            };
            keep(whole);
            for at in 0..done.events {
                let (cut, _) = run(world, Some(Stop { at, how: How::Cut }))?;
                cut.cut(reach.most, at as u64).into_iter().for_each(&mut keep);
                for &shows in reach.failures {
                    keep(run(world, Some(Stop { at, how: How::FailAll(shows) }))?.0);
                    if world.disks.len() > 1 {
                        keep(run(world, Some(Stop { at, how: How::Fail(shows) }))?.0);
                    }
                }
            }
        }
        worlds = next;
    }
    Ok(openings)
}

/// Roots near both ends of a ring, where the slots of a take-over wrap.
const NUMBERS: [u64; 4] = [1, 5, 58, 63 + 64];

fn whole(of: usize, number: u64) -> World {
    World::new(of, (1 << of) - 1, number)
}

/// Tables A and B of the format note, 7.5: each cut of one opening with every
/// state it leaves, and each cut of a second opening after each of those. With
/// one part and with two, each losing its own.
#[test]
fn every_cut_of_two_openings_in_a_row() {
    let numbers = if common::short() { &NUMBERS[2..3] } else { &NUMBERS[..] };
    for &number in numbers {
        for of in 1..=2 {
            let reach = Reach { stops: 2, failures: &[], most: 256 };
            let openings = search(Way::Right, whole(of, number), &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost}"));
            println!("root {number}, {of} parts: {openings} openings");
            assert!(openings > 100, "only {openings} openings");
        }
    }
}

/// The same on a drive that forces single writes to the medium.
#[test]
fn every_cut_where_writes_are_forced() {
    for of in 1..=if common::short() { 1 } else { 2 } {
        let world = World { fua: true, ..whole(of, 58) };
        let reach = Reach { stops: 2, failures: &SOME_SHOWS, most: 256 };
        let openings = search(Way::Right, world, &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost}"));
        println!("{of} parts: {openings} openings");
    }
}

/// Table C: in place of each cut also a flush that fails, for one part or for
/// both, and the service goes on with no power cut; then the power may go.
#[test]
fn every_failed_flush_and_then_a_cut() {
    let numbers = if common::short() { &NUMBERS[2..3] } else { &NUMBERS[..] };
    for &number in numbers {
        for of in 1..=2 {
            let failures: &[Shows] = if common::short() { &SOME_SHOWS } else { &ALL_SHOWS };
            let reach = Reach { stops: 2, failures, most: if common::short() { 1 } else { 81 } };
            let openings = search(Way::Right, whole(of, number), &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost}"));
            println!("root {number}, {of} parts: {openings} openings");
        }
    }
}

/// One stop more, with one part. Minutes, so the daily run has it.
#[test]
fn every_cut_and_failure_of_three_openings_in_a_row() {
    if common::short() {
        return;
    }
    let reach = Reach { stops: 3, failures: &SOME_SHOWS, most: 27 };
    let openings = search(Way::Right, whole(1, 58), &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost}"));
    println!("{openings} openings");
}

/// The first draft wrote the root again in its own slot. Two cuts lose it.
#[test]
fn the_first_draft_loses_a_root_to_two_cuts() {
    for of in 1..=2 {
        let one = Reach { stops: 1, failures: &[], most: 256 };
        search(Way::OwnSlot, whole(of, 5), &[Act::Root], one).expect("one cut alone is no harm");
        let two = Reach { stops: 2, ..one };
        let lost = search(Way::OwnSlot, whole(of, 5), &[Act::Root], two).expect_err("the broken take-over was not found out");
        println!("{}", &lost[..lost.len().min(160)]);
    }
}

/// Table D's last line, and why the spare avoids the root before the newest: its
/// only good copy may be a spare. Written out for two parts; the first does not
/// keep what it was told.
fn a_confirmed_root_that_only_a_spare_holds(way: Way) -> Result<(), Lost> {
    // Flushes of one opening: 0, 1 step 1; 2, 3 step 2; 4, 5 step 3; 6, 7 the root.
    let fail = |at| Some(Stop { at, how: How::Fail(Shows(0)) });
    let mut world = whole(2, 5);
    // Root 6 is shown by the first part, and is not on its medium.
    world.run(way, &[Act::Root], fail(6))?;
    // So is a spare of it, in slot 8.
    world.run(way, &[Act::Root], fail(2))?;
    // The next spare is on the medium, in slot 9: root 6 is told of. Root 7 is not on the medium.
    world.run(way, &[Act::Root], fail(6))?;
    assert_eq!(world.told.sequence, 6);
    // At root 7, whose spare could go to slot 9. The power goes in the middle.
    world.run(way, &[Act::Root], Some(Stop { at: 2, how: How::Cut }))?;
    for mut world in world.cut(1, 0) {
        world.run(way, &[Act::Root], None)?;
    }
    Ok(())
}

#[test]
fn a_spare_never_goes_over_the_root_before_the_newest() {
    a_confirmed_root_that_only_a_spare_holds(Way::Right).unwrap();
    let lost = a_confirmed_root_that_only_a_spare_holds(Way::NotNewestAlone).expect_err("the broken take-over was not found out");
    // It opens at 5, or sees a root 7 and none that is complete below it but 5.
    let back = matches!(lost, Lost::Told { told, found } if told.sequence == 6 && found.sequence == 5);
    assert!(back || lost == Lost::Verdict(Verdict::ReadOnly(Why::Newer)), "{lost:?}");
}

/// The other lines of table D: a cut tears the newest root in one ring, a
/// take-over then fails at step 2 or 3, and the power goes in the next.
#[test]
fn a_torn_root_then_a_failure_then_a_cut() {
    for torn in 1..16u8 {
        let bits = [torn & 3, torn >> 2];
        if bits.contains(&3) {
            continue;
        }
        let mut world = whole(2, 5);
        for part in 0..2 {
            for ring in (0..2).filter(|ring| bits[part] >> ring & 1 == 1) {
                world.disks[part].settle(geometry().slot(ring, 5), Held::Torn);
            }
        }
        let failures: &[Shows] = if common::short() { &SOME_SHOWS[..2] } else { &ALL_SHOWS };
        for step in 2..6 {
            for &shows in failures {
                for how in [How::Fail(shows), How::FailAll(shows)] {
                    let mut world = world.clone();
                    world.run(Way::Right, &[], Some(Stop { at: step, how })).unwrap();
                    for at in 0..8 {
                        let mut next = world.clone();
                        next.run(Way::Right, &[Act::Root], Some(Stop { at, how: How::Cut })).unwrap();
                        for mut after in next.cut(if common::short() { 1 } else { 81 }, u64::from(torn)) {
                            after.run(Way::Right, &[Act::Root], None).unwrap_or_else(|lost| panic!("torn {torn}, step {step}, cut {at}: {lost:?}"));
                        }
                    }
                }
            }
        }
    }
}

/// Many openings one after another, each stopped somewhere or not, with parts
/// that join and leave. Answers the openings run, or the first loss and its run.
fn long_runs(way: Way, seeds: std::ops::Range<u64>, failures: bool) -> Result<u64, String> {
    let mut openings = 0;
    for seed in seeds {
        let mut state = mix(seed);
        let mut roll = |below: u64| {
            state = mix(state);
            state % below
        };
        let of = 1 + roll(3) as usize;
        let mut world = World::new(of, 1 + roll((1 << of) - 1) as u8, 1 + roll(130));
        world.fua = roll(4) == 0;
        // Take-overs in a row that were not completed. The format promises nothing
        // after six of them with a failure among them (7.4).
        let mut unfinished = 0;
        for turn in 0..16 {
            let mut acts = Vec::new();
            for _ in 0..roll(3) {
                acts.push(if roll(3) == 0 { Act::Change(roll(of as u64) as usize) } else { Act::Root });
            }
            let how = match roll(5) {
                0 => None,
                1 | 2 if failures && unfinished < 5 => {
                    let shows = Shows(roll(2 * SEEDED));
                    Some(if roll(2) == 0 { How::Fail(shows) } else { How::FailAll(shows) })
                }
                _ => Some(How::Cut),
            };
            let most = (3 + 17 * u64::from(world.fua)) * u64::from(world.told.parts.count_ones()) + 8;
            let stop = how.map(|how| Stop { at: roll(most) as usize, how });
            openings += 1;
            let done = world.run(way, &acts, stop).map_err(|lost| format!("seed {seed}, opening {turn}: {lost:?}"))?;
            unfinished = if done.took_over { 0 } else { unfinished + 1 };
            // A cut that comes after the last flush loses nothing more.
            if stop.is_some_and(|stop| stop.how == How::Cut) || roll(4) == 0 {
                world.cut_once(roll(u64::MAX));
            } else if roll(3) == 0 {
                let seed = roll(u64::MAX);
                world.disks.iter_mut().for_each(|disk| disk.show_again(seed));
            }
            world.trim();
        }
        world.run(way, &[], None).map_err(|lost| format!("seed {seed}, at the end: {lost:?}"))?;
    }
    Ok(openings)
}

fn seeds() -> std::ops::Range<u64> {
    0..if common::short() { 400 } else { 40_000 }
}

/// Power cuts alone never lose a root, however many there are in a row.
#[test]
fn many_openings_with_cuts_alone() {
    println!("{} openings", long_runs(Way::Right, seeds(), false).unwrap());
}

#[test]
fn many_openings_with_cuts_and_failures() {
    println!("{} openings", long_runs(Way::Right, seeds(), true).unwrap());
}

/// Every wrong take-over is found out by the same runs, and what each loses is
/// said. With cuts alone the first draft is, too.
#[test]
fn the_long_runs_find_every_wrong_take_over() {
    println!("cuts alone: {}", long_runs(Way::OwnSlot, 0..400, false).expect_err("the first draft was not found out"));
    let mut missed = Vec::new();
    // `NoFirstFlush` is found as a block written twice with no flush between: a
    // rule broken, and not a root lost. No run here shows that one would be.
    // The last two take thousands of runs to find (seeds 7713 and 8732 when this
    // was written). If one is missed after a change of the order in which the dice
    // are rolled, more seeds may be all that is needed. The first of them has a
    // test of its own besides.
    let ways = [Way::OwnSlot, Way::NoFirstFlush, Way::NoZeros, Way::OneFlush, Way::NotNewestAlone, Way::NextZeroAlone];
    for &way in &ways[..if common::short() { 4 } else { 6 }] {
        match long_runs(way, 0..20_000, true) {
            Err(lost) => println!("{way:?}: {lost}"),
            Ok(openings) => missed.push((way, openings)),
        }
    }
    assert!(missed.is_empty(), "not found out: {missed:?}");
}

/// Format version 1, which the volumes in use when this was written have. Does
/// it lose a confirmed root, and to what? Three questions, one part: to power
/// cuts alone; to flushes that fail while reads go on showing what was written,
/// which is what its document assumes; and to those after which reads show
/// something else for a while, which it does not speak of.
#[test]
fn what_version_1_loses() {
    let runs = |failures: &'static [Shows], seeds: u64| -> Result<u64, String> {
        let mut openings = 0;
        for number in NUMBERS {
            let reach = Reach { stops: if common::short() { 2 } else { 3 }, failures, most: 81 };
            openings += search(Way::Version1, whole(1, number), &[Act::Root], reach)?;
        }
        for seed in 0..seeds {
            let mut state = mix(seed);
            let mut roll = |below: u64| {
                state = mix(state);
                state % below
            };
            let mut world = whole(1, 1 + roll(130));
            // More in a row than a ring has slots.
            for turn in 0..90 {
                let how = match roll(5) {
                    0 => None,
                    1..=3 if !failures.is_empty() => Some(How::Fail(failures[roll(failures.len() as u64) as usize])),
                    _ => Some(How::Cut),
                };
                let stop = how.map(|how| Stop { at: roll(5) as usize, how });
                openings += 1;
                world.run(Way::Version1, &[Act::Root][..roll(2) as usize], stop).map_err(|lost| format!("seed {seed}, opening {turn}: {lost:?}"))?;
                if how == Some(How::Cut) {
                    world.cut_once(roll(u64::MAX));
                }
                world.trim();
            }
        }
        Ok(openings)
    };
    let seeds = if common::short() { 100 } else { 10_000 };
    let cuts = runs(&[], seeds);
    println!("version 1, power cuts alone: {cuts:?}");
    let shown = runs(&[Shows(0)], seeds);
    println!("version 1, failed flushes, reads show what was written: {shown:?}");
    let other = runs(&ALL_SHOWS, seeds);
    println!("version 1, failed flushes, reads show anything: {other:?}");
    assert!(cuts.is_ok() && shown.is_ok(), "{cuts:?} {shown:?}");
}

/// Seven spares in a row that were cut but arrived: every slot shows the root,
/// and the eighth goes over one of them. Cuts alone lose nothing by it.
#[test]
fn more_cuts_in_a_row_than_there_are_places_for_spares() {
    let mut world = whole(2, 60);
    for turn in 0..20 {
        world.run(Way::Right, &[], Some(Stop { at: 2, how: How::Cut })).unwrap();
        let mut left = world.cut(1 << 20, 0);
        for world in &left {
            world.clone().run(Way::Right, &[], None).unwrap_or_else(|lost| panic!("turn {turn}: {lost:?}"));
        }
        // The one where all arrived.
        world = left.pop().unwrap();
    }
}

/// What opens when slots do not read: never, for writing, anything before what
/// was told of.
#[test]
fn slots_that_do_not_read() {
    let mut unknown = 0;
    for stop in 0..8 {
        let mut world = whole(2, 5);
        world.run(Way::Right, &[Act::Root], Some(Stop { at: stop, how: How::Cut })).unwrap();
        for after in world.cut(256, 0).into_iter().step_by(if common::short() { 11 } else { 1 }) {
            for (part, ring, slot) in (0..2).flat_map(|part| (0..2).flat_map(move |ring| (4..16).map(move |slot| (part, ring, slot)))) {
                let mut after = after.clone();
                after.disks[part].bad.insert(geometry().slot(ring, slot));
                match after.run(Way::Right, &[Act::Root], None) {
                    Ok(_) => {}
                    Err(Lost::Verdict(Verdict::ReadOnly(Why::Unknown))) => unknown += 1,
                    Err(lost) => panic!("stop {stop}, part {part}, ring {ring}, slot {slot}: {lost:?}"),
                }
            }
        }
    }
    assert!(unknown > 0, "no slot was unknown");
}

/// Runs `with` on the parts in `here`, and answers what it does and the disks.
fn on_parts<T>(disks: &[Disk], here: &[usize], stop: Option<Stop>, with: impl FnOnce(&mut [Part<'_, Drive>]) -> T) -> (T, Vec<Disk>) {
    let course = Rc::new(RefCell::new(Course { stop, ..Course::default() }));
    let mut drives: Vec<Drive> =
        here.iter().map(|&part| Drive { part, disk: disks[part].clone(), course: course.clone() }).collect();
    let mut parts: Vec<Part<'_, Drive>> =
        drives.iter_mut().zip(here).map(|(dev, &part)| Part { id: id(part), dev, geometry: geometry() }).collect();
    let out = with(&mut parts);
    drop(parts);
    (out, drives.into_iter().map(|drive| drive.disk).collect())
}

fn verdict(disks: &[Disk], here: &[usize]) -> Verdict {
    on_parts(disks, here, None, |parts| rings::look(parts, &mut Root::read).verdict()).0
}

/// The lines of the table of 7.2 that a cut does not reach.
#[test]
fn parts_that_are_missing_old_or_copied() {
    // No root at all.
    assert_eq!(verdict(&[Disk::default(), Disk::default()], &[0, 1]), Verdict::Blank);
    let mut torn = Disk::default();
    torn.settle(1, Held::Torn);
    assert_eq!(verdict(&[torn], &[0]), Verdict::NoRecord);
    // Made up: a number no pool reaches, and a root that names no part.
    for root in [Root { sequence: u64::MAX, which: 0, parts: 1 }, Root { sequence: u64::MAX - 3, which: 0, parts: 1 }] {
        let mut made_up = Disk::default();
        made_up.settle(geometry().slot(0, root.sequence % SLOTS), Held::Root(root));
        assert_eq!(verdict(&[made_up], &[0]), Verdict::NoRecord);
    }
    let mut nobody = Disk::default();
    nobody.settle(geometry().slot(0, 5), Held::Root(Root { sequence: 5, which: 0, parts: 0 }));
    assert_eq!(verdict(&[nobody], &[0]), Verdict::ReadOnly(Why::NoneComplete));

    let run = |world: &mut World, acts: &[Act]| drop(world.run(Way::Right, acts, None).unwrap());
    let mut world = whole(2, 5);
    assert_eq!(verdict(&world.disks, &[0, 0]), Verdict::Copies);
    assert_eq!(verdict(&world.disks, &[0]), Verdict::Missing);
    let old = world.disks[1].clone();
    // One checkpoint back cannot be told from a cut, more can.
    run(&mut world, &[Act::Root]);
    assert!(matches!(verdict(&[world.disks[0].clone(), old.clone()], &[0, 1]), Verdict::Opens(_)));
    run(&mut world, &[Act::Root, Act::Root]);
    assert_eq!(verdict(&[world.disks[0].clone(), old.clone()], &[0, 1]), Verdict::ReadOnly(Why::Newer));
    for _ in 0..40 {
        run(&mut world, &[Act::Root, Act::Root]);
    }
    assert_eq!(verdict(&[world.disks[0].clone(), old], &[0, 1]), Verdict::ReadOnly(Why::NoneComplete));

    // A part that has just joined and is gone; and later.
    let mut world = World::new(2, 1, 5);
    run(&mut world, &[Act::Change(1)]);
    assert!(matches!(verdict(&world.disks, &[0]), Verdict::BeforeJoining(_)));
    assert!(matches!(verdict(&world.disks, &[0, 1]), Verdict::Opens(_)));
    // The part that joined, alone, has no root from before.
    assert_eq!(verdict(&world.disks, &[1]), Verdict::Missing);
    run(&mut world, &[Act::Root]);
    assert_eq!(verdict(&world.disks, &[0]), Verdict::Missing);
    // A part that is out is not missed.
    run(&mut world, &[Act::Change(1)]);
    assert!(matches!(verdict(&world.disks, &[0]), Verdict::Opens(_)));
    assert!(matches!(verdict(&world.disks, &[0, 1]), Verdict::Opens(_)));

    // Two copies of a pool, out of each of which another part went.
    let both = whole(2, 5);
    let (mut one, mut two) = (both.clone(), both);
    run(&mut one, &[Act::Change(1)]);
    run(&mut two, &[Act::Change(0)]);
    assert_eq!(verdict(&[one.disks[0].clone(), two.disks[1].clone()], &[0, 1]), Verdict::ReadOnly(Why::TwoNewest));
}

/// Goes back to root `to`, as a person asks after an opening for reading only.
fn roll_back(disks: &[Disk], here: &[usize], to: u64, stop: Option<Stop>) -> (Result<(), DeviceError>, Vec<Disk>) {
    on_parts(disks, here, stop, |parts| {
        let found = rings::look(parts, &mut Root::read);
        let at = found.records().iter().position(|root| root.sequence == to).unwrap();
        let root = found.records()[at];
        rings::roll_back(parts, &found, at, &root.block())
    })
}

/// A roll-back that is stopped anywhere, by a cut or by a flush that fails, is
/// asked for again or has happened; the root it goes to is made sure of before
/// any newer one is erased; and once it is done a new history is written over
/// the one given up, whatever comes of its first openings. The third part is
/// here and is not named by the root gone back to.
#[test]
fn a_roll_back_that_is_stopped() {
    let mut world = World::new(3, 3, 5);
    // Root 6 names two parts, 7 and 8 the third, too.
    world.run(Way::Right, &[Act::Root, Act::Change(2), Act::Root], None).unwrap();
    // Root 6 is shown, and is not on the medium.
    for disk in &mut world.disks[..2] {
        for ring in 0..2 {
            let block = geometry().slot(ring, 6);
            let held = disk.old(block);
            assert!(matches!(held, Held::Root(root) if root.sequence == 6));
            disk.settle(block, Held::Zeros);
            disk.waiting.push(Write { block, held, given_up: true, shown: Shown::New });
        }
    }
    let here = [0, 1, 2];
    let shown = |disks: &[Disk], of: u64| {
        disks[..2].iter().all(|disk| {
            (0..2).any(|ring| (0..SLOTS).any(|slot| matches!(disk.shows(geometry().slot(ring, slot)), Held::Root(root) if root.sequence == of)))
        })
    };
    let hows = [How::Cut, How::FailAll(Shows(0)), How::FailAll(Shows(1)), How::FailAll(Shows(7)), How::Fail(Shows(1))];
    let stops = (0..8).flat_map(|at| hows.map(|how| Some(Stop { at, how }))).chain([None]);
    let mut stopped = 0;
    for stop in stops {
        let (done, mut disks) = roll_back(&world.disks, &here, 6, stop);
        stopped += u64::from(done.is_err());
        if let Some(Stop { how: How::FailAll(shows), .. }) = stop.filter(|_| done.is_err()) {
            disks.iter_mut().enumerate().for_each(|(part, disk)| disk.fail(part, shows));
        }
        let after = World { disks, ..world.clone() };
        for (n, left) in after.cut(256, 0).into_iter().enumerate() {
            // The spare may go over root 8. Root 7 is erased, and only after root 6 is safe.
            assert!(shown(&left.disks, 7) || shown(&left.disks, 6), "{stop:?}: root 7 went before root 6 was safe");
            let found = verdict(&left.disks, &here);
            assert!(matches!(found, Verdict::Opens(_) | Verdict::ReadOnly(Why::Newer | Why::NoneComplete)), "{stop:?}: {found:?}");
            if done.is_err() && !shown(&left.disks, 6) {
                continue;
            }
            // Asked again, or done: nothing newer is left.
            let disks = if done.is_ok() { left.disks.clone() } else { roll_back(&left.disks, &here, 6, None).1 };
            assert!(shown(&disks, 6) && !shown(&disks, 7) && !shown(&disks, 8));
            // Each of these is some hundred openings.
            if n % if common::short() { 41 } else { 7 } != 0 {
                continue;
            }
            let root = Root { sequence: 6, which: 0, parts: 3 };
            let gone = world.made.iter().copied().filter(|other| other.sequence > 6).collect();
            let mut new = World { fua: false, disks, told: root, harmed: gone, made: world.made.clone() };
            new.trim();
            let reach = Reach { stops: 1, failures: &SOME_SHOWS, most: 1 };
            search(Way::Right, new, &[Act::Root], reach).unwrap_or_else(|lost| panic!("{stop:?}: {lost}"));
        }
    }
    assert!(stopped > 20, "{stopped} stops");
}

/// A newer root in a slot that does not read while the pool goes back, far past
/// what a take-over clears: it must not come back when the slot reads again.
#[test]
fn a_roll_back_erases_what_does_not_read() {
    let mut world = whole(1, 5);
    for _ in 0..20 {
        world.run(Way::Right, &[Act::Root], None).unwrap();
    }
    assert_eq!(world.told.sequence, 25);
    let newest = geometry().slot(0, 25);
    world.disks[0].bad.insert(newest);
    let (done, disks) = roll_back(&world.disks, &[0], 6, None);
    done.unwrap();
    assert!(disks[0].bad.is_empty(), "a slot that did not read was left");
    let mut new = World { disks, told: Root { sequence: 6, which: 0, parts: 1 }, harmed: world.made.clone(), made: world.made.clone(), fua: false };
    new.harmed.retain(|root| root.sequence > 6);
    new.run(Way::Right, &[Act::Root], None).unwrap();
    new.run(Way::Right, &[Act::Root], None).unwrap();
    assert_eq!(new.told.sequence, 8);
}
