//! Making sure no core can still use a translation for a page just unmapped
//! from a domain: which core runs each domain, which cores are in a program,
//! and which must flush before running a domain again. It is kept per domain,
//! as translations are: while a domain has one thread, one core at most runs it.
//!
//! A core about to run domain `p` marks itself in a program, records where `p`
//! runs, then reads and clears its bit in `flush[p]`, all sequentially
//! consistent, as `shootdown` sets `flush[p]` and then reads where `p` runs. (It
//! sets it with `fetch_or`, not a plain store, so that it is ordered against
//! the cores' `fetch_and` in the one modification order; loom only models that
//! for read-modify-writes.) So
//! either `shootdown` sees that core, and waits until it has left the program
//! (it flushes before entering again), or that core sees the bit and flushes
//! before entering. Cores not running `p` have its tables inactive, and flush
//! when they next run it.

use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use crate::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use crate::sync::{seq_cst_fence, spin_hint};

/// No core.
pub const NOWHERE: usize = usize::MAX;

pub struct Shootdown<const CORES: usize, const DOMAINS: usize> {
    /// Per core: how many times it has left a program, counted once it has
    /// switched back to the kernel's tables.
    exits: [AtomicU64; CORES],
    /// Cores in a program right now. Cleared only after the core has switched
    /// back to the kernel's tables, so it then holds no stale entries for that
    /// program.
    in_user: [AtomicBool; CORES],
    /// Per domain: the core running it, or `NOWHERE`; set before it runs, so a
    /// core unmapping its pages knows whom to interrupt.
    running_on: [AtomicUsize; DOMAINS],
    /// Per domain: cores that must forget their cached translations for it
    /// before running it again, because pages were unmapped from it.
    flush: [AtomicU64; DOMAINS],
}

impl<const CORES: usize, const DOMAINS: usize> Shootdown<CORES, DOMAINS> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Shootdown {
            exits: [const { AtomicU64::new(0) }; CORES],
            in_user: [const { AtomicBool::new(false) }; CORES],
            running_on: [const { AtomicUsize::new(NOWHERE) }; DOMAINS],
            flush: [const { AtomicU64::new(0) }; DOMAINS],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Shootdown {
            exits: core::array::from_fn(|_| AtomicU64::new(0)),
            in_user: core::array::from_fn(|_| AtomicBool::new(false)),
            running_on: core::array::from_fn(|_| AtomicUsize::new(NOWHERE)),
            flush: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// A new domain starts at `domain`; cores may still cache translations of
    /// the last one with its tag.
    pub fn reset(&self, domain: usize) {
        self.running_on[domain].store(NOWHERE, SeqCst);
        self.flush[domain].store(u64::MAX, Relaxed);
    }

    /// Core `core` is about to enter a program of domain `domain`. True if it
    /// must flush its cached translations first.
    pub fn enter(&self, core: usize, domain: usize) -> bool {
        // In this order, with `shootdown`: see above.
        self.in_user[core].store(true, SeqCst);
        self.running_on[domain].store(core, SeqCst);
        seq_cst_fence();
        self.flush[domain].fetch_and(!(1 << core), SeqCst) & (1 << core) != 0
    }

    /// Core `core` has left the program, and switched to the kernel's tables.
    pub fn leave(&self, core: usize) {
        self.exits[core].fetch_add(1, Release);
        self.in_user[core].store(false, Release);
    }

    /// No core runs domain `domain` any more.
    pub fn stopped(&self, domain: usize) {
        self.running_on[domain].store(NOWHERE, SeqCst);
    }

    /// The core running domain `domain`, or `NOWHERE`.
    pub fn running_on(&self, domain: usize) -> usize {
        self.running_on[domain].load(SeqCst)
    }

    /// Makes sure no core can still reach pages just unmapped from domain
    /// `p`. Its core leaves the program at once, by way of `interrupt`, and
    /// holds no stale entries after. `current` is the domain whose thread's
    /// system call is being handled, whose core is in the kernel and needs no
    /// interrupting.
    pub fn shootdown(&self, p: usize, current: Option<usize>, interrupt: impl FnOnce(usize)) {
        // Wherever it runs next, it forgets the old translations first.
        self.flush[p].fetch_or(u64::MAX, SeqCst);
        seq_cst_fence();
        let core = self.running_on[p].load(SeqCst);
        if core == NOWHERE || current.is_some_and(|i| self.running_on[i].load(SeqCst) == core) {
            // Not running, or it is this core, which is in the kernel.
            return;
        }
        // It may leave and enter a program again before this looks, so wait
        // for either it being out or it having left once since.
        let exits = self.exits[core].load(Acquire);
        interrupt(core);
        while self.in_user[core].load(Acquire) && self.exits[core].load(Acquire) == exits {
            spin_hint();
        }
    }
}

impl<const CORES: usize, const DOMAINS: usize> Default for Shootdown<CORES, DOMAINS> {
    fn default() -> Self {
        Self::new()
    }
}
