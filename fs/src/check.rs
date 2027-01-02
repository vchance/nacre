//! The checker, the scrub and the export: three walks over everything a pool
//! keeps (`docs/filesystem.md` sections 8, 22 and 23).
//!
//! `check` is the reachability oracle: it walks the pool tree and every kept
//! commit and verifies every invariant of the format note, above all that
//! each block of the data area has exactly one owner and that the dead list
//! says exactly which blocks only older commits hold. `scrub` reads every
//! block once and compares its hash. `export` walks a directory and hands
//! everything below it to a sink, going on past what it cannot read.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::store::MATURE_RUNS;
use crate::Error;
use crate::device::{BLOCK, BlockDevice};
use crate::format::{
    ATTR_MAX, CommitRecord, INLINE_MAX, KIND_CHUNK, Kind, Label, NODE, NODE_BLOCKS, ObjectRecord, PartState, Pointer, REUSE_DELAY, RootRecord, SLOTS,
    TREE_POOL, TREE_VOLUME, VOLUME_MARKED, VolumeRecord, chunk_offset, entry_decode, item, key_numbers, name_ok, object_key_parts,
    table,
};
use crate::fs::{Fs, ROOT, VOLUME};
use crate::moved::Item;
use crate::ops::{Handle, Rights};
use crate::rings::{Record, SPARES};
use crate::store::Store;
use crate::tree::{Body, Link, Tree};

/// What `check` found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Every broken invariant, in words. Empty for a sound pool. At most 200
    /// are kept.
    pub errors: Vec<String>,
    /// What is not as it is written but breaks no rule: a root record that
    /// only one ring holds, as a power cut between the two writes, or damage
    /// to one copy, leaves it. The checkpoints that follow write over it.
    /// Also a label that does not read as this pool's: nothing writes it again.
    pub notes: Vec<String>,
    /// Kept commits walked.
    pub commits: u64,
    /// Tree nodes visited, the pool tree's included, counting a shared node
    /// once.
    pub nodes: u64,
    /// Chunks kept commits reach, counting a shared chunk once.
    pub chunks: u64,
    /// Blocks some kept commit reaches.
    pub volume_blocks: u64,
    /// Blocks of the pool tree.
    pub pool_blocks: u64,
    /// Free blocks, by the table on the disk.
    pub free_blocks: u64,
    /// Blocks waiting for reuse, by the table on the disk.
    pub waiting_blocks: u64,
    /// Blocks that lie elsewhere than at their own addresses.
    pub moved_blocks: u64,
}

/// What a block that does not read belongs to ([`Fs::unread_files`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unread {
    /// The kept commit that has it.
    pub commit: u64,
    /// The file, by one of its names; `None` where it is of the commit's own
    /// records, and anything in it may be lost.
    pub path: Option<String>,
}

impl CheckReport {
    /// Whether every invariant held.
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
    fn fault(&mut self, message: String) {
        if self.errors.len() < 200 {
            self.errors.push(message);
        }
    }
}

/// One block run whose hash was wrong or that could not be read or parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrubError {
    /// Virtual address of the run.
    pub address: u64,
    /// Blocks in it.
    pub blocks: u64,
    /// `"pool node"`, `"volume node"` or `"chunk"`.
    pub what: &'static str,
    /// The oldest kept commit that reaches it; 0 for the pool tree.
    pub commit: u64,
    /// The object a chunk belongs to; 0 for a node.
    pub object: u64,
    /// Why.
    pub error: Error,
}

/// One run of blocks the pool keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveRun {
    /// Virtual address of the run.
    pub address: u64,
    /// Blocks in it.
    pub blocks: u64,
    /// Bytes of it that are hashed.
    pub bytes: u64,
    /// `"pool node"`, `"volume node"` or `"chunk"`.
    pub what: &'static str,
    /// A node's level.
    pub level: u8,
    /// The oldest kept commit that reaches it; 0 for the pool tree.
    pub commit: u64,
}

/// What `scrub` found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Tree nodes read.
    pub nodes: u64,
    /// Chunks read.
    pub chunks: u64,
    /// Bytes read and hashed.
    pub bytes: u64,
    /// What failed.
    pub errors: Vec<ScrubError>,
}

/// Receives an exported tree.
pub trait ExportSink {
    /// A directory, by its path below the exported one (`""` is that one).
    fn dir(&mut self, path: &str);
    /// A file begins: its path and size. Its content follows in `data`
    /// calls, in order, then `end`.
    fn file(&mut self, path: &str, size: u64);
    /// The next bytes of the file.
    fn data(&mut self, bytes: &[u8]);
    /// The file is complete, or was cut short by an error just reported.
    fn end(&mut self);
    /// An attribute of the object at `path`.
    fn attr(&mut self, path: &str, name: &str, value: &[u8]);
    /// Something at `path` could not be read. The export goes on.
    fn error(&mut self, path: &str, error: Error);
}

/// How much an export carried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportCounts {
    /// Directories.
    pub dirs: u64,
    /// Files.
    pub files: u64,
    /// Bytes of file content.
    pub bytes: u64,
    /// Errors reported to the sink.
    pub errors: u64,
}

