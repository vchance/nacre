//! Counters: what the kernel counts about its threads, domains, cores and
//! itself, kept so that counting costs a core nothing it could notice and
//! never takes a lock. See `docs/metrics.md`.
//!
//! # How a counter is kept
//!
//! Every counter has one slot per core, and a slot is written only by the core
//! it belongs to. A core adds to its own slot with a relaxed load and a relaxed
//! store, not a `fetch_add`. That is correct because nothing else writes the
//! slot: the kernel runs with interrupts masked, so no handler can come between
//! the load and the store, and no other core touches the word. It is cheaper
//! because a read-modify-write is a locked instruction on x86 (and a
//! load-exclusive loop or an atomic instruction on Arm) that waits for the
//! core's earlier stores to drain, where the load and the store are two plain
//! moves. A `fetch_add` would be needed only if two cores could add to one
//! word, which the layout rules out: that is what the per-core slots are for.
//!
//! The slots of different cores are on different cache lines (each is aligned
//! to 64 bytes), so a core adding to its counters never takes a line from
//! another core. A reader adds up the slots. A counter only grows, so a reader
//! that sees the slots at slightly different moments gets a value that was true
//! at some moment between its first and its last load.
//!
//! The counters that have no core are `slow_calls` and those of domains as
//! objects (domains made and ended, and what was mapped into and given to each),
//! which are added to while the global lock is held: the lock makes the writer
//! one at a time, and the calls they count bounce its cache line anyway.
//!
//! # A slot is reused
//!
//! A thread's slot, and a domain's, is used again when the thread or domain
//! ends and another is made. The new one must not inherit the counts. Nobody
//! may write a core's slot but that core, so nobody can zero it for the core.
//! Instead each per-core slot carries an `epoch`, the generation of the thread
//! (or domain) whose counts it holds, and the core that writes it first clears
//! it and sets the epoch if the epoch is older than the generation it writes
//! for. A reader counts only slots whose epoch is the current generation, which
//! `thread_started` and `domain_started` publish. So a new thread starts at
//! zero the moment it is made, with no write to any other core's slot.
//!
//! Races, all harmless, and all for a thread or domain that has just ended:
//!
//! * A core that was still charging the old thread (a `cpu` call that comes
//!   after the slot was reused) finds the epoch newer than its generation and
//!   drops the update.
//! * A reader that is summing as a core clears its slot for the new thread
//!   would read a half cleared slot, so the core marks the slot (`RESETTING`)
//!   first, and the reader reads the epoch before and after the values and
//!   leaves the slot out if it changed. The sum of a slot being reused may
//!   therefore go down once, at the reuse, which is what reuse means.
//!
//! # The layout
//!
//! The structures are plain `#[repr(C)]` and fixed in size, so that the
//! read-only pages a later step maps for readers can be these very structures:
//! a reader that knows `LAYOUT_VERSION` knows every offset. Nothing here is
//! mapped anywhere yet. Changing a field or its place means a new version.
//!
//! What a core counts for threads, domains, calls and the global lock is one
//! structure, `CoreCounters`, of which there is one per core, in memory sized
//! at boot (`Metrics::install`): fixed tables indexed by thread slot and
//! domain slot. A core's structure is its own, so no core's counting takes a
//! cache line from another. They are not charged to any budget yet (budget charging comes with
//! the metrics pages, which need budgets as capabilities); they are part of the
//! scheduler.
//!
//! # Not built yet
//!
//! From the table in `docs/metrics.md` section 2, these wait for the events
//! they count: a domain's memory
//! mapped, frames held and objects by kind (these go up and down, and are
//! better read from the domain's own accounting, under the global lock, than
//! counted per core); the core's run-queue length (a sampled gauge); the
//! wait and hold times of locks other than the global one; budget
//! charges and refunds; other histograms; every event.

use core::fmt;

use crate::cores::BootCell;
use crate::scheduler::{MAX_DOMAINS, MAX_THREADS, ThreadId};
use crate::sync::array_of;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicU64, fence};

/// The version of the layout of the structures below.
pub const LAYOUT_VERSION: u32 = 14;

/// Why a region fault took the exclusive path instead of the shared one
/// (`docs/design-fault-locking.md` section 3.2). Indexes
/// `CoreCounters::region_fallbacks`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionFallback {
    /// The thread or its domain is ending.
    Ending,
    /// It fails: above the region's ceiling, past its pager's end, or the
    /// pager is missing or going.
    Refused,
    /// The thread is its domain's last that waits for no handler, and the
    /// domain could answer one.
    LastThread,
    /// The pager's endpoint is closed.
    Closed,
    /// No receiver waits on the pager's endpoint.
    NoReceiver,
}

pub const REGION_FALLBACKS: usize = RegionFallback::NoReceiver as usize + 1;

/// How many cores the tests' and fakes' counters are for.
#[cfg(any(test, feature = "fake"))]
pub const FAKE_CORES: usize = if cfg!(loom) { 4 } else { 8 };

/// How many system call numbers have a counter: the numbers below this have
/// one each (the last used are `abi::call::DOMAIN_NOTIFY`, 65, and `CONSOLE_WRITE`,
/// 66, bucketed after the region calls), and any other number is counted in `UNKNOWN_CALL`. Adding
/// a call above the last bucket means raising this and `LAYOUT_VERSION`.
pub const CALLS: usize = 47;
/// The bucket of a number that is not a system call.
pub const UNKNOWN_CALL: usize = CALLS - 1;
const _: () = assert!((abi::call::DOMAIN_CEILING as usize) < UNKNOWN_CALL);

/// The bucket system call `number` is counted in.
pub fn bucket(number: u64) -> usize {
    use abi::call::{CONSOLE_WRITE, DOMAIN_CEILING, DOMAIN_NOTIFY, RECOVER, REGION_CREATE, REGION_UNMAP};
    match number {
        // `PRINT` has the bucket `WRITE`, retired, had: the first.
        abi::call::PRINT => 0,
        // `LIMITS` is counted with `SPLIT`, the other call that moves a budget's shares.
        abi::call::LIMITS => abi::call::SPLIT as usize,
        // `TIME_SET_FROM` is counted with `TIME_SET`.
        abi::call::TIME_SET_FROM => abi::call::TIME_SET as usize,
        0..=DOMAIN_CEILING => number as usize,
        RECOVER => DOMAIN_CEILING as usize + 1,
        REGION_CREATE..=REGION_UNMAP => {
            DOMAIN_CEILING as usize + 2 + (number - REGION_CREATE) as usize
        }
        DOMAIN_NOTIFY..=CONSOLE_WRITE => {
            DOMAIN_CEILING as usize + 2 + (REGION_UNMAP - REGION_CREATE) as usize + 1 + (number - DOMAIN_NOTIFY) as usize
        }
        _ => UNKNOWN_CALL,
    }
}

