//! History: commits, pins, retention, what space history holds, an object's
//! versions, and the difference between two commits
//! (`docs/filesystem.md` section 6).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{
    CommitRecord, Hash, Kind, Retention, Stamp, TREE_SNAPSHOT, TREE_VOLUME, VERSION_2, item, key, key_numbers, name_ok, object_key, object_key_parts,
    table,
};
use crate::fs::{Fs, Src, VOLUME};
use crate::ops::{Handle, Rights};
use crate::tree;

/// The most items of the dead list held at once while a commit is given up.
const DEAD_SLICE: usize = 1024;

/// What a commit alone holds, by the dead list.
struct Dead {
    blocks: u64,
    runs: u64,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
}

/// A kept commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    /// Its sequence number: the checkpoint that made it.
    pub sequence: u64,
    /// Its id: the hash of its record, which fixes the volume's whole
    /// content and the history behind it.
    pub id: Hash,
    /// The commit that was the head when this one was made; 0 for the first.
    pub parent: u64,
    /// That commit's id.
    pub parent_id: Hash,
    /// The hash of the volume tree's root: equal for equal content.
    pub tree: Hash,
    /// When it was made.
    pub stamp: Stamp,
    /// The committer's note.
    pub note: String,
}

/// The space a volume holds, in blocks (`docs/filesystem.md` 6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// Blocks the head reaches.
    pub head_blocks: u64,
    /// Blocks only older commits reach.
    pub history_blocks: u64,
    /// The part of `history_blocks` that a pinned commit reaches: what
    /// dropping every commit without a pin would still leave.
    pub pinned_blocks: u64,
}

/// One version of an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    /// The checkpoint at which the object took this form.
    pub changed: u64,
    /// The newest kept commit that holds this form; `None` when it is in no
    /// checkpoint yet.
    pub commit: Option<u64>,
    /// The size it had.
    pub size: u64,
}

/// What differs for one object between two commits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// The object.
    pub id: u64,
    /// It is in the newer commit and not in the older.
    pub created: bool,
    /// It is in the older commit and not in the newer.
    pub removed: bool,
    /// Its record differs (size, link count, change stamp, parent).
    pub record: bool,
    /// Its attributes differ.
    pub attributes: bool,
    /// Its entries differ: these names were added, removed or now name
    /// another object.
    pub names: Vec<String>,
    /// Its content differs: the offsets of the chunks that do, or `[0]` for
    /// a file stored inline in either commit.
    pub chunks: Vec<u64>,
}

/// What the caller knows of the time of day. The core has no clock
/// (`docs/review-2026-12-15.md` 12r): whoever calls says whether the wall
/// clock service reports its time as confirmed, and what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WallClock {
    /// Nobody vouches for the time. Nothing is dropped by age.
    Unconfirmed,
    /// The wall clock service reports this time, in seconds, as confirmed.
    Confirmed(i64),
}

/// What one retention pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPass {
    /// The commits dropped, oldest first.
    pub dropped: Vec<u64>,
    /// The policy would have dropped this many more: the pass stopped at
    /// its share of the history, or they hold a never-purge version.
    pub left: usize,
    /// Nothing was dropped by age because the clock is not confirmed, or is
    /// earlier than the newest commit's stamp.
    pub clock_refused: bool,
}

/// The commits a retention policy drops, of `commits` (sequence and wall
/// time, any order): never `head`, never a member of `pinned`. Format note,
/// section 5.1.
pub fn retention_drops(policy: &Retention, commits: &[(u64, Option<i64>)], head: u64, pinned: &BTreeSet<u64>, now: i64) -> Vec<u64> {
    let tiers: Vec<_> = policy.0.iter().filter(|tier| tier.age != 0).collect();
    let protected = |sequence: u64| sequence == head || pinned.contains(&sequence);
    if tiers.is_empty() {
        return commits.iter().map(|c| c.0).filter(|&s| !protected(s)).collect();
    }
    // The newest commit of each (tier, interval).
    let mut newest: BTreeMap<(usize, i64), u64> = BTreeMap::new();
    let mut drops = Vec::new();
    let mut placed = Vec::new();
    for &(sequence, wall) in commits {
        let Some(wall) = wall else { continue };
        let age = now.saturating_sub(wall).max(0) as u64;
        match tiers.iter().position(|tier| age < tier.age) {
            None => {
                if !protected(sequence) {
                    drops.push(sequence);
                }
            }
            Some(tier) => {
                let interval = tiers[tier].interval;
                if interval != 0 {
                    let slot = (tier, wall.div_euclid(interval.min(i64::MAX as u64) as i64));
                    let entry = newest.entry(slot).or_insert(sequence);
                    *entry = (*entry).max(sequence);
                    placed.push((sequence, slot));
                }
            }
        }
    }
    for (sequence, slot) in placed {
        if newest.get(&slot) != Some(&sequence) && !protected(sequence) {
            drops.push(sequence);
        }
    }
    drops.sort_unstable();
    drops
}

