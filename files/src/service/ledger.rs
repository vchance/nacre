//! What keeps one client's changes from harming the others
//! (`docs/design-storage-fairness.md`): how much was stored through each grant,
//! and whose transactions a commit must not push out of the conflict log.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use nacre_fs::{BlockDevice, Durability, Error, Fs, OWNER_BYTES, OWNER_KEYS, OWNERS, OpenSince, Txn};

use super::{SESSIONS, Stop, refuse};
use crate::proto::{TXN_ITEMS, cap_mebibytes, status};

// Each session has a share even if each is of another grant. The largest
// transaction fits in one by count, and by bytes where its names are of up to
// 55 bytes: a key and its place in the log then take at most 160.
const _: () = assert!(OWNERS == SESSIONS && TXN_ITEMS <= OWNER_KEYS / 2 && TXN_ITEMS * 160 <= OWNER_BYTES);

/// Of the keys that wait for a checkpoint, the ones remembered for one grant.
const WAITING_KEYS: usize = 1 << 13;

#[derive(Default)]
pub(super) struct Ledger {
    /// Bytes stored through each grant that has a cap, by its badge. The
    /// badges are the root task's choice and the derived grants that are, so
    /// they are few.
    stored: BTreeMap<u64, u64>,
    /// `Config::most_pieces`.
    most_pieces: [u64; 2],
    /// The runs there were at the first refusal for their number, until told.
    refusal: Option<u64>,
    refused: bool,
    /// What each of these grants changed since the last checkpoint, and the most
    /// tree nodes that each change can make it write.
    waiting: BTreeMap<u64, BTreeMap<Vec<u8>, u64>>,
    /// `Fs::tree_bytes` and the sequence number at that checkpoint.
    written: (u64, u64),
    /// Whether the next checkpoint should not wait for its time, because what a
    /// grant has left may not be enough for what waits.
    pub(super) early: bool,
    /// Of the session whose request is being run. What it changes counts for its
    /// grant, so that neither closing the session nor opening more of them makes
    /// a difference, and a session does not begin with another client's changes.
    grant: u64,
    open: OpenSince,
}

/// The most tree nodes a checkpoint writes for changes that may need `each`.
fn total<D: BlockDevice>(fs: &Fs<D>, each: impl Iterator<Item = u64>) -> u64 {
    each.fold(fs.path_bytes(), u64::saturating_add)
}

impl Ledger {
    /// A derived grant is gone: nothing more is counted for it.
    pub(super) fn forget(&mut self, grant: u64) {
        self.stored.remove(&grant);
        self.waiting.remove(&grant);
    }

    /// A request of a session under `grant` begins.
    pub(super) fn begin<D: BlockDevice>(&mut self, fs: &Fs<D>, grant: u64, open: OpenSince) {
        (self.grant, self.open) = (grant, open);
        self.settle(fs);
    }

    /// After a checkpoint each grant is charged for the tree nodes it wrote: all
    /// of them, but no more than its own changes can have made necessary. How many
    /// that really were depends on what else is in the tree and in the checkpoint.
    /// To share them out would let one client's changes hide in another's.
    fn settle<D: BlockDevice>(&mut self, fs: &Fs<D>) {
        let now = (fs.tree_bytes(), fs.info().sequence);
        // Nothing waits either if the pool was opened again and lost it.
        if now == self.written && fs.unsaved() {
            return;
        }
        let nodes = now.0.saturating_sub(self.written.0);
        (self.written, self.early) = (now, false);
        for (grant, keys) in core::mem::take(&mut self.waiting) {
            self.count(grant, nodes.min(total(fs, keys.values().copied())));
        }
    }

    pub fn new(most_pieces: [u64; 2]) -> Self {
        Self { most_pieces, ..Self::default() }
    }

    pub fn take_refusal(&mut self) -> Option<u64> {
        self.refusal.take()
    }

    /// `grant` stored so much more.
    fn count(&mut self, grant: u64, bytes: u64) {
        let stored = self.stored.entry(grant).or_default();
        *stored = stored.saturating_add(bytes);
    }

    /// Whether the session may commit `txn` now. Nothing is changed by the
    /// refusal, and the transaction may stay open.
    pub(super) fn admit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: &mut Txn) -> Result<(), Stop> {
        let cap = cap_mebibytes(self.grant) << 20;
        // The drive's free space is held in memory, a run at a time: past so
        // many runs, what would make more of them is not stored. Taking away
        // goes on.
        let pieces = fs.free_pieces();
        if pieces >= self.most_pieces[usize::from(cap == 0)] && !txn.takes_away() && fs.stores_small(txn) {
            if !self.refused {
                (self.refused, self.refusal) = (true, Some(pieces));
            }
            return refuse(status::NO_SPACE);
        }
        if cap != 0 && !txn.is_empty() {
            let (content, items) = fs.stores(txn);
            // Taking away needs room too, for the versions of the trees. So that
            // a client at its cap can tidy up, it has as much again for that.
            let limit = if txn.takes_away() { 2 * cap } else { cap };
            let stored = self.stored.get(&self.grant).unwrap_or(&0).saturating_add(content + items);
            if stored > limit {
                return refuse(status::NO_SPACE);
            }
            let new = fs.tree_bytes_at_most(txn);
            let Some(waiting) = self.waiting.get(&self.grant) else {
                // By itself a commit may need more than is left, or nobody could
                // use the last of a cap, but not more than a whole cap.
                return if total(fs, new.iter().map(|(_, most)| *most)) > cap { refuse(status::TOO_LARGE) } else { self.room(fs, txn) };
            };
            // With what waits for the checkpoint already it may not.
            let more = new.iter().filter_map(|(key, most)| Some(most.saturating_sub(*waiting.get(key)?)));
            let fresh = new.iter().filter(|(key, _)| !waiting.contains_key(key)).map(|(_, most)| *most);
            let keys = waiting.len() + fresh.clone().count();
            let (most, left) = (total(fs, waiting.values().copied().chain(more).chain(fresh)), limit - stored);
            self.early |= most > left / 2 || keys > WAITING_KEYS / 2;
            if most > left || keys > WAITING_KEYS {
                return refuse(status::LATER);
            }
        }
        self.room(fs, txn)
    }

    /// Whether the conflict log has room for it.
    fn room<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: &mut Txn) -> Result<(), Stop> {
        if !fs.log_has_room(self.grant, txn, &self.open) {
            return refuse(status::FULL);
        }
        Ok(())
    }

    /// Commits a transaction that [`Self::admit`] let through.
    pub(super) fn commit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: Txn, durability: Durability) -> Result<u64, Stop> {
        if cap_mebibytes(self.grant) == 0 {
            return Ok(fs.commit_as(self.grant, txn, durability)?);
        }
        let (content, _) = fs.stores(&txn);
        let keys = fs.tree_bytes_at_most(&txn);
        let committed = fs.commit_as(self.grant, txn, durability);
        // Any other failure may have come after some of it was written.
        if !keys.is_empty() && !matches!(committed, Err(Error::Conflict | Error::NoSpace)) {
            if fs.unsaved() {
                // To make room it may have made checkpoints before it was applied:
                // those wrote what waited until then, and not this.
                self.settle(fs);
            }
            self.count(self.grant, content);
            let waiting = self.waiting.entry(self.grant).or_default();
            for (key, most) in keys {
                let known = waiting.entry(key).or_default();
                *known = most.max(*known);
            }
        }
        Ok(committed?)
    }
}