/// The ways a domain ends that are counted: `abi::domain::how` less `NONE`.
pub const REASONS: usize = abi::domain::how::LAST_THREAD as usize;

/// The kinds of object teardown counts, apart from budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reclaimed {
    Domain,
    Thread,
    Endpoint,
    Notification,
    Reply,
    Memory,
    Device,
}

/// How many `Reclaimed` there are.
pub const RECLAIMED: usize = 7;

/// What a hold of the global lock (the world lock, held exclusively) was for,
/// beyond the call numbers' buckets (`bucket`): a fault, a step of a `DESTROY`, `REVOKE` or `ALLOCATE`, and
/// everything else (boot, the end, the kernel's own).
pub const LOCK_FAULT: usize = CALLS;
pub const LOCK_WORK: usize = CALLS + 1;
pub const LOCK_OTHER: usize = CALLS + 2;
/// A hold that began as a `REPLY` or `REPLY_RECEIVE` which answered a region
/// fault: counted here and not in the call's bucket.
pub const LOCK_PAGER_REPLY: usize = CALLS + 3;
pub const LOCK_KINDS: usize = CALLS + 4;
/// What a lock kind is called.
pub fn lock_kind_name(kind: usize) -> &'static str {
    const CALL_NAMES: [&str; CALLS] = [
        "print", "exit", "2", "3", "signal", "wait", "map", "revoke", "allocate", "split",
        "create", "delete", "derive", "clock", "call", "send", "receive", "reply",
        "reply_receive", "version", "thread_create", "thread_start", "thread_exit",
        "thread_stop", "domain_create", "domain_give", "map_into", "domain_end", "domain_info",
        "device_memory", "interrupt_create", "ports_create", "interrupt_bind", "interrupt_ack",
        "fault_handler", "destroy", "context_set", "context_bind", "domain_ceiling", "recover",
        "region_create", "region_attach", "region_map", "region_unmap", "domain_notify",
        "console_write", "unknown",
    ];
    match kind {
        LOCK_FAULT => "fault",
        LOCK_WORK => "teardown work",
        LOCK_PAGER_REPLY => "pager reply",
        LOCK_OTHER => "other",
        _ => CALL_NAMES[kind],
    }
}

/// Buckets of the wait and hold histograms: bucket `n` is for times of
/// `2^(n-1)` to `2^n - 1` nanoseconds, bucket 0 for 0, and the last for all
/// longer ones (4 ms and up).
pub const BUCKETS: usize = 24;

/// The bucket a time of `ns` goes in.
pub fn time_bucket(ns: u64) -> usize {
    ((u64::BITS - ns.leading_zeros()) as usize).min(BUCKETS - 1)
}

/// The epoch of a slot that is being cleared for a newer generation, which no
/// reader trusts.
const RESETTING: u64 = u64::MAX;

