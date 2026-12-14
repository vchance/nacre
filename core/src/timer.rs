//! Deadlines: what each core must wake for, and when. A thread that blocks
//! with a deadline leaves an entry on the queue of the core it blocked on, and
//! that core's timer fires at the earliest one.
//!
//! Entries are never taken back. A thread woken before its deadline leaves its
//! entry where it is, and when the entry comes due the scheduler finds the
//! wait it stood for already over (see the epoch in `ipc`) and does nothing.
//! That makes a wake-up on one core and a deadline on another need no
//! coordination beyond the scheduler's own, and costs at worst a timer
//! interrupt that finds nothing to do.
//!
//! An entry names its thread by slot, epoch and generation. The epoch is what
//! decides: epochs are never reset when a slot is reused, so an entry of an
//! earlier thread never matches a wait of a later one. The generation is
//! carried as well so that the entry stands on its own, and `timeout` need
//! not rely on that. An entry of a thread that has ended may sit in a queue
//! until it comes due; a new thread in its slot replaces it, being one entry
//! per slot.
//!
//! Nothing here allocates. A queue holds at most one entry per thread: a thread
//! that blocks again on a core which still holds an entry of its earlier wait
//! replaces it, since that wait is over. So a queue of `N` entries suffices
//! for `N` threads.
#![forbid(unsafe_code)]

use crate::scheduler::ThreadId;
use crate::sync::{SpinLock, rank};
use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Acquire, Release};

/// "Wait for ever": the deadline that never comes.
pub const NEVER: u64 = u64::MAX;

/// `value * numerator / denominator`, rounded down, without a wider type and
/// without overflow so long as the numerator and the denominator are below
/// 2^32, as a clock's frequency and a billion are: converts between ticks and
/// nanoseconds. Saturates if the answer does not fit.
pub fn scale(value: u64, numerator: u64, denominator: u64) -> u64 {
    debug_assert!(numerator < 1 << 32 && denominator < 1 << 32 && denominator > 0);
    let whole = (value / denominator).saturating_mul(numerator);
    whole.saturating_add(value % denominator * numerator / denominator)
}

/// A wait that ends at `deadline` if nothing ends it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// When, in nanoseconds on the monotonic clock.
    pub deadline: u64,
    pub thread: usize,
    /// Which use of the thread's slot it is (see `ThreadId`).
    pub generation: u64,
    /// The epoch of the wait, which says which one this is.
    pub epoch: u64,
}

impl Entry {
    /// The thread the entry is for, as `Scheduler::timeout` takes it.
    pub fn id(&self) -> ThreadId {
        ThreadId {
            slot: self.thread,
            generation: self.generation,
        }
    }
}

/// One core's entries, earliest first; entries with equal deadlines in the
/// order they came.
pub struct Queue<const N: usize> {
    entries: [Option<Entry>; N],
    length: usize,
}

impl<const N: usize> Default for Queue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Queue<N> {
    pub const fn new() -> Self {
        Queue {
            entries: [None; N],
            length: 0,
        }
    }

    /// Adds `entry`, replacing the thread's earlier one if the queue has one.
    pub fn insert(&mut self, entry: Entry) {
        if let Some(old) = self.position(|e| e.thread == entry.thread) {
            self.remove(old);
        }
        assert!(self.length < N, "more entries than threads");
        let at = self
            .position(|e| e.deadline > entry.deadline)
            .unwrap_or(self.length);
        self.entries.copy_within(at..self.length, at + 1);
        self.entries[at] = Some(entry);
        self.length += 1;
    }

    fn position(&self, wanted: impl Fn(&Entry) -> bool) -> Option<usize> {
        self.entries[..self.length]
            .iter()
            .position(|e| e.as_ref().is_some_and(&wanted))
    }

    fn remove(&mut self, at: usize) -> Entry {
        let entry = self.entries[at].expect("an entry is there");
        self.entries.copy_within(at + 1..self.length, at);
        self.length -= 1;
        self.entries[self.length] = None;
        entry
    }

    /// When the first entry is due.
    pub fn earliest(&self) -> Option<u64> {
        self.entries[0].map(|e| e.deadline)
    }

    /// Takes the first entry if it is due at `now`.
    pub fn pop_due(&mut self, now: u64) -> Option<Entry> {
        let first = self.entries[0]?;
        (first.deadline <= now).then(|| self.remove(0))
    }

    pub fn len(&self) -> usize {
        self.length
    }

    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
}

/// A queue for each of `CORES` cores, each under its own lock, and a note of
/// when each is next due that can be read without it, so that a core going
/// back to a program does not take a lock to learn that nothing is due.
pub struct Timers<const CORES: usize, const N: usize> {
    queues: [SpinLock<Queue<N>>; CORES],
    earliest: [AtomicU64; CORES],
}

impl<const CORES: usize, const N: usize> Timers<CORES, N> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Timers {
            queues: [const { SpinLock::new(Queue::new()) }; CORES],
            earliest: [const { AtomicU64::new(NEVER) }; CORES],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Timers {
            queues: core::array::from_fn(|_| SpinLock::new(Queue::new())),
            earliest: core::array::from_fn(|_| AtomicU64::new(NEVER)),
        }
    }

    /// Adds a deadline to `core`'s queue. The caller is that core, which is
    /// where the thread blocks.
    pub fn insert(&self, core: usize, entry: Entry) {
        let mut queue = self.queues[core].lock_rank(rank::TIMER | core as u32);
        queue.insert(entry);
        self.earliest[core].store(queue.earliest().unwrap_or(NEVER), Release);
    }

    /// When `core` is next due, as of some moment just now: a deadline
    /// inserted by another core meanwhile may be missed, which is why only the
    /// core itself inserts, before it goes back to a program or sleeps.
    pub fn earliest(&self, core: usize) -> Option<u64> {
        match self.earliest[core].load(Acquire) {
            NEVER => None,
            deadline => Some(deadline),
        }
    }

    /// Takes the first entry of `core`'s queue if it is due at `now`. The
    /// lock is let go before the caller wakes anyone.
    pub fn pop_due(&self, core: usize, now: u64) -> Option<Entry> {
        if self.earliest(core).is_none_or(|due| due > now) {
            return None;
        }
        let mut queue = self.queues[core].lock_rank(rank::TIMER | core as u32);
        let entry = queue.pop_due(now);
        self.earliest[core].store(queue.earliest().unwrap_or(NEVER), Release);
        entry
    }
}
