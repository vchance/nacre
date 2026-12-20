//! Making sure no core can still use a translation for a page just unmapped
//! from a domain: which core runs each domain, which cores are in a program,
//! and which must flush before running a domain again. It is kept per domain,
//! as translations are: while a domain has one thread, one core at most runs it.
//!
//! A core about to run domain `p` marks itself in a program, adds itself to
//! the set of cores running `p`, then reads and clears its bit in `flush[p]`,
//! all sequentially consistent, as `shootdown` sets `flush[p]` and then reads
//! the set. (Both are set with read-modify-writes, `fetch_or` and
//! `fetch_and`, not plain stores, so that they are ordered against the other
//! cores' operations in the one modification order; loom only models that for
//! read-modify-writes.) So for each core `c`, either `shootdown` sees `c`'s
//! bit in the mask, and waits until `c` has left the program (it flushes
//! before entering again), or `c` sees its flush bit and flushes before
//! entering. Each core has its own bit in the set, so several cores may run
//! threads of one domain at once, and none of them is missed. Cores not
//! running `p` have its tables inactive, and flush when they next run it.
//!
//! The wait needs nothing kept by the core that waits, which a set of cores of
//! any size would make large: a shootdown counts itself in `count` after it has
//! set the flush bits, and each core notes the count it saw on its way into a
//! program, before it looked at its flush bit. A core that noted this count or
//! a later one saw the bit, and flushes.

use crate::cores::{CoreSet, words};
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use crate::sync::atomic::{AtomicBool, AtomicU64};
use crate::sync::{seq_cst_fence, spin_hint};

/// What is written on every entry of a program is kept apart by this much:
/// Apple's cores have 128-byte lines, and x86 fetches lines in pairs.
const APART: usize = 128;

/// What a core has to itself here. A line each, as every entry of a program
/// writes it.
#[repr(align(128))]
pub struct ShootCore {
    /// Whether the core is in a program now. Cleared when it has come back to
    /// the kernel. On AArch64 it has by then left the program's tables; on
    /// x86-64 it may stay on them, as the kernel is in every root, and is safe
    /// because the kernel never reads or writes program addresses and the core
    /// flushes before it next enters.
    in_user: AtomicBool,
    /// The count of shootdowns as of the core's last entry into a program,
    /// read before it looked at its flush bit.
    entered: AtomicU64,
}

impl ShootCore {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        ShootCore {
            in_user: AtomicBool::new(false),
            entered: AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        ShootCore {
            in_user: AtomicBool::new(false),
            entered: AtomicU64::new(0),
        }
    }
}

impl Default for ShootCore {
    fn default() -> Self {
        Self::new()
    }
}

/// How many words `Shootdown::new` needs for `domains` domains on `cores`
/// cores: two sets of cores a domain.
pub const fn set_words(domains: usize, cores: usize) -> usize {
    domains * stride(cores)
}

/// Words from one domain's sets to the next's: its two sets together, on lines
/// of their own, so that entries into different domains write no common line.
const fn stride(cores: usize) -> usize {
    (2 * words(cores)).next_multiple_of(APART / 8)
}

/// A value on a line of its own.
#[repr(align(128))]
struct Line<T>(T);

pub struct Shootdown<'a> {
    cores: &'a [ShootCore],
    /// Per domain, `stride` words apart: the cores running it, set before a
    /// core runs it, so a core unmapping its pages knows whom to interrupt;
    /// then the cores that must forget their cached translations for it before
    /// running it again, because pages were unmapped from it.
    sets: &'a [AtomicU64],
    /// Words in each set.
    width: usize,
    domains: usize,
    /// How many shootdowns there have been. Read on every entry and written
    /// only by a shootdown.
    count: Line<AtomicU64>,
}

impl<'a> Shootdown<'a> {
    /// `cores` has one element a core, and `sets` `set_words` words, all zero.
    #[cfg(not(loom))]
    pub const fn new(cores: &'a [ShootCore], sets: &'a [AtomicU64], domains: usize) -> Self {
        let width = words(cores.len());
        assert!(
            sets.len() == set_words(domains, cores.len()),
            "the wrong number of words"
        );
        Shootdown {
            cores,
            sets,
            width,
            domains,
            count: Line(AtomicU64::new(0)),
        }
    }

