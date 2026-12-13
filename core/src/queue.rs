//! Per-core queues of runnable work, with stealing. Each core has its own queue
//! and its own lock, so preempting a process touches only its core's queue, and
//! an idle core takes work from the others.
//!
//! Generic over what is queued, so the scheduler's choices can be tested without
//! a machine. Lock order, which the scheduler relies on: its own lock, then
//! queue locks in core order. Nothing here holds two queue locks except
//! `quiescent`, which takes all of them in that order.

use crate::sync::SpinLock;
use crate::sync::atomic::AtomicUsize;
use crate::sync::atomic::Ordering::SeqCst;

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
        // Each process is in at most one queue, so there is always room.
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
pub struct RunQueues<T, const CORES: usize, const N: usize> {
    queues: [SpinLock<Queue<T, N>>; CORES],
    busy: AtomicUsize,
}

impl<T, const CORES: usize, const N: usize> RunQueues<T, CORES, N> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        RunQueues {
            queues: [const { SpinLock::new(Queue::new()) }; CORES],
            busy: AtomicUsize::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        RunQueues {
            queues: core::array::from_fn(|_| SpinLock::new(Queue::new())),
            busy: AtomicUsize::new(0),
        }
    }

    pub fn push(&self, core: usize, run: T) {
        self.queues[core].lock().push(run);
    }

    /// Work from this core's queue, or else stolen from another's. Counts the
    /// core as busy before the queue lock is let go, so that `quiescent` never
    /// sees the work in neither place.
    pub fn next(&self, core: usize) -> Option<T> {
        (0..CORES).map(|k| (core + k) % CORES).find_map(|q| {
            let mut queue = self.queues[q].lock();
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
    }

    /// How many cores hold work.
    pub fn busy(&self) -> usize {
        self.busy.load(SeqCst)
    }

    /// How much work is queued, in one queue.
    pub fn queued(&self, core: usize) -> usize {
        self.queues[core].lock().len()
    }

    /// True if no core holds work and none is queued. Locks every queue, so
    /// nothing can be queued or taken meanwhile; the caller holds the
    /// scheduler's lock, which keeps it so for as long as it holds that.
    pub fn quiescent(&self) -> bool {
        if self.busy() != 0 {
            return false;
        }
        let queues: [_; CORES] = core::array::from_fn(|q| self.queues[q].lock());
        self.busy() == 0 && queues.iter().all(|queue| queue.is_empty())
    }
}

impl<T, const CORES: usize, const N: usize> Default for RunQueues<T, CORES, N> {
    fn default() -> Self {
        Self::new()
    }
}
