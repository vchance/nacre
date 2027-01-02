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
//! shown or not, and is on the medium or not, in every mixture; a flush that
//! succeeds later says nothing of it. At a power cut every block with writes in
//! doubt holds its old content, that of any of them, or noise.
//!
//! An opening must find a root that counts, for writing, which is the last one
//! that was told of or a newer one, and none whose blocks another instance has
//! written over.
//!
//! The same is run with two take-overs that are wrong: the first draft of the
//! format, which wrote the root again in its own slot, and one that looks out
//! for the newest root alone. Both must lose a root, or this finds nothing.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::format::{Geometry, SLOTS};
use nacre_fs::rings::{self, Look, Part, PartId, Record, Slot, Verdict, Why};

const BLOCKS: u64 = 256;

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

/// A write that no successful flush has covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Write {
    block: u64,
    held: Held,
    /// A flush after it failed: no later one says anything of it.
    given_up: bool,
    /// Reads show it.
    shown: bool,
}

/// One part's disk. Blocks that are not here are zeros.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Disk {
    medium: BTreeMap<u64, Held>,
    waiting: Vec<Write>,
    /// Blocks that do not read until they are written.
    bad: BTreeSet<u64>,
}

impl Disk {
    fn shows(&self, block: u64) -> Held {
        let waiting = self.waiting.iter().rev().find(|write| write.block == block && write.shown);
        waiting.map(|write| write.held).or_else(|| self.medium.get(&block).copied()).unwrap_or(Held::Zeros)
    }

    fn settle(&mut self, block: u64, held: Held) {
        match held {
            Held::Zeros => self.medium.remove(&block),
            held => self.medium.insert(block, held),
        };
    }

    /// A flush that succeeds: what was written since the last failure is on the
    /// medium, and with it nothing older of the same blocks.
    fn flushed(&mut self) {
        for write in std::mem::take(&mut self.waiting) {
            if write.given_up {
                self.waiting.push(write);
            } else {
                self.waiting.retain(|older| older.block != write.block);
                self.settle(write.block, write.held);
            }
        }
    }

    /// A flush that fails.
    fn fail(&mut self, shown: &mut dyn FnMut(usize) -> bool) {
        for (n, write) in self.waiting.iter_mut().filter(|write| !write.given_up).enumerate() {
            write.given_up = true;
            write.shown = shown(n);
        }
    }

    /// For each block in doubt, what it may hold after a power cut.
    fn doubts(&self) -> BTreeMap<u64, Vec<Held>> {
        let mut out = BTreeMap::new();
        for write in &self.waiting {
            let old = self.medium.get(&write.block).copied().unwrap_or(Held::Zeros);
            let may: &mut Vec<Held> = out.entry(write.block).or_insert_with(|| vec![old, Held::Torn]);
            if !may.contains(&write.held) {
                may.push(write.held);
            }
        }
        out
    }
}

/// How one run of an instance ends early: at which flush of any part, counted
/// from 0, and how.
#[derive(Clone, Copy, Debug)]
struct Stop {
    at: usize,
    how: How,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// The power goes before the flush is done.
    Cut,
    /// The flush fails; bit `n` says whether its `n`th write is shown.
    Fail(u64),
}

/// What the parts' disks share during one run.
#[derive(Default)]
struct Course {
    stop: Option<Stop>,
    flushes: usize,
    stopped: bool,
}

struct Drive {
    disk: Disk,
    course: Rc<RefCell<Course>>,
}