    #[cfg(loom)]
    pub fn new(cores: &'a [ShootCore], sets: &'a [AtomicU64], domains: usize) -> Self {
        let width = words(cores.len());
        assert!(
            sets.len() == set_words(domains, cores.len()),
            "the wrong number of words"
        );
        Shootdown {
            cores,
            sets,
            width,
            domains,
            count: Line(AtomicU64::new(0)),
        }
    }

    fn running_set(&self, domain: usize) -> CoreSet<'a> {
        assert!(domain < self.domains);
        CoreSet(&self.sets[domain * stride(self.cores.len())..][..self.width])
    }

    fn flush_set(&self, domain: usize) -> CoreSet<'a> {
        assert!(domain < self.domains);
        CoreSet(&self.sets[domain * stride(self.cores.len()) + self.width..][..self.width])
    }

    /// A new domain starts at `domain`; cores may still cache translations of
    /// the last one with its tag.
    pub fn reset(&self, domain: usize) {
        for word in self.running_set(domain).0 {
            word.store(0, SeqCst);
        }
        for word in self.flush_set(domain).0 {
            word.store(u64::MAX, Relaxed);
        }
    }

    /// Core `core` is about to enter a program of domain `domain`. True if it
    /// must flush its cached translations first.
    pub fn enter(&self, core: usize, domain: usize) -> bool {
        // In this order, with `shootdown`: see above.
        let mine = &self.cores[core];
        mine.in_user.store(true, SeqCst);
        self.running_set(domain).insert(core);
        seq_cst_fence();
        mine.entered.store(self.count.0.load(SeqCst), Release);
        seq_cst_fence();
        self.flush_set(domain).remove(core)
    }

    /// Core `core` has left the program, and switched to the kernel's tables.
    pub fn leave(&self, core: usize) {
        self.cores[core].in_user.store(false, Release);
    }

    /// Core `core` no longer runs domain `domain`.
    pub fn stopped(&self, core: usize, domain: usize) {
        self.running_set(domain).remove(core);
    }

    /// Whether core `core` runs domain `domain`.
    pub fn is_running(&self, core: usize, domain: usize) -> bool {
        self.running_set(domain).contains(core)
    }

    /// Makes sure no core can still reach pages just unmapped from domain
    /// `p`. Every core running it leaves the program at once, by way of
    /// `interrupt`, and holds no stale entries after. `this_core` is the core
    /// handling a system call, which is in the kernel and needs no
    /// interrupting, whatever it last ran. Returns how many cores it
    /// interrupted.
    pub fn shootdown(&self, p: usize, this_core: usize, interrupt: impl FnMut(usize)) -> usize {
        self.shootdown_gathered(p, this_core, interrupt, || {})
    }

    /// `shootdown`, for an `interrupt` that may only gather the cores it is
    /// given: `sent` is called once, after the last of them and before any is
    /// waited for, and must by its return have sent every interrupt gathered
    /// (`docs/design-shootdown-send.md`). The wait rests on memory, not on the
    /// interrupts: one sent late only delays it, and one never sent would leave
    /// the wait to the core's next trap.
    pub fn shootdown_gathered(
        &self,
        p: usize,
        this_core: usize,
        mut interrupt: impl FnMut(usize),
        sent: impl FnOnce(),
    ) -> usize {
        let mut interrupted = 0;
        // Wherever it runs next, it forgets the old translations first.
        self.flush_set(p).fill();
        seq_cst_fence();
        let mine = self.count.0.fetch_add(1, SeqCst) + 1;
        seq_cst_fence();
        let running = self.running_set(p);
        // Every core is interrupted before any is waited for. A core that
        // appears in the set between the two loops entered after `count` went
        // up, or its flush bit was set before it looked: waiting for it too
        // is harmless.
        for core in running.iter().filter(|&core| core != this_core) {
            interrupt(core);
            interrupted += 1;
        }
        sent();
        // Each may leave and enter a program again before this looks, so wait
        // for either it being out, or it having entered after the flush was
        // asked for, which it then sees.
        for core in running.iter().filter(|&core| core != this_core) {
            let other = &self.cores[core];
            while other.in_user.load(Acquire) && other.entered.load(Acquire) < mine {
                spin_hint();
            }
        }
        interrupted
    }
}