impl<D: BlockDevice> Fs<D> {
    /// The sequence number of the head commit: the newest.
    pub fn head(&self) -> u64 {
        self.vol.head
    }

    /// Whether the head has changes that are in no checkpoint yet.
    pub fn unsaved(&self) -> bool {
        self.vol_dirty || self.pool_dirty
    }

    /// The kept commits, oldest first.
    pub fn commits(&mut self) -> Result<Vec<CommitInfo>, Error> {
        let mut out = Vec::with_capacity(self.commits.len());
        for sequence in self.commits.clone() {
            out.push(self.commit_info(sequence)?);
        }
        Ok(out)
    }

    /// The newest kept commits older than `before` (0: than all that will
    /// be), newest first, `limit` at most: each with the wall-clock time it
    /// was made at, if there was one.
    pub fn commits_before(&mut self, before: u64, limit: usize) -> Result<Vec<(u64, Option<i64>)>, Error> {
        let end = if before == 0 { u64::MAX } else { before };
        let found: Vec<u64> = self.commits.range(..end).rev().take(limit).copied().collect();
        found.into_iter().map(|sequence| Ok((sequence, self.commit_record(sequence)?.stamp.wall))).collect()
    }

    /// The oldest kept commit that is `sequence` or newer.
    pub fn commit_from(&self, sequence: u64) -> Option<u64> {
        self.commits.range(sequence..).next().copied()
    }

    /// The names of the folder with the object number `folder` that differ
    /// between the kept commits `old` and `new`, in byte order: those after
    /// `after`, `limit` at most, each with whether `old` has it. Only that
    /// folder's part of the two trees is read, and of it what differs. After
    /// `reads` reads of the drive it stops, and answers also the name it got
    /// to: the ones up to that name have all been looked at.
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    pub fn names_changed(
        &mut self,
        old: u64,
        new: u64,
        folder: u64,
        after: &str,
        limit: usize,
        reads: u64,
    ) -> Result<(Vec<(String, bool)>, Option<String>), Error> {
        let a = self.commit_record(old)?.tree;
        let b = self.commit_record(new)?.tree;
        let mut low = object_key(folder, item::ENTRY, after.as_bytes());
        if !after.is_empty() {
            // The smallest key above `after`.
            low.push(0);
        }
        let high = object_key(folder, item::ENTRY + 1, &[]);
        let kind = if self.version == VERSION_2 { TREE_SNAPSHOT } else { TREE_VOLUME };
        let (mut names, mut bad) = (Vec::new(), false);
        let name_of = |k: &[u8]| object_key_parts(k).ok().and_then(|(_, _, rest)| core::str::from_utf8(rest).ok()).map(String::from);
        let reached = tree::diff_within(&mut self.st, kind, a, b, &low, Some(&high), reads, &mut |k, before, _| {
            match name_of(k) {
                Some(name) => names.push((name, before.is_some())),
                None => bad = true,
            }
            names.len() < limit
        })?;
        let reached = match reached {
            Some(key) => Some(name_of(&key).ok_or(Error::Corrupt("volume tree key"))?),
            None => None,
        };
        if bad {
            return Err(Error::Corrupt("volume tree key"));
        }
        Ok((names, reached))
    }

