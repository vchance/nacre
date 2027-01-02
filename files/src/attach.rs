//! What the file service does when the driver it reads and writes through was
//! replaced (`docs/restart-w2.md`, stage W2 of `docs/design-rewire.md`), as
//! pure decisions: which calls wait, which are refused, how a request the
//! driver's end interrupted is answered, and when waiting stops. The program
//! (`user/src/bin/files.rs`) applies them; the host tests check them.
//!
//! The service is **attached** while it has a driver. When a call to the
//! driver says the driver instance is gone ([`nacre_blk::instance_lost`]) it is
//! **detached**: it makes no device call and writes nothing until the root
//! task has given it a new range and it has re-opened the driver, flushed, and
//! opened the pool again. Clients' calls wait ("park") meanwhile; the request
//! that was running is answered once, after the pool is open again.

use alloc::collections::VecDeque;

use crate::proto::{DURABLE, OP_MASK, SESSIONS, op};

/// What one attempt of the root task's restart of a driver may take: a backoff
/// of up to 10 s, a driver that takes up to 120 s to serve
/// (`DRIVER_PATIENCE`) or, if it does not, 10 s to end, and 20 s to reap the
/// budget of the one that did not (`DESTROY`: windows, the invalidation).
/// Kept in step with root's own constants by the assertions there
/// (`docs/storage-waits.md`).
pub const ROOT_DRIVER_ATTEMPT_NS: u64 = 160_000_000_000;

/// How many attempts the root task makes in one incident before it gives the
/// pair up (`nacre_supervise::MAX_FAILED_STARTS`, asserted in the root task):
/// the policy's window does not bound them, root's own count does.
pub const ROOT_DRIVER_ATTEMPTS: u64 = 5;

/// How long the service waits detached for the root task's `REWIRE` before it
/// gives up and ends. Longer than the root task's **worst** restart of a
/// driver, every attempt it makes in one incident, and then its `INFO` and
/// `RANGE` calls (45 s each) and a margin: a service that gave up before the
/// root task did would be restarted by the cascade though the rewire was still
/// coming. (Should it end all the same while the root task is rewiring, the
/// root task counts it as a failed rewire, not as a death of its own.)
pub const DETACH_PATIENCE_NS: u64 = ROOT_DRIVER_ATTEMPTS * ROOT_DRIVER_ATTEMPT_NS + 90_000_000_000 + 60_000_000_000;

/// How long `REWIRE` itself may take in the service: the calls it makes (a new
/// `OPEN`, a `FLUSH`, the reads that open the pool) each give up at this
/// moment at the latest, so the service answers in time to be heard, and the
/// root task's own wait is longer ([`REWIRE_ANSWER_NS`]).
pub const REWIRE_WORK_NS: u64 = 100_000_000_000;

/// How long the root task waits for the answer to `REWIRE`: longer than the
/// work, so a service that gave up says so (`FAILED`) before it is given up on.
pub const REWIRE_ANSWER_NS: u64 = REWIRE_WORK_NS + 20_000_000_000;

/// The same two for `JOIN`. The work is two checkpoints, 130 blocks of zeros
/// and a few flushes: as long as one slow call to the driver may take, and the
/// calls that follow.
pub const JOIN_WORK_NS: u64 = 60_000_000_000;
pub const JOIN_ANSWER_NS: u64 = JOIN_WORK_NS + 20_000_000_000;

/// The most calls parked at once: one per session, since a session's client
/// is blocked in its call.
pub const PARK_MAX: usize = SESSIONS;

const _: () = assert!(REWIRE_ANSWER_NS > REWIRE_WORK_NS);
const _: () = assert!(DETACH_PATIENCE_NS > REWIRE_ANSWER_NS);

/// What a request is to the pool, for what is done with it when the driver
/// goes in the middle of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Changes nothing in the pool: it is run again, once, on the pool as it
    /// is found.
    Read,
    /// `COMMIT`: the pool says whether it landed.
    Commit,
    /// Anything else: it may have changed the pool, and its answer cannot be
    /// made again from what is left. `FAILED`, as when a pool fails today:
    /// the outcome is unknown, and it is never run again.
    Other,
}

