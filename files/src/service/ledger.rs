//! What keeps one client's changes from harming the others
//! (`docs/design-storage-fairness.md`): how much was stored through each grant,
//! and whose transactions a commit must not push out of the conflict log.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use nacre_fs::{BlockDevice, Durability, Error, Fs, OWNER_KEYS, OWNERS, OpenSince, Txn};

use super::{SESSIONS, Stop, refuse};
use crate::proto::{CAP_SHIFT, SESSION_BADGE, TXN_ITEMS, status};

// Each session has a share even if each is of another grant, and the largest
// transaction fits in one.
const _: () = assert!(OWNERS == SESSIONS && TXN_ITEMS <= OWNER_KEYS / 2);

/// Of the keys that wait for a checkpoint, the ones remembered for one grant.
const WAITING_KEYS: usize = 1 << 13;

#[derive(Default)]
pub(super) struct Ledger {
    /// Bytes stored through each grant that has a cap, by its badge. The
    /// badges are the root task's choice, so they are few.
    stored: BTreeMap<u64, u64>,
    /// The keys each of these grants changed since the last checkpoint.
    waiting: BTreeMap<u64, BTreeSet<Vec<u8>>>,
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

impl Ledger {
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
            self.count(grant, nodes.min(fs.tree_bytes_at_most(keys.len())));
        }
    }

    /// `grant` stored so much more.
    fn count(&mut self, grant: u64, bytes: u64) {
        let stored = self.stored.entry(grant).or_default();
        *stored = stored.saturating_add(bytes);
    }

    /// Whether the session may commit `txn` now. Nothing is changed by the
    /// refusal, and the transaction may stay open.
    pub(super) fn admit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: &mut Txn) -> Result<(), Stop> {
        let cap = (self.grant & !SESSION_BADGE) >> CAP_SHIFT << 20;
        if cap != 0 && !txn.is_empty() {
            let (content, items) = fs.stores(txn);
            // Taking away needs room too, for the versions of the trees. So that
            // a client at its cap can tidy up, it has as much again for that.
            let limit = if txn.takes_away() { 2 * cap } else { cap };
            let stored = self.stored.get(&self.grant).unwrap_or(&0).saturating_add(content + items);
            if stored > limit {
                return refuse(status::NO_SPACE);
            }
            // What waits for a checkpoint may take more than is left. One commit
            // by itself is let through, or nobody could use the last of a cap.
            if let Some(waiting) = self.waiting.get(&self.grant) {
                let keys = waiting.len() + txn.keys().filter(|key| !waiting.contains(*key)).count();
                let (most, left) = (fs.tree_bytes_at_most(keys), limit - stored);
                self.early |= most > left / 2 || keys > WAITING_KEYS / 2;
                if most > left || keys > WAITING_KEYS {
                    return refuse(status::FULL);
                }
            }
        }
        if !fs.log_has_room(self.grant, txn, &self.open) {
            return refuse(status::FULL);
        }
        Ok(())
    }

    /// Commits a transaction that [`Self::admit`] let through.
    pub(super) fn commit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: Txn, durability: Durability) -> Result<u64, Stop> {
        if self.grant >> CAP_SHIFT == 0 {
            return Ok(fs.commit_as(self.grant, txn, durability)?);
        }
        let (content, _) = fs.stores(&txn);
        let keys: Vec<Vec<u8>> = txn.keys().cloned().collect();
        let committed = fs.commit_as(self.grant, txn, durability);
        // Any other failure may have come after some of it was written.
        if !keys.is_empty() && !matches!(committed, Err(Error::Conflict | Error::NoSpace)) {
            self.count(self.grant, content);
            self.waiting.entry(self.grant).or_default().extend(keys);
        }
        Ok(committed?)
    }
}
