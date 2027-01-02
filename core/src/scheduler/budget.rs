//! CPU budgets (`docs/realtime.md` section 7a): the scheduler's side of
//! `reserve`. A context with a thread that runs on it has its account in a table here,
//! one entry a thread slot under a lock of its own, because the core that
//! charges it holds no other lock.
//!
//! What a core does with them:
//!
//! - `charge` wherever it counts CPU time for the thread it holds; the answer
//!   is when to look at that thread again, which goes into its timer.
//! - `yielded` when it gives a thread up to a queue: the answer is which
//!   queue, or that the thread is out of budget and has been set aside.
//! - `replenish` before it looks for work, and `next_replenishment` when it
//!   sets its timer.
//!
//! A thread set aside (*throttled*) is `Ready`, held by no core and on no
//! queue; its bit is set in `throttled` and its account says until when.
//! Whoever ends that (the replenishment, an unbind, a new budget) clears the
//! account's flag under the account's lock and queues the thread, so exactly
//! one does.
//!
//! Locks: an account's ranks just above every thread's, so it is taken with
//! the thread's lock held or alone. The overrun notification of a context is
//! named under a second lock a thread slot, ranked as an interrupt line's
//! binding: signalling takes it and then the notification's, as the delivery
//! of an interrupt does. A wake-up that finds its thread out of budget holds
//! locks above that, so it only marks the overrun, and the next core through
//! `replenish` or `yielded`, which hold nothing, signals it.

use super::*;
use crate::cores::BootCell;
use crate::sync::atomic::Ordering::SeqCst;
use crate::queue::Rank;
use crate::reserve::Account;

/// What a bound scheduling context signals when its thread overruns its
/// budget: the notification's object, which the binding holds a reference
/// to, its slot, and the bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Overrun {
    pub(super) object: ObjectId,
    pub(super) slot: Slot,
    pub(super) bits: u64,
}

/// What one core has to itself for budgets: when the first thread set aside
/// on it is due back.
#[repr(align(64))]
pub struct CoreTime {
    next: AtomicU64,
    /// What the core has admitted (`docs/realtime.md` 7b).
    load: SpinLock<crate::admit::Ledger>,
}

impl CoreTime {
    #[cfg(not(loom))]
    pub const fn new() -> CoreTime {
        CoreTime {
            next: AtomicU64::new(NEVER),
            load: SpinLock::new(crate::admit::Ledger::EMPTY),
        }
    }

    #[cfg(loom)]
    pub fn new() -> CoreTime {
        CoreTime {
            next: AtomicU64::new(NEVER),
            load: SpinLock::new(crate::admit::Ledger::EMPTY),
        }
    }
}

impl Default for CoreTime {
    fn default() -> Self {
        CoreTime::new()
    }
}

/// One `CoreTime` a core, given at boot (`Scheduler::install_times`).
pub(super) struct CoreTimes {
    installed: BootCell<&'static [CoreTime]>,
    /// The fakes' and tests' own, made when first needed.
    #[cfg(any(test, feature = "fake"))]
    own: std::sync::OnceLock<std::boxed::Box<[CoreTime]>>,
}

impl CoreTimes {
    #[cfg(not(loom))]
    pub(super) const fn new() -> Self {
        CoreTimes {
            installed: BootCell::new(),
            #[cfg(any(test, feature = "fake"))]
            own: std::sync::OnceLock::new(),
        }
    }

    /// Not constant: loom's types are built at run time, and before a
    /// model's threads are.
    #[cfg(loom)]
    pub(super) fn new() -> Self {
        let times = CoreTimes {
            installed: BootCell::new(),
            #[cfg(any(test, feature = "fake"))]
            own: std::sync::OnceLock::new(),
        };
        times.all();
        times
    }

    fn all(&self) -> &[CoreTime] {
        match self.installed.get() {
            Some(cores) => cores,
            #[cfg(any(test, feature = "fake"))]
            None => self.own.get_or_init(|| {
                (0..crate::metrics::FAKE_CORES)
                    .map(|_| CoreTime::new())
                    .collect()
            }),
            #[cfg(not(any(test, feature = "fake")))]
            None => &[],
        }
    }
}

/// Where a thread its core gave up goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Yielded {
    /// On `core`'s queue, at `rank`.
    Queue { core: usize, rank: Rank },
    /// Nowhere: it is out of budget and has been set aside until its next
    /// period, when `replenish` queues it.
    Throttled,
}

impl<H: Host> Scheduler<H> {
    /// Gives the scheduler what each core has to itself for budgets, one a
    /// core. Once, at boot, before any thread has a budget.
    pub fn install_times(&self, cores: &'static [CoreTime]) {
        self.times.installed.set(cores);
    }

    /// Does `f` to what `core` has admitted, under its lock; `None` for a
    /// core there is not.
    pub(super) fn with_load<R>(
        &self,
        core: usize,
        f: impl FnOnce(&mut crate::admit::Ledger) -> R,
    ) -> Option<R> {
        let time = self.times.all().get(core)?;
        Some(f(&mut time.load.lock_rank(rank::LOAD)))
    }