/// The class of the request `label` (with or without [`DURABLE`]).
pub const fn class(label: u32) -> Class {
    match label & OP_MASK {
        op::INFO | op::VOLUME | op::PARTS | op::UNREAD | op::LOOKUP | op::LIST | op::LIST_STAT | op::STAT | op::READ | op::OPEN_AT | op::VERSIONS | op::AT_TIME | op::COMMITS | op::PAST | op::GONE | op::WRITER | op::SYNC
        | op::MAP_VERSION => Class::Read,
        op::COMMIT => Class::Commit,
        _ => Class::Other,
    }
}

/// What to answer a request that the driver's end interrupted, once the pool
/// is open again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Run it again (a read, the first time; a request that never began).
    Rerun,
    /// It landed: `OK`, with the commit's number and, if durable, its id.
    Landed,
    /// It did not land and never will: `ABORTED` (the transaction went with
    /// the reopen).
    Aborted,
    /// Unknown: `FAILED`.
    Failed,
    /// The pool is not where the request left it (older than it began, or
    /// not one of the numbers the request could have made): `FAILED`, and
    /// the program says so loudly (an acknowledged checkpoint was lost, or
    /// the pool was opened at an older root).
    Inconsistent,
}

/// What is known when a request is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The pool's last checkpoint when the request began.
    pub before: u64,
    /// What the reopened pool holds.
    pub after: u64,
    /// The checkpoint the request's own commit was making when the driver
    /// went (`Fs::commit_target`): not `before + 1` if the commit first made
    /// a checkpoint to make space. `None`: it never began its own.
    pub target: Option<u64>,
    /// The new device was flushed before the pool was read from it. A pool
    /// read from a drive's volatile cache, that nothing flushed, may hold a
    /// root that a power cut takes away: nothing is then `Landed`.
    pub flushed: bool,
}

/// How a request that was running when the driver went is answered.
/// `attempts` is how many times it has already been run and interrupted
/// (a read that meets the loss again is not run a third time: a request
/// that ends the driver is not run again and again).
pub const fn resolve(label: u32, attempts: u8, facts: Facts) -> Resolution {
    let Facts { before, after, target, flushed } = facts;
    match class(label) {
        Class::Read => {
            if attempts == 0 {
                Resolution::Rerun
            } else {
                Resolution::Failed
            }
        }
        Class::Commit => {
            if after < before {
                // Not a pool the request began on: a checkpoint that was
                // answered is not there, or an older root was opened.
                return Resolution::Inconsistent;
            }
            if label & DURABLE != 0 {
                // A durable commit is one checkpoint of its own, there or not.
                match target {
                    // Its own checkpoint never began; the transaction was
                    // only in memory, whatever made space before it.
                    None => Resolution::Aborted,
                    Some(own) if after.saturating_add(1) == own => Resolution::Aborted,
                    Some(own) if after == own => {
                        if flushed {
                            Resolution::Landed
                        } else {
                            Resolution::Failed
                        }
                    }
                    Some(_) => Resolution::Inconsistent,
                }
            } else if after == before {
                // Nothing of a non-durable commit reaches the device by itself.
                Resolution::Aborted
            } else {
                Resolution::Failed
            }
        }
        Class::Other => Resolution::Failed,
    }
}

/// Who a call is from, as far as the service can tell from the badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The one capability only the root task holds.
    Supervisor,
    /// A grant's capability: it can open a session and nothing else.
    Grant,
    /// A session's capability, with its place.
    Session(usize),
}

/// What to do with a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// As always.
    Serve,
    /// Keep the call and its reply object; answer it after the pool is open
    /// again.
    Park,
    /// Answer `FULL` at once: nothing was done (an `OPEN` while detached; a
    /// second call of a session that has one parked).
    Full,
    /// `REWIRE`.
    Rewire,
    /// Answer `UNSUPPORTED`: the supervisor's badge makes no other call, and
    /// nobody else makes this one.
    Refuse,
}

/// A parked call with what the program keeps for it.
#[derive(Debug)]
pub struct Parked<T> {
    /// The session's place.
    pub slot: usize,
    /// What the program keeps (the reply object, the request).
    pub what: T,
}

/// Attached or detached, and the calls waiting.
#[derive(Debug)]
pub struct Attachment<T> {
    /// When the loss was seen, if detached.
    since: Option<u64>,
    parked: VecDeque<Parked<T>>,
}

