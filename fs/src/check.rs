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
    ATTR_MAX, CommitRecord, FEATURE_FILE_FLAGS, INLINE_MAX, KEY_MAX, KEY_MAX_V2, KIND_CHUNK, Kind, Label, NODE, ObjectRecord, Pointer, REUSE_DELAY,
    RootRecord, SLOTS, TREE_POOL, TREE_SNAPSHOT, TREE_VOLUME, VERSION_2, VolumeRecord, chunk_offset, entry_decode, item, key_numbers,
    name_ok, object_key_parts, past_parts, table,
};
use crate::fs::{Fs, ROOT, VOLUME};
use crate::ops::{Handle, Rights};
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

fn claim(owner: &mut [u8], report: &mut CheckReport, start: u64, count: u64, who: u8, what: &str) {
    let total = owner.len() as u64;
    match start.checked_add(count) {
        Some(end) if end <= total && count > 0 => {
            for block in start..end {
                let slot = &mut owner[block as usize];
                if *slot != 0 {
                    report.fault(format!("block {block} has two owners: {what} and owner {slot}"));
                    break;
                }
                *slot = who;
            }
        }
        _ => report.fault(format!("{what} at {start}+{count} leaves the data area")),
    }
}

/// Visits every node and item below `pointer`, going on past what cannot be
/// read. `skip` is asked about each node before it is read.
fn walk<D: BlockDevice>(
    st: &mut Store<D>,
    kind: u8,
    key_max: usize,
    pointer: &Pointer,
    low: Option<&[u8]>,
    high: Option<&[u8]>,
    skip: &mut dyn FnMut(&Pointer) -> bool,
    visit: &mut dyn FnMut(Seen<'_>),
) {
    st.key_max = key_max;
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
                walk(st, kind, key_max, child, below, above, skip, visit);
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
        if self.unsaved() || self.failed {
            return Err(Error::Busy);
        }
        self.st.forget_nodes();
        let mut report = CheckReport::default();
        let total = self.st.geo.data_blocks();
        // Who owns each block of the data area: 0 nobody yet.
        let mut owner = alloc::vec![0u8; total as usize];

        // The labels. The pool opens by either.
        let mut block = alloc::vec![0u8; BLOCK];
        for at in self.st.geo.labels() {
            let read = self.st.dev.read(at, &mut block);
            if read.is_err() || Label::decode(&block).ok() != Some(self.label) {
                report.notes.push(format!("the label at block {at} is damaged"));
            }
        }

        // The root in use, and the rings.
        let mut slots = alloc::vec![0u8; SLOTS as usize * BLOCK];
        let mut rings: [Vec<Option<RootRecord>>; 2] = [Vec::new(), Vec::new()];
        for (ring, found) in rings.iter_mut().enumerate() {
            match self.st.dev.read(self.st.geo.slot(ring, 0), &mut slots) {
                Ok(()) => {
                    for slot in 0..SLOTS as usize {
                        let record = RootRecord::decode(&slots[slot * BLOCK..(slot + 1) * BLOCK], self.st.verify);
                        found.push(record.ok().flatten().filter(|r| r.pool == self.label.pool));
                    }
                }
                Err(error) => report.fault(format!("ring {ring} cannot be read: {error:?}")),
            }
        }
        let mut root = None;
        for slot in 0..SLOTS as usize {
            let pair = [rings[0].get(slot).copied().flatten(), rings[1].get(slot).copied().flatten()];
            if let [Some(a), Some(b)] = pair {
                if a.sequence == b.sequence && a != b {
                    report.fault(format!("the rings differ for sequence {}", a.sequence));
                }
            }
            for record in pair.into_iter().flatten() {
                if record.sequence % SLOTS != slot as u64 {
                    report.fault(format!("root {} is in slot {slot}", record.sequence));
                }
                if record.sequence > self.seq {
                    report.fault(format!("root {} is newer than the root in use, {}", record.sequence, self.seq));
                }
                if record.sequence == self.seq {
                    root = Some(record);
                }
            }
        }
        for (ring, found) in rings.iter().enumerate() {
            let held = found.get((self.seq % SLOTS) as usize).copied().flatten();
            if !found.is_empty() && held.is_none_or(|r| r.sequence != self.seq) {
                report.notes.push(format!("ring {ring} does not hold root {}", self.seq));
            }
        }
        let Some(root) = root else {
            report.fault(format!("no root record for sequence {}", self.seq));
            return Ok(report);
        };

        // The pool tree.
        let mut last: Option<Vec<u8>> = None;
        let mut volume = None;
        let mut commits: Vec<CommitRecord> = Vec::new();
        let mut pins: Vec<(String, u64)> = Vec::new();
        // Dead list: (address) -> (death, birth, blocks).
        let mut dead: BTreeMap<u64, (u64, u64, u64)> = BTreeMap::new();
        let mut free: Vec<(u64, u64)> = Vec::new();
        let mut waiting: Vec<(u64, u64, u64)> = Vec::new();
        let mut pool_nodes: Vec<Pointer> = Vec::new();
        let mut held: Vec<(u64, u64, u64, u64)> = Vec::new();
        let seq = self.seq;
        {
            let report = &mut report;
            walk(&mut self.st, TREE_POOL, KEY_MAX, &root.tree, None, None, &mut |_| false, &mut |seen| match seen {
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
                            table::HELD if root.version == VERSION_2 => {
                                let ([id, death, birth, object], rest) = key_numbers::<4>(k)?;
                                let blocks = u64::from_le_bytes(<[u8; 8]>::try_from(v).map_err(|_| bad)?);
                                if id != VOLUME || !rest.is_empty() || death <= birth {
                                    return Err(bad);
                                }
                                held.push((object, death, birth, blocks));
                            }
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
        // An instance frees what is due once its own first root is flushed,
        // and its tables say so from its next root on. So only the first root
        // of an instance, which has another epoch than the root before it, can
        // hold runs that are older than that. Where the root before does not
        // read, nothing is said of their age.
        let settled = rings
            .iter()
            .filter_map(|ring| ring.get((seq.wrapping_sub(1) % SLOTS) as usize).copied().flatten())
            .any(|before| before.sequence.checked_add(1) == Some(seq) && before.epoch == root.epoch);
        let (mut overdue, mut first_overdue) = (0u64, None);
        for &(sequence, start, count) in &waiting {
            if sequence > seq {
                report.fault(format!("a run waits since {sequence}, after the root"));
            }
            if settled && sequence.checked_add(REUSE_DELAY).is_some_and(|until| until < seq) {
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
            if self.st.geo.data_blocks() <= MATURE_RUNS as u64 {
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

        if root.version == VERSION_2 {
            self.check_version2(&mut report, &root, &volume, &commits, &mut owner, &held, &mut dead);
            return Ok(report);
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
                walk(&mut self.st, TREE_VOLUME, KEY_MAX, &commit.tree, None, None, &mut |_| false, &mut |seen| match seen {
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
                                if (record.no_history() || record.never_purge()) && root.features[2] & FEATURE_FILE_FLAGS == 0 {
                                    report.fault(format!("commit {at}: object {id} is marked and the root lacks the feature flag"));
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
            Self::check_objects(&mut report, commit, &objects, false);
        }

        // The dead list against what the commits reach.
        let head = commits.len().saturating_sub(1);
        let mut head_blocks = 0;
        let mut dead_blocks = 0;
        for (&address, run) in &runs {
            report.volume_blocks += run.blocks;
            claim(&mut owner, &mut report, address, run.blocks, 4, "a block a commit reaches");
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
        let unowned = owner.iter().filter(|&&who| who == 0).count();
        if unowned != 0 {
            let first = owner.iter().position(|&who| who == 0).unwrap_or(0);
            report.fault(format!("{unowned} blocks have no owner, the first at {first}"));
        }
        Ok(report)
    }

    /// Section 14.5 at a version-2 root. Pool, free and waiting blocks are
    /// already claimed. Object-tree nodes, snapshot nodes and chunk runs are
    /// claimed here.
    fn check_version2(
        &mut self,
        report: &mut CheckReport,
        root: &RootRecord,
        volume: &VolumeRecord,
        commits: &[CommitRecord],
        owner: &mut [u8],
        held: &[(u64, u64, u64, u64)],
        dead: &mut BTreeMap<u64, (u64, u64, u64)>,
    ) {
        struct VerSeen {
            record: Option<ObjectRecord>,
            chunks: Vec<(u64, Pointer)>,
            inline: Option<usize>,
        }
        struct FileSeen {
            current: Option<VerSeen>,
            past: BTreeMap<u64, VerSeen>,
            forgot: bool,
        }
        struct Stub {
            sequence: u64,
            object: u64,
            record: ObjectRecord,
        }
        fn slot<'a>(file: &'a mut FileSeen, seq: Option<u64>) -> &'a mut VerSeen {
            if let Some(seq) = seq {
                return file.past.entry(seq).or_insert(VerSeen { record: None, chunks: Vec::new(), inline: None });
            }
            file.current.get_or_insert(VerSeen { record: None, chunks: Vec::new(), inline: None })
        }
        fn find<'a>(file: &'a FileSeen, changed: u64) -> Option<&'a VerSeen> {
            if file.current.as_ref().is_some_and(|ver| ver.record.is_some_and(|r| r.changed == changed)) {
                file.current.as_ref()
            } else {
                file.past.get(&changed)
            }
        }
        fn withheld(file: &FileSeen) -> bool {
            if file.forgot || file.current.as_ref().is_some_and(|ver| ver.record.is_some_and(|r| r.no_history())) {
                return true;
            }
            file.current.is_none() && !file.past.is_empty() && file.past.values().all(|ver| ver.record.is_some_and(|r| r.no_history()))
        }
        /// The first and last sequence the death of a version can be, as far
        /// as what is kept says.
        fn versions_death(file: &FileSeen, changed: u64, stubs: &[Stub], id: u64, commits: &[CommitRecord]) -> (u64, u64) {
            let mut later = None;
            if let Some(cur) = file.current.as_ref().and_then(|ver| ver.record) {
                if cur.changed > changed {
                    later = Some(cur.changed);
                }
            }
            for seq in file.past.keys() {
                if *seq > changed {
                    later = Some(later.map_or(*seq, |got: u64| got.min(*seq)));
                }
            }
            // It died after the last commit that names it, and no later than
            // the version that followed was made, where that one is still
            // there (commits between may be gone, and versions with them).
            let last = stubs.iter().filter(|stub| stub.object == id && stub.record.changed == changed).map(|stub| stub.sequence).max();
            let Some(named) = last else { return (0, 0) };
            let by = later.or_else(|| commits.iter().map(|commit| commit.sequence).find(|seq| *seq > named));
            by.map_or((0, 0), |by| ((named + 1).min(by), by))
        }

        let Some(object_root) = root.object_tree else {
            report.fault("a version-2 root has no object tree".into());
            return;
        };
        let (nodes, items) = self.collect(TREE_VOLUME, KEY_MAX_V2, &object_root, report, "object node");
        let mut files: BTreeMap<u64, FileSeen> = BTreeMap::new();
        let mut last: Option<Vec<u8>> = None;
        let mut head_blocks = 0u64;
        for pointer in &nodes {
            if pointer.birth > root.sequence {
                report.fault(format!("object node at {} is born after the root", pointer.address));
            }
            if dead.contains_key(&pointer.address) {
                report.fault(format!("the dead list names object node {}", pointer.address));
                dead.remove(&pointer.address);
            }
            claim(owner, report, pointer.address, pointer.blocks(), 5, "an object-tree node");
            report.nodes += 1;
            report.volume_blocks += pointer.blocks();
            head_blocks += pointer.blocks();
        }
        for (k, v) in &items {
            if last.as_deref().is_some_and(|last| last >= k.as_slice()) {
                report.fault(format!("object tree keys out of order at {k:02x?}"));
            }
            last = Some(k.clone());
            let Ok((id, kind, rest)) = object_key_parts(k) else {
                report.fault(format!("object tree key {k:02x?}"));
                continue;
            };
            if id == 0 {
                report.fault(format!("object tree key {k:02x?} names object 0"));
                continue;
            }
            let file = files.entry(id).or_insert(FileSeen { current: None, past: BTreeMap::new(), forgot: false });
            let marked = |record: &ObjectRecord, report: &mut CheckReport| {
                if (record.no_history() || record.never_purge()) && root.features[2] & FEATURE_FILE_FLAGS == 0 {
                    report.fault(format!("object {id} is marked and the root lacks the feature flag"));
                }
            };
            match kind {
                item::RECORD if rest.is_empty() => {
                    match crate::format::decode_object(VERSION_2, v) {
                        Ok(record) if record.kind == Kind::File => {
                            marked(&record, report);
                            let ver = slot(file, None);
                            if ver.record.is_some() {
                                report.fault(format!("object {id} has two current records"));
                            }
                            ver.record = Some(record);
                        }
                        Ok(_) => report.fault(format!("object {id} is a directory in the object tree")),
                        Err(error) => report.fault(format!("object {id}: {error}")),
                    }
                }
                item::ATTR => {
                    let Ok(name) = core::str::from_utf8(rest) else {
                        report.fault(format!("object {id} has an attribute name that is not UTF-8"));
                        continue;
                    };
                    if !name_ok(name) || v.len() > ATTR_MAX {
                        report.fault(format!("object {id} has attribute {name:?}"));
                    }
                    slot(file, None);
                }
                item::CHUNK => match (chunk_offset(rest), Pointer::decode(v)) {
                    (Ok(offset), Ok(pointer)) if pointer.kind == KIND_CHUNK => slot(file, None).chunks.push((offset, pointer)),
                    _ => report.fault(format!("object {id} has a bad chunk key")),
                },
                item::INLINE if rest.is_empty() && v.len() <= INLINE_MAX => {
                    slot(file, None).inline = Some(v.len());
                }
                item::PAST => match past_parts(k) {
                    Ok((_, seq, inner, tail)) => {
                        let ver = slot(file, Some(seq));
                        match inner {
                            item::RECORD if tail.is_empty() => match crate::format::decode_object(VERSION_2, v) {
                                Ok(record) if record.kind == Kind::File && record.changed == seq => {
                                    marked(&record, report);
                                    if ver.record.is_some() {
                                        report.fault(format!("object {id} version {seq} has two records"));
                                    }
                                    ver.record = Some(record);
                                }
                                Ok(_) => report.fault(format!("object {id} version {seq} is not that file version")),
                                Err(error) => report.fault(format!("object {id} version {seq}: {error}")),
                            },
                            item::ATTR => {
                                let Ok(name) = core::str::from_utf8(tail) else {
                                    report.fault(format!("object {id} version {seq} has an attribute name that is not UTF-8"));
                                    continue;
                                };
                                if !name_ok(name) || v.len() > ATTR_MAX {
                                    report.fault(format!("object {id} version {seq} has attribute {name:?}"));
                                }
                            }
                            item::CHUNK => match (chunk_offset(tail), Pointer::decode(v)) {
                                (Ok(offset), Ok(pointer)) if pointer.kind == KIND_CHUNK => ver.chunks.push((offset, pointer)),
                                _ => report.fault(format!("object {id} version {seq} has a bad chunk")),
                            },
                            item::INLINE if tail.is_empty() && v.len() <= INLINE_MAX => ver.inline = Some(v.len()),
                            _ => report.fault(format!("object {id} version {seq} has kind {inner}")),
                        }
                    }
                    Err(error) => report.fault(format!("object tree key {k:02x?}: {error}")),
                },
                item::FORGOT if rest.is_empty() && v.is_empty() => file.forgot = true,
                item::ENTRY => report.fault(format!("object {id} has a directory entry in the object tree")),
                _ => report.fault(format!("object tree key {k:02x?}")),
            }
        }

        let mut chunk_of: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for (&id, file) in &files {
            if let Some(cur) = &file.current {
                if cur.record.is_none() {
                    report.fault(format!("object {id} has items and no record"));
                }
                if file.past.contains_key(&cur.record.map(|r| r.changed).unwrap_or(0)) && cur.record.is_some() {
                    report.fault(format!("object {id} stores its current version under 06 as well"));
                }
            }
            let past_flag = file.past.values().any(|ver| ver.record.is_some_and(|r| r.no_history()));
            let current_flag = file.current.as_ref().is_some_and(|ver| ver.record.is_some_and(|r| r.no_history()));
            if past_flag && !current_flag && !file.forgot && file.current.is_some() {
                report.fault(format!("object {id} has NO_HISTORY on a past version only"));
            }
            let gone = withheld(file);
            let mut versions: Vec<&VerSeen> = file.past.values().collect();
            if let Some(cur) = &file.current {
                versions.push(cur);
            }
            for ver in &versions {
                let Some(record) = ver.record else {
                    report.fault(format!("object {id} has items and no record"));
                    continue;
                };
                let Some(owner_ver) = find(file, record.content) else {
                    report.fault(format!("object {id} version {} names a missing content owner {}", record.changed, record.content));
                    continue;
                };
                let Some(owned) = owner_ver.record else {
                    report.fault(format!("object {id} content {} has no record", record.content));
                    continue;
                };
                if owned.size != record.size || owned.chunk_shift != record.chunk_shift || owned.inline() != record.inline() {
                    report.fault(format!("object {id} version {} does not agree with content {}", record.changed, record.content));
                }
                let is_current = file.current.as_ref().and_then(|ver| ver.record).is_some_and(|cur| cur.changed == record.changed);
                // Code before 2026-12-30 left a marked file naming the sequence
                // before after a change of metadata; its bytes are current.
                let stores = record.content == record.changed || (is_current && record.no_history());
                // Setting NO_HISTORY removes past 04/05 items and leaves the
                // record, including an INLINE flag whose bytes are gone.
                if gone && !is_current {
                    if !ver.chunks.is_empty() || ver.inline.is_some() {
                        report.fault(format!("object {id} keeps past content after NO_HISTORY"));
                    }
                } else if !stores && (!ver.chunks.is_empty() || ver.inline.is_some()) {
                    report.fault(format!("object {id} version {} stores bytes it does not own", record.changed));
                } else if stores && record.inline() {
                    if ver.inline != Some(record.size as usize) {
                        report.fault(format!("object {id} version {} inline content does not match its size", record.changed));
                    }
                } else if ver.inline.is_some() {
                    report.fault(format!("object {id} version {} has inline content and is not the inline owner", record.changed));
                }
                if !stores {
                    continue;
                }
                for &(offset, pointer) in &ver.chunks {
                    let fits = record.kind == Kind::File
                        && !record.inline()
                        && offset % record.chunk_size() == 0
                        && offset < record.size
                        && u64::from(pointer.length) <= record.chunk_size().min(record.size - offset)
                        && pointer.birth <= record.changed
                        && pointer.birth <= root.sequence;
                    if !fits {
                        report.fault(format!("object {id} version {}: chunk at {offset} does not fit", record.changed));
                    }
                    if dead.contains_key(&pointer.address) {
                        report.fault(format!("the dead list names chunk {}", pointer.address));
                        dead.remove(&pointer.address);
                    }
                    match chunk_of.get(&pointer.address) {
                        Some(&(other, blocks)) if other != id || blocks != pointer.blocks() => {
                            report.fault(format!("chunk at {} is stored by files {other} and {id}", pointer.address));
                        }
                        Some(_) => {}
                        None => {
                            chunk_of.insert(pointer.address, (id, pointer.blocks()));
                            claim(owner, report, pointer.address, pointer.blocks(), 8, "a chunk");
                            report.chunks += 1;
                            report.volume_blocks += pointer.blocks();
                        }
                    }
                }
            }
        }

        if commits.is_empty() {
            report.fault("no commits".into());
        }
        let newest = commits.len().saturating_sub(1);
        let mut runs: BTreeMap<u64, (u64, u64, usize, usize, usize)> = BTreeMap::new();
        let mut stubs: Vec<Stub> = Vec::new();
        for (index, commit) in commits.iter().enumerate() {
            report.commits += 1;
            let (nodes, items) = self.collect(TREE_SNAPSHOT, KEY_MAX, &commit.tree, report, "snapshot node");
            for pointer in &nodes {
                if pointer.birth > commit.sequence {
                    report.fault(format!("commit {}: snapshot node at {} is born at {}", commit.sequence, pointer.address, pointer.birth));
                }
                let run = runs.entry(pointer.address).or_insert((pointer.blocks(), pointer.birth, index, index, 0));
                if run.0 != pointer.blocks() || run.1 != pointer.birth {
                    report.fault(format!("commit {}: snapshot node at {} differs from an older snapshot", commit.sequence, pointer.address));
                }
                if run.4 == 0 {
                    report.nodes += 1;
                }
                if run.3 != index || run.4 == 0 {
                    run.3 = index;
                    run.4 += 1;
                } else {
                    report.fault(format!("commit {}: snapshot node at {} is reached twice", commit.sequence, pointer.address));
                }
            }
            let mut objects = Objects::default();
            let mut last: Option<Vec<u8>> = None;
            for (k, v) in &items {
                if last.as_deref().is_some_and(|last| last >= k.as_slice()) {
                    report.fault(format!("commit {}: keys out of order at {k:02x?}", commit.sequence));
                }
                last = Some(k.clone());
                let Ok((id, kind, rest)) = object_key_parts(k) else {
                    report.fault(format!("commit {}: key {k:02x?}", commit.sequence));
                    continue;
                };
                match kind {
                    item::RECORD if rest.is_empty() => match crate::format::decode_object(VERSION_2, v) {
                        Ok(record) => {
                            if record.kind == Kind::File {
                                if !rest.is_empty() {
                                    report.fault(format!("commit {}: file {id} has another key", commit.sequence));
                                }
                                stubs.push(Stub { sequence: commit.sequence, object: id, record });
                            } else if kind == item::RECORD {
                                // directory
                            }
                            if (record.no_history() || record.never_purge()) && root.features[2] & FEATURE_FILE_FLAGS == 0 {
                                report.fault(format!("commit {}: object {id} is marked and the root lacks the feature flag", commit.sequence));
                            }
                            objects.records.insert(id, record);
                        }
                        Err(error) => report.fault(format!("commit {}: object {id}: {error}", commit.sequence)),
                    },
                    item::ATTR | item::CHUNK | item::INLINE => {
                        let file = objects.records.get(&id).is_some_and(|r| r.kind == Kind::File)
                            || stubs.iter().any(|s| s.sequence == commit.sequence && s.object == id);
                        if file || kind != item::ATTR {
                            report.fault(format!("commit {}: snapshot holds a file key {kind} for {id}", commit.sequence));
                        } else {
                            let Ok(name) = core::str::from_utf8(rest) else {
                                report.fault(format!("commit {}: attribute name", commit.sequence));
                                continue;
                            };
                            if !name_ok(name) || v.len() > ATTR_MAX {
                                report.fault(format!("commit {}: attribute {name:?}", commit.sequence));
                            }
                            objects.attrs.push(id);
                        }
                    }
                    item::ENTRY => {
                        let Ok(name) = core::str::from_utf8(rest) else {
                            report.fault(format!("commit {}: entry name", commit.sequence));
                            continue;
                        };
                        match entry_decode(v) {
                            Ok((object, ekind)) if name_ok(name) => objects.entries.push((id, name.into(), object, ekind)),
                            _ => report.fault(format!("commit {}: entry {name:?}", commit.sequence)),
                        }
                    }
                    _ => report.fault(format!("commit {}: key {k:02x?}", commit.sequence)),
                }
            }
            Self::check_objects(report, commit, &objects, true);
        }

        for (&id, file) in &files {
            let gone = withheld(file);
            if let (Some(cur), Some(record)) = (&file.current, file.current.as_ref().and_then(|v| v.record)) {
                let _ = cur;
                let head = commits.get(newest);
                let stub = head.and_then(|commit| {
                    stubs.iter().find(|s| s.sequence == commit.sequence && s.object == id)
                });
                match stub {
                    Some(stub) if stub.record == record => {}
                    Some(_) => report.fault(format!("object {id}: the head stub is not the current record")),
                    None => report.fault(format!("object {id}: the head snapshot has no stub")),
                }
            }
            for stub in stubs.iter().filter(|s| s.object == id) {
                if let Some(ver) = find(file, stub.record.changed) {
                    if ver.record != Some(stub.record) {
                        report.fault(format!("commit {}: file {id} stub is not the held record", stub.sequence));
                    }
                } else if !(gone || stub.record.no_history()) {
                    report.fault(format!("commit {}: file {id} names version {}, which is absent", stub.sequence, stub.record.changed));
                }
            }
            if gone {
                if held.iter().any(|row| row.0 == id) {
                    report.fault(format!("object {id} has a held-table item after NO_HISTORY"));
                }
                continue;
            }
            for (changed, ver) in &file.past {
                let Some(record) = ver.record else { continue };
                let named = stubs.iter().any(|s| s.object == id && s.record.changed == *changed);
                if !named {
                    continue;
                }
                let death = versions_death(file, *changed, &stubs, id, commits);
                let blocks: u64 = if record.content == record.changed {
                    ver.chunks.iter().map(|(_, p)| p.blocks()).sum()
                } else {
                    0
                };
                let rows: Vec<_> = held.iter().filter(|row| row.0 == id && row.2 == *changed).copied().collect();
                match rows.as_slice() {
                    [( _, death_got, _, blocks_got)] if (death.0..=death.1).contains(death_got) && *blocks_got == blocks => {}
                    [] => report.fault(format!("object {id} version {changed} is named by a snapshot and has no held-table item")),
                    _ => report.fault(format!("object {id} version {changed} held-table item does not match a death in {death:?} and {blocks} blocks")),
                }
            }
        }
        for &(object, death, birth, _) in held {
            let Some(file) = files.get(&object) else {
                report.fault(format!("held-table item for object {object}, which has no file"));
                continue;
            };
            if withheld(file) {
                continue;
            }
            let named = file.past.get(&birth).is_some_and(|ver| ver.record.is_some())
                && stubs.iter().any(|s| s.object == object && s.record.changed == birth);
            if !named {
                report.fault(format!("held-table item for object {object} version {birth} (death {death}), which no snapshot names"));
            }
        }

        let mut dead_blocks = 0u64;
        for (&address, &(blocks, birth, first, last, count)) in &runs {
            report.volume_blocks += blocks;
            let head = last == newest && !commits.is_empty();
            claim(owner, report, address, blocks, if head { 6 } else { 7 }, "a snapshot node");
            if count != last - first + 1 {
                report.fault(format!("snapshot node {address} is not reached by every snapshot between its first and last"));
            }
            if commits.is_empty() {
                continue;
            }
            let first_seq = commits[first].sequence;
            if birth > first_seq || (first > 0 && commits[first - 1].sequence >= birth) {
                report.fault(format!("snapshot node {address}, born at {birth}, is first reached by commit {first_seq}"));
            }
            let listed = dead.remove(&address);
            if head {
                head_blocks += blocks;
                if listed.is_some() {
                    report.fault(format!("snapshot node {address} is in the dead list and the head reaches it"));
                }
            } else {
                dead_blocks += blocks;
                let last_seq = commits[last].sequence;
                let next = commits.get(last + 1).map(|c| c.sequence);
                match (listed, next) {
                    (Some((death, dbirth, dblocks)), Some(next))
                        if dbirth == birth && dblocks == blocks && last_seq < death && death <= next => {}
                    (Some((death, dbirth, dblocks)), _) => report.fault(format!(
                        "the dead-list item for {address} says born {dbirth}, died {death}, {dblocks} blocks; the snapshots say born {birth}, last reached by {last_seq}"
                    )),
                    (None, _) => report.fault(format!("snapshot node {address}, last reached by commit {last_seq}, is not in the dead list")),
                }
            }
        }
        for (address, (death, birth, _)) in dead.iter() {
            report.fault(format!("the dead list holds {address} (born {birth}, died {death}), which no kept snapshot reaches"));
        }
        if head_blocks != volume.head_blocks || dead_blocks != volume.dead_blocks {
            report.fault(format!(
                "the volume record says {} head and {} dead blocks; the trees reach {} and {}",
                volume.head_blocks, volume.dead_blocks, head_blocks, dead_blocks
            ));
        }
        let unowned = owner.iter().filter(|&&who| who == 0).count();
        if unowned != 0 {
            let first = owner.iter().position(|&who| who == 0).unwrap_or(0);
            report.fault(format!("{unowned} blocks have no owner, the first at {first}"));
        }
    }

    fn collect(
        &mut self,
        kind: u8,
        key_max: usize,
        pointer: &Pointer,
        report: &mut CheckReport,
        what: &str,
    ) -> (Vec<Pointer>, Vec<(Vec<u8>, Vec<u8>)>) {
        let mut nodes = Vec::new();
        let mut items = Vec::new();
        walk(&mut self.st, kind, key_max, pointer, None, None, &mut |_| false, &mut |seen| match seen {
            Seen::Node(pointer) => nodes.push(*pointer),
            Seen::Bad(pointer, error) => report.fault(format!("{what} at {}: {error}", pointer.address)),
            Seen::Item(k, v) => items.push((k.to_vec(), v.to_vec())),
        });
        (nodes, items)
    }

    fn check_objects(report: &mut CheckReport, commit: &CommitRecord, objects: &Objects, snapshot: bool) {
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
                // A snapshot stub names the version. The inline bytes live in
                // the object tree, on the content owner.
                (true, None) if snapshot && record.kind == Kind::File => {}
                _ => report.fault(format!("commit {at}: object {id}'s inline content does not match its record")),
            }
        }
        for id in objects.inline.keys().chain(objects.attrs.iter()) {
            if !objects.records.contains_key(id) {
                report.fault(format!("commit {at}: an item of object {id}, which has no record"));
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
        if self.version == VERSION_2 {
            return self.sweep_v2(read_chunks, each);
        }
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
        let flagged = self.features[2] & FEATURE_FILE_FLAGS != 0;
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
                    KEY_MAX,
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

    fn sweep_v2(&mut self, read_chunks: bool, each: &mut dyn FnMut(LiveRun)) -> Result<ScrubReport, Error> {
        let mut report = ScrubReport::default();
        let mut done: BTreeSet<u64> = BTreeSet::new();
        let mut trees: Vec<(u64, u8, Pointer, usize)> = Vec::new();
        match &self.pool.root {
            Link::Disk(pointer) => trees.push((0, TREE_POOL, *pointer, KEY_MAX)),
            Link::Mem(_) => return Err(Error::Busy),
        }
        for sequence in self.commits.clone() {
            match self.commit_record(sequence) {
                Ok(record) => trees.push((sequence, TREE_SNAPSHOT, record.tree, KEY_MAX)),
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
        match self.objects.as_ref().map(|tree| &tree.root) {
            Some(Link::Disk(pointer)) => trees.push((0, TREE_VOLUME, *pointer, KEY_MAX_V2)),
            Some(Link::Mem(_)) => return Err(Error::Busy),
            None => report.errors.push(ScrubError {
                address: 0,
                blocks: 0,
                what: "volume node",
                commit: 0,
                object: 0,
                error: Error::Corrupt("no object tree"),
            }),
        }
        let mut chunks: Vec<(u64, Pointer)> = Vec::new();
        for (commit, kind, root, key_max) in trees {
            let what = if kind == TREE_POOL { "pool node" } else { "volume node" };
            let mut fresh: Vec<u64> = Vec::new();
            walk(
                &mut self.st,
                kind,
                key_max,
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
                        if kind != TREE_VOLUME {
                            return;
                        }
                        let chunk = match object_key_parts(k) {
                            Ok((object, item::CHUNK, _)) => Some((object, v)),
                            Ok((object, item::PAST, _)) => match past_parts(k) {
                                Ok((_, _, item::CHUNK, _)) => Some((object, v)),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some((object, value)) = chunk {
                            if let Ok(pointer) = Pointer::decode(value) {
                                chunks.push((object, pointer));
                            }
                        }
                    }
                },
            );
            done.extend(fresh);
        }
        for (object, pointer) in chunks {
            if !done.insert(pointer.address) {
                continue;
            }
            each(LiveRun {
                address: pointer.address,
                blocks: pointer.blocks(),
                bytes: u64::from(pointer.length),
                what: "chunk",
                level: 0,
                commit: 0,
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
                    commit: 0,
                    object,
                    error,
                }),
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