/// Defines `new`, constant unless the atomics are loom's.
macro_rules! new_fn {
    ($(#[$meta:meta])* $vis:vis fn new() -> $ty:ty $body:block) => {
        $(#[$meta])*
        #[cfg(not(loom))]
        $vis const fn new() -> $ty $body
        $(#[$meta])*
        #[cfg(loom)]
        $vis fn new() -> $ty $body
    };
}

/// Adds `n` to a word only this core writes. See the module comment for why
/// this is not a `fetch_add`.
#[inline]
fn add(word: &AtomicU64, n: u64) {
    if cfg!(feature = "no-metrics") {
        return;
    }
    word.store(word.load(Relaxed).wrapping_add(n), Relaxed);
}

#[inline]
fn get(word: &AtomicU64) -> u64 {
    word.load(Relaxed)
}

/// What a core has counted for one thread, in the layout a reader sees. One
/// per thread per core, and 6 cache lines long.
#[repr(C, align(64))]
pub struct ThreadSlot {
    /// The generation of the thread these counts are of.
    pub epoch: AtomicU64,
    /// Nanoseconds this core ran it, kernel time on its behalf included.
    pub cpu_ns: AtomicU64,
    /// How many times this core took it up to run.
    pub runs: AtomicU64,
    /// Calls it made that send a message: `CALL`, `SEND`, `REPLY`,
    /// `REPLY_RECEIVE`. Counted when made, whether or not it succeeded.
    pub ipc_sent: AtomicU64,
    /// Calls it made that receive one: `RECEIVE`, `REPLY_RECEIVE`.
    pub ipc_received: AtomicU64,
    /// Faults it took.
    pub faults: AtomicU64,
    /// Times the timer took this core from it.
    pub preemptions: AtomicU64,
    /// Times it was taken up here after last running on another core.
    pub migrations: AtomicU64,
    /// System calls by number (`bucket`), `UNKNOWN_CALL` for any other.
    pub syscalls: [AtomicU64; CALLS],
}

/// What a core has counted for one domain: the sums of what it counted for the
/// domain's threads, kept apart so they outlive the threads. One per domain
/// per core, one cache line long.
#[repr(C, align(64))]
pub struct DomainSlot {
    /// The generation of the domain these counts are of.
    pub epoch: AtomicU64,
    pub cpu_ns: AtomicU64,
    /// How many times this core took up one of its threads to run. Nonzero
    /// says the domain ran on this core.
    pub runs: AtomicU64,
    pub syscalls: AtomicU64,
    pub ipc_sent: AtomicU64,
    pub ipc_received: AtomicU64,
    pub faults: AtomicU64,
    pub preemptions: AtomicU64,
}

/// What is kept of a thread apart from the cores' slots.
#[repr(C, align(64))]
pub struct ThreadCounters {
    /// The generation counted now. Written when the thread is made, under the
    /// global lock.
    pub generation: AtomicU64,
}

/// What is kept of a domain apart from the cores' slots.
#[repr(C, align(64))]
pub struct DomainCounters {
    /// Counts up each time a domain starts in the slot.
    pub generation: AtomicU64,
    /// `MAP_INTO`s that mapped into this domain. Written only with the global
    /// lock held, as `given` is.
    pub mapped_into: AtomicU64,
    /// Capabilities `DOMAIN_GIVE` put in its table.
    pub given: AtomicU64,
    /// Faults of its threads that reached a handler, faults answered by
    /// resuming, faults answered by ending (the thread or the domain, a badly
    /// formed answer or a deleted reply object included), and faults that
    /// ended the domain for want of a handler. Written as `mapped_into` is.
    pub faults_delivered: AtomicU64,
    pub faults_resumed: AtomicU64,
    pub faults_ended: AtomicU64,
    pub faults_unhandled: AtomicU64,
    /// Data faults its recovery range took (`RECOVER`, `docs/ipc.md`
    /// 4.15): the thread ran on and no handler was asked. Not among the
    /// four above. Written as they are.
    pub faults_recovered: AtomicU64,
}

/// What a core counts for the kernel as a whole.
#[repr(C, align(64))]
pub struct KernelSlot {
    /// `CALL`s handed straight to a waiting server on this core.
    pub fast_calls: AtomicU64,
    /// `REPLY_RECEIVE`s handed straight to a waiting caller on this core.
    pub fast_replies: AtomicU64,
    /// CPU budgets (`docs/realtime.md` 7a), counted by the core that saw
    /// them: threads set aside out of budget, periods that ended with budget
    /// left although the thread wanted the CPU throughout, and threads put
    /// back at their next period.
    pub overruns: AtomicU64,
    pub misses: AtomicU64,
    pub replenishments: AtomicU64,
    /// Admission (`docs/realtime.md` 7b): budgets and shares refused, and
    /// console writes on this core while it held an admitted context.
    pub refused: AtomicU64,
    pub console_on_reserved: AtomicU64,
    _pad: [u64; 1],
}

/// The kernel's counters.
#[repr(C, align(64))]
pub struct KernelCounters {
    /// How many calls took the global lock. Written only with it held.
    pub slow_calls: AtomicU64,
    /// Domains made, at boot or by `DOMAIN_CREATE`. Written only with the
    /// global lock held, as `domains_ended` is.
    pub domains_created: AtomicU64,
    /// Domains ended, by how (`abi::domain::how`, from `EXIT` on).
    pub domains_ended: [AtomicU64; REASONS],
    /// Budgets destroyed by `DESTROY`, and the steps it took (`teardown`).
    /// Written only with the global lock held, as the objects reclaimed are.
    pub budgets_destroyed: AtomicU64,
    pub teardown_steps: AtomicU64,
    /// Objects `DESTROY` destroyed, by `Reclaimed`.
    pub reclaimed: [AtomicU64; RECLAIMED],
    /// `REVOKE` calls that named a capability, the table capabilities they
    /// deleted, and how often one left the lock with work still to do. Written
    /// only with the global lock held.
    pub revocations: AtomicU64,
    pub capabilities_revoked: AtomicU64,
    pub revocation_preemptions: AtomicU64,
    /// How often a `DELETE` left the lock with mappings still to remove.
    pub deletion_preemptions: AtomicU64,
}

/// A counter no model is to interleave: the standard atomic under loom too.
///
/// For the global lock's counts only. Nothing is published or decided by them
/// and no model reads them. As loom's atomics they took the scheduler's models
/// from seconds to minutes: every hold of the lock writes some after the lock
/// is let go, which loom interleaves (the models' threads all say they are core
/// 0, so they meet in one slot), and there are thousands of words to build for
/// each interleaving.
type Statistic = core::sync::atomic::AtomicU64;

/// `add` and `get` for a `Statistic`.
#[inline]
fn tally(word: &Statistic, n: u64) {
    if cfg!(feature = "no-metrics") {
        return;
    }
    word.store(word.load(Relaxed).wrapping_add(n), Relaxed);
}

#[inline]
fn tallied(word: &Statistic) -> u64 {
    word.load(Relaxed)
}

/// What a core has counted of the global lock, for one kind of hold.
#[repr(C, align(64))]
pub struct LockSlot {
    pub acquisitions: Statistic,
    /// Of those, the ones that found the lock held and waited.
    pub contended: Statistic,
    pub wait_ns: Statistic,
    pub hold_ns: Statistic,
    /// The waits and holds by `time_bucket`; an acquisition that did not
    /// wait is in the first bucket of the waits.
    pub wait: [Statistic; BUCKETS],
    pub hold: [Statistic; BUCKETS],
}

/// Everything one core counts for the scheduler.
#[repr(C, align(64))]
pub struct CoreCounters {
    pub threads: [ThreadSlot; MAX_THREADS],
    pub domains: [DomainSlot; MAX_DOMAINS],
    pub kernel: KernelSlot,
    pub global_lock: [LockSlot; LOCK_KINDS],
    /// Entries to the world lock shared, by kind as `global_lock` is: a wait is
    /// for an exclusive holder, a hold is the section's.
    pub shared_lock: [LockSlot; LOCK_KINDS],
    /// Budget locks taken by calls in shared sections (a call in the
    /// exclusive form takes them uncontended, so they are not counted).
    pub budget_lock: LockSlot,
    /// Region faults that fell back to the exclusive path, by
    /// `RegionFallback`. None in the exclusive form.
    pub region_fallbacks: [AtomicU64; REGION_FALLBACKS],
}

/// What a core counts about itself.
#[repr(C, align(64))]
pub struct CoreSlot {
    /// Nanoseconds spent idle, asleep waiting for work.
    pub idle_ns: AtomicU64,
    /// Interrupts taken while running a program.
    pub interrupts: AtomicU64,
    /// Interrupts this core sent to others to make them look at their queues.
    pub kicks: AtomicU64,
    /// Rounds of unmapping pages that this core made others forget.
    pub shootdowns_sent: AtomicU64,
    /// Times this core flushed its cached translations before running a
    /// domain, because pages were unmapped from it (`Shootdown`), or it is the
    /// first run since the domain's slot was reused.
    pub shootdowns_received: AtomicU64,
    /// Nanoseconds this core spent in shootdowns it sent, and their histogram
    /// by `time_bucket`.
    pub shootdown_wait_ns: AtomicU64,
    pub shootdown_wait: [AtomicU64; BUCKETS],
    /// Shootdowns by how many cores they interrupted (`count_bucket`).
    pub shootdown_cores: [AtomicU64; CORE_BUCKETS],
    /// Shootdowns by how many pages they were for (`count_bucket`); those for
    /// no pages (I/O ports) are in the first.
    pub shootdown_pages: [AtomicU64; PAGE_BUCKETS],
    _pad: [u64; 3],
}

/// Buckets of counts: 0, 1, 2-3, 4-7 and so on; the last takes all above.
pub const CORE_BUCKETS: usize = 8;
pub const PAGE_BUCKETS: usize = 12;

/// The bucket of count `n` in a histogram of `buckets`.
pub fn count_bucket(n: usize, buckets: usize) -> usize {
    ((usize::BITS - n.leading_zeros()) as usize).min(buckets - 1)
}

/// What all cores counted of the shootdowns they sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShootdownTotals {
    pub wait_ns: u64,
    pub wait: [u64; BUCKETS],
    pub cores: [u64; CORE_BUCKETS],
    pub pages: [u64; PAGE_BUCKETS],
}

#[cfg(not(loom))]
const _: () = {
    // The layout a reader relies on, version 1.
    assert!(core::mem::size_of::<ThreadSlot>() == 448);
    assert!(core::mem::size_of::<DomainSlot>() == 64);
    assert!(core::mem::size_of::<KernelSlot>() == 64);
    assert!(core::mem::size_of::<CoreSlot>() == 448);
    assert!(core::mem::size_of::<ThreadCounters>() == 64);
    assert!(core::mem::size_of::<DomainCounters>() == 64);
    assert!(core::mem::size_of::<LockSlot>() == 448);
    assert!(core::mem::align_of::<ThreadSlot>() == 64);
    assert!(core::mem::offset_of!(ThreadSlot, syscalls) == 64);
};

impl ThreadSlot {
    new_fn! {
        #[cfg(any(test, feature = "fake"))]
        fn new() -> ThreadSlot {
            ThreadSlot {
                epoch: AtomicU64::new(0),
                cpu_ns: AtomicU64::new(0),
                runs: AtomicU64::new(0),
                ipc_sent: AtomicU64::new(0),
                ipc_received: AtomicU64::new(0),
                faults: AtomicU64::new(0),
                preemptions: AtomicU64::new(0),
                migrations: AtomicU64::new(0),
                syscalls: array_of!(CALLS, AtomicU64::new(0)),
            }
        }
    }

    /// Makes the slot ready for thread generation `generation`: false if it
    /// holds a newer one, which the caller must not count into. Called only
    /// by the slot's core.
    fn open(&self, generation: u64) -> bool {
        let epoch = get(&self.epoch);
        if epoch == generation {
            return true;
        }
        if epoch > generation {
            return false;
        }
        self.epoch.store(RESETTING, Relaxed);
        fence(Release);
        for word in [
            &self.cpu_ns,
            &self.runs,
            &self.ipc_sent,
            &self.ipc_received,
            &self.faults,
            &self.preemptions,
            &self.migrations,
        ] {
            word.store(0, Relaxed);
        }
        for word in &self.syscalls {
            word.store(0, Relaxed);
        }
        self.epoch.store(generation, Release);
        true
    }

    /// Adds this slot's counts to `totals` if it is of `generation`.
    fn sum_into(&self, generation: u64, totals: &mut ThreadTotals) {
        let before = self.epoch.load(Acquire);
        if before != generation {
            return;
        }
        let mut seen = ThreadTotals {
            cpu_ns: get(&self.cpu_ns),
            runs: get(&self.runs),
            ipc_sent: get(&self.ipc_sent),
            ipc_received: get(&self.ipc_received),
            faults: get(&self.faults),
            preemptions: get(&self.preemptions),
            migrations: get(&self.migrations),
            syscalls: 0,
        };
        for word in &self.syscalls {
            seen.syscalls += get(word);
        }
        fence(Acquire);
        if self.epoch.load(Relaxed) == before {
            totals.add(&seen);
        }
    }
}

impl DomainSlot {
    new_fn! {
        #[cfg(any(test, feature = "fake"))]
        fn new() -> DomainSlot {
            DomainSlot {
                epoch: AtomicU64::new(0),
                cpu_ns: AtomicU64::new(0),
                runs: AtomicU64::new(0),
                syscalls: AtomicU64::new(0),
                ipc_sent: AtomicU64::new(0),
                ipc_received: AtomicU64::new(0),
                faults: AtomicU64::new(0),
                preemptions: AtomicU64::new(0),
            }
        }
    }

    /// As `ThreadSlot::open`.
    fn open(&self, generation: u64) -> bool {
        let epoch = get(&self.epoch);
        if epoch == generation {
            return true;
        }
        if epoch > generation {
            return false;
        }
        self.epoch.store(RESETTING, Relaxed);
        fence(Release);
        for word in [
            &self.cpu_ns,
            &self.runs,
            &self.syscalls,
            &self.ipc_sent,
            &self.ipc_received,
            &self.faults,
            &self.preemptions,
        ] {
            word.store(0, Relaxed);
        }
        self.epoch.store(generation, Release);
        true
    }

    /// The slot's counts, if it is of `generation` and was not being reused
    /// while they were read.
    fn read(&self, generation: u64) -> Option<DomainTotals> {
        let before = self.epoch.load(Acquire);
        if before != generation {
            return None;
        }
        let seen = DomainTotals {
            cpu_ns: get(&self.cpu_ns),
            runs: get(&self.runs),
            syscalls: get(&self.syscalls),
            ipc_sent: get(&self.ipc_sent),
            ipc_received: get(&self.ipc_received),
            faults: get(&self.faults),
            preemptions: get(&self.preemptions),
        };
        fence(Acquire);
        (self.epoch.load(Relaxed) == before).then_some(seen)
    }
}

impl KernelSlot {
    new_fn! {
        #[cfg(any(test, feature = "fake"))]
        fn new() -> KernelSlot {
            KernelSlot {
                fast_calls: AtomicU64::new(0),
                fast_replies: AtomicU64::new(0),
                overruns: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                replenishments: AtomicU64::new(0),
                refused: AtomicU64::new(0),
                console_on_reserved: AtomicU64::new(0),
                _pad: [0; 1],
            }
        }
    }
}

impl CoreSlot {
    new_fn! {
        /// Nothing counted.
        pub fn new() -> CoreSlot {
            CoreSlot {
                idle_ns: AtomicU64::new(0),
                interrupts: AtomicU64::new(0),
                kicks: AtomicU64::new(0),
                shootdowns_sent: AtomicU64::new(0),
                shootdowns_received: AtomicU64::new(0),
                shootdown_wait_ns: AtomicU64::new(0),
                shootdown_wait: array_of!(BUCKETS, AtomicU64::new(0)),
                shootdown_cores: array_of!(CORE_BUCKETS, AtomicU64::new(0)),
                shootdown_pages: array_of!(PAGE_BUCKETS, AtomicU64::new(0)),
                _pad: [0; 3],
            }
        }
    }
}

impl LockSlot {
    /// One acquisition: it waited `wait_ns` if that is `Some`, and held for
    /// `hold_ns`. Only the core this slot is of writes it.
    fn count(&self, wait_ns: Option<u64>, hold_ns: u64) {
        tally(&self.acquisitions, 1);
        let waited = wait_ns.unwrap_or(0);
        if wait_ns.is_some() {
            tally(&self.contended, 1);
            tally(&self.wait_ns, waited);
        }
        tally(&self.wait[time_bucket(waited)], 1);
        tally(&self.hold_ns, hold_ns);
        tally(&self.hold[time_bucket(hold_ns)], 1);
    }

    new_fn! {
        #[cfg(any(test, feature = "fake"))]
        fn new() -> LockSlot {
            LockSlot {
                acquisitions: Statistic::new(0),
                contended: Statistic::new(0),
                wait_ns: Statistic::new(0),
                hold_ns: Statistic::new(0),
                wait: array_of!(BUCKETS, Statistic::new(0)),
                hold: array_of!(BUCKETS, Statistic::new(0)),
            }
        }
    }
}

#[cfg(any(test, feature = "fake"))]
impl Default for CoreCounters {
    fn default() -> Self {
        CoreCounters::new()
    }
}

#[cfg(any(test, feature = "fake"))]
impl CoreCounters {
    fn new() -> CoreCounters {
        CoreCounters {
            threads: array_of!(MAX_THREADS, ThreadSlot::new()),
            domains: array_of!(MAX_DOMAINS, DomainSlot::new()),
            kernel: KernelSlot::new(),
            global_lock: array_of!(LOCK_KINDS, LockSlot::new()),
            shared_lock: array_of!(LOCK_KINDS, LockSlot::new()),
            budget_lock: LockSlot::new(),
            region_fallbacks: array_of!(REGION_FALLBACKS, AtomicU64::new(0)),
        }
    }
}

/// What all cores counted of the global lock, for one kind of hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockTotals {
    pub acquisitions: u64,
    pub contended: u64,
    pub wait_ns: u64,
    pub hold_ns: u64,
    pub wait: [u64; BUCKETS],
    pub hold: [u64; BUCKETS],
}

impl LockTotals {
    /// The upper end in nanoseconds of the bucket that holds the `percent`th
    /// percentile of `histogram`; 0 if it is empty.
    pub fn percentile(histogram: &[u64; BUCKETS], percent: u64) -> u64 {
        let total: u64 = histogram.iter().sum();
        let mut seen = 0;
        for (bucket, &count) in histogram.iter().enumerate() {
            seen += count;
            if total > 0 && seen * 100 >= total * percent {
                return if bucket == 0 { 0 } else { (1u64 << bucket) - 1 };
            }
        }
        0
    }
}

/// A thread's counters, summed over the cores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadTotals {
    pub cpu_ns: u64,
    pub runs: u64,
    pub ipc_sent: u64,
    pub ipc_received: u64,
    pub faults: u64,
    pub preemptions: u64,
    pub migrations: u64,
    /// All system calls, the unknown ones too.
    pub syscalls: u64,
}

