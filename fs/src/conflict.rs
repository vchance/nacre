//! What was changed since the oldest open transaction began, so that a commit
//! that crosses another's change is refused. Each key is kept once, with the last
//! commit that changed it and who made that commit.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Bound;

use crate::format::{item, object_key, object_key_parts};
use crate::fs::Txn;

/// How many owners' shares the log holds. When it is full the oldest keys go, and
/// a transaction from before them conflicts with everything.
pub const OWNERS: usize = 8;
/// Of the keys kept, the ones one owner may have that others still need.
pub const OWNER_KEYS: usize = 1 << 13;
/// The most memory the keys kept take ([`cost`]): it is met well before the
/// counts above, and then the oldest half goes, whoever's they are.
pub const LOG_BYTES: usize = 4 << 20;
/// Of that, the most one owner may have that others still need: one transaction
/// of 4,096 changes to names of up to 55 bytes.
pub const OWNER_BYTES: usize = 640 << 10;
// What a transaction that is kept needs is within the 7/8 of the log that stays
// when the oldest go. Each owner that was there before it and still is has a
// sure 1/16; all the others, those that ended and those that are new, one 1/16
// among them; and what any needs above that comes from a common 1/4.
/// Past this many owners, those that hold nothing are dropped.
const OWNERS_KEPT: usize = 8 * OWNERS;

/// What one key takes of the heap: its own block and its place in the map.
fn cost(key: &[u8]) -> usize {
    crate::tree::block(key.len()) + 96
}

/// Where the oldest open transactions began ([`Txn::began`]), `None` for none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenSince {
    /// Of the client that is about to commit.
    pub own: Option<u64>,
    /// Of every other client, also one that is the same owner.
    pub others: Option<u64>,
    /// Of these, among those that must not be made to conflict to make room. Not
    /// older than `others`.
    pub kept: Option<u64>,
    /// The owners that have a session; 0 for none.
    pub live: [u64; OWNERS],
}

#[derive(Default)]
struct Owner {
    /// The commit at which it was first seen.
    since: u64,
    /// The refusal for the sake of a kept transaction: `OpenSince::kept`, the
    /// bytes it then had, and those it wanted and would have added. So that
    /// asking again does not have the log looked through again.
    held_off: Option<(u64, usize, usize, usize)>,
    /// How many of the keys are its, and what they cost.
    count: usize,
    bytes: usize,
    /// The newest of its changes that was forgotten although one of its own
    /// transactions could have needed it.
    floor: u64,
    /// When it was last refused: `OpenSince::kept`, `count`, and how many of its
    /// keys, and bytes of them, could not be forgotten. So a client that asks again and again does
    /// not have the log looked through each time.
    refused: Option<(u64, usize, usize, usize)>,
}

pub(crate) struct ConflictLog {
    keys: BTreeMap<Vec<u8>, (u64, u64)>,
    owners: BTreeMap<u64, Owner>,
    /// The newest change that was forgotten although a transaction could have
    /// needed it.
    floor: u64,
    /// `OWNER_KEYS`, but for tests.
    share: usize,
    /// What the keys cost, and the most they may; `LOG_BYTES`, but for tests.
    bytes: usize,
    most: usize,
}

/// The key of the record of the object that `key` is a part of. Whoever changes
/// an attribute or content changes the record too, so the log keeps only that,
/// and a file of any size is removed with two keys. `None` for a record itself
/// and for a name in a folder, which are kept as they are.
fn record_of(key: &[u8]) -> Option<Vec<u8>> {
    let (object, kind, _) = object_key_parts(key).ok()?;
    (kind != item::RECORD && kind != item::ENTRY).then(|| object_key(object, item::RECORD, &[]))
}

impl ConflictLog {
    pub(crate) fn new() -> Self {
        Self { keys: BTreeMap::new(), owners: BTreeMap::new(), floor: 0, share: OWNER_KEYS, bytes: 0, most: LOG_BYTES }
    }

    /// Whether `key` itself is known to have changed after `tick`.
    fn changed(&self, key: &[u8], tick: u64) -> bool {
        self.keys.get(key).is_some_and(|(at, _)| *at > tick)
    }

    pub(crate) fn conflicts(&self, owner: u64, txn: &Txn) -> bool {
        txn.base < self.floor || self.owners.get(&owner).is_some_and(|o| txn.base < o.floor) || self.depends_changed(txn)
    }

