//! What was changed since the oldest open transaction began, so that a commit
//! that crosses another's change is refused. Each key is kept once, with the last
//! commit that changed it and who made that commit.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Bound;

use crate::fs::Txn;

/// The clients that are told apart.
pub const OWNERS: usize = 8;
/// Of the keys kept, the ones one owner may have that others still need. With
/// `OWNERS` times as many the log is full: the oldest go, and a transaction from
/// before them conflicts with everything.
pub const OWNER_KEYS: usize = 1 << 13;

/// Where the oldest open transactions began ([`Txn::began`]), `None` for none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenSince {
    /// Of the owner who is about to commit.
    pub own: Option<u64>,
    /// Of everybody else.
    pub others: Option<u64>,
    /// Of everybody else, among those that must not be made to conflict to make
    /// room. Not older than `others`.
    pub kept: Option<u64>,
}

pub(crate) struct ConflictLog {
    keys: BTreeMap<Vec<u8>, (u64, usize)>,
    /// How many of `keys` are each owner's.
    counts: [usize; OWNERS],
    /// The newest change that was forgotten although a transaction could have
    /// needed it.
    floor: u64,
    /// The same, needed only by transactions of the owner who made it.
    own_floor: [u64; OWNERS],
    /// `OWNER_KEYS`, but for tests.
    share: usize,
}

impl ConflictLog {
    pub(crate) fn new() -> Self {
        Self { keys: BTreeMap::new(), counts: [0; OWNERS], floor: 0, own_floor: [0; OWNERS], share: OWNER_KEYS }
    }

    pub(crate) fn conflicts(&self, owner: usize, txn: &Txn) -> bool {
        if txn.base < self.floor || txn.base < self.own_floor[owner % OWNERS] {
            return true;
        }
        let since = |key: &Vec<u8>| self.keys.get(key).is_some_and(|(tick, _)| *tick > txn.base);
        txn.reads.iter().any(since)
            || txn.over.keys().any(since)
            || txn.ranges.iter().any(|(low, high)| {
                low < high
                    && self
                        .keys
                        .range::<Vec<u8>, _>((Bound::Included(low), Bound::Excluded(high)))
                        .any(|(_, (tick, _))| *tick > txn.base)
            })
    }

    /// The keys a commit changed.
    pub(crate) fn add(&mut self, tick: u64, owner: usize, keys: Vec<Vec<u8>>) {
        let owner = owner % OWNERS;
        for key in keys {
            if let Some((_, before)) = self.keys.insert(key, (tick, owner)) {
                self.counts[before] -= 1;
            }
            self.counts[owner] += 1;
        }
        if self.keys.len() > self.share * OWNERS {
            // Down to half, so that this is not done for each commit.
            let mut ticks: Vec<u64> = self.keys.values().map(|(tick, _)| *tick).collect();
            ticks.sort_unstable();
            let floor = ticks[ticks.len() - self.share * OWNERS / 2];
            self.floor = self.floor.max(floor);
            self.forget(|tick, _| tick <= floor);
        }
    }

    /// Forgets what `gone` says: the newest commit among it, 0 for nothing.
    fn forget(&mut self, gone: impl Fn(u64, usize) -> bool) -> u64 {
        let counts = &mut self.counts;
        let mut newest = 0;
        self.keys.retain(|_, (tick, owner)| {
            let gone = gone(*tick, *owner);
            if gone {
                counts[*owner] -= 1;
                newest = newest.max(*tick);
            }
            !gone
        });
        newest
    }