enum Seen<'a> {
    Node(&'a Pointer),
    Item(&'a [u8], &'a [u8]),
    Bad(&'a Pointer, Error),
}

fn claim(owners: &mut Owners, report: &mut CheckReport, start: u64, count: u64, who: u8, what: &str) {
    // On one part as a whole.
    let run = owners.parts.iter_mut().find_map(|(first, who)| {
        let from = usize::try_from(start.checked_sub(*first)?).ok()?;
        who.get_mut(from..from.checked_add(usize::try_from(count).ok()?)?)
    });
    match run.filter(|run| !run.is_empty()) {
        Some(run) => {
            for (block, slot) in (start..).zip(run) {
                if *slot != 0 {
                    report.fault(format!("block {block} has two owners: {what} and owner {slot}"));
                    break;
                }
                *slot = who;
            }
        }
        None => report.fault(format!("{what} at {start}+{count} leaves the data area")),
    }
}

/// Who owns each address: for each part its first, and from there on who, 0
/// nobody yet.
struct Owners {
    parts: Vec<(u64, Vec<u8>)>,
}

/// Calls `each` with the address of every node at and below `link`, in memory
/// or not, and with every item.
#[allow(clippy::type_complexity)]
fn below<D: BlockDevice>(
    link: &Link,
    st: &mut Store<D>,
    kind: u8,
    each: &mut dyn FnMut(Option<u64>, Option<(&[u8], &[u8])>),
) -> Result<(), Error> {
    let held;
    let node = match link {
        Link::Mem(node) => node,
        Link::Disk(pointer) => {
            held = st.load(pointer, kind)?;
            &*held
        }
    };
    each(Some(node.address), None);
    match &node.body {
        Body::Leaf(items) => items.iter().for_each(|(k, v)| each(None, Some((k, v)))),
        Body::Inner(children) => {
            for (_, child) in children {
                below(child, st, kind, each)?;
            }
        }
    }
    Ok(())
}

/// Visits every node and item below `pointer`, going on past what cannot be
/// read. `skip` is asked about each node before it is read.
fn walk<D: BlockDevice>(
    st: &mut Store<D>,
    kind: u8,
    pointer: &Pointer,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    skip: &mut dyn FnMut(&Pointer) -> bool,
    visit: &mut dyn FnMut(Seen<'_>),
) {
    if skip(pointer) {
        return;
    }
    let node = match st.load(pointer, kind) {
        Ok(node) => node,
        Err(error) => return visit(Seen::Bad(pointer, error)),
    };
    visit(Seen::Node(pointer));
    let outside = |k: &[u8]| low.is_some_and(|low| k < low) || high.is_some_and(|high| k >= high);
    match &node.body {
        Body::Leaf(items) => {
            for (k, v) in items {
                if outside(k) {
                    visit(Seen::Bad(pointer, Error::Corrupt("a key outside its node's range")));
                }
                visit(Seen::Item(k, v));
            }
        }
        Body::Inner(children) => {
            for (i, (k, child)) in children.iter().enumerate() {
                let Link::Disk(child) = child else { continue };
                // The first key need not be a lower bound of its subtree, so
                // it may lie below this node's own.
                if high.is_some_and(|high| k.as_slice() >= high) || (i > 0 && outside(k)) {
                    visit(Seen::Bad(pointer, Error::Corrupt("a key outside its node's range")));
                }
                // The first child also takes keys below its own.
                let below = if i == 0 { low } else { Some(k.as_slice()) };
                let above = children.get(i + 1).map(|next| next.0.as_slice()).or(high);
                walk(st, kind, child, below, above, skip, visit);
            }
        }
    }
}

/// A block run a kept commit reaches, and which commits do.
struct Run {
    blocks: u64,
    birth: u64,
    first: usize,
    last: usize,
    count: usize,
    /// A chunk of a file that keeps no history: only the head reaches it.
    plain: bool,
}

/// What one commit's tree holds, for the object rules of the format note's
/// section 6.
#[derive(Default)]
struct Objects {
    records: BTreeMap<u64, ObjectRecord>,
    entries: Vec<(u64, String, u64, Kind)>,
    inline: BTreeMap<u64, usize>,
    chunks: Vec<(u64, u64, u32)>,
    attrs: Vec<u64>,
}

impl<D: BlockDevice> Fs<D> {
    /// Verifies every invariant of the pool as it is on the device. `Busy`
    /// if there are changes that are in no checkpoint yet. Reads every node
    /// of every kept commit; does not read file content (`scrub` does).
    pub fn check(&mut self) -> Result<CheckReport, Error> {
        if self.unsaved() || self.failed || self.st.write_failed {
            return Err(Error::Busy);
        }
        self.st.forget_nodes();
        let mut report = CheckReport::default();
        let mut owner = Owners {
            parts: self.st.parts.iter().map(|part| (part.geo.first, alloc::vec![0u8; part.geo.data_blocks() as usize])).collect(),
        };

        // The labels (a part is found by either), and the rings of each part.
        let mut block = alloc::vec![0u8; BLOCK];
        let mut slots = alloc::vec![0u8; SLOTS as usize * BLOCK];
        let several = self.st.parts.len() > 1;
        // What a ring is called, and its records by slot.
        let mut rings: Vec<(String, Vec<Option<RootRecord>>)> = Vec::new();
        for (number, part) in self.st.parts.iter_mut().enumerate() {
            let on = if several { format!("part {}: ", number + 1) } else { String::new() };
            for at in part.geo.labels() {
                let read = part.dev.read(at, &mut block);
                if read.is_err() || Label::decode(&block).ok() != Some(part.label) {
                    report.notes.push(format!("{on}the label at block {at} is damaged"));
                }
            }
            for ring in 0..2 {
                let name = format!("{on}ring {ring}");
                let mut found = Vec::new();
                match part.dev.read(part.geo.slot(ring, 0), &mut slots) {
                    Ok(()) => {
                        for slot in slots.chunks_exact(BLOCK) {
                            let record = RootRecord::decode(slot, self.st.verify);
                            found.push(record.ok().flatten().filter(|r| r.pool == self.label.pool));
                        }
                    }
                    Err(error) => report.fault(format!("{name} cannot be read: {error:?}")),
                }
                rings.push((name, found));
            }
        }
        // The root in use.
        let mut root = None;
        // The different records, by number: a spare copy is the same one.
        let mut known: BTreeMap<u64, RootRecord> = BTreeMap::new();
        // Whether every part that a record names has it. One that it names may
        // be none of the parts in use.
        let complete = |record: &RootRecord| {
            record.named().iter().all(|id| {
                let part = self.st.parts.iter().position(|part| part.label.part == *id);
                part.is_some_and(|part| rings[2 * part..][..2].iter().flat_map(|(_, ring)| ring).flatten().any(|other| other == record))
            })
        };
        for (slot, record) in rings.iter().flat_map(|(_, ring)| ring.iter().enumerate()) {
            let Some(record) = *record else { continue };
            // In its own slot, or where a take-over puts the spare copy.
            let on = (slot as u64 + SLOTS - record.sequence % SLOTS) % SLOTS;
            if on != 0 && !SPARES.contains(&on) {
                report.fault(format!("root {} is in slot {slot}", record.sequence));
            }
            // What a cut left that came while the next root was written to one
            // part after another (format note, 7.2). The take-over erases it.
            if record.sequence == self.seq + 1 && self.doubt.is_some() && !complete(&record) {
                report.notes.push(format!(
                    "root {} is not on all the parts that it names, and does not count: the power went while it was written, or, \
                     if it had been answered as durable, a part has lost it",
                    record.sequence
                ));
                continue;
            }
            if known.insert(record.sequence, record).is_some_and(|other| other != record) {
                report.fault(format!("the rings differ for sequence {}", record.sequence));
            }
            if record.sequence > self.seq {
                report.fault(format!("root {} is newer than the root in use, {}", record.sequence, self.seq));
            }
            if record.sequence == self.seq {
                root = Some(record);
            }
        }
        for (name, found) in &rings {
            let held = found.get((self.seq % SLOTS) as usize).copied().flatten();
            if !found.is_empty() && held.is_none_or(|r| r.sequence != self.seq) {
                report.notes.push(format!("{name} does not hold root {}", self.seq));
            }
        }
        let Some(root) = root else {
            report.fault(format!("no root record for sequence {}", self.seq));
            return Ok(report);
        };
        // It is on every part that it names, in one place at least.
        for (number, both) in rings.chunks(2).enumerate() {
            if several && !both.iter().flat_map(|(_, ring)| ring).flatten().any(|record| *record == root) {
                report.fault(format!("part {} does not have root {}", number + 1, self.seq));
            }
        }
        let parts: Vec<_> = self.st.parts.iter().map(|part| (part.label.part, part.geo.first, part.geo.data_blocks())).collect();
        let needed = root.parts.iter().filter(|part| part.state != PartState::Out);
        if !needed.map(|part| (part.id, part.first, part.blocks)).eq(parts) || *root.parts != *self.parts() {
            report.fault("the root's table of parts is not that of the parts in use".into());
        }

        // The pool tree.
        let mut last: Option<Vec<u8>> = None;
        let mut volume = None;
        let mut commits: Vec<CommitRecord> = Vec::new();
        let mut pins: Vec<(String, u64)> = Vec::new();
        // Dead list: (address) -> (death, birth, blocks).
        let mut dead: BTreeMap<u64, (u64, u64, u64)> = BTreeMap::new();
        let mut free: Vec<(u64, u64)> = Vec::new();
        let mut waiting: Vec<(u64, u64, u64)> = Vec::new();
        let mut items: Vec<Item> = Vec::new();
        let mut pool_nodes: Vec<Pointer> = Vec::new();
        let seq = self.seq;
        {
            let report = &mut report;
            walk(&mut self.st, TREE_POOL, &root.tree, None, None, &mut |_| false, &mut |seen| match seen {
                Seen::Node(pointer) => {
                    if pointer.birth > seq {
                        report.fault(format!("pool node at {} is born after the root", pointer.address));
                    }
                    pool_nodes.push(*pointer);
                }
                Seen::Bad(pointer, error) => report.fault(format!("pool node at {}: {error}", pointer.address)),
                Seen::Item(k, v) => {
                    if last.as_deref().is_some_and(|last| last >= k) {
                        report.fault(format!("pool tree keys out of order at {k:02x?}"));
                    }
                    last = Some(k.to_vec());
                    let fine = (|| -> Result<(), Error> {
                        let bad = Error::Corrupt("pool tree item");
                        match k[0] {
                            table::VOLUME => {
                                let ([id], rest) = key_numbers::<1>(k)?;
                                if id != VOLUME || !rest.is_empty() || volume.is_some() {
                                    return Err(bad);
                                }
                                volume = Some(VolumeRecord::decode(v)?);
                            }
                            table::COMMIT => {
                                let ([id, sequence], rest) = key_numbers::<2>(k)?;
                                let record = CommitRecord::decode(v)?;
                                if id != VOLUME || !rest.is_empty() || record.sequence != sequence {
                                    return Err(bad);
                                }
                                commits.push(record);
                            }
                            table::PIN => {
                                let ([id], name) = key_numbers::<1>(k)?;
                                let name = core::str::from_utf8(name).map_err(|_| bad)?;
                                let sequence = <[u8; 8]>::try_from(v).map_err(|_| bad)?;
                                if id != VOLUME || !name_ok(name) {
                                    return Err(bad);
                                }
                                pins.push((name.into(), u64::from_le_bytes(sequence)));
                            }
                            table::DEAD => {
                                let ([id, death, birth, address], rest) = key_numbers::<4>(k)?;
                                let count = u64::from(u32::from_le_bytes(<[u8; 4]>::try_from(v).map_err(|_| bad)?));
                                if id != VOLUME || !rest.is_empty() || dead.insert(address, (death, birth, count)).is_some() {
                                    return Err(bad);
                                }
                            }
                            table::FREE => {
                                let ([start], rest) = key_numbers::<1>(k)?;
                                let count = u64::from_le_bytes(<[u8; 8]>::try_from(v).map_err(|_| bad)?);
                                if !rest.is_empty() {
                                    return Err(bad);
                                }
                                free.push((start, count));
                            }
                            table::WAITING => {
                                let ([sequence, start], rest) = key_numbers::<2>(k)?;
                                let count = u64::from_le_bytes(<[u8; 8]>::try_from(v).map_err(|_| bad)?);
                                if !rest.is_empty() {
                                    return Err(bad);
                                }
                                waiting.push((sequence, start, count));
                            }
                            table::MOVED => items.push(Item::decode(k, v)?),
                            _ => return Err(bad),
                        }
                        Ok(())
                    })();
                    if let Err(error) = fine {
                        report.fault(format!("pool tree item {k:02x?}: {error}"));
                    }
                }
            });
        }
        for pointer in &pool_nodes {
            claim(&mut owner, &mut report, pointer.address, pointer.blocks(), 3, "a pool tree node");
            report.pool_blocks += pointer.blocks();
            report.nodes += 1;
        }
        let mut end_of_last = None;
        for &(start, count) in &free {
            if end_of_last.is_some_and(|end| end >= start) {
                report.fault(format!("free runs touch or overlap at {start}"));
            }
            end_of_last = start.checked_add(count);
            claim(&mut owner, &mut report, start, count, 1, "a free run");
            report.free_blocks += count;
        }
        // Before a root is written, what was due at the root before it is free
        // (format note, section 8): that one was known to be on the medium.
        let (mut overdue, mut first_overdue) = (0u64, None);
        for &(sequence, start, count) in &waiting {
            if sequence > seq {
                report.fault(format!("a run waits since {sequence}, after the root"));
            }
            if sequence.checked_add(REUSE_DELAY).is_some_and(|until| until < seq) {
                overdue += 1;
                first_overdue.get_or_insert(sequence);
            }
            claim(&mut owner, &mut report, start, count, 2, "a waiting run");
            report.waiting_blocks += count;
        }
        if let Some(sequence) = first_overdue {
            let words = format!("{overdue} runs, the first freed at {sequence}, are still waiting at {seq}");
            // A checkpoint frees only so many. A pool too small to have more
            // runs than that leaves none; on a larger one the tables alone
            // cannot say whether these are what was left over.
            if self.st.data_blocks() <= MATURE_RUNS as u64 {
                report.fault(words);
            } else {
                report.notes.push(words);
            }
        }
        if report.free_blocks != root.free || report.waiting_blocks != root.waiting {
            report.fault(format!(
                "the root says {} free and {} waiting; the tables say {} and {}",
                root.free, root.waiting, report.free_blocks, report.waiting_blocks
            ));
        }
        // The moved table, and how many blocks of each item a commit reaches.
        let parts = root.parts;
        let of = |at: u64| parts.iter().position(|part| part.addresses().contains(&at));
        for pointer in &pool_nodes {
            if of(pointer.address).is_some_and(|part| parts[part].state == PartState::Emptied) {
                report.fault(format!("the pool tree node at {} is on a part that is emptied", pointer.address));
            }
        }
        for &(_, start, count) in &waiting {
            if of(start).is_some_and(|part| parts[part].state == PartState::Emptied) {
                report.fault(format!("{count} blocks from {start} wait, on a part that is emptied"));
            }
        }
        if !self.st.space.counts_are_right() {
            report.fault("free or waiting blocks in memory are not as many as their runs say".into());
        }
        let mut reached: BTreeMap<u64, (Item, u64)> = BTreeMap::new();
        let mut held = alloc::vec![0u64; parts.len()];
        let mut end_of_last = 0;
        for item in &items {
            if item.at < end_of_last {
                report.fault(format!("moved items overlap at {}", item.at));
            }
            end_of_last = item.at + item.count;
            claim(&mut owner, &mut report, item.place, item.count, 5, "a new place");
            if !of(item.place).is_some_and(|part| matches!(parts[part].state, PartState::InUse | PartState::Leaving)) {
                report.fault(format!("the new place {} of {} is on no part that may have one", item.place, item.at));
            }
            let (first, last) = (of(item.at), of(end_of_last - 1));
            if first != last {
                report.fault(format!("the moved item at {} is not of one part", item.at));
            } else if let Some(part) = first {
                held[part] += item.count;
                if parts[part].state != PartState::Out {
                    claim(&mut owner, &mut report, item.at, item.count, 6, "a moved address");
                }
            }
            report.moved_blocks += item.count;
            reached.insert(item.at, (*item, 0));
        }
        if (root.moved, root.moved_entries) != (report.moved_blocks, items.len() as u64)
            || (root.moved, root.moved_entries) != (self.st.moved.blocks, self.st.moved.entries)
            || !parts.iter().map(|part| part.held).eq(held.iter().copied())
        {
            report.fault(format!(
                "the root says {} blocks moved by {} items, {:?} of them held; the table says {}, {} and {held:?}",
                root.moved,
                root.moved_entries,
                parts.iter().map(|part| part.held).collect::<Vec<_>>(),
                report.moved_blocks,
                items.len()
            ));
        }
        // What is in memory must be what the tables say, with the runs whose
        // wait is over made free.
        let matured: u64 = waiting
            .iter()
            .filter(|w| self.doubt.is_none() && w.0.checked_add(REUSE_DELAY).is_some_and(|until| until <= seq))
            .take(MATURE_RUNS)
            .map(|w| w.2)
            .sum();
        if self.st.space.free_blocks != report.free_blocks + matured
            || self.st.space.waiting_blocks + matured != report.waiting_blocks
        {
            report.fault(format!(
                "free space in memory ({} free, {} waiting) is not the tables' ({}, {}, {} due)",
                self.st.space.free_blocks, self.st.space.waiting_blocks, report.free_blocks, report.waiting_blocks, matured
            ));
        }

        let Some(volume) = volume else {
            report.fault("no volume record".into());
            return Ok(report);
        };
        if volume != self.vol {
            report.fault("the volume record on the disk is not the one in memory".into());
        }
        let kept: Vec<u64> = commits.iter().map(|c| c.sequence).collect();
        if kept.iter().copied().collect::<BTreeSet<u64>>() != self.commits {
            report.fault("the commit table on the disk is not the one in memory".into());
        }
        if kept.last() != Some(&volume.head) {
            report.fault(format!("the head is {} but the newest commit is {:?}", volume.head, kept.last()));
        }
        for (i, commit) in commits.iter().enumerate() {
            if commit.sequence > seq || commit.tree.birth > commit.sequence {
                report.fault(format!("commit {} is from the future", commit.sequence));
            }
            if commit.next_object > volume.next_object {
                report.fault(format!("commit {} has object ids the volume has not handed out", commit.sequence));
            }
            if let Some(parent) = commits.iter().find(|c| c.sequence == commit.parent) {
                if parent.id() != commit.parent_id {
                    report.fault(format!("commit {}'s parent id is not commit {}'s id", commit.sequence, commit.parent));
                }
            }
            if i > 0 && commit.parent < commits[i - 1].sequence {
                // The parent was the head when this commit was made, so no
                // commit that is still kept lies between them.
                report.fault(format!("commit {}'s parent {} is older than a kept commit before it", commit.sequence, commit.parent));
            }
        }
        for (name, sequence) in &pins {
            if !kept.contains(sequence) {
                report.fault(format!("pin {name:?} names commit {sequence}, which is not kept"));
            }
        }

        // Every kept commit.
        let mut runs: BTreeMap<u64, Run> = BTreeMap::new();
        let newest = commits.len().saturating_sub(1);
        for (index, commit) in commits.iter().enumerate() {
            report.commits += 1;
            let mut objects = Objects::default();
            let mut last: Option<Vec<u8>> = None;
            let at = commit.sequence;
            {
                let report = &mut report;
                let runs = &mut runs;
                let mut reach = |report: &mut CheckReport, pointer: &Pointer, what: &str, plain: bool| {
                    if pointer.birth > at {
                        report.fault(format!("commit {at}: {what} at {} is born at {}", pointer.address, pointer.birth));
                    }
                    let run = runs.entry(pointer.address).or_insert(Run {
                        blocks: pointer.blocks(),
                        birth: pointer.birth,
                        first: index,
                        last: index,
                        count: 0,
                        plain,
                    });
                    if run.blocks != pointer.blocks() || run.birth != pointer.birth {
                        report.fault(format!("commit {at}: {what} at {} differs from an older commit's", pointer.address));
                    }
                    if run.count == 0 {
                        if what == "a node" {
                            report.nodes += 1;
                        } else {
                            report.chunks += 1;
                        }
                    }
                    if run.last != index || run.count == 0 {
                        run.last = index;
                        run.count += 1;
                    } else {
                        report.fault(format!("commit {at}: {what} at {} is reached twice", pointer.address));
                    }
                };
                let mut nodes: Vec<Pointer> = Vec::new();
                let mut items: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                walk(&mut self.st, TREE_VOLUME, &commit.tree, None, None, &mut |_| false, &mut |seen| match seen {
                    Seen::Node(pointer) => nodes.push(*pointer),
                    Seen::Bad(pointer, error) => report.fault(format!("commit {at}: node at {}: {error}", pointer.address)),
                    Seen::Item(k, v) => items.push((k.to_vec(), v.to_vec())),
                });
                for pointer in &nodes {
                    reach(report, pointer, "a node", false);
                }
                for (k, v) in &items {
                    if last.as_deref().is_some_and(|last| last >= k.as_slice()) {
                        report.fault(format!("commit {at}: keys out of order at {k:02x?}"));
                    }
                    last = Some(k.clone());
                    let fine = (|| -> Result<(), Error> {
                        let bad = Error::Corrupt("volume tree item");
                        let (id, kind, rest) = object_key_parts(k)?;
                        if id == 0 {
                            return Err(bad);
                        }
                        match kind {
                            item::RECORD if rest.is_empty() => {
                                let record = ObjectRecord::decode(v)?;
                                if (record.no_history() || record.never_purge()) && volume.flags & VOLUME_MARKED == 0 {
                                    report.fault(format!("commit {at}: object {id} is marked and the volume record does not say so"));
                                }
                                objects.records.insert(id, record);
                            }
                            item::ATTR => {
                                let name = core::str::from_utf8(rest).map_err(|_| bad)?;
                                if !name_ok(name) || v.len() > ATTR_MAX {
                                    return Err(bad);
                                }
                                objects.attrs.push(id);
                            }
                            item::ENTRY => {
                                let name = core::str::from_utf8(rest).map_err(|_| bad)?;
                                let (object, kind) = entry_decode(v)?;
                                if !name_ok(name) {
                                    return Err(bad);
                                }
                                objects.entries.push((id, name.into(), object, kind));
                            }
                            item::CHUNK => {
                                let offset = chunk_offset(rest)?;
                                let pointer = Pointer::decode(v)?;
                                if pointer.kind != KIND_CHUNK {
                                    return Err(bad);
                                }
                                // A file that keeps no history: its chunks
                                // are the head's alone. What an older commit
                                // names was freed and may be anything now.
                                let plain = objects.records.get(&id).is_some_and(|record| record.no_history());
                                if !plain || index == newest {
                                    reach(report, &pointer, "a chunk", plain);
                                }
                                objects.chunks.push((id, offset, pointer.length));
                            }
                            item::INLINE if rest.is_empty() && v.len() <= INLINE_MAX => {
                                objects.inline.insert(id, v.len());
                            }
                            _ => return Err(bad),
                        }
                        Ok(())
                    })();
                    if let Err(error) = fine {
                        report.fault(format!("commit {at}: item {k:02x?}: {error}"));
                    }
                }
            }
            Self::check_objects(&mut report, commit, &objects);
        }

        // The dead list against what the commits reach.
        let head = commits.len().saturating_sub(1);
        let mut head_blocks = 0;
        let mut dead_blocks = 0;
        let mut end_of_last = 0;
        for (&address, run) in &runs {
            report.volume_blocks += run.blocks;
            if address < end_of_last {
                report.fault(format!("the run at {address} overlaps the one before it"));
            }
            end_of_last = address.saturating_add(run.blocks);
            // Each block at its own place, or moved.
            let mut at = address;
            while at < end_of_last {
                let here = reached.range_mut(..=at).next_back().map(|(_, entry)| entry).filter(|(item, _)| at < item.at + item.count);
                if let Some((item, blocks)) = here {
                    let end = end_of_last.min(item.at + item.count);
                    *blocks += end - at;
                    at = end;
                } else {
                    let end = reached.range(at..).next().map_or(end_of_last, |(&next, _)| next.min(end_of_last));
                    claim(&mut owner, &mut report, at, end - at, 4, "a block a commit reaches");
                    // The one thing that separating must never leave.
                    if of(at).is_some_and(|part| parts[part].state == PartState::Emptied) {
                        report.fault(format!("{} blocks from {at} are used, on a part that is emptied", end - at));
                    }
                    at = end;
                }
            }
            if run.count != run.last - run.first + 1 {
                report.fault(format!("the run at {address} is not reached by every commit between its first and last"));
            }
            let first = commits[run.first].sequence;
            if run.birth > first || (!run.plain && run.first > 0 && commits[run.first - 1].sequence >= run.birth) {
                report.fault(format!(
                    "the run at {address}, born at {}, is first reached by commit {first}",
                    run.birth
                ));
            }
            let listed = dead.remove(&address);
            if run.last == head {
                head_blocks += run.blocks;
                if listed.is_some() {
                    report.fault(format!("the run at {address} is in the dead list and the head reaches it"));
                }
            } else {
                dead_blocks += run.blocks;
                let last = commits[run.last].sequence;
                let next = commits[run.last + 1].sequence;
                match listed {
                    Some((death, birth, blocks)) => {
                        if birth != run.birth || blocks != run.blocks || !(last < death && death <= next) {
                            report.fault(format!(
                                "the dead-list item for {address} says born {birth}, died {death}, {blocks} blocks; \
                                 the commits say born {}, last reached by {last}, {} blocks",
                                run.birth, run.blocks
                            ));
                        }
                    }
                    None => report.fault(format!(
                        "the run at {address}, last reached by commit {last}, is not in the dead list"
                    )),
                }
            }
        }
        for (address, (death, birth, _)) in &dead {
            report.fault(format!(
                "the dead list holds {address} (born {birth}, died {death}), which no kept commit reaches"
            ));
        }
        if head_blocks != volume.head_blocks || dead_blocks != volume.dead_blocks {
            report.fault(format!(
                "the volume record says {} head and {} dead blocks; the commits reach {} and {}",
                volume.head_blocks, volume.dead_blocks, head_blocks, dead_blocks
            ));
        }
        for (item, blocks) in reached.values().filter(|(item, blocks)| *blocks != item.count) {
            report.fault(format!("kept commits reach {blocks} of the {} blocks moved from {}", item.count, item.at));
        }
        // The addresses of a part that is emptied may be in no table.
        let whole = owner.parts.iter().filter(|(first, _)| of(*first).is_none_or(|part| parts[part].state != PartState::Emptied));
        let mut lone = whole.flat_map(|(first, who)| (*first..).zip(who)).filter(|(_, who)| **who == 0);
        if let Some((first, _)) = lone.next() {
            let unowned = 1 + lone.count();
            report.fault(format!("{unowned} blocks have no owner, the first at {first}"));
        }
        Ok(report)
    }

    /// The table of the format note's section 8 as it is in memory, with what no
    /// checkpoint has written yet: that every address of a part is exactly one of
    /// free, waiting, a node of the pool's tree, used at its own place by a kept
    /// commit or the head, held, or a new place; that every moved address is used;
    /// and that the counters say the same. Nothing of when a block may be used
    /// again, nor of what lies at a new place: the power cuts and [`Fs::scrub`]
    /// are for those. Answers what is not so. [`Fs::check`] asks the same of the medium,
    /// and only when everything is written. It walks every kept commit: for
    /// tests, after each step they take.
    #[doc(hidden)]
    pub fn blocks_add_up(&mut self) -> Result<Vec<String>, Error> {
        let mut report = CheckReport::default();
        let mut owner =
            Owners { parts: self.st.table.iter().map(|part| (part.first, alloc::vec![0u8; part.blocks as usize])).collect() };
        if !self.st.space.counts_are_right() {
            report.fault("free or waiting blocks are not as many as the runs say".into());
        }
        let (free, waiting) = self.st.space.every_run();
        for (runs, who, what) in [(free, 1, "a free run"), (waiting, 2, "a waiting run")] {
            for (at, count) in runs {
                claim(&mut owner, &mut report, at, count, who, what);
            }
        }
        // What the pool's tree has replaced waits from the next checkpoint on.
        for pointer in &self.pool.freed {
            claim(&mut owner, &mut report, pointer.address, pointer.blocks(), 2, "a replaced node of the pool tree");
        }
        let mut nodes = Vec::new();
        below(&self.pool.root, &mut self.st, TREE_POOL, &mut |at, _| nodes.extend(at))?;
        for at in nodes {
            claim(&mut owner, &mut report, at, NODE_BLOCKS, 3, "a pool tree node");
        }

        // What the kept commits and the head use, by address.
        let mut used: BTreeMap<u64, u64> = BTreeMap::new();
        let mut trees = Vec::new();
        for commit in self.commits.clone() {
            trees.push((commit == self.vol.head && !self.vol_dirty, Link::Disk(self.commit_record(commit)?.tree)));
        }
        for (head, tree) in trees.iter().map(|(head, tree)| (*head, tree)).chain([(true, &self.tree.root)]) {
            let (mut plain, mut bad) = (false, None);
            below(tree, &mut self.st, TREE_VOLUME, &mut |at, item| {
                used.extend(at.map(|at| (at, NODE_BLOCKS)));
                let Some((k, v)) = item else { return };
                match object_key_parts(k) {
                    Ok((_, item::RECORD, _)) => plain = ObjectRecord::decode(v).is_ok_and(|record| record.no_history()),
                    // Those of a file without history are the head's alone.
                    Ok((_, item::CHUNK, _)) if head || !plain => match Pointer::decode(v) {
                        Ok(pointer) => drop(used.insert(pointer.address, pointer.blocks())),
                        Err(error) => bad = Some(error),
                    },
                    _ => {}
                }
            })?;
            if let Some(error) = bad {
                return Err(error);
            }
        }

        let table = self.st.table;
        let state = |at: u64| table.iter().find(|part| part.addresses().contains(&at)).map(|part| part.state);
        let shut = table.iter().find(|part| matches!(part.state, PartState::Leaving | PartState::Emptied)).map(|part| part.addresses());
        if self.st.space.closed_part() != shut {
            report.fault(format!("{:?} is closed, and {shut:?} is leaving or emptied", self.st.space.closed_part()));
        }
        let mut items: BTreeMap<u64, u64> = BTreeMap::new();
        let mut held = alloc::vec![0u64; owner.parts.len()];
        let mut moved = (0, 0);
        let mut from = 0;
        while let Some(item) = self.st.next_item(from)? {
            from = item.at + item.count;
            moved = (moved.0 + item.count, moved.1 + 1);
            if let Some(part) = table.iter().position(|part| part.addresses().contains(&item.at)) {
                held[part] += item.count;
            }
            claim(&mut owner, &mut report, item.place, item.count, 5, "a new place");
            if !matches!(state(item.place), Some(PartState::InUse | PartState::Leaving)) {
                report.fault(format!("the new place {} of {} is on no part that may have one", item.place, item.at));
            }
            if !matches!(state(item.at), None | Some(PartState::Out)) {
                claim(&mut owner, &mut report, item.at, item.count, 6, "a moved address");
            }
            items.insert(item.at, item.count);
        }
        if moved != (self.st.moved.blocks, self.st.moved.entries) || !table.iter().map(|part| part.held).eq(held.iter().copied()) {
            report.fault(format!("the items say {moved:?} blocks and entries, and {held:?} held: the counters do not"));
        }
        for (&address, &blocks) in &used {
            for (at, count, place) in self.st.split(address, blocks)? {
                if place.is_none() {
                    claim(&mut owner, &mut report, at, count, 4, "a block that is used");
                    if state(at) == Some(PartState::Emptied) {
                        report.fault(format!("{count} blocks from {at} are used, on a part that is emptied"));
                    }
                } else if let Some((_, left)) = items.range_mut(..=at).next_back() {
                    *left = left.saturating_sub(count);
                }
            }
        }
        for (at, left) in items.iter().filter(|(_, left)| **left != 0) {
            report.fault(format!("{left} blocks of the item for {at} are used by nothing"));
        }
        for (part, (first, who)) in table.iter().zip(&owner.parts) {
            let lone = who.iter().filter(|&&who| who == 0).count();
            if lone != 0 && matches!(part.state, PartState::InUse | PartState::Leaving) {
                let at = who.iter().position(|&who| who == 0).unwrap_or(0) as u64;
                report.fault(format!("{lone} blocks of a part are nothing, the first at {}", first + at));
            }
            if part.state == PartState::Emptied && who.iter().any(|who| matches!(who, 2..=5)) {
                report.fault("a part that is emptied has more than free and moved addresses".into());
            }
            // Its moved addresses are not claimed above.
            if part.state == PartState::Out && who.iter().any(|&who| who != 0) {
                report.fault("a part that is out has an address that is not moved".into());
            }
        }
        Ok(report.errors)
    }

    /// The different pointers of kept commits to runs with one of `places`.
    pub(crate) fn pointers_into(&mut self, places: core::ops::Range<u64>) -> Result<Vec<Pointer>, Error> {
        let mut found: Vec<Pointer> = Vec::new();
        let mut done: BTreeSet<u64> = BTreeSet::new();
        for commit in self.commits.clone() {
            let tree = self.commit_record(commit)?.tree;
            let mut fresh = Vec::new();
            let mut take = |pointer: Pointer| {
                let hit = pointer.address < places.end && places.start < pointer.address + pointer.blocks();
                if hit && !found.contains(&pointer) {
                    found.push(pointer);
                }
            };
            walk(&mut self.st, TREE_VOLUME, &tree, None, None, &mut |pointer| done.contains(&pointer.address), &mut |seen| match seen {
                Seen::Node(pointer) => {
                    fresh.push(pointer.address);
                    take(*pointer);
                }
                // It may be the one that is asked about.
                Seen::Bad(pointer, _) => take(*pointer),
                Seen::Item(k, v) => {
                    if let (Ok((_, item::CHUNK, _)), Ok(pointer)) = (object_key_parts(k), Pointer::decode(v)) {
                        take(pointer);
                    }
                }
            });
            done.extend(fresh);
        }
        Ok(found)
    }

    /// The files and versions that have one of the blocks which the move of a
    /// part found not to read, for the person who is asked to give them up. It
    /// reads the records of every kept commit.
    pub fn unread_files(&mut self) -> Result<Vec<Unread>, Error> {
        let bad: BTreeSet<u64> = self.unread().into_iter().collect();
        let mut found = Vec::new();
        if bad.is_empty() {
            return Ok(found);
        }
        // A node in memory would hide that its block does not read.
        self.st.forget_nodes();
        let hit = |pointer: &Pointer| bad.range(pointer.address..pointer.address + pointer.blocks()).next().is_some();
        for commit in self.commits.clone() {
            let tree = self.commit_record(commit)?.tree;
            // Each name by its object, and the files that are hit.
            let mut names: BTreeMap<u64, (u64, String)> = BTreeMap::new();
            let mut files: BTreeSet<u64> = BTreeSet::new();
            let (mut records, mut plain) = (false, false);
            let head = commit == self.vol.head;
            walk(&mut self.st, TREE_VOLUME, &tree, None, None, &mut |_| false, &mut |seen| match seen {
                Seen::Node(_) => {}
                Seen::Bad(..) => records = true,
                Seen::Item(k, v) => match object_key_parts(k) {
                    // A file's record comes before its chunks. Those of one
                    // without history are the head's alone.
                    Ok((_, item::RECORD, _)) => plain = ObjectRecord::decode(v).is_ok_and(|record| record.no_history()),
                    Ok((dir, item::ENTRY, name)) => {
                        if let (Ok((object, _)), Ok(name)) = (entry_decode(v), core::str::from_utf8(name)) {
                            names.insert(object, (dir, name.into()));
                        }
                    }
                    Ok((object, item::CHUNK, _)) if (head || !plain) && Pointer::decode(v).is_ok_and(|pointer| hit(&pointer)) => {
                        files.insert(object);
                    }
                    _ => {}
                },
            });
            if records {
                found.push(Unread { commit, path: None });
            }
            for file in files {
                let (mut path, mut at, mut depth) = (String::new(), file, 0);
                while let Some((dir, name)) = names.get(&at).filter(|_| depth < 4096) {
                    path = if path.is_empty() { name.clone() } else { format!("{name}/{path}") };
                    (at, depth) = (*dir, depth + 1);
                }
                found.push(Unread { commit, path: Some(path) });
            }
        }
        Ok(found)
    }

    fn check_objects(report: &mut CheckReport, commit: &CommitRecord, objects: &Objects) {
        let at = commit.sequence;
        let mut named: BTreeMap<u64, u32> = BTreeMap::new();
        let mut below: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for (dir, name, object, kind) in &objects.entries {
            match objects.records.get(dir) {
                Some(record) if record.kind == Kind::Dir => {}
                _ => report.fault(format!("commit {at}: entry {name:?} is in {dir}, which is not a directory")),
            }
            match objects.records.get(object) {
                Some(record) if record.kind == *kind => {
                    if *kind == Kind::Dir && record.parent != *dir {
                        report.fault(format!("commit {at}: directory {object} is in {dir} but says its parent is {}", record.parent));
                    }
                }
                _ => report.fault(format!("commit {at}: entry {name:?} in {dir} names {object}, which is not there or of another kind")),
            }
            *named.entry(*object).or_default() += 1;
            below.entry(*dir).or_default().push(*object);
        }
        match objects.records.get(&ROOT) {
            Some(record) if record.kind == Kind::Dir && record.parent == 0 => {}
            _ => report.fault(format!("commit {at}: no root directory")),
        }
        for (&id, record) in &objects.records {
            let names = named.get(&id).copied().unwrap_or(0);
            let expected = if id == ROOT { 0 } else { record.links };
            if names != expected {
                report.fault(format!("commit {at}: object {id} has {names} names and a link count of {}", record.links));
            }
            if id >= commit.next_object || record.created > record.changed || record.changed > at {
                report.fault(format!("commit {at}: object {id} has an id or a stamp from the future"));
            }
            match (record.inline(), objects.inline.get(&id)) {
                (true, Some(&length)) if length as u64 == record.size => {}
                (false, None) => {}
                _ => report.fault(format!("commit {at}: object {id}'s inline content does not match its record")),
            }
        }
        for id in objects.inline.keys().chain(objects.attrs.iter()) {
            if !objects.records.contains_key(id) {
                report.fault(format!("commit {at}: an item of object {id}, which has no record"));
            }
        }
        let mut stored: BTreeMap<u64, u64> = BTreeMap::new();
        for &(id, _, length) in &objects.chunks {
            *stored.entry(id).or_default() += u64::from(length);
        }
        for (id, record) in &objects.records {
            let sum = stored.get(id).copied().unwrap_or(0);
            if record.stored != sum {
                report.fault(format!("commit {at}: object {id} stores {sum} bytes and its record says {}", record.stored));
            }
        }
        for &(id, offset, length) in &objects.chunks {
            let fits = objects.records.get(&id).is_some_and(|record| {
                record.kind == Kind::File
                    && !record.inline()
                    && offset % record.chunk_size() == 0
                    && offset < record.size
                    && u64::from(length) <= record.chunk_size().min(record.size - offset)
            });
            if !fits {
                report.fault(format!("commit {at}: the chunk of object {id} at {offset} ({length} bytes) does not fit its file"));
            }
        }
        // Everything is below the root.
        let mut reached = BTreeSet::from([ROOT]);
        let mut queue = alloc::vec![ROOT];
        while let Some(dir) = queue.pop() {
            for &object in below.get(&dir).map(Vec::as_slice).unwrap_or(&[]) {
                if reached.insert(object) {
                    queue.push(object);
                }
            }
        }
        if let Some(lost) = objects.records.keys().find(|id| !reached.contains(id)) {
            report.fault(format!("commit {at}: object {lost} is not below the root"));
        }
    }

    /// Reads every block the pool keeps, once, and compares it with its
    /// hash: the pool tree and every kept commit, file content included.
    /// Reports what failed and goes on. Nothing is repaired: version 1 has
    /// one copy.
    pub fn scrub(&mut self) -> Result<ScrubReport, Error> {
        self.sweep(true, &mut |_| {})
    }

    /// Every run of blocks the pool keeps, each once: the pool tree's nodes
    /// and what the kept commits reach. For the host tool and for tests that
    /// damage a chosen kind of block.
    pub fn live_runs(&mut self) -> Result<Vec<LiveRun>, Error> {
        let mut runs = Vec::new();
        self.sweep(false, &mut |run| runs.push(run))?;
        Ok(runs)
    }

    fn sweep(&mut self, read_chunks: bool, each: &mut dyn FnMut(LiveRun)) -> Result<ScrubReport, Error> {
        self.st.forget_nodes();
        let mut report = ScrubReport::default();
        let mut done: BTreeSet<u64> = BTreeSet::new();
        let mut trees: Vec<(u64, u8, Pointer)> = Vec::new();
        match &self.pool.root {
            Link::Disk(pointer) => trees.push((0, TREE_POOL, *pointer)),
            Link::Mem(_) => return Err(Error::Busy),
        }
        for sequence in self.commits.clone() {
            match self.commit_record(sequence) {
                Ok(record) => trees.push((sequence, TREE_VOLUME, record.tree)),
                Err(error) => report.errors.push(ScrubError {
                    address: 0,
                    blocks: 0,
                    what: "pool node",
                    commit: sequence,
                    object: 0,
                    error,
                }),
            }
        }
        let flagged = self.vol.flags & VOLUME_MARKED != 0;
        let head = trees.last().filter(|tree| tree.1 == TREE_VOLUME).map(|tree| (tree.0, tree.2));
        for (commit, kind, root) in trees {
            let what = if kind == TREE_POOL { "pool node" } else { "volume node" };
            let mut chunks: Vec<(u64, Pointer, Vec<u8>, Vec<u8>)> = Vec::new();
            {
                let report = &mut report;
                let done = &mut done;
                // A node already read, with everything below it, is skipped.
                let mut fresh: Vec<u64> = Vec::new();
                walk(
                    &mut self.st,
                    kind,
                    &root,
                    None,
                    None,
                    &mut |pointer| done.contains(&pointer.address),
                    &mut |seen| match seen {
                        Seen::Node(pointer) => {
                            report.nodes += 1;
                            report.bytes += NODE as u64;
                            fresh.push(pointer.address);
                            each(LiveRun {
                                address: pointer.address,
                                blocks: pointer.blocks(),
                                bytes: NODE as u64,
                                what,
                                level: pointer.level,
                                commit,
                            });
                        }
                        Seen::Bad(pointer, error) => report.errors.push(ScrubError {
                            address: pointer.address,
                            blocks: pointer.blocks(),
                            what,
                            commit,
                            object: 0,
                            error,
                        }),
                        Seen::Item(k, v) => {
                            if kind == TREE_VOLUME {
                                if let Ok((object, item::CHUNK, _)) = object_key_parts(k) {
                                    if let Ok(pointer) = Pointer::decode(v) {
                                        chunks.push((object, pointer, k.to_vec(), v.to_vec()));
                                    }
                                }
                            }
                        }
                    },
                );
                done.extend(fresh);
            }
            // An older commit's chunks of a file that keeps no history are
            // kept only where the head still has the same ones.
            let stale = flagged && Some(commit) != head.map(|(sequence, _)| sequence);
            let mut owner = (0, false);
            for (object, pointer, k, v) in chunks {
                if done.contains(&pointer.address) {
                    continue;
                }
                if stale {
                    if owner.0 != object {
                        let record = Tree::open(root, TREE_VOLUME)
                            .get(&mut self.st, &crate::format::object_key(object, item::RECORD, &[]))
                            .ok()
                            .flatten()
                            .and_then(|bytes| ObjectRecord::decode(&bytes).ok());
                        owner = (object, record.is_some_and(|record| record.no_history()));
                    }
                    if owner.1 {
                        let now = head.and_then(|(_, tree)| Tree::open(tree, TREE_VOLUME).get(&mut self.st, &k).ok().flatten());
                        if now.as_deref() != Some(&v[..]) {
                            continue;
                        }
                    }
                }
                done.insert(pointer.address);
                each(LiveRun {
                    address: pointer.address,
                    blocks: pointer.blocks(),
                    bytes: u64::from(pointer.length),
                    what: "chunk",
                    level: 0,
                    commit,
                });
                if !read_chunks {
                    continue;
                }
                match self.st.read_run(&pointer) {
                    Ok(bytes) => {
                        report.chunks += 1;
                        report.bytes += bytes.len() as u64;
                    }
                    Err(error) => report.errors.push(ScrubError {
                        address: pointer.address,
                        blocks: pointer.blocks(),
                        what: "chunk",
                        commit,
                        object,
                        error,
                    }),
                }
            }
        }
        Ok(report)
    }

    /// Hands everything below `from` to `sink`: directories before what is
    /// in them, names in byte order. What cannot be read is reported to the
    /// sink and left out; the rest is still exported. Needs `READ`, `LIST`
    /// and `LOOKUP`. A file with several names is exported once for each.
    pub fn export(&mut self, from: &Handle, sink: &mut dyn ExportSink) -> Result<ExportCounts, Error> {
        if !from.rights().has(Rights::READ.with(Rights::LIST).with(Rights::LOOKUP)) {
            return Err(Error::Denied);
        }
        self.stat(None, from)?;
        let mut counts = ExportCounts::default();
        let mut seen = BTreeSet::from([from.id()]);
        let mut stack: Vec<(Handle, String)> = alloc::vec![(*from, String::new())];
        while let Some((handle, path)) = stack.pop() {
            let fail = |sink: &mut dyn ExportSink, counts: &mut ExportCounts, path: &str, error| {
                counts.errors += 1;
                sink.error(path, error);
            };
            match self.attrs(None, &handle) {
                Ok(attrs) => {
                    for (name, value) in attrs {
                        sink.attr(&path, &name, &value);
                    }
                }
                Err(error) => fail(sink, &mut counts, &path, error),
            }
            if handle.kind() == Kind::File {
                let size = match self.stat(None, &handle) {
                    Ok(stat) => stat.size,
                    Err(error) => {
                        fail(sink, &mut counts, &path, error);
                        continue;
                    }
                };
                counts.files += 1;
                sink.file(&path, size);
                let mut offset = 0;
                while offset < size {
                    match self.read(None, &handle, offset, 1 << 20) {
                        Ok(bytes) if !bytes.is_empty() => {
                            offset += bytes.len() as u64;
                            counts.bytes += bytes.len() as u64;
                            sink.data(&bytes);
                        }
                        Ok(_) => break,
                        Err(error) => {
                            fail(sink, &mut counts, &path, error);
                            break;
                        }
                    }
                }
                sink.end();
                continue;
            }
            counts.dirs += 1;
            sink.dir(&path);
            let mut entries = Vec::new();
            let mut after: Option<String> = None;
            loop {
                match self.list(None, &handle, after.as_deref(), 1024) {
                    Ok(batch) => {
                        let Some(last) = batch.last() else { break };
                        after = Some(last.name.clone());
                        entries.extend(batch);
                    }
                    Err(error) => {
                        fail(sink, &mut counts, &path, error);
                        break;
                    }
                }
            }
            // Pushed in reverse so that they are taken in name order.
            for entry in entries.into_iter().rev() {
                let below = if path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{path}/{}", entry.name)
                };
                if entry.kind == Kind::Dir && !seen.insert(entry.id) {
                    fail(sink, &mut counts, &below, Error::Corrupt("directories form a loop"));
                    continue;
                }
                match self.lookup(None, &handle, &entry.name) {
                    Ok(child) => stack.push((child, below)),
                    Err(error) => fail(sink, &mut counts, &below, error),
                }
            }
        }
        Ok(counts)
    }
}
