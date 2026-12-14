//! Per-core queues of runnable work, with stealing. Each core has its own queue
//! and its own lock, so preempting a thread touches only its core's queue, and
//! an idle core takes work from the others.
//!
//! Generic over what is queued, so the scheduler's choices can be tested without
//! a machine. Lock order, which the scheduler relies on: every other lock (see
//! `sync::rank`), then queue locks in core order. Nothing here holds two queue locks except
//! `quiescent`, which takes all of them in that order.

use crate::sync::{SpinLock, rank};
use crate::sync::atomic::Ordering::SeqCst;
use crate::sync::atomic::{self, AtomicU64, AtomicUsize};

/// A ring of at most `N` entries.
pub struct Queue<T, const N: usize> {
    entries: [Option<T>; N],
    head: usize,
    length: usize,
}

impl<T, const N: usize> Queue<T, N> {
    pub const fn new() -> Self {
        Queue {
            entries: [const { None }; N],
            head: 0,
            length: 0,
        }
    }

    pub fn push(&mut self, run: T) {
        // Each thread is in at most one queue, and the owner of the queues
        // makes room for what is left of one that has ended.
        assert!(self.length < N, "queue full");
        self.entries[(self.head + self.length) % N] = Some(run);
        self.length += 1;
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.length == 0 {
            return None;
        }
        let run = self.entries[self.head].take();
        self.head = (self.head + 1) % N;
        self.length -= 1;
        run
    }

    /// Takes out the first entry `wanted` is true of, keeping the order of the
    /// others.
    pub fn remove_where(&mut self, wanted: impl Fn(&T) -> bool) -> Option<T> {
        let mut found = None;
        for _ in 0..self.length {
            let entry = self.entries[self.head].take();
            self.head = (self.head + 1) % N;
            self.length -= 1;
            match entry {
                Some(entry) if found.is_none() && wanted(&entry) => found = Some(entry),
                Some(entry) => self.push(entry),
                None => {}
            }
        }
        found
    }

    pub fn len(&self) -> usize {
        self.length
    }

    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
}

impl<T, const N: usize> Default for Queue<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// One queue per core, and a count of cores holding work taken from a queue:
/// running it, or handling its system call. Only they can make others
/// runnable, so no work is left once nothing is queued and none is held.
///
/// Cores with nothing to do sleep, and are listed in a mask of idle cores so
/// that whoever makes work or an end visible can wake one. A core announces
/// itself idle first and looks for work after, and a waker publishes the work
/// first and reads the mask after; with a full fence between each pair, at
/// least one of them sees the other, so a sleeper is never left asleep beside
/// work. A waker takes the core's bit out of the mask as it wakes it, so two
/// wakers wake two cores.
pub struct RunQueues<T, const CORES: usize, const N: usize> {
    queues: [SpinLock<Queue<T, N>>; CORES],
    busy: AtomicUsize,
    idle: AtomicU64,
    /// Wakes the core it is given: an interrupt that ends its sleep.
    kick: fn(usize),
}

impl<T, const CORES: usize, const N: usize> RunQueues<T, CORES, N> {
    #[cfg(not(loom))]
    pub const fn new(kick: fn(usize)) -> Self {
        assert!(CORES <= 64, "the idle mask has a bit per core");
        RunQueues {
            queues: [const { SpinLock::new(Queue::new()) }; CORES],
            busy: AtomicUsize::new(0),
            idle: AtomicU64::new(0),
            kick,
        }
    }

    #[cfg(loom)]
    pub fn new(kick: fn(usize)) -> Self {
        RunQueues {
            queues: core::array::from_fn(|_| SpinLock::new(Queue::new())),
            busy: AtomicUsize::new(0),
            idle: AtomicU64::new(0),
            kick,
        }
    }

    /// Queues work on `core`, and wakes an idle core to take it, `core` itself
    /// if it sleeps, as it has the work's cache.
    pub fn push(&self, core: usize, run: T) {
        self.queues[core].lock_rank(rank::RUNQUEUE | core as u32).push(run);
        atomic::fence(SeqCst);
        self.wake_one(core);
    }