    /// See `Fs::log_has_room`.
    pub(crate) fn room(&mut self, owner: usize, txn: &Txn, open: &OpenSince) -> bool {
        let owner = owner % OWNERS;
        let wanted = txn.over.len();
        let fits = |log: &Self| log.counts[owner] + wanted <= log.share;
        if fits(self) {
            return true;
        }
        let since = |began: Option<u64>| began.unwrap_or(u64::MAX);
        let (own, others, kept) = (since(open.own), since(open.others), since(open.kept));
        // What nobody needs goes first: changes from before every transaction.
        self.forget(|tick, _| tick <= own.min(others));
        if fits(self) {
            return true;
        }
        // Then what only the owner's own transactions need.
        let newest = self.forget(|tick, who| who == owner && tick <= others);
        self.own_floor[owner] = self.own_floor[owner].max(newest);
        if fits(self) {
            return true;
        }
        // Then what others need whose transactions are no longer kept from it.
        let newest = self.forget(|tick, who| who == owner && tick <= kept);
        self.floor = self.floor.max(newest);
        self.own_floor[owner] = self.own_floor[owner].max(newest);
        fits(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::Over;
    use proptest::prelude::*;

    #[derive(Clone, Debug)]
    enum Step {
        /// An owner opens a transaction that reads these keys.
        Open(usize, Vec<u8>),
        /// The `n`th open one ends.
        End(usize),
        /// An owner commits a change of these keys, asking for room or not.
        Commit(usize, Vec<u8>, bool),
    }

    fn step() -> impl Strategy<Value = Step> {
        let keys = |n| proptest::collection::vec(any::<u8>(), 1..n);
        prop_oneof![
            1 => (0..3usize, keys(4)).prop_map(|(o, k)| Step::Open(o, k)),
            1 => (0..8usize).prop_map(Step::End),
            6 => (0..3usize, keys(6), prop::bool::weighted(0.98)).prop_map(|(o, k, asks)| Step::Commit(o, k, asks)),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]
        /// Beside a log that forgets nothing: a conflict is never missed, whoever
        /// asked for room or did not; and while everybody asks, no transaction
        /// that is kept conflicts for want of memory.
        #[test]
        fn like_a_log_that_never_forgets(steps in proptest::collection::vec(step(), 1..120), kept_for in 1..60usize) {
            let mut log = ConflictLog { share: 12, ..ConflictLog::new() };
            let mut all: Vec<(u64, Vec<u8>)> = Vec::new();
            // Whose, when it began in steps, and itself.
            let mut open: Vec<(usize, usize, Txn)> = Vec::new();
            let (mut tick, mut everybody_asked) = (0u64, true);
            for (now, step) in steps.into_iter().enumerate() {
                let kept = |born: usize| now - born < kept_for;
                match step {
                    Step::Open(owner, keys) => {
                        let mut t = Txn::at(tick);
                        t.reads.extend(keys.into_iter().map(|k| alloc::vec![k]));
                        open.push((owner, now, t));
                    }
                    Step::End(n) => {
                        if n < open.len() {
                            open.remove(n);
                        }
                    }
                    Step::Commit(owner, keys, asks) => {
                        let first = |own: bool, all: bool| {
                            let these = open.iter().filter(|(o, born, _)| (*o == owner) == own && (all || kept(*born)));
                            these.map(|(.., t)| t.base).min()
                        };
                        let since = OpenSince { own: first(true, true), others: first(false, true), kept: first(false, false) };
                        let mut t = Txn::at(tick);
                        t.over.extend(keys.iter().map(|&k| (alloc::vec![k], Over::Gone)));
                        if asks {
                            if !log.room(owner, &t, &since) {
                                continue;
                            }
                        } else {
                            everybody_asked = false;
                        }
                        tick += 1;
                        let keys: Vec<Vec<u8>> = t.over.into_keys().collect();
                        all.extend(keys.iter().map(|k| (tick, k.clone())));
                        log.add(tick, owner, keys);
                    }
                }
                for (owner, born, t) in &open {
                    let really = all.iter().any(|(at, k)| *at > t.base && t.reads.contains(k));
                    let says = log.conflicts(*owner, t);
                    prop_assert!(says || !really, "a conflict was missed");
                    // Its owner's own changes may still have pushed it out.
                    if everybody_asked && kept(*born) && t.base >= log.own_floor[*owner] {
                        prop_assert_eq!(says, really);
                    }
                }
                let mut counts = [0; OWNERS];
                log.keys.values().for_each(|(_, o)| counts[*o] += 1);
                prop_assert_eq!(counts, log.counts);
                prop_assert!(!everybody_asked || counts.iter().all(|&c| c <= 12));
            }
        }
    }
}