impl ThreadTotals {
    fn add(&mut self, other: &ThreadTotals) {
        self.cpu_ns += other.cpu_ns;
        self.runs += other.runs;
        self.ipc_sent += other.ipc_sent;
        self.ipc_received += other.ipc_received;
        self.faults += other.faults;
        self.preemptions += other.preemptions;
        self.migrations += other.migrations;
        self.syscalls += other.syscalls;
    }
}

/// A domain's counters, summed over the cores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomainTotals {
    pub cpu_ns: u64,
    pub runs: u64,
    pub syscalls: u64,
    pub ipc_sent: u64,
    pub ipc_received: u64,
    pub faults: u64,
    pub preemptions: u64,
}

impl DomainTotals {
    fn add(&mut self, other: &DomainTotals) {
        self.cpu_ns += other.cpu_ns;
        self.runs += other.runs;
        self.syscalls += other.syscalls;
        self.ipc_sent += other.ipc_sent;
        self.ipc_received += other.ipc_received;
        self.faults += other.faults;
        self.preemptions += other.preemptions;
    }
}

/// One core's counters about itself, as read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreTotals {
    pub idle_ns: u64,
    pub interrupts: u64,
    pub kicks: u64,
    pub shootdowns_sent: u64,
    pub shootdowns_received: u64,
}

