//! A fair spin lock: a ticket lock. Cores get the lock in the order they asked
//! for it, so a core cannot be starved by others that keep taking and dropping
//! it (on real hardware the core whose cache holds the word wins a plain
//! test-and-set again and again).
//!
//! Why a ticket lock and not MCS: MCS has each waiter spin on its own node,
//! which saves cache traffic at high core counts, but every acquisition then
//! needs a node whose address stays put while queued, and the kernel holds up
//! to 23 ranked locks at once behind guards that move. A ticket lock is two
//! words in the lock, needs no node, no core number (so it works before the
//! kernel has one) and stays a `const` value. A release costs in proportion to
//! the cores waiting, so with many cores a lock that all of them want, the
//! global lock above all, is where this shows: `metrics` counts its waits, and
//! `docs/locking.md` says what is to be done if they are long. Locks per
//! object, table and queue have few waiters.
//!
//! Interrupts: kernel code runs with interrupts masked, so a core holding or
//! waiting for a lock is never interrupted, and no handler on that core can
//! take a ticket behind its own and wait for itself. A fault handler that runs
//! inside a critical section (a panic) must not take the same lock again: it
//! would wait for ever, as it would for any spin lock.
//!
//! The cost of fairness: the lock passes to the next ticket whether or not
//! that core is running. Under a hypervisor, or an emulator on a loaded host,
//! a preempted waiter therefore stalls every waiter behind it until the host
//! runs it again. A test-and-set lock would let a running core overtake. The
//! kernel's critical sections are short and contention low, and the matrix's
//! IPC round trips are what to watch if that changes.
//!
//! Also where the atomics come from: the standard ones, or loom's model of
//! them when built with `--cfg loom`, so the concurrent pieces can be checked
//! against every interleaving.

use core::ops::{Deref, DerefMut};

#[cfg(not(loom))]
pub use core::sync::atomic;
#[cfg(loom)]
pub use loom::sync::atomic;

use atomic::AtomicU32;
use atomic::Ordering::{Acquire, Relaxed, Release};

#[cfg(not(loom))]
use core::cell::UnsafeCell;
#[cfg(loom)]
use loom::cell::UnsafeCell;

/// Gives a core a moment to let another go ahead. Under loom a spinning thread
/// must yield, or the model never runs the one it waits for.
pub fn spin_hint() {
    #[cfg(loom)]
    loom::thread::yield_now();
    #[cfg(not(loom))]
    core::hint::spin_loop();
}

/// Orders every earlier access before every later one, as the sequentially
/// consistent accesses beside it already do on real hardware. Loom does not
/// model those accesses as sequentially consistent, only its fence, so under
/// loom this is what makes a store-then-load pattern checkable.
pub fn seq_cst_fence() {
    #[cfg(loom)]
    atomic::fence(atomic::Ordering::SeqCst);
}