    /// Whether `txn` may be seeing two states at once: something it changed
    /// has been changed by another since it began. A transaction sees its own
    /// changes over the head as it is now and everything else from the head,
    /// so only its changes can make a mix. What it read and listed counts for
    /// [`Self::conflicts`] and not here: it would hide damage for good.
    ///
    /// It is not known whose the transaction is. An owner's floor is past
    /// nothing that another's transaction began after, so the highest of them
    /// is no false alarm.
    pub(crate) fn overtaken(&self, txn: &Txn) -> bool {
        let forgotten = txn.base < self.floor || self.owners.values().any(|o| txn.base < o.floor);
        txn.changes().any(|(key, _)| forgotten || self.changed_under(key, txn.base))
    }

    /// Whether `key`, or the record that covers it, changed after `base`.
    fn changed_under(&self, key: &[u8], base: u64) -> bool {
        self.changed(key, base) || record_of(key).is_some_and(|record| self.changed(&record, base))
    }

    /// Whether something the log still has changed under `txn`.
    fn depends_changed(&self, txn: &Txn) -> bool {
        let since = |key: &[u8]| self.changed_under(key, txn.base);
        txn.keys_read().any(since)
            || txn.changes().any(|(key, _)| since(key))
            || txn.ranges_listed().any(|(low, high)| {
                low < high
                    && (record_of(low).is_some_and(|record| self.changed(&record, txn.base))
                        || self
                            .keys
                            .range::<[u8], _>((Bound::Included(low), Bound::Excluded(high)))
                            .any(|(_, (tick, _))| *tick > txn.base))
            })
    }

    /// The keys a commit changed, in order.
    pub(crate) fn add(&mut self, tick: u64, owner: u64, keys: Vec<Vec<u8>>) {
        let covered = |key: &Vec<u8>| record_of(key).is_some_and(|record| keys.binary_search(&record).is_ok());
        let covered: Vec<bool> = keys.iter().map(covered).collect();
        for (key, covered) in keys.into_iter().zip(covered) {
            if covered {
                continue;
            }
            let takes = cost(&key);
            match self.keys.insert(key, (tick, owner)) {
                Some((_, before)) => {
                    if let Some(before) = self.owners.get_mut(&before) {
                        before.count -= 1;
                        before.bytes -= takes;
                    }
                }
                None => self.bytes += takes,
            }
            let known = self.owners.entry(owner).or_insert_with(|| Owner { since: tick, ..Owner::default() });
            known.count += 1;
            known.bytes += takes;
        }
        if self.keys.len() > self.share * OWNERS || self.bytes > self.most {
            // Down to half, so that this is not done for each commit: the
            // newest commit of which not half may stay goes, with all before.
            let mut kept: Vec<(u64, usize)> = self.keys.iter().map(|(key, (tick, _))| (*tick, cost(key))).collect();
            kept.sort_unstable_by(|a, b| b.cmp(a));
            let (mut count, mut bytes) = (0, 0);
            let floor = kept.into_iter().find(|(_, takes)| {
                count += 1;
                bytes += takes;
                count > self.share * OWNERS / 2 || bytes > self.most / 8 * 7
            });
            if let Some((floor, _)) = floor {
                self.floor = self.floor.max(floor);
                self.forget(|tick, _| tick <= floor);
            }
        }
        if self.owners.len() > OWNERS_KEPT {
            // Nothing is lost with an owner that has no key and no floor, but
            // that it was there: the first seen stay.
            let mut first: Vec<u64> = self.owners.values().map(|o| o.since).collect();
            first.sort_unstable();
            let first = first[OWNERS - 1];
            self.owners.retain(|_, o| o.count > 0 || o.floor > 0 || o.since <= first);
        }
        if self.owners.len() > OWNERS_KEPT {
            // A floor that goes with its owner stays for everybody.
            let floor = &mut self.floor;
            self.owners.retain(|_, o| {
                if o.count == 0 {
                    *floor = (*floor).max(o.floor);
                }
                o.count > 0
            });
        }
    }