impl BlockDevice for Drive {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { blocks: BLOCKS, atomic_bytes: 512, volatile_cache: true, flush: true, fua: false, read_only: false }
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
    fn write(&mut self, block: u64, data: &[u8], _: bool) -> Result<(), DeviceError> {
        if self.course.borrow().stopped {
            return Err(DeviceError::Gone);
        }
        for (n, data) in data.chunks(BLOCK).enumerate() {
            let block = block + n as u64;
            self.disk.bad.remove(&block);
            // Two writes of a block with no flush between them are the store's fault.
            let twice = self.disk.waiting.iter().any(|write| write.block == block && !write.given_up);
            assert!(!twice, "block {block} was written twice between two flushes");
            self.disk.waiting.push(Write { block, held: Held::of(data), given_up: false, shown: true });
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        let mut course = self.course.borrow_mut();
        if course.stopped {
            return Err(DeviceError::Gone);
        }
        let at = course.flushes;
        course.flushes += 1;
        match course.stop.filter(|stop| stop.at == at).map(|stop| stop.how) {
            None => {
                self.disk.flushed();
                Ok(())
            }
            Some(how) => {
                course.stopped = true;
                if let How::Fail(shown) = how {
                    self.disk.fail(&mut |n| n >= 64 || shown >> n & 1 == 1);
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
    /// As the right one, with a slot that only does not show the newest root.
    NotNewestAlone,
}

fn take_over(way: Way, parts: &mut [Part<'_, Drive>], found: &Look<Root>, at: usize) -> Result<(), DeviceError> {
    let root = found.records()[at];
    let all = |parts: &mut [Part<'_, Drive>]| parts.iter_mut().filter(|part| root.names(&part.id)).try_for_each(|part| part.dev.flush());
    match way {
        Way::Right => rings::take_over(parts, &root, &root.block(), found.spare(at)),
        Way::OwnSlot => {
            all(parts)?;
            for ring in 0..2 {
                for part in parts.iter_mut().filter(|part| root.names(&part.id)) {
                    part.dev.write(part.geometry.slot(ring, root.sequence % SLOTS), &root.block(), false)?;
                    part.dev.write(part.geometry.slot(ring, (root.sequence + 1) % SLOTS), &vec![0; BLOCK], false)?;
                }
                all(parts)?;
            }
            Ok(())
        }
        Way::NotNewestAlone => {
            let shows = |parts: &[Part<'_, Drive>], slot: u64| {
                parts.iter().any(|part| (0..2).any(|ring| part.dev.disk.shows(part.geometry.slot(ring, slot)) == Held::Root(root)))
            };
            let spare = (2..=8).map(|on| (root.sequence + on) % SLOTS).find(|&slot| !shows(&*parts, slot));
            rings::take_over(parts, &root, &root.block(), spare.unwrap_or((root.sequence + 2) % SLOTS))
        }
    }
}

/// A pool between two runs, and what is known of it beside its disks.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World {
    disks: Vec<Disk>,
    /// The last root that somebody was told is safe.
    told: Root,
    /// Roots whose blocks were written over: none of them may be opened at.
    harmed: BTreeSet<Root>,
    /// Every root that was ever begun.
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

impl World {
    /// A pool of the parts in `named`, with `of` parts here, whose root `sequence` is safe.
    fn new(of: usize, named: u8, sequence: u64) -> Self {
        let told = Root { sequence, which: 0, parts: named };
        let mut disks = vec![Disk::default(); of];
        let geometry = Geometry::new(BLOCKS).unwrap();
        for (_, disk) in disks.iter_mut().enumerate().filter(|(part, _)| told.has(*part)) {
            for ring in 0..2 {
                disk.medium.insert(geometry.slot(ring, sequence % SLOTS), Held::Root(told));
            }
        }
        Self { disks, told, harmed: BTreeSet::new(), made: BTreeSet::from([told]) }
    }

    /// One opening for writing, which takes over and does `acts`, or stops at
    /// `stop`. Answers how many flushes it came to, or what is wrong with what
    /// it found.
    fn run(&mut self, way: Way, acts: &[Act], stop: Option<Stop>) -> Result<usize, Lost> {
        let course = Rc::new(RefCell::new(Course { stop, ..Course::default() }));
        let mut drives: Vec<Drive> =
            self.disks.iter_mut().map(|disk| Drive { disk: std::mem::take(disk), course: course.clone() }).collect();
        let done = self.instance(way, acts, &mut drives);
        self.disks = drives.into_iter().map(|drive| drive.disk).collect();
        done.map(|()| course.borrow().flushes)
    }

    fn instance(&mut self, way: Way, acts: &[Act], drives: &mut [Drive]) -> Result<(), Lost> {
        let geometry = Geometry::new(BLOCKS).unwrap();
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
        if self.harmed.contains(&root) {
            return Err(Lost::Harmed(root));
        }
        if take_over(way, &mut parts, &found, at).is_err() {
            return Ok(());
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
                    return Ok(());
                }
            }
            let sequence = root.sequence + 1;
            // Unlike every other one of this number that is left anywhere.
            let others = self.made.iter().filter(|other| other.sequence == sequence);
            let which = others.map(|other| other.which + 1).max().unwrap_or(0);
            root = Root { sequence, which, parts: named };
            self.made.insert(root);
            if rings::write_root(&mut parts, &root, &root.block()).is_err() {
                return Ok(());
            }
            self.told = root;
        }
        Ok(())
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

    /// One world that a power cut can leave: all old, all torn, all arrived, or
    /// each block by itself.
    fn cut_once(&mut self, seed: u64) {
        for (part, disk) in self.disks.iter_mut().enumerate() {
            let doubts = disk.doubts();
            disk.waiting.clear();
            for (block, may) in doubts {
                let one = match seed % 6 {
                    0 => 0,
                    1 => 1,
                    2 => may.len() - 1,
                    _ => mix(seed ^ block << 8 ^ part as u64) as usize % may.len(),
                };
                disk.settle(block, may[one]);
            }
        }
    }

    /// The worlds a power cut can leave: every mixture when they are at most
    /// `most`, otherwise all blocks one way, each block alone another way, and
    /// some at random.
    fn cut(&self, most: usize, seed: u64) -> Vec<World> {
        let doubts: Vec<(usize, u64, Vec<Held>)> = self
            .disks
            .iter()
            .enumerate()
            .flat_map(|(part, disk)| disk.doubts().into_iter().map(move |(block, may)| (part, block, may)))
            .collect();
        let sizes: Vec<usize> = doubts.iter().map(|(_, _, may)| may.len()).collect();
        let chosen = mixtures(&sizes, most, seed);
        chosen
            .into_iter()
            .map(|choice| {
                let mut world = self.clone();
                for disk in &mut world.disks {
                    disk.waiting.clear();
                }
                for (&(part, block, ref may), one) in doubts.iter().zip(choice) {
                    world.disks[part].settle(block, may[one]);
                }
                world
            })
            .collect()
    }
}

/// Choices of one out of each of `sizes`: all, when they are at most `most`.
/// The last of each is the newest write, the first the old content, the second
/// noise.
fn mixtures(sizes: &[usize], most: usize, seed: u64) -> Vec<Vec<usize>> {
    let count = sizes.iter().try_fold(1usize, |all, &size| all.checked_mul(size).filter(|&all| all <= most));
    if let Some(count) = count {
        return (0..count)
            .map(|mut n| {
                let one = |&size: &usize| {
                    let at = n % size;
                    n /= size;
                    at
                };
                sizes.iter().map(one).collect()
            })
            .collect();
    }
    let same: [Vec<usize>; 3] = [vec![0; sizes.len()], vec![1; sizes.len()], sizes.iter().map(|size| size - 1).collect()];
    let mut out = same.to_vec();
    for base in &same {
        for (block, &size) in sizes.iter().enumerate() {
            out.extend((0..size).filter(|&one| one != base[block]).map(|one| {
                let mut choice = base.clone();
                choice[block] = one;
                choice
            }));
        }
    }
    for n in 0..8 {
        out.push(sizes.iter().enumerate().map(|(block, &size)| mix(seed ^ n << 32 ^ block as u64) as usize % size).collect());
    }
    out.sort();
    out.dedup();
    out
}

/// What an opening must never find.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    /// The pool does not open for writing.
    Verdict(Verdict),
    /// It opens before what somebody was told is safe.
    Told { told: Root, found: Root },
    /// It opens at a root whose blocks were written over.
    Harmed(Root),
}

/// How far a search goes.
#[derive(Clone, Copy)]
struct Reach {
    /// Openings that are stopped, one after another.
    stops: usize,
    /// Flushes fail, too.
    failures: bool,
    /// Mixtures tried whole up to this many.
    most: usize,
}

/// Every way to stop one opening after another, from `worlds`. Answers how many
/// openings were run, or the first loss.
fn search(way: Way, mut worlds: Vec<World>, acts: &[Act], reach: Reach) -> Result<u64, (Lost, World)> {
    let mut openings = 0;
    for round in 0..=reach.stops {
        let mut next = Vec::new();
        let mut seen = HashSet::new();
        for world in &worlds {
            let mut whole = world.clone();
            openings += 1;
            let flushes = whole.run(way, acts, None).map_err(|lost| (lost, world.clone()))?;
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
            for at in 0..flushes {
                let mut cut = world.clone();
                openings += 1;
                cut.run(way, acts, Some(Stop { at, how: How::Cut })).map_err(|lost| (lost, world.clone()))?;
                cut.cut(reach.most, at as u64).into_iter().for_each(&mut keep);
                if !reach.failures {
                    continue;
                }
                // All shown, none, and for the few blocks of one root each alone.
                for shown in [u64::MAX, 0, 1, 2] {
                    let mut failed = world.clone();
                    openings += 1;
                    failed.run(way, acts, Some(Stop { at, how: How::Fail(shown) })).map_err(|lost| (lost, world.clone()))?;
                    keep(failed);
                }
            }
        }
        worlds = next;
    }
    Ok(openings)
}

/// Roots near both ends of a ring, where the slots of a take-over wrap.
const NUMBERS: [u64; 4] = [1, 5, 58, 63];

/// Tables A and B of the format note, 7.5: each cut of one opening with every
/// state it leaves, and each cut of a second opening after each of those. With
/// one part and with two, each losing its own.
#[test]
fn every_cut_of_two_openings_in_a_row() {
    let numbers = if common::short() { &NUMBERS[2..3] } else { &NUMBERS[..] };
    for &number in numbers {
        for of in 1..=2 {
            let world = World::new(of, (1 << of) - 1, number);
            let reach = Reach { stops: 2, failures: false, most: 256 };
            let openings = search(Way::Right, vec![world], &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost:?}"));
            println!("root {number}, {of} parts: {openings} openings");
            assert!(openings > 100, "only {openings} openings");
        }
    }
}

/// Table C: in place of each cut also a flush that fails, and the service goes
/// on with no power cut; then the power may go.
#[test]
fn every_failed_flush_and_then_a_cut() {
    let numbers = if common::short() { &NUMBERS[2..3] } else { &NUMBERS[..] };
    for &number in numbers {
        for of in 1..=2 {
            let world = World::new(of, (1 << of) - 1, number);
            let most = if common::short() { 16 } else { 256 };
            let reach = Reach { stops: 2, failures: true, most };
            let openings = search(Way::Right, vec![world], &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost:?}"));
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
    let reach = Reach { stops: 3, failures: true, most: 81 };
    let openings = search(Way::Right, vec![World::new(1, 1, 58)], &[Act::Root], reach).unwrap_or_else(|lost| panic!("{lost:?}"));
    println!("{openings} openings");
}

/// The first draft wrote the root again in its own slot. Two cuts lose it.
#[test]
fn the_first_draft_loses_a_root_to_two_cuts() {
    for of in 1..=2 {
        let world = World::new(of, (1 << of) - 1, 5);
        let one = Reach { stops: 1, failures: false, most: 256 };
        search(Way::OwnSlot, vec![world.clone()], &[Act::Root], one).expect("one cut alone is no harm");
        let two = Reach { stops: 2, ..one };
        let (lost, _) = search(Way::OwnSlot, vec![world], &[Act::Root], two).expect_err("the broken take-over was not found out");
        assert!(matches!(lost, Lost::Told { .. } | Lost::Verdict(_)), "{lost:?}");
    }
}

/// Table D's last line, and why the spare avoids the root before the newest: its
/// only good copy may be a spare. Written out for two parts; the first does not
/// keep what it was told.
fn a_confirmed_root_that_only_a_spare_holds(way: Way) -> Result<(), Lost> {
    // Flushes of one opening: 0, 1 step 1; 2, 3 step 2; 4, 5 step 3; 6, 7 the root.
    let fail = |at| Some(Stop { at, how: How::Fail(u64::MAX) });
    let mut world = World::new(2, 3, 5);
    // Root 6 is shown by the first part, and is not on its medium.
    world.run(way, &[Act::Root], fail(6))?;
    // So is a spare of it, in slot 8.
    world.run(way, &[Act::Root], fail(2))?;
    // The next spare is on the medium, in slot 9: root 6 is told of. Root 7 is not on the medium.
    world.run(way, &[Act::Root], fail(6))?;
    assert_eq!(world.told.sequence, 6);
    // At root 7, whose spare could go to slot 9. The power goes in the middle.
    world.run(way, &[Act::Root], Some(Stop { at: 2, how: How::Cut }))?;
    for mut world in world.cut(1 << 20, 0) {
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
    let geometry = Geometry::new(BLOCKS).unwrap();
    for torn in 1..16u8 {
        let mut world = World::new(2, 3, 5);
        let mut whole = true;
        for part in 0..2 {
            let bits = torn >> (2 * part) & 3;
            whole &= bits != 3;
            for ring in (0..2).filter(|ring| bits >> ring & 1 == 1) {
                world.disks[part].medium.insert(geometry.slot(ring, 5), Held::Torn);
            }
        }
        if !whole {
            continue;
        }
        for step in 2..6 {
            for shown in [u64::MAX, 0, 1, 2] {
                let mut world = world.clone();
                world.run(Way::Right, &[], Some(Stop { at: step, how: How::Fail(shown) })).unwrap();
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
        // Take-overs in a row that did not end. The format promises nothing after
        // six of them with a failure among them (7.4).
        let mut unfinished = 0;
        for turn in 0..16 {
            let mut acts = Vec::new();
            for _ in 0..roll(3) {
                acts.push(if roll(3) == 0 { Act::Change(roll(of as u64) as usize) } else { Act::Root });
            }
            let how = match roll(4) {
                0 => None,
                1 if failures && unfinished < 5 => Some(How::Fail(roll(u64::MAX))),
                _ => Some(How::Cut),
            };
            let stop = how.map(|how| Stop { at: roll(3 * world.told.parts.count_ones() as u64 + 8) as usize, how });
            let before = world.told;
            openings += 1;
            let flushes = world.run(way, &acts, stop).map_err(|lost| format!("seed {seed}, opening {turn}: {lost:?}"))?;
            let reached = stop.is_some_and(|stop| stop.at < flushes);
            unfinished = if world.told == before && reached { unfinished + 1 } else { 0 };
            // A cut that comes after the last flush loses nothing more.
            if stop.is_some_and(|stop| stop.how == How::Cut) || roll(4) == 0 {
                world.cut_once(roll(u64::MAX));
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

#[test]
fn the_long_runs_find_the_first_draft_out() {
    let lost = long_runs(Way::OwnSlot, 0..400, false).expect_err("the broken take-over was not found out");
    println!("{lost}");
}

/// Seven spares in a row that were cut but arrived: every slot shows the root,
/// and the eighth goes over one of them. Cuts alone lose nothing by it.
#[test]
fn more_cuts_in_a_row_than_there_are_places_for_spares() {
    let mut world = World::new(2, 3, 60);
    for turn in 0..20 {
        world.run(Way::Right, &[], Some(Stop { at: 2, how: How::Cut })).unwrap();
        let mut left = world.cut(1 << 20, 0);
        // All arrived, or from the eighth on all torn.
        let arrived = left.len() - 1;
        for world in &left {
            world.clone().run(Way::Right, &[], None).unwrap_or_else(|lost| panic!("turn {turn}: {lost:?}"));
        }
        world = left.swap_remove(arrived);
    }
}

/// What opens when slots do not read: never, for writing, anything before what
/// was told of.
#[test]
fn slots_that_do_not_read() {
    let geometry = Geometry::new(BLOCKS).unwrap();
    let mut unknown = 0;
    for stop in 0..8 {
        let mut world = World::new(2, 3, 5);
        world.run(Way::Right, &[Act::Root], Some(Stop { at: stop, how: How::Cut })).unwrap();
        for after in world.cut(256, 0).into_iter().step_by(if common::short() { 11 } else { 1 }) {
            for (part, ring, slot) in (0..2).flat_map(|part| (0..2).flat_map(move |ring| (4..16).map(move |slot| (part, ring, slot)))) {
                let mut after = after.clone();
                after.disks[part].bad.insert(geometry.slot(ring, slot));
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

fn verdict(disks: &[Disk], here: &[usize]) -> Verdict {
    let course = Rc::new(RefCell::new(Course::default()));
    let mut drives: Vec<Drive> = here.iter().map(|&part| Drive { disk: disks[part].clone(), course: course.clone() }).collect();
    let geometry = Geometry::new(BLOCKS).unwrap();
    let mut parts: Vec<Part<'_, Drive>> =
        drives.iter_mut().zip(here).map(|(dev, &part)| Part { id: id(part), dev, geometry }).collect();
    rings::look(&mut parts, &mut Root::read).verdict()
}

/// The lines of the table of 7.2 that a cut does not reach.
#[test]
fn parts_that_are_missing_old_or_copied() {
    // No root at all.
    assert_eq!(verdict(&[Disk::default(), Disk::default()], &[0, 1]), Verdict::Blank);
    let mut torn = Disk::default();
    torn.medium.insert(1, Held::Torn);
    assert_eq!(verdict(&[torn], &[0]), Verdict::NoRecord);

    let run = |world: &mut World, acts: &[Act]| world.run(Way::Right, acts, None).unwrap();
    let mut world = World::new(2, 3, 5);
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
    let both = World::new(2, 3, 5);
    let (mut one, mut two) = (both.clone(), both);
    run(&mut one, &[Act::Change(1)]);
    run(&mut two, &[Act::Change(0)]);
    assert_eq!(verdict(&[one.disks[0].clone(), two.disks[1].clone()], &[0, 1]), Verdict::ReadOnly(Why::TwoNewest));
}

/// A roll-back first makes sure of the root it goes to, which reads may show
/// from the cache alone.
#[test]
fn a_roll_back_that_is_cut() {
    let geometry = Geometry::new(BLOCKS).unwrap();
    let mut world = World::new(2, 3, 5);
    world.run(Way::Right, &[Act::Root, Act::Root, Act::Root], None).unwrap();
    // Root 6 is shown and is not on the medium: 5 is, which step 3 left alone.
    for disk in &mut world.disks {
        for ring in 0..2 {
            let block = geometry.slot(ring, 6);
            let held = disk.medium.remove(&block).unwrap();
            disk.waiting.push(Write { block, held, given_up: true, shown: true });
        }
    }
    for stop in (0..6).map(|at| Some(Stop { at, how: How::Cut })).chain([None]) {
        let course = Rc::new(RefCell::new(Course { stop, ..Course::default() }));
        let mut drives: Vec<Drive> = world.disks.iter().map(|disk| Drive { disk: disk.clone(), course: course.clone() }).collect();
        let mut parts: Vec<Part<'_, Drive>> =
            drives.iter_mut().enumerate().map(|(part, dev)| Part { id: id(part), dev, geometry }).collect();
        let found = rings::look(&mut parts, &mut Root::read);
        let to = found.records().iter().position(|root| root.sequence == 6).unwrap();
        let root = found.records()[to];
        let done = rings::roll_back(&mut parts, &found, to, &root.block());
        assert_eq!(done.is_ok(), stop.is_none());
        drop(parts);
        let mut after = world.clone();
        after.disks = drives.into_iter().map(|drive| drive.disk).collect();
        for left in after.cut(256, 0) {
            let shown = |of: u64| {
                left.disks.iter().all(|disk| disk.medium.values().any(|held| matches!(held, Held::Root(root) if root.sequence == of)))
            };
            // The spare goes over root 8. Root 7 is erased, and only after root 6 is safe.
            assert!(shown(7) || shown(6), "stop {stop:?}: root 7 went before root 6 was safe");
            if stop.is_none() {
                assert!(matches!(verdict(&left.disks, &[0, 1]), Verdict::Opens(_)));
                assert!(shown(6) && !shown(7) && !shown(8));
            }
        }
    }
}