/// Gathers the targets of one shootdown into writes of an interrupt
/// controller's register: consecutive targets of one `group` share a write,
/// their `bits` or-ed together (`docs/design-shootdown-send.md`). `write` gets
/// each group and its bits once; `finish` writes what is left.
pub struct Gather<W: FnMut(u64, u64)> {
    pending: Option<(u64, u64)>,
    write: W,
}

impl<W: FnMut(u64, u64)> Gather<W> {
    pub fn new(write: W) -> Self {
        Gather {
            pending: None,
            write,
        }
    }

    /// One target, in `group`, named by `bits` within it.
    pub fn add(&mut self, group: u64, bits: u64) {
        match self.pending {
            Some((pending, gathered)) if pending == group => {
                self.pending = Some((group, gathered | bits));
            }
            Some((pending, gathered)) => {
                (self.write)(pending, gathered);
                self.pending = Some((group, bits));
            }
            None => self.pending = Some((group, bits)),
        }
    }

    /// Writes the last group, if any.
    pub fn finish(&mut self) {
        if let Some((group, bits)) = self.pending.take() {
            (self.write)(group, bits);
        }
    }
}

#[cfg(any(test, feature = "fake"))]
impl Shootdown<'static> {
    /// State for `cores` cores and `domains` domains, in storage that is never
    /// given back.
    pub fn leaked(cores: usize, domains: usize) -> Self {
        let state = crate::cores::leaked(cores, |_| ShootCore::new());
        let sets = crate::cores::leaked(set_words(domains, cores), |_| AtomicU64::new(0));
        Shootdown::new(state, sets, domains)
    }
}

/// Frames unmapped from the kernel's half, on a machine whose invalidation
/// reaches only the core that makes it (x86-64): a count every core catches up
/// with at its next entry to the kernel and before it next leaves it, by
/// forgetting every translation it holds (`docs/limits.md` section 3).
///
/// The core that unmaps clears the entry, forgets the translation itself, and
/// only then counts (`unmapped`). A core that finds the count ahead of what it
/// last saw (`catch_up`) reads the count **before** it flushes, so its flush
/// comes after the clearing of every entry the count covers, and a walk after
/// it finds none of them: once a core has caught up with a count, it holds no
/// translation of a frame unmapped before that count. A frame unmapped while
/// it flushes is counted after what it read, and is caught up with next time.
pub struct KernelUnmaps {
    count: AtomicU64,
}

impl KernelUnmaps {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        KernelUnmaps {
            count: AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        KernelUnmaps {
            count: AtomicU64::new(0),
        }
    }

    /// An entry of the kernel's half was cleared, and this core has forgotten
    /// its translation: every other core is to forget it too.
    pub fn unmapped(&self) {
        self.count.fetch_add(1, SeqCst);
    }

    /// How many unmaps there have been.
    pub fn count(&self) -> u64 {
        self.count.load(SeqCst)
    }

    /// Brings a core up to date: if frames were unmapped since `seen`, the
    /// count this core last caught up with, runs `flush`, which forgets every
    /// translation the core holds, and notes the count read before it.
    /// Whether it flushed. One load when there is nothing to do.
    pub fn catch_up(&self, seen: &mut u64, flush: impl FnOnce()) -> bool {
        let now = self.count.load(SeqCst);
        if now == *seen {
            return false;
        }
        flush();
        *seen = now;
        true
    }
}

impl Default for KernelUnmaps {
    fn default() -> Self {
        Self::new()
    }
}