impl<T> Default for Attachment<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Attachment<T> {
    /// Attached, nothing waiting.
    pub const fn new() -> Self {
        Self { since: None, parked: VecDeque::new() }
    }

    /// Whether the driver is lost.
    pub fn detached(&self) -> bool {
        self.since.is_some()
    }

    /// How many calls wait.
    pub fn parked(&self) -> usize {
        self.parked.len()
    }

    /// The driver was lost at `now`. A second loss while detached keeps the
    /// first time: the wait is for the root task, which was already told.
    pub fn lost(&mut self, now: u64) {
        self.since.get_or_insert(now);
    }

    /// Whether the wait for the root task has run out at `now`.
    pub fn expired(&self, now: u64) -> bool {
        self.since.is_some_and(|since| now.saturating_sub(since) >= DETACH_PATIENCE_NS)
    }

    /// The time `receive` should give up at, when detached.
    pub fn deadline(&self) -> Option<u64> {
        self.since.map(|since| since.saturating_add(DETACH_PATIENCE_NS))
    }

    /// What to do with a call. `rewiring`: the call is `REWIRE`. `opening`:
    /// it is `OPEN`.
    pub fn call(&self, caller: Caller, rewiring: bool) -> Verdict {
        match caller {
            Caller::Supervisor if rewiring => Verdict::Rewire,
            Caller::Supervisor => Verdict::Refuse,
            // Only the supervisor's badge makes this call.
            Caller::Session(_) | Caller::Grant if rewiring => Verdict::Refuse,
            Caller::Grant if self.detached() => Verdict::Full,
            Caller::Grant => Verdict::Serve,
            Caller::Session(slot) => {
                if !self.detached() {
                    Verdict::Serve
                } else if self.parked.iter().any(|p| p.slot == slot) || self.parked.len() >= PARK_MAX {
                    Verdict::Full
                } else {
                    Verdict::Park
                }
            }
        }
    }

    /// Keeps a call that came after the loss (a [`Verdict::Park`]), behind
    /// those already waiting.
    pub fn park(&mut self, slot: usize, what: T) {
        self.parked.push_back(Parked { slot, what });
    }

    /// Keeps the request that was running when the driver went, **ahead** of
    /// those that came after it: it answers first.
    pub fn park_interrupted(&mut self, slot: usize, what: T) {
        self.parked.push_front(Parked { slot, what });
    }

    /// The pool is open on the new driver: attached again. The waiting calls
    /// are taken with [`Attachment::next`], in the order they were kept.
    pub fn rewired(&mut self) {
        self.since = None;
    }

    /// The next waiting call, if attached. When detached (again) nothing
    /// comes out: they wait for the next rewire.
    pub fn next(&mut self) -> Option<Parked<T>> {
        if self.detached() { None } else { self.parked.pop_front() }
    }

    /// Takes a waiting call back, at the front: its run met the loss again.
    pub fn put_back(&mut self, parked: Parked<T>) {
        self.parked.push_front(parked);
    }

    /// Everything that waits, for the program to answer when it gives up.
    pub fn drain(&mut self) -> impl Iterator<Item = Parked<T>> + '_ {
        self.parked.drain(..)
    }
}

/// Whether the new range may replace the pool's device: the same partition
/// (`blocks` and `start` of the old and the new range), and a pool that was
/// read-only (`was_read_only`) does not become writable again (a driver that
/// took writes before and refuses them now is followed; the reverse is not:
/// the supervisor's latch is sticky and the service honours it too).
/// `now_read_only` is what the flag, the range and the driver's `INFO` say
/// together. The range's `origin` is not compared: a driver instance makes its
/// root range afresh, and the origin of a root is its own id.
pub const fn may_rewire(old_blocks: u64, new_blocks: u64, old_start: u64, new_start: u64, was_read_only: bool, now_read_only: bool) -> bool {
    old_blocks == new_blocks && old_start == new_start && new_blocks != 0 && (now_read_only || !was_read_only)
}

