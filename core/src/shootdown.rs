//! Making sure no core can still use a translation for a page just unmapped
//! from a domain: which core runs each domain, which cores are in a program,
//! and which must flush before running a domain again. It is kept per domain,
//! as translations are: while a domain has one thread, one core at most runs it.
//!
//! A core about to run domain `p` marks itself in a program, adds itself to
//! the mask of cores running `p`, then reads and clears its bit in `flush[p]`,
//! all sequentially consistent, as `shootdown` sets `flush[p]` and then reads
//! the mask. (Both are set with read-modify-writes, `fetch_or` and
//! `fetch_and`, not plain stores, so that they are ordered against the other
//! cores' operations in the one modification order; loom only models that for
//! read-modify-writes.) So for each core `c`, either `shootdown` sees `c`'s
//! bit in the mask, and waits until `c` has left the program (it flushes
//! before entering again), or `c` sees its flush bit and flushes before
//! entering. Each core has its own bit in the mask, so several cores may run
//! threads of one domain at once, and none of them is missed. Cores not
//! running `p` have its tables inactive, and flush when they next run it.

use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use crate::sync::atomic::{AtomicBool, AtomicU64};
use crate::sync::{seq_cst_fence, spin_hint};

pub struct Shootdown<const CORES: usize, const DOMAINS: usize> {
    /// Per core: how many times it has left a program, counted once it has
    /// switched back to the kernel's tables.
    exits: [AtomicU64; CORES],
    /// Cores in a program right now. Cleared only after the core has switched
    /// back to the kernel's tables, so it then holds no stale entries for that
    /// program.
    in_user: [AtomicBool; CORES],
    /// Per domain: the cores running it, one bit each; set before a core runs
    /// it, so a core unmapping its pages knows whom to interrupt.
    running_on: [AtomicU64; DOMAINS],
    /// Per domain: cores that must forget their cached translations for it
    /// before running it again, because pages were unmapped from it.
    flush: [AtomicU64; DOMAINS],
}

impl<const CORES: usize, const DOMAINS: usize> Shootdown<CORES, DOMAINS> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        const { assert!(CORES <= 64, "the core masks are 64 bits") };
        Shootdown {
            exits: [const { AtomicU64::new(0) }; CORES],
            in_user: [const { AtomicBool::new(false) }; CORES],
            running_on: [const { AtomicU64::new(0) }; DOMAINS],
            flush: [const { AtomicU64::new(0) }; DOMAINS],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        assert!(CORES <= 64, "the core masks are 64 bits");
        Shootdown {
            exits: core::array::from_fn(|_| AtomicU64::new(0)),
            in_user: core::array::from_fn(|_| AtomicBool::new(false)),
            running_on: core::array::from_fn(|_| AtomicU64::new(0)),
            flush: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// A new domain starts at `domain`; cores may still cache translations of
    /// the last one with its tag.
    pub fn reset(&self, domain: usize) {
        self.running_on[domain].store(0, SeqCst);
        self.flush[domain].store(u64::MAX, Relaxed);
    }

    /// Core `core` is about to enter a program of domain `domain`. True if it
    /// must flush its cached translations first.
    pub fn enter(&self, core: usize, domain: usize) -> bool {
        // In this order, with `shootdown`: see above.
        self.in_user[core].store(true, SeqCst);
        self.running_on[domain].fetch_or(1 << core, SeqCst);
        seq_cst_fence();
        self.flush[domain].fetch_and(!(1 << core), SeqCst) & (1 << core) != 0
    }

    /// Core `core` has left the program, and switched to the kernel's tables.
    pub fn leave(&self, core: usize) {
        self.exits[core].fetch_add(1, Release);
        self.in_user[core].store(false, Release);
    }

    /// Core `core` no longer runs domain `domain`.
    pub fn stopped(&self, core: usize, domain: usize) {
        self.running_on[domain].fetch_and(!(1 << core), SeqCst);
    }

    /// The cores running domain `domain`, one bit each.
    pub fn running_on(&self, domain: usize) -> u64 {
        self.running_on[domain].load(SeqCst)
    }

    /// Makes sure no core can still reach pages just unmapped from domain
    /// `p`. Every core running it leaves the program at once, by way of
    /// `interrupt`, and holds no stale entries after. `this_core` is the core
    /// handling a system call, which is in the kernel and needs no
    /// interrupting, whatever it last ran.
    pub fn shootdown(&self, p: usize, this_core: usize, mut interrupt: impl FnMut(usize)) {
        // Wherever it runs next, it forgets the old translations first.
        self.flush[p].fetch_or(u64::MAX, SeqCst);
        seq_cst_fence();
        let mask = self.running_on[p].load(SeqCst) & !(1 << this_core);
        // Each may leave and enter a program again before this looks, so wait
        // for either it being out or it having left once since. Every core is
        // interrupted before any is waited for.
        let mut exits = [0; CORES];
        for core in (0..CORES).filter(|core| mask & (1 << core) != 0) {
            exits[core] = self.exits[core].load(Acquire);
            interrupt(core);
        }
        for core in (0..CORES).filter(|core| mask & (1 << core) != 0) {
            while self.in_user[core].load(Acquire) && self.exits[core].load(Acquire) == exits[core]
            {
                spin_hint();
            }
        }
    }
}

impl<const CORES: usize, const DOMAINS: usize> Default for Shootdown<CORES, DOMAINS> {
    fn default() -> Self {
        Self::new()
    }
}