/// Lock ranks: the one order in which locks may be held together, outermost
/// first. A lock is taken with `lock_rank`, passing its class and, among locks
/// of one class that are held together, its index, which must rise. Host
/// builds (tests, the fake machine, loom) check every acquisition against the
/// locks the thread already holds and panic on a violation, so a test that
/// runs a path checks its order. The kernel's debug builds check too, once the
/// kernel has told `set_core_id` how to find the current core; its release
/// builds do not check.
///
/// The classes, as `docs/ipc.md` section 4.13 gives them:
///
/// 1. `WORLD`: the world lock (`world`), a shared mark or exclusive, taken
///    by everything that is not a plain IPC call.
/// 2. `TABLE`: a domain's capability table, by domain number.
/// - `DOMAIN`: one domain's memory: its address space, regions and region
///   attachments (`memory`); never two at once.
/// - `INTERRUPT`: one interrupt line, by its slot, below the tables and above
///   the objects: taken alone by a delivery and by `INTERRUPT_ACK` (under a
///   table), and before the notification it signals.
/// 3. `OBJECT`: one IPC object (endpoint or notification), then
///    4. `REPLY`: a reply object, the only nesting of two.
/// 5. `LINK`: a thread's wait links; never two at once.
/// - `OVERRUN`: what one scheduling context signals when its thread is out
///   of budget, by thread slot: ranked as an interrupt line, and taken
///   alone, before the notification.
/// - `WAITERS`: the list of threads that wait for one region's pager.
/// 6. `THREAD`: a thread's saved state and wake-up flags.
/// - `ACCOUNT`: one scheduling context's CPU account, by thread slot: taken
///   alone or under the thread's lock, and nothing under it.
/// - `LOAD`: what one core has admitted of CPU time: taken alone.
/// 7. `TIMER`: a core's deadline queue.
/// 8. `RUNQUEUE`: a core's run queue, by core.
/// 9. `CONSOLE`: the kernel's output, one whole `WRITE` or log line a time.
/// - `BUDGET`: one budget's lock, taken under a table or under nothing, and
///   nothing under it (`docs/locking.md` section 5).
pub mod rank {
    pub const WORLD: u32 = 1 << 16;
    pub const TABLE: u32 = 2 << 16;
    /// Above every table's index.
    pub const INTERRUPT: u32 = TABLE | 0x8000;
    /// What a scheduling context signals at an overrun, by thread slot: as an
    /// interrupt line's binding, below every IPC object, and above every
    /// line's index.
    pub const OVERRUN: u32 = TABLE | 0xc000;
    /// A domain's memory (`memory`): after a table, before every IPC object.
    /// It has no index, so no core holds two.
    pub const DOMAIN: u32 = TABLE | 0xe000;
    pub const OBJECT: u32 = 3 << 16;
    /// Notifications' index is offset by this, so that an endpoint and a
    /// notification are never mistaken for each other.
    pub const NOTIFICATION: u32 = 0x8000;
    pub const REPLY: u32 = 4 << 16;
    pub const LINK: u32 = 5 << 16;
    /// One region's list of threads waiting for its pager (`waiters`): after a
    /// link and before the records of the threads on the list. One at a time.
    pub const WAITERS: u32 = LINK | 0x8000;
    pub const THREAD: u32 = 6 << 16;
    /// A scheduling context's account, by thread slot: above every thread's
    /// index, so that it is taken with the thread's lock held and never the
    /// other way round.
    pub const ACCOUNT: u32 = THREAD | 0x8000;
    /// What one core has admitted (`admit::CoreLoad`): taken alone, by a
    /// call that holds the world lock exclusively or by a core that counts
    /// a console write, and nothing under it.
    pub const LOAD: u32 = THREAD | 0xc000;
    pub const TIMER: u32 = 7 << 16;
    pub const RUNQUEUE: u32 = 8 << 16;
    /// What keeps one core's output whole: taken last, and nothing under it.
    pub const CONSOLE: u32 = 9 << 16;
    /// The frames of an `ALLOCATE` in progress, by thread: taken with the
    /// world lock held or with nothing held, and nothing under it.
    pub const PAGES: u32 = 10 << 16;
    /// A budget's lock (`object`): a leaf. It is the highest rank, so nothing
    /// ranked can be taken under it, and it has no index, so no core holds
    /// two.
    pub const BUDGET: u32 = 11 << 16;
}

#[cfg(all(test, not(loom)))]
pub(crate) use held::aside;

#[cfg(any(test, feature = "fake"))]
mod held {
    use std::cell::RefCell;
    use std::vec::Vec;

    // Each lock is also counted, for the tests of what a hold does (`tally`).
    // Under loom, every thread of a model runs on one operating system thread,
    // so what each holds is kept by loom's own notion of a thread.
    #[cfg(not(loom))]
    thread_local! {
        static HELD: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    }
    #[cfg(loom)]
    loom::thread_local! {
        static HELD: RefCell<Vec<u32>> = RefCell::new(Vec::new());
    }

    pub fn acquire(rank: u32) {
        crate::tally::locks(1);
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(&last) = held.iter().max() {
                assert!(
                    rank > last,
                    "lock order violated: taking rank {rank:#x} while holding {last:#x}"
                );
            }
            held.push(rank);
        });
    }

    pub fn release(rank: u32) {
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            let at = held.iter().rposition(|&r| r == rank).expect("held");
            held.remove(at);
        });
    }

    /// Runs `f` as another core would, which holds none of what this one does.
    #[cfg(all(test, not(loom)))]
    pub fn aside(f: impl FnOnce()) {
        let ours = HELD.with(|held| held.take());
        f();
        HELD.with(|held| held.replace(ours));
    }
}

