//! What keeps one client's changes from harming the others
//! (`docs/design-storage-fairness.md`): how much was stored through each grant,
//! and whose transactions a commit must not push out of the conflict log.

use alloc::collections::BTreeMap;

use nacre_fs::{BlockDevice, Durability, Fs, OWNER_KEYS, OWNERS, OpenSince, Txn};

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
    /// Of the session whose request is being run. What it changes counts for its
    /// grant, so that neither closing the session nor opening more of them makes
    /// a difference, and a session does not begin with another client's changes.
    grant: u64,
    open: OpenSince,
}

impl Ledger {
    /// A request of a session under `grant` begins.
    pub(super) fn begin(&mut self, grant: u64, open: OpenSince) {
        (self.grant, self.open) = (grant, open);
    }

    /// Whether the session may commit `txn` now. Nothing is changed by the
    /// refusal, and the transaction may stay open.
    pub(super) fn admit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: &mut Txn) -> Result<(), Stop> {
        let cap = (self.grant & !SESSION_BADGE) >> CAP_SHIFT << 20;
        let stores = if self.grant >> CAP_SHIFT == 0 { 0 } else { fs.stores(txn) };
        if cap != 0 && stores != 0 && self.stored.get(&self.grant).unwrap_or(&0).saturating_add(stores) > cap {
            return refuse(status::NO_SPACE);
        }
        if !fs.log_has_room(self.grant, txn, &self.open) {
            return refuse(status::FULL);
        }
        Ok(())
    }

    /// Commits a transaction that [`Self::admit`] let through.
    pub(super) fn commit<D: BlockDevice>(&mut self, fs: &mut Fs<D>, txn: Txn, durability: Durability) -> Result<u64, Stop> {
        let stores = if self.grant >> CAP_SHIFT == 0 { 0 } else { fs.stores(&txn) };
        let sequence = fs.commit_as(self.grant, txn, durability)?;
        if stores != 0 {
            let stored = self.stored.entry(self.grant).or_default();
            *stored = stored.saturating_add(stores);
        }
        Ok(sequence)
    }
}