/// The counters of the scheduler's threads and domains, and of the kernel's
/// calls. Part of `Scheduler`; the kernel's own, per core, are `CoreMetrics`.
pub struct Metrics {
    threads: [ThreadCounters; MAX_THREADS],
    domains: [DomainCounters; MAX_DOMAINS],
    kernel: KernelCounters,
    /// One per core, given at boot.
    installed: BootCell<&'static [CoreCounters]>,
    /// The fakes' and tests' own, for `FAKE_CORES` cores, made when first
    /// needed and freed with this.
    #[cfg(any(test, feature = "fake"))]
    own: std::sync::OnceLock<std::boxed::Box<[CoreCounters]>>,
}

impl Metrics {
    new_fn! {
        /// All counters zero, with no core's counters until `install`.
        pub fn new() -> Metrics {
            let metrics = Metrics {
                threads: array_of!(
                    MAX_THREADS,
                    ThreadCounters {
                        generation: AtomicU64::new(0),
                    }
                ),
                domains: array_of!(
                    MAX_DOMAINS,
                    DomainCounters {
                        generation: AtomicU64::new(0),
                        mapped_into: AtomicU64::new(0),
                        given: AtomicU64::new(0),
                        faults_delivered: AtomicU64::new(0),
                        faults_resumed: AtomicU64::new(0),
                        faults_ended: AtomicU64::new(0),
                        faults_unhandled: AtomicU64::new(0),
                        faults_recovered: AtomicU64::new(0),
                    }
                ),
                kernel: KernelCounters {
                    slow_calls: AtomicU64::new(0),
                    domains_created: AtomicU64::new(0),
                    domains_ended: array_of!(REASONS, AtomicU64::new(0)),
                    budgets_destroyed: AtomicU64::new(0),
                    teardown_steps: AtomicU64::new(0),
                    reclaimed: array_of!(RECLAIMED, AtomicU64::new(0)),
                    revocations: AtomicU64::new(0),
                    capabilities_revoked: AtomicU64::new(0),
                    revocation_preemptions: AtomicU64::new(0),
                    deletion_preemptions: AtomicU64::new(0),
                },
                installed: BootCell::new(),
                #[cfg(any(test, feature = "fake"))]
                own: std::sync::OnceLock::new(),
            };
            // A model's atomics are made before its threads are.
            #[cfg(loom)]
            metrics.cores();
            metrics
        }
    }

    /// Gives the counters their memory, one element a core, all zero. Once,
    /// before any core counts.
    pub fn install(&self, cores: &'static [CoreCounters]) {
        self.installed.set(cores);
    }

    /// The cores' counters: none before `install`, except in a fake.
    fn cores(&self) -> &[CoreCounters] {
        match self.installed.get() {
            Some(cores) => cores,
            #[cfg(any(test, feature = "fake"))]
            None => self.own.get_or_init(|| (0..FAKE_CORES).map(|_| CoreCounters::new()).collect()),
            #[cfg(not(any(test, feature = "fake")))]
            None => &[],
        }
    }