/// Kernel debug builds check ranks too, with a stack of held ranks per core,
/// sized at boot. A core holds locks only with interrupts masked, so only it
/// touches its own stack. The core's number comes from a function the kernel
/// registers with `set_core_id`, with the stacks; until it has, nothing is
/// checked.
#[cfg(all(not(any(test, feature = "fake")), debug_assertions))]
mod held {
    use core::sync::atomic::AtomicU32;
    use core::sync::atomic::AtomicUsize;
    use core::sync::atomic::Ordering::Relaxed;

    use crate::cores::BootCell;

    /// The most locks one core holds at once. The slow path holds the global
    /// lock and every domain's table (`MAX_DOMAINS`, 16), and may then take
    /// an object, a reply object, a link, a thread, a timer queue and a run
    /// queue: 23 in all.
    const DEPTH: usize = 32;

    /// The registered function, as an address; 0 if there is none.
    static CORE_ID: AtomicUsize = AtomicUsize::new(0);
    static STACKS: BootCell<&'static [HeldStack]> = BootCell::new();

    /// The ranks one core holds, and how many.
    #[repr(align(64))]
    pub struct HeldStack {
        ranks: [AtomicU32; DEPTH],
        count: AtomicUsize,
    }

    impl HeldStack {
        pub const fn new() -> Self {
            HeldStack {
                ranks: [const { AtomicU32::new(0) }; DEPTH],
                count: AtomicUsize::new(0),
            }
        }
    }

    impl Default for HeldStack {
        fn default() -> Self {
            Self::new()
        }
    }

    pub fn set_core_id(core_id: fn() -> usize, stacks: &'static [HeldStack]) {
        STACKS.set(stacks);
        CORE_ID.store(core_id as usize, Relaxed);
    }

    fn core() -> Option<usize> {
        match CORE_ID.load(Relaxed) {
            0 => None,
            address => {
                // SAFETY: the address was stored by `set_core_id` from a
                // `fn() -> usize`, and nothing else is ever stored.
                let core_id = unsafe { core::mem::transmute::<usize, fn() -> usize>(address) };
                Some(core_id())
            }
        }
    }

    pub fn acquire(rank: u32) {
        let Some(mine) = mine() else { return };
        let count = mine.count.load(Relaxed);
        let held = &mine.ranks;
        let highest = held[..count].iter().map(|r| r.load(Relaxed)).max();
        if let Some(last) = highest {
            assert!(
                rank > last,
                "lock order violated: taking rank {rank:#x} while holding {last:#x}"
            );
        }
        assert!(count < DEPTH, "too many ranked locks held at once");
        held[count].store(rank, Relaxed);
        mine.count.store(count + 1, Relaxed);
    }

    fn mine() -> Option<&'static HeldStack> {
        let core = core()?;
        Some(&STACKS.get()?[core])
    }

    pub fn release(rank: u32) {
        let Some(mine) = mine() else { return };
        let count = mine.count.load(Relaxed);
        let held = &mine.ranks;
        // A lock taken before the function was registered is not in the stack.
        let Some(at) = (0..count).rev().find(|&i| held[i].load(Relaxed) == rank) else {
            return;
        };
        for i in at..count - 1 {
            held[i].store(held[i + 1].load(Relaxed), Relaxed);
        }
        mine.count.store(count - 1, Relaxed);
    }
}

#[cfg(not(any(test, feature = "fake")))]
pub use held::{HeldStack, set_core_id};

#[cfg(not(any(test, feature = "fake", debug_assertions)))]
mod held {
    /// Release builds do not check, so there is nothing to keep or register.
    pub struct HeldStack;

    impl HeldStack {
        pub const fn new() -> Self {
            HeldStack
        }
    }

    impl Default for HeldStack {
        fn default() -> Self {
            Self::new()
        }
    }