    /// What `core` has admitted, what is leaving it included.
    pub fn load_of(&self, core: usize) -> crate::admit::CoreLoad {
        let now = H::now();
        self.with_load(core, |ledger| ledger.load(now))
            .unwrap_or(crate::admit::CoreLoad::EMPTY)
    }

    /// The calling core writes to the console, which keeps it from
    /// switching for far longer than admission assumes: counted, if the
    /// core has admitted anything (`docs/realtime.md` 7b).
    pub(super) fn console_write(&self) {
        let core = H::core();
        if self.load_of(core).rate() != 0 {
            self.metrics.admission_events(core, 0, 1);
        }
    }

    /// The account of the context thread slot `t` runs on.
    pub(super) fn account(&self, t: usize) -> Guard<'_, Account> {
        tally::threads(1);
        self.accounts[t].lock_rank(rank::ACCOUNT | t as u32)
    }

    /// What the context bound to thread slot `t` signals at an overrun.
    pub(super) fn overrun(&self, t: usize) -> Guard<'_, Option<Overrun>> {
        tally::threads(1);
        self.overruns[t].lock_rank(rank::OVERRUN | t as u32)
    }

    /// Whether thread slot `t` is bound to a context that has a budget.
    pub(super) fn budgeted(&self, t: usize) -> bool {
        self.budgeted.load(Acquire) & 1 << t != 0
    }

    /// Whether any thread is set aside for its next period: it will run
    /// again, though no core holds it and it is on no queue.
    pub fn has_throttled(&self) -> bool {
        self.throttled.load(Acquire) != 0
    }

    /// Thread `id`, which the calling core holds, ran for the `ns` that ended
    /// at `now`: charges its context's account, if it has a budget. Answers
    /// when the core must look at the thread again if it runs on: at the end
    /// of its budget or of its period, `NEVER` with no budget, and no later
    /// than `now` if it is out of budget, which is the core's cue to give it
    /// up (`yielded`).
    ///
    /// A thread without a budget costs one load. No lock but the account's.
    /// If the thread ended in the call just handled and its slot has been
    /// taken again already, the charge lands on the slot's new account: one
    /// call's time, and nothing else.
    pub fn charge(&self, id: ThreadId, now: u64, ns: u64) -> u64 {
        let t = id.slot;
        let mut ns = ns;
        loop {
            // Looked at again each time round: another core may have moved
            // the thread while this one waited for the account.
            ns = self.settle_owed(t, now, ns);
            // A caller that has lent has no budget to run on, and what its
            // core charges after that is still its context's: the end of
            // its `CALL`.
            if !self.budgeted(t) && !self.has_lent(t) {
                return NEVER;
            }
            // The account it runs on, which may be taken from it while this
            // core waits for its lock.
            let a = self.runs_on(t);
            let mut charged = None;
            self.with_account(a, |account| {
                if self.runs_on(t) == a && !self.owes_time(t, ns) {
                    charged = Some(if self.budgeted(t) {
                        account.charge(now, ns)
                    } else {
                        // It has lent: whether the account's thread waits is
                        // the server's to say.
                        account.late(now, ns);
                        NEVER
                    });
                }
            });
            if let Some(next) = charged {
                return next;
            }
        }
    }

    /// Does `f` to thread slot `t`'s account, under its lock, and counts the
    /// periods it found missed.
    pub(super) fn with_account<R>(&self, t: usize, f: impl FnOnce(&mut Account) -> R) -> R {
        let (result, missed) = {
            let mut account = self.account(t);
            let before = account.totals().misses;
            let result = f(&mut account);
            self.publish(t, &account);
            // Nothing new if `f` took the account away (an unbind): its
            // counts start again, below what they were.
            (result, account.totals().misses.saturating_sub(before))
        };
        self.metrics.budget_events(H::core(), 0, missed, 0);
        result
    }

    /// Notes the deadline a reservation of thread slot `t` is ranked by,
    /// whose account is locked.
    pub(super) fn publish(&self, a: usize, account: &Account) {
        // To the thread on it.
        if let Some(t) = self.present(a) {
            self.deadlines[t].store(account.deadline(), Release);
        }
    }

    /// The core `core` has given thread `id` up (`let_go` said to queue it):
    /// where it goes. Out of budget, it is set aside here and now, and the
    /// core queues nothing. The caller holds no lock.
    pub fn yielded(&self, id: ThreadId, core: usize) -> Yielded {
        let t = id.slot;
        // Ranked after the account is brought up to date, and placed after a
        // loan that ran out has gone back.
        let queue = || Yielded::Queue {
            core: self.placement(t).core.unwrap_or(core),
            rank: self.rank_of(t),
        };
        if !self.budgeted(t) {
            return queue();
        }
        let throttled = {
            let thread = self.thread(t);
            // An entry of a thread that has ended is the queue's to drop.
            thread.is(id)
                && !thread.dying
                && self.set_aside(t, self.placement(t).core.unwrap_or(thread.last_core))
        };
        if !throttled {
            return queue();
        }
        self.signal_overruns();
        Yielded::Throttled
    }

    /// If thread `t`'s account is out of budget, sets the thread aside until
    /// its next period, which `core` will see to; true if it did. The
    /// thread's lock is held, and the thread is `Ready` and on no queue.
    pub(super) fn set_aside(&self, t: usize, core: usize) -> bool {
        let now = H::now();
        // Out of what was lent to it, a server does not wait: it goes home.
        let a = self.runs_on(t);
        let mut core = core;
        if a != t {
            let mut account = self.account(a);
            if self.runs_on(t) == a && self.runner(a) == t {
                account.wake(now);
                if !account.spent() {
                    self.publish(a, &account);
                    return false;
                }
                self.overrun_pending.fetch_or(1 << a, AcqRel);
                self.run_out(t, a, account);
                core = self.placement(t).core.unwrap_or(core);
                if !self.budgeted(t) {
                    return false;
                }
            }
        }
        let until = self.with_account(t, |account| {
            account.wake(now);
            account.spent().then(|| {
                let until = account.throttle();
                self.throttled.fetch_or(1 << t, SeqCst);
                until
            })
        });
        let Some(until) = until else {
            return false;
        };
        self.metrics.budget_events(H::core(), 1, 0, 0);
        self.overrun_pending.fetch_or(1 << t, AcqRel);
        self.due(core, until);
        true
    }

    /// `core` has a thread to put back at `at`: if that is sooner than it
    /// knew, it is interrupted, to set its timer again. (The calling core is
    /// in the kernel, and sets its own before it runs anything.)
    pub(super) fn due(&self, core: usize, at: u64) {
        let Some(time) = self.times.all().get(core) else {
            return;
        };
        // `SeqCst`, as the bit set before it and `replenish`'s two steps:
        // see there.
        if time.next.fetch_min(at, SeqCst) > at && core != H::core() {
            H::kick(core);
        }
    }

    /// When `core` must next put a thread back, if it must.
    pub fn next_replenishment(&self, core: usize) -> Option<u64> {
        match self.times.all().get(core)?.next.load(Acquire) {
            NEVER => None,
            at => Some(at),
        }
    }

    /// Puts back every thread set aside whose next period has begun by
    /// `now`, on whichever core it belongs to, and signals the overruns that
    /// wait to be signalled. True if it queued a thread. Called by `core`
    /// before it looks for work, with no lock held.
    ///
    /// Nothing to do costs two loads. Otherwise every thread set aside is
    /// looked at, at most one a thread slot, each under its own lock and its
    /// account's.
    pub fn replenish(&self, core: usize, now: u64) -> bool {
        self.signal_overruns();
        let Some(time) = self.times.all().get(core) else {
            return false;
        };
        if time.next.load(Acquire) > now {
            return false;
        }
        // Emptied first: a thread set aside from here on brings its own time
        // (`due`), and those found below theirs. The core that sets one
        // aside writes its bit and then the time; this one writes the time
        // and then reads the bits. One of the two sees the other only if
        // the four steps are in one order all cores agree on (`SeqCst`):
        // with less, this store could wait in the core's store buffer while
        // the bits are read without the new one, and then wipe the time out,
        // and the thread would be set aside for good. (Loom found it.)
        time.next.swap(NEVER, SeqCst);
        let mut back = 0;
        for t in bits(self.throttled.load(SeqCst)) {
            let thread = self.thread(t);
            let home = self.placement(t).core.unwrap_or(thread.last_core);
            let mut account = self.account(t);
            if !account.is_throttled() {
                continue;
            }
            let again = account.replenish(now);
            self.publish(t, &account);
            if !again {
                let at = account.deadline();
                drop(account);
                self.due(home, at);
                continue;
            }
            self.throttled.fetch_and(!(1 << t), AcqRel);
            drop(account);
            if thread.alive && !thread.dying {
                self.enqueue(t, &thread);
                back += 1;
            }
        }
        self.metrics.budget_events(core, 0, 0, back);
        back != 0
    }

    /// Signals the notifications of the contexts whose threads were set
    /// aside since the last call. The caller holds no lock.
    pub(super) fn signal_overruns(&self) {
        if self.overrun_pending.load(Acquire) == 0 {
            return;
        }
        for t in bits(self.overrun_pending.swap(0, AcqRel)) {
            let bound = self.overrun(t);
            if let Some(overrun) = *bound {
                let mut notification = self.notification(overrun.slot);
                notification.signal(overrun.bits);
                while let Some((waiter, bits)) = notification.next_waiter(&self.threads) {
                    self.wake(waiter, short([status::OK, bits, 0, 0]));
                }
            }
        }
    }

    /// What the account of the context bound to thread slot `t` says now,
    /// for tests.
    pub fn account_of(&self, t: usize) -> Account {
        *self.account(t)
    }
}