    /// Core `core` held the global lock for `hold_ns` nanoseconds, for `kind`
    /// (`bucket` of a call, or `LOCK_*`), after waiting `wait_ns` for it, if it
    /// waited at all.
    pub fn global_lock(&self, core: usize, kind: usize, wait_ns: Option<u64>, hold_ns: u64) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        let Some(counters) = self.cores().get(core) else {
            return;
        };
        counters.global_lock[kind].count(wait_ns, hold_ns);
    }

    /// Core `core` was in a shared section of the world lock for `hold_ns`
    /// nanoseconds, for `kind`, after waiting `wait_ns` for an exclusive holder,
    /// if it waited at all.
    pub fn shared_lock(&self, core: usize, kind: usize, wait_ns: Option<u64>, hold_ns: u64) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(counters) = self.cores().get(core) {
            counters.shared_lock[kind].count(wait_ns, hold_ns);
        }
    }

    /// Core `core` held a budget's lock for `hold_ns` nanoseconds, after
    /// waiting `wait_ns` for it, if it waited at all.
    pub fn budget_lock(&self, core: usize, wait_ns: Option<u64>, hold_ns: u64) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(counters) = self.cores().get(core) {
            counters.budget_lock.count(wait_ns, hold_ns);
        }
    }

    /// A region fault on `core` took the exclusive path.
    pub fn region_fallback(&self, core: usize, why: RegionFallback) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(counters) = self.cores().get(core) {
            add(&counters.region_fallbacks[why as usize], 1);
        }
    }

    /// What all cores counted of the global lock for `kind`.
    pub fn global_lock_totals(&self, kind: usize) -> LockTotals {
        self.lock_totals(|counters| &counters.global_lock[kind])
    }

    /// What all cores counted of shared entries to the world lock for `kind`.
    pub fn shared_lock_totals(&self, kind: usize) -> LockTotals {
        self.lock_totals(|counters| &counters.shared_lock[kind])
    }

    /// What all cores counted of budget locks.
    pub fn budget_lock_totals(&self) -> LockTotals {
        self.lock_totals(|counters| &counters.budget_lock)
    }

    /// How many region faults all cores sent the exclusive way for `why`.
    pub fn region_fallbacks(&self, why: RegionFallback) -> u64 {
        self.cores()
            .iter()
            .map(|counters| get(&counters.region_fallbacks[why as usize]))
            .sum()
    }

    fn lock_totals(&self, slot: impl Fn(&CoreCounters) -> &LockSlot) -> LockTotals {
        let mut totals = LockTotals::default();
        for counters in self.cores() {
            let slot = slot(counters);
            totals.acquisitions += tallied(&slot.acquisitions);
            totals.contended += tallied(&slot.contended);
            totals.wait_ns += tallied(&slot.wait_ns);
            totals.hold_ns += tallied(&slot.hold_ns);
            for bucket in 0..BUCKETS {
                totals.wait[bucket] += tallied(&slot.wait[bucket]);
                totals.hold[bucket] += tallied(&slot.hold[bucket]);
            }
        }
        totals
    }

    // What the scheduler and the kernel's run loop record. Each takes the core
    // that is making the call, which is the only writer of its slots.

    /// A new thread has taken thread slot `slot`, as generation `generation`:
    /// its counts start at zero. Called with the global lock held.
    pub fn thread_started(&self, slot: usize, generation: u64) {
        self.threads[slot].generation.store(generation, Release);
    }

    /// A new domain has taken domain slot `domain`: its counts start at zero.
    /// Called with the global lock held.
    pub fn domain_started(&self, domain: usize) {
        let counters = &self.domains[domain];
        counters.mapped_into.store(0, Relaxed);
        counters.given.store(0, Relaxed);
        for word in [
            &counters.faults_delivered,
            &counters.faults_resumed,
            &counters.faults_ended,
            &counters.faults_unhandled,
            &counters.faults_recovered,
        ] {
            word.store(0, Relaxed);
        }
        counters
            .generation
            .store(get(&counters.generation) + 1, Release);
        add(&self.kernel.domains_created, 1);
    }

    /// A domain ended as `how` (`abi::domain::how`) says. Called with the
    /// global lock held.
    pub fn domain_ended(&self, how: u64) {
        add(&self.kernel.domains_ended[how as usize - 1], 1);
    }

    /// A `MAP_INTO` mapped into domain slot `domain`. Called with the global
    /// lock held.
    /// A budget was destroyed; the global lock is held, as for the next two.
    pub fn budget_destroyed(&self) {
        add(&self.kernel.budgets_destroyed, 1);
    }

    pub fn teardown_step(&self) {
        add(&self.kernel.teardown_steps, 1);
    }

    pub fn object_reclaimed(&self, kind: Reclaimed) {
        add(&self.kernel.reclaimed[kind as usize], 1);
    }

    /// A `REVOKE` began; the global lock is held, as for the next two.
    pub fn revocation(&self) {
        add(&self.kernel.revocations, 1);
    }

    pub fn capability_revoked(&self) {
        add(&self.kernel.capabilities_revoked, 1);
    }

    pub fn revocation_preempted(&self) {
        add(&self.kernel.revocation_preemptions, 1);
    }

    pub fn deletion_preempted(&self) {
        add(&self.kernel.deletion_preemptions, 1);
    }

    pub fn mapped_into(&self, domain: usize) {
        add(&self.domains[domain].mapped_into, 1);
    }

    /// A `DOMAIN_GIVE` gave domain slot `domain` a capability. Called with the
    /// global lock held.
    pub fn given(&self, domain: usize) {
        add(&self.domains[domain].given, 1);
    }

    /// A fault of a thread of domain slot `domain` reached a handler, was
    /// answered by resuming or by ending, or had none. All are called with the
    /// global lock held.
    pub fn fault_delivered(&self, domain: usize) {
        add(&self.domains[domain].faults_delivered, 1);
    }

    pub fn fault_resumed(&self, domain: usize) {
        add(&self.domains[domain].faults_resumed, 1);
    }

    pub fn fault_ended(&self, domain: usize) {
        add(&self.domains[domain].faults_ended, 1);
    }

    pub fn fault_unhandled(&self, domain: usize) {
        add(&self.domains[domain].faults_unhandled, 1);
    }

    /// A data fault of a thread of domain slot `domain` was inside its
    /// recovery range, and the thread ran on. Called with the global lock
    /// held.
    pub fn fault_recovered(&self, domain: usize) {
        add(&self.domains[domain].faults_recovered, 1);
    }

    /// Faults the recovery range of the domain in slot `domain` took.
    pub fn domain_faults_recovered(&self, domain: usize) -> u64 {
        get(&self.domains[domain].faults_recovered)
    }

    /// (delivered, resumed, ended, unhandled) for the domain in slot `domain`
    /// now.
    pub fn domain_faults(&self, domain: usize) -> [u64; 4] {
        let counters = &self.domains[domain];
        [
            get(&counters.faults_delivered),
            get(&counters.faults_resumed),
            get(&counters.faults_ended),
            get(&counters.faults_unhandled),
        ]
    }

    /// Domains made since boot.
    pub fn domains_created(&self) -> u64 {
        get(&self.kernel.domains_created)
    }

    /// Domains ended as `how` (`abi::domain::how`, not `NONE`).
    pub fn domains_ended(&self, how: u64) -> u64 {
        get(&self.kernel.domains_ended[how as usize - 1])
    }

    /// (`MAP_INTO`s into, capabilities given to) the domain in slot `domain`
    /// now.
    pub fn domain_setup(&self, domain: usize) -> (u64, u64) {
        let counters = &self.domains[domain];
        (get(&counters.mapped_into), get(&counters.given))
    }

    fn thread_slot(&self, core: usize, thread: ThreadId) -> Option<&ThreadSlot> {
        let slot = &self.cores().get(core)?.threads[thread.slot];
        slot.open(thread.generation).then_some(slot)
    }

    fn domain_slot(&self, core: usize, domain: usize) -> Option<&DomainSlot> {
        let slot = &self.cores().get(core)?.domains[domain];
        slot.open(get(&self.domains[domain].generation))
            .then_some(slot)
    }

    /// `core` took `thread` of `domain` up to run.
    pub fn ran(&self, core: usize, thread: ThreadId, domain: usize) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.runs, 1);
        }
        if let Some(slot) = self.domain_slot(core, domain) {
            add(&slot.runs, 1);
        }
    }

    /// `core` took `thread` up after it last ran on another core.
    pub fn migrated(&self, core: usize, thread: ThreadId) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.migrations, 1);
        }
    }

    /// `core` ran `thread` of `domain` for `ns` more nanoseconds.
    pub fn cpu(&self, core: usize, thread: ThreadId, domain: usize, ns: u64) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.cpu_ns, ns);
        }
        if let Some(slot) = self.domain_slot(core, domain) {
            add(&slot.cpu_ns, ns);
        }
    }

    /// The timer took `core` from `thread` of `domain`.
    pub fn preempted(&self, core: usize, thread: ThreadId, domain: usize) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.preemptions, 1);
        }
        if let Some(slot) = self.domain_slot(core, domain) {
            add(&slot.preemptions, 1);
        }
    }

    /// `thread` of `domain` took a fault on `core`.
    pub fn fault(&self, core: usize, thread: ThreadId, domain: usize) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.faults, 1);
        }
        if let Some(slot) = self.domain_slot(core, domain) {
            add(&slot.faults, 1);
        }
    }

    /// `thread` of `domain` made system call `number` on `core`.
    pub fn syscall(&self, core: usize, thread: ThreadId, domain: usize, number: u64) {
        if cfg!(feature = "no-metrics") {
            return;
        }
        use abi::call::{CALL, REPLY, REPLY_RECEIVE, RECEIVE, SEND};
        let sends = matches!(number, CALL | SEND | REPLY | REPLY_RECEIVE) as u64;
        let receives = matches!(number, RECEIVE | REPLY_RECEIVE) as u64;
        if let Some(slot) = self.thread_slot(core, thread) {
            add(&slot.syscalls[bucket(number)], 1);
            if sends | receives != 0 {
                add(&slot.ipc_sent, sends);
                add(&slot.ipc_received, receives);
            }
        }
        if let Some(slot) = self.domain_slot(core, domain) {
            add(&slot.syscalls, 1);
            if sends | receives != 0 {
                add(&slot.ipc_sent, sends);
                add(&slot.ipc_received, receives);
            }
        }
    }

    /// `core` handed a `CALL` straight to a waiting server.
    pub fn fast_call(&self, core: usize) {
        if let Some(counters) = self.cores().get(core) {
            add(&counters.kernel.fast_calls, 1);
        }
    }

    /// `core` handed a `REPLY_RECEIVE` straight to a waiting caller.
    pub fn fast_reply(&self, core: usize) {
        if let Some(counters) = self.cores().get(core) {
            add(&counters.kernel.fast_replies, 1);
        }
    }

    /// `core` set a thread aside, out of budget, `overruns` times; saw
    /// `misses` periods missed; and put `replenishments` threads back.
    pub fn budget_events(&self, core: usize, overruns: u64, misses: u64, replenishments: u64) {
        if overruns | misses | replenishments == 0 {
            return;
        }
        if let Some(counters) = self.cores().get(core) {
            add(&counters.kernel.overruns, overruns);
            add(&counters.kernel.misses, misses);
            add(&counters.kernel.replenishments, replenishments);
        }
    }

    /// `core` refused `refused` budgets or shares, and wrote to the console
    /// `console` times while it held an admitted context.
    pub fn admission_events(&self, core: usize, refused: u64, console: u64) {
        if let Some(counters) = self.cores().get(core) {
            add(&counters.kernel.refused, refused);
            add(&counters.kernel.console_on_reserved, console);
        }
    }

    /// Budgets and shares refused, and console writes on cores that held
    /// an admitted context, over all cores.
    pub fn admission_totals(&self) -> (u64, u64) {
        self.cores().iter().fold((0, 0), |(r, c), core| {
            (r + get(&core.kernel.refused), c + get(&core.kernel.console_on_reserved))
        })
    }

    /// A call took the global lock, which the caller holds.
    pub fn slow_call(&self) {
        add(&self.kernel.slow_calls, 1);
    }

    // Reading.

    /// Thread slot `slot`'s counts, for the thread there now.
    pub fn thread(&self, slot: usize) -> ThreadTotals {
        let counters = &self.threads[slot];
        let generation = counters.generation.load(Acquire);
        let mut totals = ThreadTotals::default();
        for core in self.cores() {
            core.threads[slot].sum_into(generation, &mut totals);
        }
        totals
    }

    /// Only the CPU time of the thread in slot `slot`: what `thread` says of it,
    /// read the same way, without summing the call counts.
    pub fn thread_cpu_ns(&self, slot: usize) -> u64 {
        let counters = &self.threads[slot];
        let generation = counters.generation.load(Acquire);
        let mut total = 0;
        for counters in self.cores() {
            let core = &counters.threads[slot];
            let before = core.epoch.load(Acquire);
            if before != generation {
                continue;
            }
            let seen = get(&core.cpu_ns);
            fence(Acquire);
            if core.epoch.load(Relaxed) == before {
                total += seen;
            }
        }
        total
    }

    /// How many times the thread in slot `slot` made system call `number`
    /// (counted with the unknown calls if it is not one).
    pub fn thread_syscalls(&self, slot: usize, number: u64) -> u64 {
        let counters = &self.threads[slot];
        let generation = counters.generation.load(Acquire);
        self.cores()
            .iter()
            .map(|core| &core.threads[slot])
            .filter(|core| core.epoch.load(Acquire) == generation)
            .map(|core| get(&core.syscalls[bucket(number)]))
            .sum()
    }

    /// Domain slot `domain`'s counts, for the domain there now.
    pub fn domain(&self, domain: usize) -> DomainTotals {
        let counters = &self.domains[domain];
        let generation = counters.generation.load(Acquire);
        let mut totals = DomainTotals::default();
        for core in self.cores() {
            if let Some(seen) = core.domains[domain].read(generation) {
                totals.add(&seen);
            }
        }
        totals
    }

    /// The cores the domain in slot `domain` has run on, lowest first.
    pub fn domain_cores(&self, domain: usize) -> impl Iterator<Item = usize> + '_ {
        let generation = self.domains[domain].generation.load(Acquire);
        self.cores().iter().enumerate().filter_map(move |(core, counters)| {
            counters.domains[domain]
                .read(generation)
                .is_some_and(|seen| seen.runs != 0)
                .then_some(core)
        })
    }

    /// `CALL`s handed straight to a waiting server, on all cores.
    pub fn fast_calls(&self) -> u64 {
        self.cores().iter().map(|core| get(&core.kernel.fast_calls)).sum()
    }

    /// `REPLY_RECEIVE`s handed straight to a waiting caller, on all cores.
    pub fn fast_replies(&self) -> u64 {
        self.cores().iter().map(|core| get(&core.kernel.fast_replies)).sum()
    }

    /// Overruns, missed periods and replenishments (`budget_events`), on all
    /// cores.
    pub fn budget_totals(&self) -> (u64, u64, u64) {
        self.cores().iter().fold((0, 0, 0), |(o, m, r), core| {
            (
                o + get(&core.kernel.overruns),
                m + get(&core.kernel.misses),
                r + get(&core.kernel.replenishments),
            )
        })
    }

    /// Calls that took the global lock.
    /// Budgets destroyed by `DESTROY`.
    pub fn budgets_destroyed(&self) -> u64 {
        get(&self.kernel.budgets_destroyed)
    }

    /// Steps teardown has taken, over every `DESTROY`.
    pub fn teardown_steps(&self) -> u64 {
        get(&self.kernel.teardown_steps)
    }

    /// Objects of `kind` that teardown destroyed.
    pub fn reclaimed(&self, kind: Reclaimed) -> u64 {
        get(&self.kernel.reclaimed[kind as usize])
    }

    /// `REVOKE` calls that named a capability.
    pub fn revocations(&self) -> u64 {
        get(&self.kernel.revocations)
    }

    /// Table capabilities that `REVOKE` deleted.
    pub fn capabilities_revoked(&self) -> u64 {
        get(&self.kernel.capabilities_revoked)
    }

    /// Times a `REVOKE` left the lock with work still to do.
    pub fn revocation_preemptions(&self) -> u64 {
        get(&self.kernel.revocation_preemptions)
    }

    /// Times a `DELETE` left the lock with mappings still to remove.
    pub fn deletion_preemptions(&self) -> u64 {
        get(&self.kernel.deletion_preemptions)
    }

    pub fn slow_calls(&self) -> u64 {
        get(&self.kernel.slow_calls)
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// What each core counts about itself, which is all in the kernel's run loop
/// and interrupt paths, in the slots the kernel gives, one a core.
pub struct CoreMetrics<'a> {
    cores: &'a [CoreSlot],
}