    /// Forgets what `gone` says: the newest commit among it, 0 for nothing.
    fn forget(&mut self, gone: impl Fn(u64, u64) -> bool) -> u64 {
        let owners = &mut self.owners;
        let bytes = &mut self.bytes;
        let mut newest = 0;
        self.keys.retain(|key, (tick, owner)| {
            let gone = gone(*tick, *owner);
            if gone {
                if let Some(owner) = owners.get_mut(owner) {
                    owner.count -= 1;
                    owner.bytes -= cost(key);
                }
                newest = newest.max(*tick);
                *bytes -= cost(key);
            }
            !gone
        });
        newest
    }

    /// See `Fs::log_has_room`. `now` is the last commit.
    pub(crate) fn room(&mut self, owner: u64, txn: &mut Txn, open: &OpenSince, now: u64) -> bool {
        // The commit itself will say so, and adds nothing.
        if self.conflicts(owner, txn) {
            return true;
        }
        if !self.make_room(owner, txn, open, now) {
            return false;
        }
        // Nothing it depends on changed until now, so what was forgotten to make
        // room for it is nothing to it.
        txn.base = now;
        true
    }

    /// Whether what the transactions kept since `kept` need stays within what
    /// is never dropped, with this commit in: see [`OWNER_BYTES`].
    #[allow(clippy::too_many_arguments)]
    fn kept_has_room(&mut self, owner: u64, txn: &Txn, open: &OpenSince, kept: u64, now: u64, wanted: usize, new: usize) -> bool {
        let (protected, part, shared) = (self.most / 8 * 7, self.most / 16, self.most / 4);
        let known = self.owners.entry(owner).or_insert_with(|| Owner { since: now, ..Owner::default() });
        let (since, bytes) = (known.since, known.bytes);
        // Its sure part holds all it has: nothing has to be looked at.
        if since <= kept && bytes + new <= part && self.bytes + wanted <= protected {
            return true;
        }
        if known.held_off.is_some_and(|(at, had, asked, added)| at == kept && had == bytes && wanted >= asked && new >= added) {
            return false;
        }
        let covered = |key: &[u8]| record_of(key).is_some_and(|record| txn.get(&record).is_some());
        let mut needed: BTreeMap<u64, usize> = BTreeMap::new();
        for (key, (_, who)) in self.keys.iter().filter(|(_, (tick, _))| *tick > kept) {
            if *who != owner || txn.get(key).is_none() || covered(key) {
                *needed.entry(*who).or_default() += cost(key);
            }
        }
        let own = needed.remove(&owner).unwrap_or(0) + wanted;
        let total: usize = own + needed.values().sum::<usize>();
        // What is above the sure parts, those without one counted as one.
        let past = |bytes: usize| bytes.saturating_sub(part);
        let (mut taken, mut rest) = (0, 0);
        for (who, bytes) in &needed {
            if open.live.contains(who) && self.owners.get(who).is_some_and(|o| o.since <= kept) {
                taken += past(*bytes);
            } else {
                rest += bytes;
            }
        }
        let (mine, taken) = if since <= kept { (past(own), taken + past(rest)) } else { (past(rest + own), taken) };
        let fits = total <= protected && (mine == 0 || taken + mine <= shared);
        if !fits && let Some(known) = self.owners.get_mut(&owner) {
            known.held_off = Some((kept, bytes, wanted, new));
        }
        fits
    }

