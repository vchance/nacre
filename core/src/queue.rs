//! Per-core queues of runnable work, with stealing. Each core has its own queue
//! and its own lock, so preempting a thread touches only its core's queue, and
//! an idle core takes work from the others.
//!
//! Generic over what is queued, so the scheduler's choices can be tested without
//! a machine. Lock order, which the scheduler relies on: every other lock (see
//! `sync::rank`), then queue locks in core order. Nothing here holds two queue locks except
//! `quiescent`, which takes all of them in that order.

use crate::cores::{CoreSet, words};
use crate::sync::{Guard, SpinLock, rank};
use crate::sync::atomic::Ordering::{Acquire, Release, SeqCst};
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
    pub fn remove_where(&mut self, mut wanted: impl FnMut(&T) -> bool) -> Option<T> {
        self.remove_entry(|_, run| wanted(run))
    }

    /// Takes out the first best-effort entry, which is all another core may
    /// take.
    fn pop_best_effort(&mut self) -> Option<T> {
        self.remove_entry(|priority, _| priority == 0)
    }

    fn remove_entry(&mut self, mut wanted: impl FnMut(u16, &T) -> bool) -> Option<T> {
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
pub struct RunQueues<'a, T, const N: usize> {
    cores: &'a [CoreQueue<T, N>],
    busy: AtomicUsize,
    idle: CoreSet<'a>,
    /// Wakes the core it is given: an interrupt that ends its sleep.
    kick: fn(usize),
    /// Whether two entries are of the same thing, and which to keep.
    same: fn(&T, &T) -> Both<()>,
}

/// What `same` says of an entry already queued and one being pushed.
pub enum Both<K> {
    /// They are of different things: both stay.
    Stay,
    /// They are of one thing, and the one queued is out of date.
    Drop(K),
    /// They are of one thing, and the one being pushed is out of date.
    Refuse,
}

/// A core's queue, and what of it others read without its lock. A cache line
/// of its own, at least.
#[repr(align(64))]
pub struct CoreQueue<T, const N: usize> {
    queue: SpinLock<Queue<T, N>>,
    running: AtomicUsize,
    /// How many entries it holds, so that a core looking for work to steal
    /// does not take the lock of every queue that has none.
    queued: AtomicUsize,
    /// How many entries were ever put in it, which `quiescent` compares.
    pushes: AtomicU64,
}

impl<T, const N: usize> CoreQueue<T, N> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        CoreQueue {
            queue: SpinLock::new(Queue::new()),
            running: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            pushes: AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        CoreQueue {
            queue: SpinLock::new(Queue::new()),
            running: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            pushes: AtomicU64::new(0),
        }
    }
}

impl<T, const N: usize> Default for CoreQueue<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// How many words `RunQueues::new` needs for the set of idle cores.
pub const fn idle_words(cores: usize) -> usize {
    words(cores)
}

fn distinct<T>(_: &T, _: &T) -> Both<()> {
    Both::Stay
}

impl<'a, T, const N: usize> RunQueues<'a, T, N> {
    /// `cores` has one element a core, and `idle` `idle_words` words, all
    /// zero.
    #[cfg(not(loom))]
    pub const fn new(
        cores: &'a [CoreQueue<T, N>],
        idle: &'a [AtomicU64],
        kick: fn(usize),
    ) -> Self {
        assert!(idle.len() == words(cores.len()), "the wrong number of words");
        RunQueues {
            cores,
            busy: AtomicUsize::new(0),
            idle: CoreSet(idle),
            kick,
            same: distinct::<T>,
        }
    }

    /// Under loom the atomics are built at run time.
    #[cfg(loom)]
    pub fn new(
        cores: &'a [CoreQueue<T, N>],
        idle: &'a [AtomicU64],
        kick: fn(usize),
    ) -> Self {
        assert!(idle.len() == words(cores.len()), "the wrong number of words");
        RunQueues {
            cores,
            busy: AtomicUsize::new(0),
            idle: CoreSet(idle),
            kick,
            same: distinct::<T>,
        }
    }

    /// With `same` saying which entries are of one thing, of which a queue then
    /// holds one: a queue of `N` entries is then enough for `N` things,
    /// however many cores push entries that are no longer good.
    pub fn replacing(mut self, same: fn(&T, &T) -> Both<()>) -> Self {
        self.same = same;
        self
    }