    /// One kept commit.
    pub fn commit_info(&mut self, sequence: u64) -> Result<CommitInfo, Error> {
        let record: CommitRecord = self.commit_record(sequence)?;
        Ok(CommitInfo {
            sequence,
            id: record.id(),
            parent: record.parent,
            parent_id: record.parent_id,
            tree: record.tree.hash,
            stamp: record.stamp,
            note: record.note,
        })
    }

    /// The newest kept commit made at or before the wall-clock time `wall`.
    /// Commits with no wall-clock time are not considered: a time is only as
    /// good as the clock was (`docs/filesystem.md` section 14).
    pub fn commit_at_time(&mut self, wall: i64) -> Result<Option<u64>, Error> {
        let mut found = None;
        for sequence in self.commits.clone() {
            if self.commit_record(sequence)?.stamp.wall.is_some_and(|w| w <= wall) {
                found = Some(sequence);
            }
        }
        Ok(found)
    }

    /// The pins: names for commits that retention will not drop.
    pub fn pins(&mut self) -> Result<Vec<(String, u64)>, Error> {
        let low = key(table::PIN, &[VOLUME], &[]);
        let high = key(table::PIN, &[VOLUME + 1], &[]);
        let mut out = Vec::new();
        for (k, v) in self.pool.range(&mut self.st, &low, Some(&high))? {
            let (_, name) = key_numbers::<1>(&k)?;
            let name = core::str::from_utf8(name).map_err(|_| Error::Corrupt("pin"))?;
            let sequence = <[u8; 8]>::try_from(&v[..]).map_err(|_| Error::Corrupt("pin"))?;
            out.push((name.into(), u64::from_le_bytes(sequence)));
        }
        Ok(out)
    }

    pub(crate) fn pinned(&mut self) -> Result<BTreeSet<u64>, Error> {
        Ok(self.pins()?.into_iter().map(|(_, sequence)| sequence).collect())
    }

    /// Names the kept commit `sequence`: a snapshot. Durable at the next
    /// checkpoint.
    pub fn pin(&mut self, name: &str, sequence: u64) -> Result<(), Error> {
        self.writable()?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        if !self.commits.contains(&sequence) {
            return Err(Error::NotFound);
        }
        let k = key(table::PIN, &[VOLUME], name.as_bytes());
        if self.pool.get(&mut self.st, &k)?.is_some() {
            return Err(Error::Exists);
        }
        self.mutate(|fs| {
            fs.pool.put(&mut fs.st, &k, sequence.to_le_bytes().to_vec())?;
            fs.pool_dirty = true;
            Ok(())
        })
    }

    /// Removes a pin. The commit it named is kept until retention drops it.
    pub fn unpin(&mut self, name: &str) -> Result<(), Error> {
        self.writable()?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let k = key(table::PIN, &[VOLUME], name.as_bytes());
        if self.pool.get(&mut self.st, &k)?.is_none() {
            return Err(Error::NotFound);
        }
        self.mutate(|fs| {
            fs.pool.delete(&mut fs.st, &k)?;
            fs.pool_dirty = true;
            Ok(())
        })
    }

    /// The commits kept before and after `sequence`, 0 for none before.
    /// `Pinned` without one after.
    fn neighbours(&self, sequence: u64) -> Result<(u64, u64), Error> {
        let before = self.commits.range(..sequence).next_back().copied().unwrap_or(0);
        let after = self.commits.range(sequence + 1..).next().copied().ok_or(Error::Pinned)?;
        Ok((before, after))
    }

    /// The first key of the dead list that dropping `sequence` looks at.
    fn dead_from(sequence: u64) -> Vec<u8> {
        key(table::DEAD, &[VOLUME, sequence + 1], &[])
    }

