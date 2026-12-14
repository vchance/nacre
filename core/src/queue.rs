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

/// A ring of at most `N` entries, highest priority first and in the order
/// they came within one. Priority 0 is best-effort: an entry with it goes to
/// the back.
pub struct Queue<T, const N: usize> {
    entries: [Option<(u16, T)>; N],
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
        self.push_at(0, run);
    }

    /// Puts `run` behind every entry of `priority` or higher. At most `N`
    /// steps; none for priority 0.
    pub fn push_at(&mut self, priority: u16, run: T) {
        // Each thread is in at most one queue, and the owner of the queues
        // makes room for what is left of one that has ended.
        assert!(self.length < N, "queue full");
        let mut at = self.length;
        while at > 0 && self.priority_at(at - 1) < priority {
            let from = (self.head + at - 1) % N;
            self.entries[(self.head + at) % N] = self.entries[from].take();
            at -= 1;
        }
        self.entries[(self.head + at) % N] = Some((priority, run));
        self.length += 1;
    }

    fn priority_at(&self, at: usize) -> u16 {
        self.entries[(self.head + at) % N].as_ref().map_or(0, |entry| entry.0)
    }

    /// The priority of the first entry; 0 if there is none.
    pub fn highest(&self) -> u16 {
        if self.length == 0 { 0 } else { self.priority_at(0) }
    }

    /// Whether there is an entry any core may take: best-effort ones are at
    /// the back.
    pub fn has_best_effort(&self) -> bool {
        self.length > 0 && self.priority_at(self.length - 1) == 0
    }

    pub fn pop(&mut self) -> Option<T> {
        self.pop_at().map(|(_, run)| run)
    }

    /// As `pop`, with the entry's priority.
    pub fn pop_at(&mut self) -> Option<(u16, T)> {
        if self.length == 0 {
            return None;
        }
        let entry = self.entries[self.head].take();
        self.head = (self.head + 1) % N;
        self.length -= 1;
        entry
    }

    /// Takes out the first entry `wanted` is true of, keeping the order of the
    /// others.
    pub fn remove_where(&mut self, wanted: impl Fn(&T) -> bool) -> Option<T> {
        self.remove_entry(|_, run| wanted(run))
    }

    /// Takes out the first best-effort entry, which is all another core may
    /// take.
    fn pop_best_effort(&mut self) -> Option<T> {
        self.remove_entry(|priority, _| priority == 0)
    }

    fn remove_entry(&mut self, wanted: impl Fn(u16, &T) -> bool) -> Option<T> {
        let mut found = None;
        for _ in 0..self.length {
            let entry = self.entries[self.head].take();
            self.head = (self.head + 1) % N;
            self.length -= 1;
            match entry {
                Some((priority, run)) if found.is_none() && wanted(priority, &run) => {
                    found = Some(run);
                }
                // Back in the order they were in.
                Some(entry) => {
                    self.entries[(self.head + self.length) % N] = Some(entry);
                    self.length += 1;
                }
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
///
/// Priorities (`docs/realtime.md`): each core records the priority of what it
/// runs, written under its queue's lock by `next` and `set_running`. A push of
/// a higher priority reads it under the same lock and interrupts the core, so
/// either the core's look at its queue finds the entry or the push sees what
/// the core went on to run.
pub struct RunQueues<T, const CORES: usize, const N: usize> {
    queues: [SpinLock<Queue<T, N>>; CORES],
    running: [AtomicUsize; CORES],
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
            running: [const { AtomicUsize::new(0) }; CORES],
            busy: AtomicUsize::new(0),
            idle: AtomicU64::new(0),
            kick,
        }
    }

    #[cfg(loom)]
    pub fn new(kick: fn(usize)) -> Self {
        RunQueues {
            queues: core::array::from_fn(|_| SpinLock::new(Queue::new())),
            running: core::array::from_fn(|_| AtomicUsize::new(0)),
            busy: AtomicUsize::new(0),
            idle: AtomicU64::new(0),
            kick,
        }
    }

    fn lock(&self, core: usize) -> crate::sync::Guard<'_, Queue<T, N>> {
        self.queues[core].lock_rank(rank::RUNQUEUE | core as u32)
    }

    /// Queues work on `core`, and wakes an idle core to take it, `core` itself
    /// if it sleeps, as it has the work's cache.
    pub fn push(&self, core: usize, run: T) {
        self.push_at(core, 0, run);
    }

    /// `push` with a priority. Work with one is only `core`'s to run: `core`
    /// is interrupted if it runs something lower, idle or not, and no other
    /// core is woken.
    pub fn push_at(&self, core: usize, priority: u16, run: T) {
        let higher = {
            let mut queue = self.lock(core);
            queue.push_at(priority, run);
            usize::from(priority) > self.running[core].load(SeqCst)
        };
        if priority == 0 {
            atomic::fence(SeqCst);
            self.wake_one(core);
        } else if higher {
            self.idle.fetch_and(!(1 << core), SeqCst);
            (self.kick)(core);
        }
    }

    /// The core now runs work of `priority`, which it did not get from its
    /// queue. True if something queued is higher, so it should be preempted.
    pub fn set_running(&self, core: usize, priority: u16) -> bool {
        let queue = self.lock(core);
        self.running[core].store(usize::from(priority), SeqCst);
        queue.highest() > priority
    }

    /// The priority `core` last said it runs.
    pub fn running(&self, core: usize) -> u16 {
        self.running[core].load(SeqCst) as u16
    }

    /// Whether something queued on `core` is higher than what it runs.
    pub fn preempts(&self, core: usize) -> bool {
        let queue = self.lock(core);
        usize::from(queue.highest()) > self.running[core].load(SeqCst)
    }

    /// Whether an interrupt that is not the end of a slice should make `core`
    /// look at its queue again: anything queued, for best-effort work, and
    /// otherwise something higher than what runs.
    pub fn waiting_above(&self, core: usize) -> bool {
        let queue = self.lock(core);
        match self.running[core].load(SeqCst) {
            0 => !queue.is_empty(),
            running => usize::from(queue.highest()) > running,
        }
    }

    /// A core that held work puts it back and takes the next piece, as a
    /// preempted program does, which is `push`, `next` and `done` but for
    /// when it wakes another core: only if work is left for one. A lone
    /// program thus stays on its core instead of being stolen by a core the
    /// push woke, and `done` does not mistake the moment for the end.
    pub fn requeue(&self, core: usize, run: T) -> Option<T> {
        self.requeue_at(core, 0, run)
    }

    /// `requeue` with the work's priority.
    pub fn requeue_at(&self, core: usize, priority: u16, run: T) -> Option<T> {
        self.lock(core).push_at(priority, run);
        let next = self.next(core);
        self.done();
        if self.lock(core).has_best_effort() {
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

    /// Work from this core's queue, or else best-effort work stolen from
    /// another's, and records its priority as what the core runs. Counts the
    /// core as busy before the queue lock is let go, so that `quiescent` never
    /// sees the work in neither place.
    pub fn next(&self, core: usize) -> Option<T> {
        {
            let mut queue = self.lock(core);
            if let Some((priority, run)) = queue.pop_at() {
                self.running[core].store(usize::from(priority), SeqCst);
                self.busy.fetch_add(1, SeqCst);
                return Some(run);
            }
            // Before the lock is let go: a later push to this core sees it.
            self.running[core].store(0, SeqCst);
        }
        (1..CORES).map(|k| (core + k) % CORES).find_map(|q| {
            let mut queue = self.lock(q);
            let run = queue.pop_best_effort()?;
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