    fn lock(&self, core: usize) -> Guard<'_, Queue<T, N>> {
        self.cores[core].queue.lock_rank(rank::RUNQUEUE | core as u32)
    }

    /// Puts an entry in `core`'s queue, whose lock is held.
    fn insert(&self, core: usize, queue: &mut Queue<T, N>, priority: u16, run: T) {
        let mine = &self.cores[core];
        let mut refused = false;
        queue.remove_where(|queued| match (self.same)(queued, &run) {
            Both::Drop(()) => true,
            Both::Refuse => {
                refused = true;
                false
            }
            Both::Stay => false,
        });
        if !refused {
            queue.push_at(priority, run);
        }
        mine.queued.store(queue.len(), Release);
        mine.pushes.store(mine.pushes.load(Acquire) + 1, Release);
    }

    /// Takes from `core`'s queue, whose lock is held, keeping the count.
    fn taken<R>(&self, core: usize, queue: &Queue<T, N>, result: R) -> R {
        self.cores[core].queued.store(queue.len(), Release);
        result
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
            self.insert(core, &mut queue, priority, run);
            usize::from(priority) > self.cores[core].running.load(SeqCst)
        };
        if priority == 0 {
            atomic::fence(SeqCst);
            self.wake_one(core);
        } else if higher {
            self.idle.remove(core);
            (self.kick)(core);
        }
    }

    /// The core now runs work of `priority`, which it did not get from its
    /// queue. True if something queued is higher, so it should be preempted.
    pub fn set_running(&self, core: usize, priority: u16) -> bool {
        let queue = self.lock(core);
        self.cores[core].running.store(usize::from(priority), SeqCst);
        queue.highest() > priority
    }

    /// The priority `core` last said it runs.
    pub fn running(&self, core: usize) -> u16 {
        self.cores[core].running.load(SeqCst) as u16
    }

    /// Whether something queued on `core` is higher than what it runs.
    pub fn preempts(&self, core: usize) -> bool {
        let queue = self.lock(core);
        usize::from(queue.highest()) > self.cores[core].running.load(SeqCst)
    }

    /// Whether an interrupt that is not the end of a slice should make `core`
    /// look at its queue again: anything queued, for best-effort work, and
    /// otherwise something higher than what runs.
    pub fn waiting_above(&self, core: usize) -> bool {
        let queue = self.lock(core);
        match self.cores[core].running.load(SeqCst) {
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
        {
            let mut queue = self.lock(core);
            self.insert(core, &mut queue, priority, run);
        }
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
        (0..self.cores.len()).find_map(|q| {
            if self.cores[q].queued.load(Acquire) == 0 {
                return None;
            }
            let mut queue = self.lock(q);
            let removed = queue.remove_where(&wanted);
            self.taken(q, &queue, removed)
        })
    }

    /// The core is about to look for work one last time and then sleep. Any
    /// work queued, or end reached, after this wakes it.
    pub fn idle_enter(&self, core: usize) {
        self.idle.insert(core);
        atomic::fence(SeqCst);
    }

    /// The core is awake again, whether or not it slept.
    pub fn idle_leave(&self, core: usize) {
        self.idle.remove(core);
    }

    /// Whether `core` sleeps or is about to.
    pub fn is_idle(&self, core: usize) -> bool {
        self.idle.contains(core)
    }

    /// Wakes one idle core, preferring `prefer`; none if none is idle.
    pub fn wake_one(&self, prefer: usize) {
        while let Some(core) = self.idle.first_from(prefer) {
            // Whoever clears the bit wakes the core; the other tries again.
            if self.idle.remove(core) {
                (self.kick)(core);
                return;
            }
        }
    }

    /// Wakes every idle core, as when the last work is gone and they must see it.
    pub fn wake_all(&self) {
        for core in self.idle.drain() {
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
                self.cores[core].running.store(usize::from(priority), SeqCst);
                self.busy.fetch_add(1, SeqCst);
                return self.taken(core, &queue, Some(run));
            }
            // Before the lock is let go: a later push to this core sees it.
            self.cores[core].running.store(0, SeqCst);
        }
        let count = self.cores.len();
        (1..count).map(|k| (core + k) % count).find_map(|q| {
            // A push this core must see, because it went idle before the push
            // looked for idle cores, has stored the count before the fences.
            if self.cores[q].queued.load(Acquire) == 0 {
                return None;
            }
            let mut queue = self.lock(q);
            let run = queue.pop_best_effort()?;
            self.busy.fetch_add(1, SeqCst);
            self.taken(q, &queue, Some(run))
        })
    }

    /// The core is done with work it took: it has queued it again, or it is
    /// gone or waiting. Queue it first, so that it is never in neither place.
    pub fn done(&self) {
        let before = self.busy.fetch_sub(1, SeqCst);
        assert!(before > 0, "done without work taken");
        if before == 1 {
            // Possibly the end: sleepers must check. Not while anything is
            // queued, as whoever takes it comes here again when done: else a
            // lone program that blocks to let its server run would interrupt
            // every sleeping core each time. A push made before the `done`
            // that brought the count to 0 is seen here.
            atomic::fence(SeqCst);
            if self.cores.iter().all(|core| core.queued.load(Acquire) == 0) {
                self.wake_all();
            }
        }
    }

    /// How many cores hold work.
    pub fn busy(&self) -> usize {
        self.busy.load(SeqCst)
    }

    /// How much work is queued, in one queue.
    pub fn queued(&self, core: usize) -> usize {
        self.lock(core).len()
    }

    /// Looks at every queue, one at a time: whether all were empty, and how
    /// many entries they have been given.
    fn look(&self) -> (bool, u64) {
        (0..self.cores.len()).fold((true, 0), |(empty, pushes), q| {
            let queue = self.lock(q);
            let so_far = self.cores[q].pushes.load(Acquire);
            (empty && queue.is_empty(), pushes.wrapping_add(so_far))
        })
    }

    /// True if at one moment no core held work and none was queued. The caller
    /// holds the scheduler's lock and knows that nothing that holds no work
    /// will queue any, which keeps it so.
    ///
    /// The queues are looked at twice. If none was given an entry between its
    /// two looks and each was empty at both, then all were empty at once,
    /// between the last look of the first round and the first of the second,
    /// which is when the cores holding work are counted.
    pub fn quiescent(&self) -> bool {
        if self.busy() != 0 {
            return false;
        }
        let (empty, before) = self.look();
        let idle = self.busy() == 0;
        let (still, after) = self.look();
        empty && idle && still && before == after && self.busy() == 0
    }
}

#[cfg(any(test, feature = "fake"))]
impl<T: 'static, const N: usize> RunQueues<'static, T, N> {
    /// Queues for `cores` cores, in storage that is never given back.
    pub fn leaked(cores: usize, kick: fn(usize)) -> Self {
        let queues = crate::cores::leaked(cores, |_| CoreQueue::new());
        let idle = crate::cores::leaked(idle_words(cores), |_| AtomicU64::new(0));
        RunQueues::new(queues, idle, kick)
    }
}