    /// The next of the dead-list items that dropping `sequence` would free
    /// (format note, section 9), from the key `from` on: their keys and their
    /// blocks, [`DEAD_SLICE`] at most. There can be one for every block of a
    /// file, so they are not held all at once.
    fn only_held_by(&mut self, sequence: u64, from: &[u8]) -> Result<Vec<(Vec<u8>, u64, u64)>, Error> {
        let (before, after) = self.neighbours(sequence)?;
        let high = key(table::DEAD, &[VOLUME, after + 1], &[]);
        let mut out = Vec::new();
        let mut bad = false;
        self.pool.scan(&mut self.st, from, Some(&high), &mut |k, v| {
            match (key_numbers::<4>(k), <[u8; 4]>::try_from(v)) {
                (Ok(([_, _death, birth, address], [])), Ok(count)) => {
                    if before < birth && birth <= sequence {
                        out.push((k.to_vec(), address, u64::from(u32::from_le_bytes(count))));
                    }
                }
                _ => bad = true,
            }
            out.len() < DEAD_SLICE
        })?;
        if bad {
            return Err(Error::Corrupt("dead list"));
        }
        Ok(out)
    }

    /// What dropping `sequence` takes from the dead list: the blocks, how
    /// many runs of adjoining blocks they make (no fewer), and the ranges of
    /// keys, items that follow one another in one.
    #[allow(clippy::type_complexity)]
    fn dead_ranges(&mut self, sequence: u64) -> Result<Dead, Error> {
        let (before, after) = self.neighbours(sequence)?;
        let high = key(table::DEAD, &[VOLUME, after + 1], &[]);
        let (mut blocks, mut runs, mut at_end) = (0, 0, u64::MAX);
        let mut ranges: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let (mut adjoins, mut bad) = (false, false);
        self.pool.scan(&mut self.st, &Self::dead_from(sequence), Some(&high), &mut |k, v| {
            match (key_numbers::<4>(k), <[u8; 4]>::try_from(v)) {
                (Ok(([_, _death, birth, address], [])), Ok(count)) => {
                    let goes = before < birth && birth <= sequence;
                    if goes {
                        let count = u64::from(u32::from_le_bytes(count));
                        blocks += count;
                        runs += u64::from(address != at_end);
                        at_end = address.saturating_add(count);
                        let end = [k, &[0]].concat();
                        match ranges.last_mut().filter(|_| adjoins) {
                            Some(range) => range.1 = end,
                            None => ranges.push((k.to_vec(), end)),
                        }
                    }
                    adjoins = goes;
                }
                _ => bad = true,
            }
            true
        })?;
        if bad {
            return Err(Error::Corrupt("dead list"));
        }
        Ok(Dead { blocks, runs, ranges })
    }

    fn droppable(&mut self, sequence: u64) -> Result<(), Error> {
        if !self.commits.contains(&sequence) {
            return Err(Error::NotFound);
        }
        if sequence == self.vol.head || self.pinned()?.contains(&sequence) {
            return Err(Error::Pinned);
        }
        if self.holds_never_purge(sequence)? {
            return Err(Error::NeverPurge);
        }
        Ok(())
    }

