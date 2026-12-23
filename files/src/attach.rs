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

/// How long the service waits detached for the root task's `REWIRE` before it
/// gives up and ends (the root task then restarts it as it would have: the
/// cascade). Longer than the root task's whole restart of a driver: a backoff
/// of 10 s, a driver that takes up to `DRIVER_PATIENCE` (120 s) to serve, and
/// its `INFO` and `RANGE` calls (45 s each).
pub const DETACH_PATIENCE_NS: u64 = 300_000_000_000;

/// How long `REWIRE` itself may take in the service: the calls it makes (a new
/// `OPEN`, a `FLUSH`, the reads that open the pool) each give up at this
/// moment at the latest, so the service answers in time to be heard, and the
/// root task's own wait is longer ([`REWIRE_ANSWER_NS`]).
pub const REWIRE_WORK_NS: u64 = 100_000_000_000;

/// How long the root task waits for the answer to `REWIRE`: longer than the
/// work, so a service that gave up says so (`FAILED`) before it is given up on.
pub const REWIRE_ANSWER_NS: u64 = REWIRE_WORK_NS + 20_000_000_000;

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
        op::INFO | op::LOOKUP | op::LIST | op::STAT | op::READ | op::OPEN_AT | op::VERSIONS | op::AT_TIME | op::COMMITS | op::SYNC
        | op::MAP_VERSION => Class::Read,
        op::COMMIT => Class::Commit,
        _ => Class::Other,
    }
}

/// What to answer a request that the driver's end interrupted, once the pool
/// is open again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Run it again (a read, the first time).
    Rerun,
    /// It landed: `OK`, with the commit's number and, if durable, its id.
    Landed,
    /// It did not land and never will: `ABORTED` (the transaction went with
    /// the reopen).
    Aborted,
    /// Unknown: `FAILED`.
    Failed,
}

/// How a request that was running when the driver went is answered.
/// `attempts` is how many times it has already been run and interrupted
/// (a read that meets the loss again is not run a third time: a request
/// that ends the driver is not run again and again). `before` is the pool's
/// last checkpoint when the request began, `after` what the reopened pool
/// holds.
pub const fn resolve(label: u32, attempts: u8, before: u64, after: u64) -> Resolution {
    match class(label) {
        Class::Read => {
            if attempts == 0 {
                Resolution::Rerun
            } else {
                Resolution::Failed
            }
        }
        Class::Commit => {
            if label & DURABLE != 0 {
                // A durable commit is one checkpoint: it is there or it is not.
                if after == before.saturating_add(1) {
                    Resolution::Landed
                } else if after <= before {
                    Resolution::Aborted
                } else {
                    Resolution::Failed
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

/// Whether the new range and the flag the supervisor sent may replace the
/// pool's device: the same partition (`blocks` of the old and the new), and a
/// pool that was read-only (`was_read_only`) does not become writable again
/// (a driver that took writes before and refuses them now is followed; the
/// reverse is not: the supervisor's latch is sticky and the service honours it
/// too). `now_read_only` is what the flag, the range and the driver's `INFO`
/// say together.
pub const fn may_rewire(old_blocks: u64, new_blocks: u64, was_read_only: bool, now_read_only: bool) -> bool {
    old_blocks == new_blocks && new_blocks != 0 && (now_read_only || !was_read_only)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes() {
        assert_eq!(class(op::READ), Class::Read);
        assert_eq!(class(op::LOOKUP), Class::Read);
        assert_eq!(class(op::SYNC | DURABLE), Class::Read);
        assert_eq!(class(op::COMMIT | DURABLE), Class::Commit);
        for op in [op::WRITE, op::CREATE, op::REMOVE, op::RENAME, op::APPEND, op::TRUNCATE, op::BEGIN, op::ABORT, op::RETAIN, op::WRITE_BACK] {
            assert_eq!(class(op), Class::Other, "{op}");
        }
    }

    #[test]
    fn a_read_is_run_once_more_and_then_failed() {
        assert_eq!(resolve(op::READ, 0, 5, 5), Resolution::Rerun);
        assert_eq!(resolve(op::READ, 1, 5, 5), Resolution::Failed);
    }

    #[test]
    fn a_durable_commit_is_what_the_pool_says() {
        let l = op::COMMIT | DURABLE;
        assert_eq!(resolve(l, 0, 5, 6), Resolution::Landed);
        assert_eq!(resolve(l, 0, 5, 5), Resolution::Aborted);
        assert_eq!(resolve(l, 0, 5, 4), Resolution::Aborted);
        assert_eq!(resolve(l, 0, 5, 7), Resolution::Failed);
    }

    #[test]
    fn a_commit_that_is_not_durable_never_says_ok() {
        for after in 0..10 {
            assert_ne!(resolve(op::COMMIT, 0, 5, after), Resolution::Landed);
        }
        assert_eq!(resolve(op::COMMIT, 0, 5, 5), Resolution::Aborted);
        assert_eq!(resolve(op::COMMIT, 0, 5, 6), Resolution::Failed);
    }

    #[test]
    fn nothing_else_is_ever_answered_ok() {
        for label in 0..64u32 {
            for durable in [0, DURABLE] {
                for after in 0..10 {
                    let r = resolve(label | durable, 0, 5, after);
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
        assert!(may_rewire(100, 100, false, false));
        assert!(may_rewire(100, 100, false, true), "read-only after writable: followed");
        assert!(may_rewire(100, 100, true, true));
        assert!(!may_rewire(100, 100, true, false), "writable after read-only: refused");
        assert!(!may_rewire(100, 101, false, false), "another extent");
        assert!(!may_rewire(0, 0, false, false));
    }

    #[test]
    fn the_waits_are_ordered() {
        // The root task hears the service's answer, and the service outwaits
        // the root task's whole restart of a driver.
        assert!(REWIRE_ANSWER_NS > REWIRE_WORK_NS);
        assert!(DETACH_PATIENCE_NS > REWIRE_ANSWER_NS);
    }
}