impl<'a> CoreMetrics<'a> {
    pub const fn new(cores: &'a [CoreSlot]) -> Self {
        CoreMetrics { cores }
    }

    /// `core` slept for `ns` nanoseconds with nothing to run.
    pub fn idle(&self, core: usize, ns: u64) {
        add(&self.cores[core].idle_ns, ns);
    }

    /// `core` took an interrupt while running a program.
    pub fn interrupt(&self, core: usize) {
        add(&self.cores[core].interrupts, 1);
    }

    /// `core` interrupted another to make it look at its queue.
    pub fn kick(&self, core: usize) {
        add(&self.cores[core].kicks, 1);
    }

    /// `core` unmapped pages and made the other cores forget them.
    pub fn shootdown_sent(&self, core: usize) {
        add(&self.cores[core].shootdowns_sent, 1);
    }

    /// `core` flushed its translations because of another's shootdown.
    pub fn shootdown_received(&self, core: usize) {
        add(&self.cores[core].shootdowns_received, 1);
    }

    /// A shootdown `core` sent, for `pages` pages, interrupted `interrupted`
    /// cores and took `wait_ns` nanoseconds.
    pub fn shootdown_waited(&self, core: usize, interrupted: usize, pages: usize, wait_ns: u64) {
        let slot = &self.cores[core];
        add(&slot.shootdown_wait_ns, wait_ns);
        add(&slot.shootdown_wait[time_bucket(wait_ns)], 1);
        add(&slot.shootdown_cores[count_bucket(interrupted, CORE_BUCKETS)], 1);
        add(&slot.shootdown_pages[count_bucket(pages, PAGE_BUCKETS)], 1);
    }