/// The generation of instance `instance` of the service while its pool was never
/// opened again, after a failure or on a new driver. A `SYNC` that names it is `LOST`
/// from the first time on that something accepted may have been dropped, where one
/// that names none answers for the pool as it is now.
pub const fn first_generation(instance: u32) -> u64 {
    (instance as u64) << crate::proto::GENERATION_SHIFT | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes() {
        assert_eq!(class(op::READ), Class::Read);
        assert_eq!(class(op::LOOKUP), Class::Read);
        assert_eq!(class(op::LIST_STAT), Class::Read);
        assert_eq!(class(op::SYNC | DURABLE), Class::Read);
        assert_eq!(class(op::COMMIT | DURABLE), Class::Commit);
        for op in [op::WRITE, op::CREATE, op::REMOVE, op::RENAME, op::APPEND, op::TRUNCATE, op::BEGIN, op::ABORT, op::RETAIN, op::WRITE_BACK] {
            assert_eq!(class(op), Class::Other, "{op}");
        }
    }

    const fn facts(before: u64, after: u64, target: Option<u64>) -> Facts {
        Facts { before, after, target, flushed: true }
    }

    #[test]
    fn a_read_is_run_once_more_and_then_failed() {
        assert_eq!(resolve(op::READ, 0, facts(5, 5, None)), Resolution::Rerun);
        assert_eq!(resolve(op::READ, 1, facts(5, 5, None)), Resolution::Failed);
    }

    #[test]
    fn a_durable_commit_is_what_the_pool_says_of_its_own_checkpoint() {
        let l = op::COMMIT | DURABLE;
        // No space to make: its checkpoint is the next.
        assert_eq!(resolve(l, 0, facts(5, 6, Some(6))), Resolution::Landed);
        assert_eq!(resolve(l, 0, facts(5, 5, Some(6))), Resolution::Aborted);
        assert_eq!(resolve(l, 0, facts(5, 7, Some(6))), Resolution::Inconsistent);
        // It never got to its own.
        assert_eq!(resolve(l, 0, facts(5, 5, None)), Resolution::Aborted);
    }

    #[test]
    fn a_checkpoint_that_made_space_is_not_the_commit() {
        let l = op::COMMIT | DURABLE;
        // The commit made one checkpoint to reclaim (6) and was making its own (7).
        assert_eq!(resolve(l, 0, facts(5, 6, Some(7))), Resolution::Aborted, "only the reclaim landed");
        assert_eq!(resolve(l, 0, facts(5, 7, Some(7))), Resolution::Landed);
        // The reclaim's checkpoint was the one in flight: its own never began.
        assert_eq!(resolve(l, 0, facts(5, 6, None)), Resolution::Aborted);
    }

    #[test]
    fn a_pool_older_than_the_request_is_inconsistent_not_aborted() {
        for label in [op::COMMIT | DURABLE, op::COMMIT] {
            for target in [None, Some(6), Some(7)] {
                assert_eq!(resolve(label, 0, facts(5, 4, target)), Resolution::Inconsistent);
            }
        }
    }

    #[test]
    fn a_pool_read_from_an_unflushed_cache_is_never_landed() {
        let l = op::COMMIT | DURABLE;
        let unflushed = Facts { before: 5, after: 6, target: Some(6), flushed: false };
        assert_eq!(resolve(l, 0, unflushed), Resolution::Failed);
        // What did not land did not, flushed or not.
        assert_eq!(resolve(l, 0, Facts { after: 5, ..unflushed }), Resolution::Aborted);
    }

    #[test]
    fn a_commit_that_is_not_durable_never_says_ok() {
        for after in 0..10 {
            assert_ne!(resolve(op::COMMIT, 0, facts(5, after, None)), Resolution::Landed);
        }
        assert_eq!(resolve(op::COMMIT, 0, facts(5, 5, None)), Resolution::Aborted);
        assert_eq!(resolve(op::COMMIT, 0, facts(5, 6, None)), Resolution::Failed);
    }

    #[test]
    fn nothing_else_is_ever_answered_ok() {
        for label in 0..64u32 {
            for durable in [0, DURABLE] {
                for after in 0..10 {
                    let r = resolve(label | durable, 0, facts(5, after, Some(6)));
                    if class(label) == Class::Other {
                        assert_eq!(r, Resolution::Failed);
                    }
                    if class(label) != Class::Commit {
                        assert_ne!(r, Resolution::Landed);
                    }
                }
            }
        }
    }

    #[test]
    fn only_the_supervisor_rewires() {
        let a: Attachment<u8> = Attachment::new();
        assert_eq!(a.call(Caller::Supervisor, true), Verdict::Rewire);
        assert_eq!(a.call(Caller::Supervisor, false), Verdict::Refuse);
        assert_eq!(a.call(Caller::Grant, true), Verdict::Refuse);
        assert_eq!(a.call(Caller::Session(3), true), Verdict::Refuse);
    }

    #[test]
    fn calls_wait_while_detached_one_per_session() {
        let mut a: Attachment<u8> = Attachment::new();
        assert_eq!(a.call(Caller::Session(1), false), Verdict::Serve);
        a.lost(10);
        assert!(a.detached());
        assert_eq!(a.call(Caller::Grant, false), Verdict::Full);
        assert_eq!(a.call(Caller::Session(1), false), Verdict::Park);
        a.park(1, 7);
        assert_eq!(a.call(Caller::Session(1), false), Verdict::Full);
        assert_eq!(a.call(Caller::Session(2), false), Verdict::Park);
        // The supervisor still gets through.
        assert_eq!(a.call(Caller::Supervisor, true), Verdict::Rewire);
    }

    #[test]
    fn the_interrupted_request_answers_first_then_the_others_in_arrival_order() {
        let mut a: Attachment<u8> = Attachment::new();
        a.lost(1);
        a.park(4, 40);
        a.park(2, 20);
        a.park_interrupted(7, 70);
        assert_eq!(a.next().map(|p| p.what), None, "nothing while detached");
        a.rewired();
        let order: alloc::vec::Vec<u8> = core::iter::from_fn(|| a.next().map(|p| p.what)).collect();
        assert_eq!(order, [70, 40, 20]);
    }

    #[test]
    fn a_second_loss_stops_the_draining_and_keeps_the_rest_in_order() {
        let mut a: Attachment<u8> = Attachment::new();
        a.lost(1);
        for (s, w) in [(0, 0u8), (1, 1), (2, 2)] {
            a.park(s, w);
        }
        a.rewired();
        let first = a.next().unwrap();
        assert_eq!(first.what, 0);
        // Its run met the loss again.
        a.lost(5);
        a.put_back(first);
        assert!(a.next().is_none());
        a.rewired();
        let order: alloc::vec::Vec<u8> = core::iter::from_fn(|| a.next().map(|p| p.what)).collect();
        assert_eq!(order, [0, 1, 2]);
    }

    #[test]
    fn parking_is_bounded() {
        let mut a: Attachment<u8> = Attachment::new();
        a.lost(0);
        for slot in 0..PARK_MAX {
            assert_eq!(a.call(Caller::Session(slot), false), Verdict::Park);
            a.park(slot, 0);
        }
        // Every session has one: any further call is a second of some session.
        for slot in 0..PARK_MAX {
            assert_eq!(a.call(Caller::Session(slot), false), Verdict::Full);
        }
    }

    #[test]
    fn the_wait_ends() {
        let mut a: Attachment<u8> = Attachment::new();
        assert!(!a.expired(u64::MAX));
        a.lost(100);
        a.lost(900);
        assert!(!a.expired(100 + DETACH_PATIENCE_NS - 1));
        assert!(a.expired(100 + DETACH_PATIENCE_NS));
        assert_eq!(a.deadline(), Some(100 + DETACH_PATIENCE_NS));
        a.rewired();
        assert!(!a.expired(u64::MAX));
    }

    #[test]
    fn a_pool_is_not_made_writable_again() {
        assert!(may_rewire(100, 100, 7, 7, false, false));
        assert!(may_rewire(100, 100, 7, 7, false, true), "read-only after writable: followed");
        assert!(may_rewire(100, 100, 7, 7, true, true));
        assert!(!may_rewire(100, 100, 7, 7, true, false), "writable after read-only: refused");
        assert!(!may_rewire(100, 101, 7, 7, false, false), "another extent");
        assert!(!may_rewire(100, 100, 7, 8, false, false), "another start");
        assert!(!may_rewire(0, 0, 0, 0, false, false));
    }

    #[test]
    fn the_waits_are_ordered() {
        // The root task hears the service's answer, and the service outwaits
        // the root task's whole restart of a driver.
        assert!(REWIRE_ANSWER_NS > REWIRE_WORK_NS);
        assert!(DETACH_PATIENCE_NS > REWIRE_ANSWER_NS);
    }
}