    /// A core that held work puts it back and takes the next piece, as a
    /// preempted program does, which is `push`, `next` and `done` but for
    /// when it wakes another core: only if work is left for one. A lone
    /// program thus stays on its core instead of being stolen by a core the
    /// push woke, and `done` does not mistake the moment for the end.
    pub fn requeue(&self, core: usize, run: T) -> Option<T> {
        self.queues[core].lock_rank(rank::RUNQUEUE | core as u32).push(run);
        let next = self.next(core);
        self.done();
        if self.queued(core) > 0 {
            atomic::fence(SeqCst);
            self.wake_one(core);
        }
        next
    }

    /// Takes the first queued entry `wanted` is true of out of whichever queue
    /// holds it. Counts nothing as taken: the entry is dropped, not run.
    pub fn remove_where(&self, wanted: impl Fn(&T) -> bool) -> Option<T> {
        (0..CORES).find_map(|q| {
            self.queues[q]
                .lock_rank(rank::RUNQUEUE | q as u32)
                .remove_where(&wanted)
        })
    }

    /// The core is about to look for work one last time and then sleep. Any
    /// work queued, or end reached, after this wakes it.
    pub fn idle_enter(&self, core: usize) {
        self.idle.fetch_or(1 << core, SeqCst);
        atomic::fence(SeqCst);
    }

    /// The core is awake again, whether or not it slept.
    pub fn idle_leave(&self, core: usize) {
        self.idle.fetch_and(!(1 << core), SeqCst);
    }

    /// The cores that sleep or are about to.
    pub fn idle_mask(&self) -> u64 {
        self.idle.load(SeqCst)
    }

    /// Wakes one idle core, preferring `prefer`; none if none is idle.
    pub fn wake_one(&self, prefer: usize) {
        loop {
            let mask = self.idle.load(SeqCst);
            if mask == 0 {
                return;
            }
            let core = if mask & 1 << prefer != 0 {
                prefer
            } else {
                mask.trailing_zeros() as usize
            };
            // Whoever clears the bit wakes the core; the other tries again.
            if self.idle.fetch_and(!(1 << core), SeqCst) & 1 << core != 0 {
                (self.kick)(core);
                return;
            }
        }
    }

    /// Wakes every idle core, as when the last work is gone and they must see it.
    pub fn wake_all(&self) {
        let mask = self.idle.swap(0, SeqCst);
        for core in (0..CORES).filter(|core| mask & 1 << core != 0) {
            (self.kick)(core);
        }
    }

    /// Work from this core's queue, or else stolen from another's. Counts the
    /// core as busy before the queue lock is let go, so that `quiescent` never
    /// sees the work in neither place.
    pub fn next(&self, core: usize) -> Option<T> {
        (0..CORES).map(|k| (core + k) % CORES).find_map(|q| {
            let mut queue = self.queues[q].lock_rank(rank::RUNQUEUE | q as u32);
            let run = queue.pop()?;
            self.busy.fetch_add(1, SeqCst);
            Some(run)
        })
    }

    /// The core is done with work it took: it has queued it again, or it is
    /// gone or waiting. Queue it first, so that it is never in neither place.
    pub fn done(&self) {
        let before = self.busy.fetch_sub(1, SeqCst);
        assert!(before > 0, "done without work taken");
        if before == 1 {
            // Possibly the end: sleepers must check.
            atomic::fence(SeqCst);
            self.wake_all();
        }
    }

    /// How many cores hold work.
    pub fn busy(&self) -> usize {
        self.busy.load(SeqCst)
    }

    /// How much work is queued, in one queue.
    pub fn queued(&self, core: usize) -> usize {
        self.queues[core].lock_rank(rank::RUNQUEUE | core as u32).len()
    }

    /// True if no core holds work and none is queued. Locks every queue, so
    /// nothing can be queued or taken meanwhile; the caller holds the
    /// scheduler's lock, which keeps it so for as long as it holds that.
    pub fn quiescent(&self) -> bool {
        if self.busy() != 0 {
            return false;
        }
        let queues: [_; CORES] = core::array::from_fn(|q| self.queues[q].lock_rank(rank::RUNQUEUE | q as u32));
        self.busy() == 0 && queues.iter().all(|queue| queue.is_empty())
    }
}
