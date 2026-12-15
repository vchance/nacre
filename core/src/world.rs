//! The world lock (`docs/locking.md` section 4): what stands where the global
//! lock stood, with two ways in.
//!
//! * **Exclusive** is the global lock: a ticket, so holders are served in the
//!   order they asked, and then every core's step out of its shared section.
//!   Every call that is not plain IPC enters this way today.
//! * **Shared** costs a write to the core's own mark and a read of one
//!   read-mostly word, and excludes nobody but an exclusive holder. It gives
//!   `&T`, so what a shared section changes of `T` is behind locks or atomics of
//!   its own. `ALLOCATE`, `CREATE` and `SPLIT` enter this way (stage 3); calls
//!   move to it a family at a time (stages 4 to 6).
//!
//! # The protocol
//!
//! `phase` is even while nobody holds the lock exclusively or is about to, and
//! odd from the moment a holder raises it until it lets go; it only counts up,
//! and only the holder of the ticket lock writes it. A core's mark is `IDLE`,
//! `IN`, or the odd phase it saw and is waiting out.
//!
//! * A shared entry stores `IN`, then loads `phase`. Even: it is in. Odd (`p`):
//!   it stores `p` in its mark and waits for `phase` to be anything else, and
//!   is then in. It does not look again.
//! * An exclusive entry takes its ticket, stores the next odd phase `p`, then
//!   waits for every mark to be `IDLE` or `p`.
//!
//! **Order.** The store then load on each side is Dekker's pattern, and all
//! four accesses are sequentially consistent: either the shared side reads the
//! odd phase, or the exclusive side reads the mark (or something stored after
//! it). So the two are never in at once. A shared section's writes are seen by
//! the next exclusive holder because it loads the mark that was stored with
//! release after them; an exclusive hold's writes are seen by shared sections
//! because they load, with acquire, a phase stored with release at or after
//! its end (the next holder's raise among them, which the ticket lock orders
//! after it).
//!
//! **Fairness.** An exclusive holder waits for at most the shared section each
//! core is in when it raises the phase: an entry after that sees the odd phase
//! and waits. A waiting entry says which holder it waits for, so the next
//! holder does not count it as waiting and waits for it, even if it has not
//! noticed yet that its turn has come. So a shared entry waits for at most one
//! exclusive hold (with the shared sections that hold waits for), however many
//! are queued, and an exclusive one for at most the holds queued before it,
//! each with one shared section a core.
//!
//! A shared section is one step of a call: it is not held across a step
//! boundary, while zeroing, or while taking the lock exclusively (the rank
//! checker sees that). As with the ticket lock, interrupts are masked in all
//! kernel code, and a preempted virtual core holds up those that wait for it.

use core::ops::{Deref, DerefMut};

use crate::cores::BootCell;
use crate::sync::atomic::AtomicU32;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use crate::sync::{self, Guard, SpinLock, rank, seq_cst_fence, spin_hint};

const IDLE: u32 = 0;
/// In a shared section. Even, so that it is no phase that is waited out.
const IN: u32 = 2;

/// What one core has to itself: its mark, and the numbers it gives capabilities.
/// A cache line of its own, so that a shared entry writes no line another core
/// writes.
#[repr(C, align(64))]
pub struct CoreBlock {
    mark: AtomicU32,
    /// How many capability ids this core has numbered. A plain count, which no
    /// model need interleave: only this core writes it.
    ids: core::sync::atomic::AtomicU64,
}

