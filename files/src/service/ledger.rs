//! What keeps one client's changes from harming the others
//! (`docs/design-storage-fairness.md`): how much was stored through each grant,
//! and whose transactions a commit must not push out of the conflict log.

use alloc::collections::BTreeMap;

use nacre_fs::{BlockDevice, Durability, Error, Fs, OWNER_KEYS, OWNERS, OpenSince, Txn};

use super::{SESSIONS, Stop, refuse};
use crate::proto::{CAP_SHIFT, SESSION_BADGE, TXN_ITEMS, status};

// Each session has a share even if each is of another grant, and the largest
// transaction fits in one.
const _: () = assert!(OWNERS == SESSIONS && TXN_ITEMS <= OWNER_KEYS / 2);

#[derive(Default)]
pub(super) struct Ledger {
    /// Bytes stored through each grant that has a cap, by its badge. The
    /// badges are the root task's choice, so they are few.
    stored: BTreeMap<u64, u64>,
    /// How many objects and names each grant changed since the last checkpoint
    /// that was accounted for, with a cap or without.
    changed: BTreeMap<u64, u64>,
    /// `Fs::tree_bytes` at that checkpoint.
    tree_bytes: u64,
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

    /// The tree nodes written since this was last done count for those whose
    /// changes were written with them, by how much each changed. How many nodes a
    /// change takes depends on what else is in the tree and in the checkpoint, so
    /// it is not known before.
    fn settle<D: BlockDevice>(&mut self, fs: &Fs<D>) {
        let now = fs.tree_bytes();
        // Less than before: the pool was opened again. What waited then is lost.
        let written = now.saturating_sub(self.tree_bytes);
        if now == self.tree_bytes {
            return;
        }
        self.tree_bytes = now;
        let changed = core::mem::take(&mut self.changed);
        let all: u64 = changed.values().sum();
        for (grant, own) in changed {
            self.count(grant, written / all.max(1) * own);
        }
    }

    /// `grant` stored so much more.
    fn count(&mut self, grant: u64, bytes: u64) {
        if grant >> CAP_SHIFT != 0 && bytes != 0 {
            let stored = self.stored.entry(grant).or_default();
            *stored = stored.saturating_add(bytes);
        }
    }

    /// Whether the session may commit `txn` now. Nothing is changed by the
    /// refusal, and the transaction may stay open.
    pub(super) fn admit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: &mut Txn) -> Result<(), Stop> {
        let cap = (self.grant & !SESSION_BADGE) >> CAP_SHIFT << 20;
        if cap != 0 && !txn.is_empty() {
            let stored = *self.stored.get(&self.grant).unwrap_or(&0);
            let (content, items) = fs.stores(txn);
            // Taking away needs room too, for the versions of the trees. So that
            // a client at its cap can tidy up, it has as much again for that.
            let full = match txn.takes_away() {
                true => stored >= 2 * cap,
                false => stored.saturating_add(content + items) > cap,
            };
            if full {
                return refuse(status::NO_SPACE);
            }
        }
        if !fs.log_has_room(self.grant, txn, &self.open) {
            return refuse(status::FULL);
        }
        Ok(())
    }

    /// Commits a transaction that [`Self::admit`] let through.
    pub(super) fn commit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: Txn, durability: Durability) -> Result<u64, Stop> {
        let ((content, _), changes) = (fs.stores(&txn), txn.changes());
        let committed = fs.commit_as(self.grant, txn, durability);
        // Any other failure may have come after some of it was written.
        if !matches!(committed, Err(Error::Conflict | Error::NoSpace)) {
            *self.changed.entry(self.grant).or_default() += changes;
            self.count(self.grant, content);
        }
        Ok(committed?)
    }
}