    pub fn set_core_id(_core_id: fn() -> usize, _stacks: &'static [HeldStack]) {}
    #[inline(always)]
    pub fn acquire(_rank: u32) {}
    #[inline(always)]
    pub fn release(_rank: u32) {}
}

/// Builds an array of `$n` locks (or anything else that is constant without
/// loom and built at run time with it) from `$e`.
#[cfg(not(loom))]
macro_rules! array_of {
    ($n:expr, $e:expr) => {
        [const { $e }; $n]
    };
}
#[cfg(loom)]
macro_rules! array_of {
    ($n:expr, $e:expr) => {
        core::array::from_fn::<_, { $n }, _>(|_| $e)
    };
}
pub(crate) use array_of;

/// The rank checker, for a mark that is no `SpinLock` (`world`).
pub(crate) fn acquire_rank(rank: u32) {
    held::acquire(rank);
}

pub(crate) fn release_rank(rank: u32) {
    held::release(rank);
}

/// Under loom, locks made while `blocking_locks` holds are loom's own blocking
/// mutex instead of the ticket lock, for the models that check what is done
/// under the locks, not the lock.
///
/// A ticket lock makes its waiters spin, and every turn of every spin is a
/// point loom interleaves, though it changes nothing; a scheduler model takes
/// dozens of locks. A mutex blocks its waiter instead. It excludes, releases
/// and acquires as the ticket lock does (taking a ticket is relaxed and orders
/// nothing), and lets waiters in in any order, the order asked in among them,
/// so a model sees no fewer behaviours of the code under the lock. That the
/// ticket lock itself excludes, orders its writes and is fair is for the
/// `loom_the_lock_*` models, and the queue models, which keep it.
#[cfg(all(loom, test))]
pub(crate) fn blocking_locks<R>(build: impl FnOnce() -> R) -> R {
    BLOCKING.set(true);
    let built = build();
    BLOCKING.set(false);
    built
}

// Loom's threads all run on the operating system thread of their model, so
// this reaches every lock the model makes and no other test's.
#[cfg(all(loom, test))]
std::thread_local! {
    static BLOCKING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

pub struct SpinLock<T> {
    /// The next ticket to hand out.
    next: AtomicU32,
    /// The ticket that holds the lock; the lock is free when it equals `next`.
    /// Both wrap, which is harmless: at most one ticket per core is out.
    serving: AtomicU32,
    value: UnsafeCell<T>,
    /// Stands in for the ticket lock, if made by `blocking_locks`.
    #[cfg(all(loom, test))]
    blocking: Option<loom::sync::Mutex<()>>,
}

// SAFETY: the lock gives one core at a time access to the value.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    #[cfg(not(loom))]
    pub const fn new(value: T) -> Self {
        SpinLock {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// Not constant: loom's types are built at run time.
    #[cfg(loom)]
    pub fn new(value: T) -> Self {
        SpinLock {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            value: UnsafeCell::new(value),
            #[cfg(test)]
            blocking: BLOCKING.get().then(|| loom::sync::Mutex::new(())),
        }
    }

    pub fn lock(&self) -> Guard<'_, T> {
        self.lock_rank(0)
    }

    /// Takes the lock as one of the ranked kind: see `rank`. A rank of 0 is
    /// not checked.
    pub fn lock_rank(&self, rank: u32) -> Guard<'_, T> {
        if rank != 0 {
            held::acquire(rank);
        }
        #[cfg(all(loom, test))]
        if let Some(mutex) = &self.blocking {
            return Guard {
                lock: self,
                ticket: 0,
                rank,
                blocked: Some(mutex.lock().expect("not poisoned")),
            };
        }
        let ticket = self.join();
        self.enter(ticket, rank)
    }

    /// As `lock_rank` if nobody holds the lock or waits for it; else `None`,
    /// without waiting.
    pub fn try_lock_rank(&self, rank: u32) -> Option<Guard<'_, T>> {
        #[cfg(all(loom, test))]
        if let Some(mutex) = &self.blocking {
            let blocked = mutex.try_lock().ok()?;
            if rank != 0 {
                held::acquire(rank);
            }
            return Some(Guard {
                lock: self,
                ticket: 0,
                rank,
                blocked: Some(blocked),
            });
        }
        // The lock is free if the next ticket is the one being served, and
        // taking that ticket takes it.
        let serving = self.serving.load(Relaxed);
        self.next
            .compare_exchange(serving, serving.wrapping_add(1), Relaxed, Relaxed)
            .ok()?;
        if rank != 0 {
            held::acquire(rank);
        }
        Some(self.enter(serving, rank))
    }