    fn make_room(&mut self, owner: u64, txn: &Txn, open: &OpenSince, now: u64) -> bool {
        // The keys it would add to the log, and of these the ones that are not
        // its owner's already.
        let (mut wanted, mut new) = (0, 0);
        let (mut wanted_bytes, mut new_bytes) = (0, 0);
        let covered = |key: &[u8]| record_of(key).is_some_and(|record| txn.get(&record).is_some());
        for (key, _) in txn.changes().filter(|(key, _)| !covered(key)) {
            wanted += 1;
            wanted_bytes += cost(key);
            if self.keys.get(key).is_none_or(|(_, who)| *who != owner) {
                new += 1;
                new_bytes += cost(key);
            }
        }
        if let Some(kept) = open.kept
            && self.bytes + wanted_bytes > self.most / 4
            && !self.kept_has_room(owner, txn, open, kept, now, wanted_bytes, new_bytes)
        {
            return false;
        }
        // A share of the keys, and of the memory, which is met first.
        let (share, share_bytes) = (self.share, OWNER_BYTES.min(self.most / 2));
        let (count, bytes) = self.owners.get(&owner).map_or((0, 0), |o| (o.count, o.bytes));
        if count + new <= share && bytes + new_bytes <= share_bytes {
            return true;
        }
        let known = self.owners.entry(owner).or_default();
        let since = |began: Option<u64>| began.unwrap_or(u64::MAX);
        let (own, others, kept) = (since(open.own), since(open.others), since(open.kept));
        if known.refused.is_some_and(|(at, count, needed, needed_bytes)| {
            at == kept && count == known.count && (needed + new > share || needed_bytes + new_bytes > share_bytes)
        }) {
            return false;
        }
        // What can go, the least harmful first: changes from before every
        // transaction, then what only the client's own transactions need, then
        // what others need whose transactions are no longer kept from it. It is
        // counted before anything goes, so that a refusal changes nothing.
        let nobody = own.min(others);
        let limits = [nobody, others, kept];
        let (mut left, mut needed) = ([wanted; 3], 0);
        let (mut left_bytes, mut needed_bytes) = ([wanted_bytes; 3], 0);
        for (key, (tick, _)) in self.keys.iter().filter(|(_, (_, who))| *who == owner) {
            if *tick > kept {
                needed += 1;
                needed_bytes += cost(key);
            }
            if txn.get(key).is_none() || covered(key) {
                limits.iter().zip(&mut left).for_each(|(limit, left)| *left += usize::from(tick > limit));
                for (limit, left) in limits.iter().zip(&mut left_bytes) {
                    *left += if tick > limit { cost(key) } else { 0 };
                }
            }
        }
        // Where nobody is kept from anything, one transaction with more long
        // names than a share holds is still taken: it could not be tried again
        // to any other end.
        let fits = |step: usize| left[step] <= share && (left_bytes[step] <= share_bytes || limits[step] == u64::MAX);
        let Some(step) = (0..3).find(|&step| fits(step)) else {
            known.refused = Some((kept, known.count, needed, needed_bytes));
            return false;
        };
        let newest = self.forget(|tick, who| tick <= nobody || who == owner && tick <= limits[step]);
        if step >= 1
            && let Some(known) = self.owners.get_mut(&owner)
        {
            known.floor = known.floor.max(newest);
        }
        if step == 2 {
            self.floor = self.floor.max(newest);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Some key of one of four objects: its record, an attribute, a name in it or
    /// a chunk.
    fn key(k: u8) -> Vec<u8> {
        let rest = [k];
        let kind = [item::RECORD, item::ATTR, item::ENTRY, item::CHUNK][usize::from(k) % 4];
        object_key(u64::from(k) / 4 % 4, kind, if kind == item::RECORD { &[] } else { &rest })
    }

    /// `Fs` reads an object's record before any part of it. The log does not
    /// depend on that, though it keeps only the record.
    #[test]
    fn a_part_read_without_its_record_conflicts() {
        let (record, chunk) = (object_key(7, item::RECORD, &[]), object_key(7, item::CHUNK, &[1]));
        let mut log = ConflictLog::new();
        log.add(5, 1, alloc::vec![record, chunk.clone()]);
        assert_eq!(log.keys.len(), 1);
        for (base, conflicts) in [(4, true), (5, false)] {
            let mut t = Txn::at(base);
            t.note_read(&chunk);
            assert_eq!(log.conflicts(2, &t), conflicts);
            let mut t = Txn::at(base);
            t.note_range(&object_key(7, item::CHUNK, &[]), &object_key(7, item::CHUNK + 1, &[]));
            assert_eq!(log.conflicts(2, &t), conflicts);
        }
    }

    #[test]
    fn long_names_do_not_push_out_a_transaction_that_is_kept() {
        let mut log = ConflictLog::new();
        let mut kept = Txn::at(0);
        kept.note_read(&object_key(1, item::RECORD, &[]));
        let open = OpenSince { others: Some(0), kept: Some(0), ..OpenSince::default() };
        let mut tick = 0;
        let refused = loop {
            let mut key = object_key(2, item::ENTRY, &[]);
            key.resize(250, b'n');
            key.extend_from_slice(&u64::to_be_bytes(tick));
            let mut t = Txn::at(tick);
            t.put(key.clone(), Vec::new());
            if !log.room(7, &mut t, &open, tick) {
                break tick;
            }
            tick += 1;
            log.add(tick, 7, alloc::vec![key]);
            assert!(tick < 3000, "never refused");
        };
        assert!((1000..1200).contains(&refused), "{refused}");
        assert!(!log.conflicts(8, &kept), "the kept transaction conflicts");
        // With nobody kept from anything, it goes on.
        let mut t = Txn::at(tick);
        t.put(object_key(2, item::ENTRY, b"next"), Vec::new());
        assert!(log.room(7, &mut t, &OpenSince::default(), tick));
    }

    #[test]
    fn many_owners_do_not_push_out_a_transaction_that_is_kept() {
        let mut log = ConflictLog::new();
        let mut kept = Txn::at(0);
        kept.note_read(&object_key(1, item::RECORD, &[]));
        let open = OpenSince { others: Some(0), kept: Some(0), ..OpenSince::default() };
        let (mut tick, mut taken) = (0, 0);
        for n in 0..80_000u64 {
            let key = object_key(2 + n, item::RECORD, &[]);
            let mut t = Txn::at(tick);
            t.put(key.clone(), Vec::new());
            if log.room(n % 16, &mut t, &open, tick) {
                tick += 1;
                taken += 1;
                log.add(tick, n % 16, alloc::vec![key]);
            }
        }
        assert!(taken > 8192 && taken < 80_000, "{taken}");
        assert!(!log.conflicts(99, &kept), "the kept transaction conflicts");
    }

    /// One commit larger than any share, taken while nobody was kept, leaves no
    /// room that is paid for with what a later transaction needs.
    #[test]
    fn a_large_commit_before_does_not_cost_a_kept_transaction() {
        let mut log = ConflictLog::new();
        let long = |object: u64| {
            let mut key = object_key(object, item::ENTRY, &[]);
            key.resize(250, b'n');
            key
        };
        let mut large = Txn::at(0);
        (0..3000).for_each(|n| large.put(long(n), Vec::new()));
        assert!(log.room(20, &mut large, &OpenSince::default(), 0));
        log.add(1, 20, (0..3000).map(long).collect());
        let mut kept = Txn::at(1);
        kept.note_read(&object_key(1, item::RECORD, &[]));
        let open = OpenSince { others: Some(1), kept: Some(1), ..OpenSince::default() };
        let mut tick = 1;
        for n in 10_000..30_000 {
            let mut t = Txn::at(tick);
            t.put(long(n), Vec::new());
            if log.room(n % 6, &mut t, &open, tick) {
                tick += 1;
                log.add(tick, n % 6, alloc::vec![long(n)]);
            }
        }
        assert!(!log.conflicts(99, &kept), "the kept transaction conflicts");
    }

    #[test]
    fn long_names_of_many_owners_take_a_bounded_amount_and_miss_no_conflict() {
        let mut log = ConflictLog::new();
        for tick in 1..=4000u64 {
            let mut key = object_key(tick, item::ENTRY, &[]);
            key.resize(264, b'n');
            let mut t = Txn::at(tick - 1);
            t.note_read(&key);
            log.add(tick, tick % 200, alloc::vec![key]);
            assert!(log.bytes <= LOG_BYTES, "{}", log.bytes);
            assert!(log.conflicts(1000, &t));
            // Those with keys, and a few with none.
            assert!(log.owners.len() <= log.keys.len() + OWNERS_KEPT);
        }
    }

    #[derive(Clone, Debug)]
    enum Step {
        /// A client opens a transaction that reads these keys, and all attributes
        /// or chunks of an object.
        Open(usize, Vec<u8>, Option<u8>),
        /// The `n`th open one ends.
        End(usize),
        /// A client commits a change of these keys, asking for room or not.
        Commit(usize, Vec<u8>, bool),
    }

    fn step() -> impl Strategy<Value = Step> {
        let keys = |n| proptest::collection::vec(any::<u8>(), 1..n);
        prop_oneof![
            1 => (0..4usize, keys(4), any::<Option<u8>>()).prop_map(|(c, k, r)| Step::Open(c, k, r)),
            1 => (0..8usize).prop_map(Step::End),
            6 => (0..4usize, keys(6), prop::bool::weighted(0.98)).prop_map(|(c, k, asks)| Step::Commit(c, k, asks)),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]
        /// Beside a log that forgets nothing: a conflict is never missed, whoever
        /// asked for room or did not; and while everybody asks, no transaction
        /// that is kept conflicts for want of memory, unless its own client's
        /// changes pushed it out. Clients 0 and 1 are one owner.
        #[test]
        fn like_a_log_that_never_forgets(steps in proptest::collection::vec(step(), 1..120), kept_for in 1..60usize) {
            let mut log = ConflictLog { share: 12, ..ConflictLog::new() };
            let whose = |client: usize| client.max(1) as u64;
            let mut all: Vec<(u64, Vec<u8>)> = Vec::new();
            // Whose, when it began in steps, and itself.
            let mut open: Vec<(usize, usize, Txn)> = Vec::new();
            // Up to where each client's own commits pushed its transactions out.
            let mut pushed = [0u64; 4];
            let (mut tick, mut everybody_asked) = (0u64, true);
            for (now, step) in steps.into_iter().enumerate() {
                let kept = |born: usize| now - born < kept_for;
                match step {
                    Step::Open(client, keys, range) => {
                        let mut t = Txn::at(tick);
                        for k in keys {
                            t.note_read(&key(k));
                        }
                        if let Some(r) = range {
                            let (object, kind) = (u64::from(r) % 4, if r > 127 { item::ATTR } else { item::CHUNK });
                            t.note_range(&object_key(object, kind, &[]), &object_key(object, kind + 1, &[]));
                            t.note_read(&object_key(object, item::RECORD, &[]));
                        }
                        // As `Fs` does: no part of an object without its record.
                        let records: Vec<_> = t.keys_read().filter_map(record_of).collect();
                        for record in records {
                            t.note_read(&record);
                        }
                        open.push((client, now, t));
                    }
                    Step::End(n) => {
                        if n < open.len() {
                            open.remove(n);
                        }
                    }
                    Step::Commit(client, keys, asks) => {
                        let first = |own: bool, all: bool| {
                            let these = open.iter().filter(|(c, born, _)| (*c == client) == own && (all || kept(*born)));
                            these.map(|(.., t)| t.base).min()
                        };
                        let mut live = [0; OWNERS];
                        live.iter_mut().zip(open.iter().map(|(c, ..)| whose(*c))).for_each(|(place, who)| *place = who);
                        let since = OpenSince { own: first(true, true), others: first(false, true), kept: first(false, false), live };
                        let mut t = Txn::at(tick);
                        for &k in &keys {
                            t.gone(key(k));
                        }
                        if asks {
                            let floors = |log: &ConflictLog| (log.floor, log.owners.get(&whose(client)).map_or(0, |o| o.floor));
                            let (before, held) = (floors(&log), log.keys.len());
                            if !log.room(whose(client), &mut t, &since, tick) {
                                prop_assert_eq!((before, held), (floors(&log), log.keys.len()), "a refusal changed something");
                                prop_assert!(since.kept.is_some(), "refused with nobody to protect");
                                continue;
                            }
                            if floors(&log).1 > before.1 {
                                pushed[client] = floors(&log).1;
                            }
                        } else {
                            everybody_asked = false;
                        }
                        tick += 1;
                        let keys: Vec<Vec<u8>> = t.changes().map(|(k, _)| k.to_vec()).collect();
                        all.extend(keys.iter().map(|k| (tick, k.clone())));
                        log.add(tick, whose(client), keys);
                    }
                }
                for (client, born, t) in &open {
                    let read = |k: &Vec<u8>| t.read(k) || t.ranges_listed().any(|(low, high)| low <= k.as_slice() && k.as_slice() < high);
                    let really = all.iter().any(|(at, k)| *at > t.base && read(k));
                    let says = log.conflicts(whose(*client), t);
                    prop_assert!(says || !really, "a conflict was missed");
                    if everybody_asked && kept(*born) && t.base >= pushed[*client] {
                        prop_assert_eq!(says, really);
                    }
                }
                prop_assert_eq!(log.bytes, log.keys.keys().map(|k| cost(k)).sum::<usize>());
                prop_assert!(log.bytes <= log.most);
                for (id, owner) in &log.owners {
                    prop_assert_eq!(owner.count, log.keys.values().filter(|(_, who)| who == id).count());
                    prop_assert!(!everybody_asked || owner.count <= 12);
                }
            }
        }
    }
}