    /// Whether the kept commit `sequence` holds a version of a kept
    /// (never-purge) file that no other kept commit holds: one that came after
    /// the kept commit before it and is not the one in the kept commit after
    /// it. Such a commit is not dropped (`docs/review-2026-12-15.md` 12q).
    /// Whether the file is kept is asked of the file as it is now, so that the
    /// versions from before the mark are held too, and none once it is taken
    /// away. The cost is that of the difference between the commit and the
    /// commit after it, and of looking up each file that differs.
    pub(crate) fn holds_never_purge(&mut self, sequence: u64) -> Result<bool, Error> {
        // Version 2 keeps the file's version, not the snapshot that named it.
        if self.version == VERSION_2 {
            return Ok(false);
        }
        if self.features[2] & crate::format::FEATURE_FILE_FLAGS == 0 {
            return Ok(false);
        }
        let Some(&after) = self.commits.range(sequence + 1..).next() else {
            return Ok(false);
        };
        let before = self.commits.range(..sequence).next_back().copied().unwrap_or(0);
        let mine = self.commit_record(sequence)?.tree;
        let next = self.commit_record(after)?.tree;
        // The records of this commit that the next one lacks or has changed.
        let mut changed: Vec<(u64, Vec<u8>)> = Vec::new();
        tree::diff(&mut self.st, TREE_VOLUME, mine, next, &mut |k, old, _| {
            if let (Some(old), Ok((object, item::RECORD, _))) = (old, object_key_parts(k)) {
                changed.push((object, old.to_vec()));
            }
        })?;
        for (object, bytes) in changed {
            let record = crate::format::ObjectRecord::decode(&bytes)?;
            if record.kind == Kind::File && record.changed > before && self.kept_since(sequence, object, record.never_purge())? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the file `object`, which the kept commit `sequence` holds with
    /// the mark `marked`, is kept: as it is now, or, if it is gone, as the
    /// last kept commit that has it says. A kept file cannot be removed, so
    /// that second case is one that was removed while marked before removing
    /// was refused, or one whose mark was taken away first.
    fn kept_since(&mut self, sequence: u64, object: u64, marked: bool) -> Result<bool, Error> {
        let key = object_key(object, item::RECORD, &[]);
        if let Some(bytes) = self.item(&mut Src::Head, &key)? {
            return Ok(crate::format::ObjectRecord::decode(&bytes)?.never_purge());
        }
        if !marked {
            return Ok(false);
        }
        // An object number is not used again, so the commits that have it are
        // the first of the later ones.
        let later: Vec<u64> = self.commits.range(sequence + 1..).copied().collect();
        let (mut low, mut high, mut last) = (0, later.len(), marked);
        while low < high {
            let middle = low + (high - low) / 2;
            let root = self.commit_record(later[middle])?.tree;
            match self.item(&mut Src::At(root), &key)? {
                Some(bytes) => {
                    last = crate::format::ObjectRecord::decode(&bytes)?.never_purge();
                    low = middle + 1;
                }
                None => high = middle,
            }
        }
        Ok(last)
    }

    /// The blocks that dropping the commit `sequence` would free.
    pub fn would_free(&mut self, sequence: u64) -> Result<u64, Error> {
        self.droppable(sequence)?;
        Ok(self.dead_ranges(sequence)?.blocks)
    }

    /// Drops the kept commit `sequence` and frees the blocks only it held.
    /// `Pinned` for the head commit and for a pinned one; `NeverPurge` for
    /// one that alone holds a version of a never-purge file. Answers the blocks
    /// freed; they can be written again after the reuse delay. Durable at the
    /// next checkpoint.
    pub fn drop_commit(&mut self, sequence: u64) -> Result<u64, Error> {
        if self.version == VERSION_2 {
            return self.drop_commit_v2(sequence);
        }
        self.writable()?;
        self.droppable(sequence)?;
        // Judged before anything is changed. A commit found too large stays
        // so: what it alone holds grows as its neighbours go, never shrinks.
        if self.too_many.contains(&sequence) {
            return Err(Error::TooManyPieces);
        }
        let Dead { runs, ranges: mut going, .. } = self.dead_ranges(sequence)?;
        if runs > self.give_up_runs {
            self.too_many.insert(sequence);
            self.left_unsaid += 1;
            return Err(Error::TooManyPieces);
        }
        let commit = key(table::COMMIT, &[VOLUME, sequence], &[]);
        going.push((commit.clone(), [&commit[..], &[0]].concat()));
        self.room_to_drop(going, &[])?;
        self.mutate(|fs| {
            let k = fs.next();
            let mut freed = 0;
            let mut from = Self::dead_from(sequence);
            loop {
                let dead = fs.only_held_by(sequence, &from)?;
                let Some(last) = dead.last() else { break };
                from = [&last.0[..], &[0]].concat();
                for (at, address, count) in dead {
                    fs.pool.delete(&mut fs.st, &at)?;
                    fs.st.space.defer(k, address, count)?;
                    fs.vol.dead_blocks = fs
                        .vol
                        .dead_blocks
                        .checked_sub(count)
                        .ok_or(Error::Corrupt("the dead list's block count"))?;
                    freed += count;
                }
            }
            fs.pool.delete(&mut fs.st, &key(table::COMMIT, &[VOLUME, sequence], &[]))?;
            fs.commits.remove(&sequence);
            fs.pool_dirty = true;
            Ok(freed)
        })
    }

    /// The volume's retention policy.
    pub fn retention(&self) -> Retention {
        self.vol.retention
    }

    /// Sets the volume's retention policy. Durable at the next checkpoint.
    pub fn set_retention(&mut self, policy: Retention) -> Result<(), Error> {
        self.writable()?;
        self.vol.retention = policy;
        self.pool_dirty = true;
        Ok(())
    }

    /// One retention pass: drops commits the policy no longer keeps, the
    /// oldest first (`docs/review-2026-12-15.md` 12q, 12r).
    ///
    /// - Age is judged only on a confirmed clock. With
    ///   [`WallClock::Unconfirmed`], or a confirmed time earlier than the
    ///   newest stamp any kept commit carries, nothing is dropped by age.
    /// - One pass drops at most `share` percent (1 to 100) of the commits
    ///   that are not the head, rounded up, so that a clock that is
    ///   confirmed and wrong costs a part of the history and not all of it.
    ///   The caller chooses the share and how often it asks.
    /// - Never the head, a pinned commit, or one that alone holds a version
    ///   of a never-purge file.
    ///
    /// A policy of no tiers at all ("no history") asks no clock and has no
    /// share: everything but the head and the pins goes.
    pub fn apply_retention(&mut self, clock: WallClock, share: u8) -> Result<RetentionPass, Error> {
        self.writable()?;
        if share == 0 || share > 100 {
            return Err(Error::InvalidArgument);
        }
        let mut commits = Vec::with_capacity(self.commits.len());
        let mut newest = None;
        for sequence in self.commits.clone() {
            let wall = self.commit_record(sequence)?.stamp.wall;
            newest = newest.max(wall);
            commits.push((sequence, wall));
        }
        let aged = self.vol.retention.0.iter().any(|tier| tier.age != 0);
        let mut pass = RetentionPass::default();
        let now = match clock {
            WallClock::Confirmed(now) if newest.is_none_or(|newest| now >= newest) => now,
            _ if !aged => 0,
            _ => {
                pass.clock_refused = true;
                return Ok(pass);
            }
        };
        let pinned = self.pinned()?;
        let drops = retention_drops(&self.vol.retention, &commits, self.vol.head, &pinned, now);
        let most = if aged {
            ((commits.len() - 1) * usize::from(share)).div_ceil(100)
        } else {
            usize::MAX
        };
        for &sequence in &drops {
            if pass.dropped.len() >= most || self.holds_never_purge(sequence)? || !self.write_runs()? {
                pass.left += 1;
                continue;
            }
            match self.drop_commit(sequence) {
                Ok(_) => pass.dropped.push(sequence),
                Err(Error::TooManyPieces) => pass.left += 1,
                Err(error) => return Err(error),
            }
        }
        Ok(pass)
    }

    /// What the volume holds.
    pub fn usage(&mut self) -> Result<Usage, Error> {
        let pinned = self.pinned()?;
        let low = key(table::DEAD, &[VOLUME], &[]);
        let high = key(table::DEAD, &[VOLUME + 1], &[]);
        let mut held = 0u64;
        let mut bad = false;
        self.pool.scan(&mut self.st, &low, Some(&high), &mut |k, v| {
            match (key_numbers::<4>(k), <[u8; 4]>::try_from(v)) {
                (Ok(([_, death, birth, _], _)), Ok(count)) if birth <= death => {
                    if pinned.range(birth..death).next().is_some() {
                        held += u64::from(u32::from_le_bytes(count));
                    }
                }
                _ => bad = true,
            }
            true
        })?;
        if bad {
            return Err(Error::Corrupt("dead list"));
        }
        Ok(Usage {
            head_blocks: self.vol.head_blocks,
            history_blocks: self.vol.dead_blocks,
            pinned_blocks: held,
        })
    }

    /// The forms the object has had, newest first: one lookup a version
    /// (`docs/filesystem.md` 6.2). Needs `HISTORY`.
    pub fn versions(&mut self, handle: &Handle) -> Result<Vec<Version>, Error> {
        if !handle.rights().has(Rights::HISTORY) {
            return Err(Error::Denied);
        }
        let mut out = Vec::new();
        let mut at = handle.commit();
        loop {
            let mut src = match at {
                None => Src::Head,
                Some(sequence) => Src::At(self.commit_record(sequence)?.tree),
            };
            let record = match self.record(&mut src, handle.id()) {
                Ok(record) => record,
                Err(Error::NotFound) => break,
                Err(error) => return Err(error),
            };
            let commit = match at {
                Some(sequence) => Some(sequence),
                None => (record.changed <= self.head()).then_some(self.head()),
            };
            let withheld = if at.is_some() {
                if self.version == VERSION_2 {
                    self.content_withheld(handle.id(), &record)?
                } else {
                    record.no_history()
                }
            } else {
                record.no_history()
            };
            if withheld {
                // Only the current content exists.
                if at.is_some() {
                    return Err(Error::NoHistory);
                }
                out.push(Version { changed: record.changed, commit, size: record.size });
                break;
            }
            out.push(Version {
                changed: record.changed,
                commit,
                size: record.size,
            });
            // The newest kept commit from before this form existed.
            let below = record.changed.min(at.unwrap_or(u64::MAX));
            match self.commits.range(..below).next_back() {
                Some(&older) => at = Some(older),
                None => break,
            }
        }
        Ok(out)
    }

    /// What differs between the kept commits `old` and `new`, by object, in
    /// id order. Subtrees the two commits share are not read.
    pub fn diff(&mut self, old: u64, new: u64) -> Result<Vec<Change>, Error> {
        let a = self.commit_record(old)?.tree;
        let b = self.commit_record(new)?.tree;
        let mut changes: BTreeMap<u64, Change> = BTreeMap::new();
        let mut bad = false;
        // Version 2 diffs snapshot trees. File bytes live in the object tree;
        // a content change still shows up as a changed stub.
        let kind = if self.version == VERSION_2 { TREE_SNAPSHOT } else { TREE_VOLUME };
        tree::diff(&mut self.st, kind, a, b, &mut |k, before, after| {
            let Ok((id, kind, rest)) = object_key_parts(k) else {
                bad = true;
                return;
            };
            let change = changes.entry(id).or_insert_with(|| Change {
                id,
                ..Change::default()
            });
            match kind {
                item::RECORD => {
                    change.created = before.is_none();
                    change.removed = after.is_none();
                    change.record = true;
                }
                item::ATTR => change.attributes = true,
                item::ENTRY => match core::str::from_utf8(rest) {
                    Ok(name) => change.names.push(name.into()),
                    Err(_) => bad = true,
                },
                item::CHUNK => match crate::format::chunk_offset(rest) {
                    Ok(offset) => change.chunks.push(offset),
                    Err(_) => bad = true,
                },
                item::INLINE => change.chunks.push(0),
                _ => bad = true,
            }
        })?;
        if bad {
            return Err(Error::Corrupt("volume tree key"));
        }
        let mut out: Vec<Change> = changes.into_values().collect();
        for change in &mut out {
            change.chunks.sort_unstable();
            change.chunks.dedup();
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::fs::UNWRITTEN_RUNS;
    use crate::{Durability, FormatOptions, Tier};

    #[test]
    fn a_retention_pass_over_scattered_chunks_holds_few_runs_at_once() {
        const CHUNKS: u64 = 40 << 10;
        let mut fs = Fs::format(MemDevice::new(96 << 10), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
        for n in 0..CHUNKS {
            fs.write(&mut txn, &file, n * 4096, &[1; 4096]).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
        // Every second chunk again, so that what each commit held lies apart.
        for part in 0..CHUNKS / 2000 {
            let mut txn = fs.begin();
            for n in 0..1000 {
                fs.write(&mut txn, &file, (part * 2000 + 2 * n) * 4096, &[2; 4096]).unwrap();
            }
            fs.commit(txn, Durability::Durable).unwrap();
        }
        // No tiers: all but the head goes, in one pass.
        fs.set_retention(Retention([Tier { age: 0, interval: 0 }; 4])).unwrap();
        fs.checkpoint().unwrap();
        let kept = fs.commits().unwrap().len();
        let pass = fs.apply_retention(WallClock::Unconfirmed, 100).unwrap();
        assert_eq!((pass.dropped.len(), pass.left), (kept - 1, 0));
        let held = fs.st.space.unwritten_runs();
        assert!(held <= UNWRITTEN_RUNS + 2000, "{held}");
        fs.checkpoint().unwrap();
        assert!(fs.check().unwrap().ok());
    }
}