    /// As `lock_rank`, and if the lock was held when asked for, how long the
    /// wait was on `clock`. An acquisition that does not wait reads no clock.
    pub fn lock_rank_timed(&self, rank: u32, clock: fn() -> u64) -> (Guard<'_, T>, Option<u64>) {
        if rank != 0 {
            held::acquire(rank);
        }
        #[cfg(all(loom, test))]
        if let Some(mutex) = &self.blocking {
            return (
                Guard {
                    lock: self,
                    ticket: 0,
                    rank,
                    blocked: Some(mutex.lock().expect("not poisoned")),
                },
                None,
            );
        }
        let ticket = self.join();
        if self.serving.load(Acquire) == ticket {
            return (self.enter(ticket, rank), None);
        }
        let from = clock();
        let guard = self.enter(ticket, rank);
        (guard, Some(clock().saturating_sub(from)))
    }

    /// Joins the queue: the ticket is the place in it. Nothing is read or
    /// written under the lock yet, so it needs no ordering.
    ///
    /// Apart from `enter` only so that a model can fix the order in which two
    /// threads asked without having them spin to see it.
    pub(crate) fn join(&self) -> u32 {
        self.next.fetch_add(1, Relaxed)
    }

    /// Waits for `ticket`'s turn. The load of `serving` is the hand-over: it
    /// has to see what the last holder wrote.
    pub(crate) fn enter(&self, ticket: u32, rank: u32) -> Guard<'_, T> {
        while self.serving.load(Acquire) != ticket {
            spin_hint();
        }
        Guard {
            lock: self,
            ticket,
            rank,
            #[cfg(all(loom, test))]
            blocked: None,
        }
    }

    /// Where the value is, to be read only: for a holder of the world lock
    /// shared (`world`), which reads what the exclusive holders left. Under
    /// loom the access is recorded as a read.
    ///
    /// # Safety
    /// Nobody may hold the lock, or write the value, while the pointer is used:
    /// the caller is in a shared section, which excludes the exclusive holders.
    pub(crate) unsafe fn read_pointer(&self) -> *const T {
        #[cfg(loom)]
        return self.value.with(|pointer| pointer);
        #[cfg(not(loom))]
        return self.value.get();
    }

    /// Where the value is. Under loom the access is recorded, so that a missing
    /// acquire or release shows up as a data race.
    fn pointer(&self) -> *mut T {
        #[cfg(loom)]
        return self.value.with_mut(|pointer| pointer);
        #[cfg(not(loom))]
        return self.value.get();
    }
}

pub struct Guard<'a, T> {
    lock: &'a SpinLock<T>,
    ticket: u32,
    rank: u32,
    /// The stand-in's guard, which lets go when dropped.
    #[cfg(all(loom, test))]
    blocked: Option<loom::sync::MutexGuard<'a, ()>>,
}

#[cfg(all(loom, test))]
impl<T> Guard<'_, T> {
    /// The place in the queue this guard was given.
    pub(crate) fn ticket(&self) -> u32 {
        self.ticket
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard means holding the lock.
        unsafe { &*self.lock.pointer() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above.
        unsafe { &mut *self.lock.pointer() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        #[cfg(all(loom, test))]
        let ticketed = self.blocked.is_none();
        #[cfg(not(all(loom, test)))]
        let ticketed = true;
        // Only the holder writes `serving`, so no read-modify-write is needed.
        if ticketed {
            self.lock
                .serving
                .store(self.ticket.wrapping_add(1), Release);
        }
        if self.rank != 0 {
            held::release(self.rank);
        }
    }
}