    pub fn shootdown_totals(&self) -> ShootdownTotals {
        let mut sum = ShootdownTotals::default();
        for slot in self.cores {
            sum.wait_ns += get(&slot.shootdown_wait_ns);
            for (to, from) in sum.wait.iter_mut().zip(&slot.shootdown_wait) {
                *to += get(from);
            }
            for (to, from) in sum.cores.iter_mut().zip(&slot.shootdown_cores) {
                *to += get(from);
            }
            for (to, from) in sum.pages.iter_mut().zip(&slot.shootdown_pages) {
                *to += get(from);
            }
        }
        sum
    }

    /// What `core` has counted.
    pub fn core(&self, core: usize) -> CoreTotals {
        let slot = &self.cores[core];
        CoreTotals {
            idle_ns: get(&slot.idle_ns),
            interrupts: get(&slot.interrupts),
            kicks: get(&slot.kicks),
            shootdowns_sent: get(&slot.shootdowns_sent),
            shootdowns_received: get(&slot.shootdowns_received),
        }
    }

    /// What all cores have counted together.
    pub fn total(&self) -> CoreTotals {
        (0..self.cores.len()).fold(CoreTotals::default(), |sum, core| {
            let one = self.core(core);
            CoreTotals {
                idle_ns: sum.idle_ns + one.idle_ns,
                interrupts: sum.interrupts + one.interrupts,
                kicks: sum.kicks + one.kicks,
                shootdowns_sent: sum.shootdowns_sent + one.shootdowns_sent,
                shootdowns_received: sum.shootdowns_received + one.shootdowns_received,
            }
        })
    }
}

#[cfg(any(test, feature = "fake"))]
impl CoreMetrics<'static> {
    /// Slots for `cores` cores, in storage that is never given back.
    pub fn leaked(cores: usize) -> Self {
        CoreMetrics::new(crate::cores::leaked(cores, |_| CoreSlot::new()))
    }
}

/// Prints the cores a domain ran on, as "0, 2", or "none".
pub struct Cores<'a>(pub &'a Metrics, pub usize);

impl fmt::Display for Cores<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for core in self.0.domain_cores(self.1) {
            write!(f, "{}{core}", if first { "" } else { ", " })?;
            first = false;
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

/// Prints nanoseconds as milliseconds with three decimals: "12.345 ms".
pub struct Millis(pub u64);

impl fmt::Display for Millis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:03} ms", self.0 / 1_000_000, self.0 / 1_000 % 1_000)
    }
}