impl CoreBlock {
    #[cfg(not(loom))]
    pub const fn new() -> CoreBlock {
        CoreBlock {
            mark: AtomicU32::new(IDLE),
            ids: core::sync::atomic::AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> CoreBlock {
        CoreBlock {
            mark: AtomicU32::new(IDLE),
            ids: core::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl Default for CoreBlock {
    fn default() -> Self {
        CoreBlock::new()
    }
}

/// The phase, on a line of its own: every shared entry reads it, and only
/// exclusive holds write it.
#[repr(align(64))]
struct Phase(AtomicU32);

pub struct WorldLock<T> {
    /// The queue of exclusive holders, and what only they reach.
    lock: SpinLock<T>,
    phase: Phase,
    /// One per core, given at boot.
    installed: BootCell<&'static [CoreBlock]>,
    /// The fakes' and tests' own, made when first needed.
    #[cfg(any(test, feature = "fake"))]
    own: std::sync::OnceLock<std::boxed::Box<[CoreBlock]>>,
}

impl<T> WorldLock<T> {
    #[cfg(not(loom))]
    pub const fn new(value: T) -> Self {
        WorldLock {
            lock: SpinLock::new(value),
            phase: Phase(AtomicU32::new(0)),
            installed: BootCell::new(),
            #[cfg(any(test, feature = "fake"))]
            own: std::sync::OnceLock::new(),
        }
    }

    /// Not constant: loom's types are built at run time.
    #[cfg(loom)]
    pub fn new(value: T) -> Self {
        let world = WorldLock {
            lock: SpinLock::new(value),
            phase: Phase(AtomicU32::new(0)),
            installed: BootCell::new(),
            #[cfg(any(test, feature = "fake"))]
            own: std::sync::OnceLock::new(),
        };
        // A model's atomics are made before its threads are.
        world.blocks();
        world
    }

    /// Gives the lock its cores' memory, one element a core. Once, before any
    /// core enters shared or a capability is numbered.
    pub fn install(&self, cores: &'static [CoreBlock]) {
        self.installed.set(cores);
    }

    /// The cores' blocks: none before `install`, except in a fake. Until then
    /// no core can be in a shared section.
    fn blocks(&self) -> &[CoreBlock] {
        match self.installed.get() {
            Some(cores) => cores,
            #[cfg(any(test, feature = "fake"))]
            None => self.own.get_or_init(|| {
                (0..crate::metrics::FAKE_CORES)
                    .map(|_| CoreBlock::new())
                    .collect()
            }),
            #[cfg(not(any(test, feature = "fake")))]
            None => &[],
        }
    }

    /// A number for a new capability, which no other call of this has given:
    /// each core counts for itself, and the core's number is the remainder.
    /// Never zero. `core` is the caller's, which holds the lock in one of its
    /// ways.
    pub fn next_id(&self, core: usize) -> u64 {
        let blocks = self.blocks();
        let count = blocks[core].ids.fetch_add(1, Relaxed) + 1;
        count * blocks.len() as u64 + core as u64
    }

    /// Enters a shared section on `core`, the caller's own, which must be in
    /// none.
    pub fn shared(&self, core: usize) -> Shared<'_, T> {
        let seen = self.announce(core);
        self.admit(core, seen)
    }

    /// As `shared`, and if the entry had to wait for an exclusive holder, how
    /// long on `clock`. An entry that does not wait reads no clock.
    pub fn shared_timed(&self, core: usize, clock: fn() -> u64) -> (Shared<'_, T>, Option<u64>) {
        let seen = self.announce(core);
        if seen & 1 == 0 {
            return (self.admit(core, seen), None);
        }
        let from = clock();
        let shared = self.admit(core, seen);
        (shared, Some(clock().saturating_sub(from)))
    }

    /// The first half of `shared`: says this core is coming in, and looks. The
    /// phase it saw, which `admit` waits out if it is odd. Apart from `admit`
    /// only so that a model can say what happens between.
    pub(crate) fn announce(&self, core: usize) -> u32 {
        sync::acquire_rank(rank::WORLD);
        let mark = &self.blocks()[core].mark;
        mark.store(IN, SeqCst);
        seq_cst_fence();
        let phase = self.phase.0.load(SeqCst);
        if phase & 1 != 0 {
            // Says which holder is waited for, so that the one after it waits
            // for this core. Release, as the store that ends a section is: it
            // may be the last this core's earlier sections are read through.
            mark.store(phase, SeqCst);
        }
        phase
    }

    pub(crate) fn admit(&self, core: usize, seen: u32) -> Shared<'_, T> {
        if seen & 1 != 0 {
            while self.phase.0.load(Acquire) == seen {
                spin_hint();
            }
        }
        Shared {
            mark: &self.blocks()[core].mark,
            value: &self.lock,
        }
    }

    /// Enters exclusively: after the holders that asked before, and once every
    /// core has left its shared section.
    pub fn exclusive(&self) -> Exclusive<'_, T> {
        let guard = self.lock.lock_rank(rank::WORLD);
        let phase = self.raise();
        self.drain(phase, || {});
        Exclusive { world: self, guard }
    }

    /// As `exclusive`, and if anything had to be waited for, how long the wait
    /// was on `clock`. An entry that does not wait reads no clock.
    pub fn exclusive_timed(&self, clock: fn() -> u64) -> (Exclusive<'_, T>, Option<u64>) {
        let (guard, waited) = self.lock.lock_rank_timed(rank::WORLD, clock);
        let phase = self.raise();
        let mut from = None;
        self.drain(phase, || {
            from.get_or_insert_with(clock);
        });
        let drained = from.map(|from| clock().saturating_sub(from));
        let waited = match (waited, drained) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        (Exclusive { world: self, guard }, waited)
    }

    /// Makes the phase odd, which stops new shared sections. Only with the
    /// ticket lock held, which makes this the one writer.
    pub(crate) fn raise(&self) -> u32 {
        let phase = self.phase.0.load(Relaxed).wrapping_add(1);
        debug_assert!(phase & 1 != 0);
        self.phase.0.store(phase, SeqCst);
        seq_cst_fence();
        phase
    }

    /// The next even phase: the waiting shared entries are let in.
    pub(crate) fn lower(&self) {
        let phase = self.phase.0.load(Relaxed).wrapping_add(1);
        self.phase.0.store(phase, Release);
    }

    /// Waits for every core that was in a shared section, or was let in after
    /// an earlier hold, to leave it; `waiting` is called each time round.
    pub(crate) fn drain(&self, phase: u32, mut waiting: impl FnMut()) {
        for block in self.blocks() {
            loop {
                let mark = block.mark.load(SeqCst);
                if mark == IDLE || mark == phase {
                    break;
                }
                waiting();
                spin_hint();
            }
        }
    }
}

/// A shared section, ended when dropped.
pub struct Shared<'a, T> {
    mark: &'a AtomicU32,
    value: &'a SpinLock<T>,
}

impl<T: Sync> Deref for Shared<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a shared section excludes every exclusive holder (the
        // protocol above), the only writers of the value, until it is dropped;
        // and `T: Sync` lets several sections read it at once.
        unsafe { &*self.value.read_pointer() }
    }
}

impl<T> Drop for Shared<'_, T> {
    fn drop(&mut self) {
        self.mark.store(IDLE, Release);
        sync::release_rank(rank::WORLD);
    }
}

/// The lock held exclusively.
pub struct Exclusive<'a, T> {
    world: &'a WorldLock<T>,
    guard: Guard<'a, T>,
}

impl<T> Deref for Exclusive<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for Exclusive<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for Exclusive<'_, T> {
    /// Lets the waiting shared entries in, then (the guard is dropped after
    /// this) passes the ticket on.
    fn drop(&mut self) {
        self.world.lower();
    }
}
