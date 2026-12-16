//! History: commits, pins, retention, what space history holds, an object's
//! versions, and the difference between two commits
//! (`docs/filesystem.md` section 6).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{
    CommitRecord, Hash, Retention, Stamp, TREE_VOLUME, item, key, key_numbers, name_ok, object_key_parts, table,
};
use crate::fs::{Fs, Src, VOLUME};
use crate::ops::{Handle, Rights};
use crate::tree;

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

    /// The dead-list items that dropping `sequence` would free: key and
    /// blocks (format note, section 9).
    fn only_held_by(&mut self, sequence: u64) -> Result<Vec<(Vec<u8>, u64, u64)>, Error> {
        let before = self.commits.range(..sequence).next_back().copied().unwrap_or(0);
        let after = self
            .commits
            .range(sequence + 1..)
            .next()
            .copied()
            .ok_or(Error::Pinned)?;
        let low = key(table::DEAD, &[VOLUME, sequence + 1], &[]);
        let high = key(table::DEAD, &[VOLUME, after + 1], &[]);
        let mut out = Vec::new();
        for (k, v) in self.pool.range(&mut self.st, &low, Some(&high))? {
            let ([_, _death, birth, address], rest) = key_numbers::<4>(&k)?;
            let count = <[u8; 4]>::try_from(&v[..]).map_err(|_| Error::Corrupt("dead list"))?;
            if !rest.is_empty() {
                return Err(Error::Corrupt("dead list"));
            }
            if before < birth && birth <= sequence {
                out.push((k, address, u64::from(u32::from_le_bytes(count))));
            }
        }
        Ok(out)
    }

    fn droppable(&mut self, sequence: u64) -> Result<(), Error> {
        if !self.commits.contains(&sequence) {
            return Err(Error::NotFound);
        }
        if sequence == self.vol.head || self.pinned()?.contains(&sequence) {
            return Err(Error::Pinned);
        }
        Ok(())
    }

    /// The blocks that dropping the commit `sequence` would free.
    pub fn would_free(&mut self, sequence: u64) -> Result<u64, Error> {
        self.droppable(sequence)?;
        Ok(self.only_held_by(sequence)?.iter().map(|(_, _, count)| count).sum())
    }

    /// Drops the kept commit `sequence` and frees the blocks only it held.
    /// `Pinned` for the head commit and for a pinned one. Answers the blocks
    /// freed; they can be written again after the reuse delay. Durable at the
    /// next checkpoint.
    pub fn drop_commit(&mut self, sequence: u64) -> Result<u64, Error> {
        self.writable()?;
        self.droppable(sequence)?;
        let dead = self.only_held_by(sequence)?;
        self.mutate(|fs| {
            let k = fs.next();
            let mut freed = 0;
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

    /// Drops the commits the policy no longer keeps at wall-clock time
    /// `now`. Answers the ones dropped.
    pub fn apply_retention(&mut self, now: i64) -> Result<Vec<u64>, Error> {
        self.writable()?;
        let mut commits = Vec::with_capacity(self.commits.len());
        for sequence in self.commits.clone() {
            commits.push((sequence, self.commit_record(sequence)?.stamp.wall));
        }
        let pinned = self.pinned()?;
        let drops = retention_drops(&self.vol.retention, &commits, self.vol.head, &pinned, now);
        for &sequence in &drops {
            self.drop_commit(sequence)?;
        }
        Ok(drops)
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
        tree::diff(&mut self.st, TREE_VOLUME, a, b, &mut |k, before, after| {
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
