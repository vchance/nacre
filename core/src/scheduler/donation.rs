//! Donation (`docs/realtime.md` section 9, step 6a): a server that
//! receives a call through a donating endpoint works on its caller's context.
//!
//! A context never moves. Its account stays in the slot of the thread it is
//! bound to (the *owner*), and `runs_on` says which account each thread runs
//! on: its own, or one lent to it. `runner` says who is on an account. A chain
//! of calls is a stack on one account: its owner, then each server in turn,
//! the last of which runs.
//!
//! Everything a core reads of a thread (`placements`, `deadlines`, the
//! `budgeted` bit) stays indexed by the thread, and follows the thread that is
//! on the account, so that the paths that read them have not changed.
//!
//! A loan of account `a` is made and taken back under `a`'s lock. A server
//! that serves a caller with no context through a donating endpoint is
//! **unhomed**: it runs as best effort, as its caller does, though it has a
//! context of its own; that state is under its own account's lock.

use super::*;
use super::priority::Placement;
use crate::sync::atomic::Ordering::SeqCst;
use crate::sync::atomic::{AtomicU16, AtomicU8};

/// Whether a level above the server's own domain's ceiling is lent: question 1
/// of `docs/realtime.md` 9.13, answered (a) by the owner on 2026-12-30 (see
/// [`ABOVE`]). The one place that says which level a server runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Above {
    /// (a): the caller's level.
    Lent,
    /// (b): no higher than the server's ceiling.
    Capped,
}

/// The answer the owner approved, 2026-12-30.
pub const ABOVE: Above = Above::Lent;

/// The band level a server runs at, whose caller's level is `caller` and whose
/// own domain's ceiling is `ceiling`.
pub fn lent_level(above: Above, caller: u16, ceiling: u16) -> u16 {
    match above {
        Above::Lent => caller,
        Above::Capped => caller.min(ceiling),
    }
}

/// What a thread's `loans` word says of it as a server: nothing, or what it
/// serves and for whom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Loan {
    None,
    /// It runs on its caller's account.
    Lent { caller: usize, reply: u16 },
    /// It ran on its caller's account, which was taken back.
    Withdrawn { caller: usize, reply: u16 },
    /// Its caller has no context: it runs as best effort. `endpoint` is
    /// where it received.
    Unhomed { caller: usize, endpoint: u16 },
}

impl Loan {
    fn pack(self) -> u64 {
        let (kind, caller, object) = match self {
            Loan::None => return 0,
            Loan::Lent { caller, reply } => (1, caller, reply),
            Loan::Withdrawn { caller, reply } => (2, caller, reply),
            Loan::Unhomed { caller, endpoint } => (3, caller, endpoint),
        };
        kind | (caller as u64) << 8 | u64::from(object) << 16
    }

    fn unpack(word: u64) -> Loan {
        let (caller, object) = ((word >> 8) as u8 as usize, (word >> 16) as u16);
        match word as u8 {
            1 => Loan::Lent { caller, reply: object },
            2 => Loan::Withdrawn { caller, reply: object },
            3 => Loan::Unhomed { caller, endpoint: object },
            _ => Loan::None,
        }
    }
}

/// `lent_to`: nobody holds a loan of this caller's.
const NOBODY: u8 = u8::MAX;

/// What a core that runs a thread has yet to charge of it, and ran before the
/// thread was moved by another core: whose that is. In one word, the time of
/// the move above the account slot, or `NOBODY` if it is nobody's. The time is
/// kept modulo 2^56 ns, which is more than two years.
#[derive(Clone, Copy)]
struct Owed {
    at: u64,
    account: u8,
}

const OWED_TIME: u64 = (1 << 56) - 1;

impl Owed {
    fn pack(self) -> u64 {
        (self.at & OWED_TIME) << 8 | u64::from(self.account)
    }

    fn unpack(word: u64) -> Option<Owed> {
        (word != 0).then_some(Owed {
            at: word >> 8,
            account: word as u8,
        })
    }
}

/// Where a test has another core act in the middle of a step of this one.
#[cfg(all(test, not(loom)))]
pub(crate) mod meanwhile {
    use std::boxed::Box;
    use std::cell::RefCell;

    std::thread_local! {
        static NEXT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// `f` runs once, the next time a core gets there.
    pub(crate) fn set(f: impl FnOnce() + 'static) {
        NEXT.with(|next| next.replace(Some(Box::new(f))));
    }

    pub(super) fn run() {
        if let Some(f) = NEXT.with(|next| next.take()) {
            crate::sync::aside(f);
        }
    }
}

/// Why a loan goes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Back {
    /// The server answered, or went to receive again.
    Returned,
    /// The kernel took it: `REPLY_INFO` tells the server so.
    Withdrawn,
}

/// The scheduler's side of donation, a word or less a thread slot.
pub(super) struct Loans {
    runs_on: [AtomicU8; MAX_THREADS],
    runner: [AtomicU8; MAX_THREADS],
    /// Per server thread (`Loan`).
    loans: [AtomicU64; MAX_THREADS],
    /// Per caller: the server that holds a loan of its call, or `NOBODY`.
    lent_to: [AtomicU8; MAX_THREADS],
    /// Per thread: the placement its own context gives it, which is what it
    /// goes back to.
    homes: [AtomicU64; MAX_THREADS],
    /// The threads that are on either side of a loan, a bit each: what the
    /// fast path reads.
    pub(super) involved: AtomicU64,
    /// The threads whose core must charge them again, their account or their
    /// budget having changed under it.
    retimed: AtomicU64,
    /// Per caller: the server that took its call through a donating endpoint,
    /// while that call waits for its answer and the server has not received
    /// again; else `NOBODY`. What a server's end answers `GONE`.
    taker: [AtomicU8; MAX_THREADS],
    /// The servers that have taken such a call since they last received.
    took: AtomicU64,
    /// Per thread: that part of what its core charges next is not its
    /// account's (`Owed`); 0 for none.
    owed: [AtomicU64; MAX_THREADS],
    /// The threads whose own context has a budget, for `run_out`, which cannot
    /// lock their accounts while it holds another's.
    homed: AtomicU64,
    /// Per domain slot: its ceiling, for `lent_level` off the world lock.
    pub(super) ceilings: [AtomicU16; MAX_DOMAINS],
    /// Takes the answer `ABOVE` does not, for the tests of it.
    #[cfg(test)]
    capped: core::sync::atomic::AtomicBool,
}

impl Loans {
    #[cfg(not(loom))]
    pub(super) const fn new() -> Loans {
        let mut own = [const { AtomicU8::new(0) }; MAX_THREADS];
        let mut runner = [const { AtomicU8::new(0) }; MAX_THREADS];
        let mut t = 0;
        while t < MAX_THREADS {
            own[t] = AtomicU8::new(t as u8);
            runner[t] = AtomicU8::new(t as u8);
            t += 1;
        }
        Loans {
            runs_on: own,
            runner,
            loans: [const { AtomicU64::new(0) }; MAX_THREADS],
            lent_to: [const { AtomicU8::new(NOBODY) }; MAX_THREADS],
            homes: [const { AtomicU64::new(0) }; MAX_THREADS],
            involved: AtomicU64::new(0),
            retimed: AtomicU64::new(0),
            taker: [const { AtomicU8::new(NOBODY) }; MAX_THREADS],
            took: AtomicU64::new(0),
            owed: [const { AtomicU64::new(0) }; MAX_THREADS],
            homed: AtomicU64::new(0),
            #[cfg(test)]
            capped: core::sync::atomic::AtomicBool::new(false),
            ceilings: [const { AtomicU16::new(0) }; MAX_DOMAINS],
        }
    }

    #[cfg(loom)]
    pub(super) fn new() -> Loans {
        Loans {
            runs_on: core::array::from_fn(|t| AtomicU8::new(t as u8)),
            runner: core::array::from_fn(|t| AtomicU8::new(t as u8)),
            loans: core::array::from_fn(|_| AtomicU64::new(0)),
            lent_to: core::array::from_fn(|_| AtomicU8::new(NOBODY)),
            homes: core::array::from_fn(|_| AtomicU64::new(0)),
            involved: AtomicU64::new(0),
            retimed: AtomicU64::new(0),
            taker: core::array::from_fn(|_| AtomicU8::new(NOBODY)),
            took: AtomicU64::new(0),
            owed: core::array::from_fn(|_| AtomicU64::new(0)),
            homed: AtomicU64::new(0),
            #[cfg(test)]
            capped: core::sync::atomic::AtomicBool::new(false),
            ceilings: core::array::from_fn(|_| AtomicU16::new(0)),
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// The account thread `t` runs on: its own, or one lent to it.
    pub(crate) fn runs_on(&self, t: usize) -> usize {
        usize::from(self.loans.runs_on[t].load(SeqCst))
    }

    /// The thread on account `a`.
    pub(crate) fn runner(&self, a: usize) -> usize {
        usize::from(self.loans.runner[a].load(SeqCst))
    }

    pub(super) fn loan(&self, t: usize) -> Loan {
        Loan::unpack(self.loans.loans[t].load(SeqCst))
    }

    fn set_loan(&self, t: usize, loan: Loan) {
        self.loans.loans[t].store(loan.pack(), SeqCst);
    }

    /// The server that holds a loan of caller `c`'s call.
    pub(crate) fn lent_to(&self, c: usize) -> Option<usize> {
        let t = self.loans.lent_to[c].load(SeqCst);
        (t != NOBODY).then_some(usize::from(t))
    }

    fn set_lent_to(&self, c: usize, t: Option<usize>) {
        self.loans.lent_to[c].store(t.map_or(NOBODY, |t| t as u8), SeqCst);
    }

    /// Notes whether thread `t` is still on either side of a loan.
    fn note_involved(&self, t: usize) {
        let serving = matches!(self.loan(t), Loan::Lent { .. } | Loan::Unhomed { .. });
        if serving || self.lent_to(t).is_some() {
            self.loans.involved.fetch_or(1 << t, SeqCst);
        } else {
            self.loans.involved.fetch_and(!(1 << t), SeqCst);
        }
    }

    /// Whether either of threads `i` and `j` is on a side of a loan.
    pub(super) fn any_loan(&self, i: usize, j: usize) -> bool {
        self.loans.involved.load(SeqCst) & (1 << i | 1 << j) != 0
    }

    /// The thread whose published state follows account `a`: the one on it,
    /// unless that one is unhomed.
    pub(super) fn present(&self, a: usize) -> Option<usize> {
        let r = self.runner(a);
        (self.runs_on(r) == a && !matches!(self.loan(r), Loan::Unhomed { .. })).then_some(r)
    }

    /// Notes whether thread `t`'s own context has a budget.
    pub(super) fn set_homed(&self, t: usize, has_budget: bool) {
        if has_budget {
            self.loans.homed.fetch_or(1 << t, SeqCst);
        } else {
            self.loans.homed.fetch_and(!(1 << t), SeqCst);
        }
    }

    /// The placement thread `t`'s own context gives it.
    pub(super) fn set_home(&self, t: usize, placement: Placement) {
        self.loans.homes[t].store(placement.pack(), SeqCst);
    }

    fn home(&self, t: usize) -> Placement {
        Placement::unpack(self.loans.homes[t].load(SeqCst))
    }

    /// Whether thread `t`'s core must charge it again, clearing that.
    pub fn retimed(&self, t: usize) -> bool {
        self.loans.retimed.load(SeqCst) & 1 << t != 0
            && self.loans.retimed.fetch_and(!(1 << t), SeqCst) & 1 << t != 0
    }

    fn retime(&self, t: usize) {
        self.loans.retimed.fetch_or(1 << t, SeqCst);
    }

    /// Whether thread `t`'s call is being served on its context.
    pub(crate) fn has_lent(&self, t: usize) -> bool {
        self.lent_to(t).is_some_and(
            |server| matches!(self.loan(server), Loan::Lent { caller, .. } if caller == t),
        )
    }

    /// Thread `t`, which a core runs, is moved now by another: of what that
    /// core charges next, what ran before is account `account`'s, or nobody's.
    fn owes(&self, t: usize, account: u8) {
        let owed = Owed { at: H::now(), account };
        self.loans.owed[t].store(owed.pack(), SeqCst);
    }

    /// Of the `ns` of thread `t` that end at `now`, those that are its
    /// account's: what ran before it was moved (`owes`) is charged here to
    /// the account it ran on then.
    pub(super) fn settle_owed(&self, t: usize, now: u64, ns: u64) -> u64 {
        if ns == 0 || self.loans.owed[t].load(SeqCst) == 0 {
            return ns;
        }
        let Some(owed) = Owed::unpack(self.loans.owed[t].swap(0, SeqCst)) else {
            return ns;
        };
        // A core reads the time before it charges: the move may be later than
        // `now`, and then all of it ran before.
        let age = now.wrapping_sub(owed.at) & OWED_TIME;
        let age = if age > OWED_TIME / 2 { 0 } else { age };
        let since = ns.min(age);
        if owed.account != NOBODY && since < ns {
            let a = usize::from(owed.account);
            self.with_account(a, |account| account.late(now.saturating_sub(age), ns - since));
        }
        since
    }

    /// Whether some core still has time of account `a` to charge.
    pub(super) fn is_owed_to(&self, a: usize) -> bool {
        (0..MAX_THREADS).any(|t| {
            Owed::unpack(self.loans.owed[t].load(SeqCst)).is_some_and(|owed| usize::from(owed.account) == a)
        })
    }

    /// Whether `settle_owed` has something to do for `ns` of thread `t`.
    pub(super) fn owes_time(&self, t: usize, ns: u64) -> bool {
        ns != 0 && self.loans.owed[t].load(SeqCst) != 0
    }

    /// The deadline a core ranks thread `t` by.
    #[cfg(test)]
    pub(crate) fn published_deadline(&self, t: usize) -> u64 {
        self.deadlines[t].load(SeqCst)
    }

    /// What thread `t`'s core still has to charge of another time: how long
    /// ago it was moved, and whose what ran before is.
    #[cfg(test)]
    pub(crate) fn owed_of(&self, t: usize, now: u64) -> Option<(u64, Option<usize>)> {
        let owed = Owed::unpack(self.loans.owed[t].load(SeqCst))?;
        let account = (owed.account != NOBODY).then(|| usize::from(owed.account));
        Some((now.wrapping_sub(owed.at) & OWED_TIME, account))
    }

    /// Account `a` is about to be replaced: whether some core still has time
    /// of it to charge, which it then will not.
    pub(super) fn drop_owed_to(&self, a: usize) -> bool {
        let mut any = false;
        for t in 0..MAX_THREADS {
            let word = self.loans.owed[t].load(SeqCst);
            if Owed::unpack(word).is_some_and(|owed| usize::from(owed.account) == a) {
                any = true;
                let nobody = word | u64::from(NOBODY);
                let _ = self.loans.owed[t].compare_exchange(word, nobody, SeqCst, SeqCst);
            }
        }
        any
    }

    /// Notes that server `t` took the call of `c` through a donating endpoint.
    fn take_call(&self, c: usize, t: usize) {
        self.loans.taker[c].store(t as u8, SeqCst);
        self.loans.took.fetch_or(1 << t, SeqCst);
    }

    /// Caller `c`'s call has ended: nobody has it to answer for.
    pub(super) fn call_ended(&self, c: usize) {
        if self.loans.taker[c].load(SeqCst) != NOBODY {
            self.loans.taker[c].store(NOBODY, SeqCst);
        }
    }

    /// Whether server `t` has taken a call since it last received.
    pub(super) fn has_taken(&self, t: usize) -> bool {
        self.loans.took.load(SeqCst) & 1 << t != 0
    }

    /// Server `t` answers for no call it took before.
    fn leave_calls(&self, t: usize) -> u64 {
        let mut left = 0;
        if !self.has_taken(t) {
            return left;
        }
        self.loans.took.fetch_and(!(1 << t), SeqCst);
        for c in 0..MAX_THREADS {
            if self.loans.taker[c]
                .compare_exchange(t as u8, NOBODY, SeqCst, SeqCst)
                .is_ok()
            {
                left |= 1 << c;
            }
        }
        left
    }

    /// What a server of `server`'s domain runs as on a loan from a thread
    /// placed as `caller`.
    fn above(&self) -> Above {
        #[cfg(test)]
        if self.loans.capped.load(SeqCst) {
            return Above::Capped;
        }
        ABOVE
    }

    /// Question 1's other answer, for this scheduler from here on.
    #[cfg(test)]
    pub(crate) fn cap_what_is_lent(&self) {
        self.loans.capped.store(true, SeqCst);
    }

    fn lent_placement(&self, caller: Placement, server: usize) -> Placement {
        let ceiling = self.loans.ceilings[self.domain_of(server)].load(SeqCst);
        Placement {
            priority: lent_level(self.above(), caller.priority, ceiling),
            ..caller
        }
    }

    /// Server `t` receives the call of thread `c` through a donating
    /// endpoint: lends it `c`'s context, or, `c` having none, has it serve as
    /// best effort. True if it was lent. `t` holds no loan. No thread's lock
    /// is held.
    pub(super) fn lend(&self, c: usize, t: usize, reply: u16, endpoint: u16) -> bool {
        debug_assert!(matches!(self.loan(t), Loan::None | Loan::Withdrawn { .. }));
        if !self.budgeted(c) {
            self.unhome(c, t, endpoint);
            return false;
        }
        let a = self.runs_on(c);
        let domain_placement = self.lent_placement(self.placement(c), t);
        // A server whose core has yet to park it: what that core charges up
        // to now was the end of its `RECEIVE`, not the caller's.
        let ending = {
            let server = self.thread(t);
            server.running && server.last_core != H::core()
        };
        {
            let mut account = self.account(a);
            // Taken from `c` meanwhile.
            if self.runner(a) != c || self.runs_on(c) != a {
                return false;
            }
            if ending {
                self.owes(t, NOBODY);
            }
            self.loans.runs_on[t].store(a as u8, SeqCst);
            self.loans.runner[a].store(t as u8, SeqCst);
            self.set_loan(t, Loan::Lent { caller: c, reply });
            self.set_lent_to(c, Some(t));
            self.budgeted.fetch_and(!(1 << c), SeqCst);
            self.placements[t].store(domain_placement.pack(), SeqCst);
            // The wake rule, if nobody ran or was ready on it: a call taken
            // from the queue. Handed over by a caller that runs, it is not
            // blocked and this only brings it up to date.
            account.wake(H::now());
            self.deadlines[t].store(account.deadline(), SeqCst);
            self.budgeted.fetch_or(1 << t, SeqCst);
        }
        self.take_call(c, t);
        // Nobody is on its own account now.
        self.with_account(t, |account| account.block(H::now()));
        self.note_involved(c);
        self.note_involved(t);
        self.retime(t);
        true
    }

    /// Server `t` serves `c`, which has no context: it runs as best effort.
    fn unhome(&self, c: usize, t: usize, endpoint: u16) {
        {
            let mut account = self.account(t);
            account.block(H::now());
            self.set_loan(t, Loan::Unhomed { caller: c, endpoint });
            self.budgeted.fetch_and(!(1 << t), SeqCst);
            self.placements[t].store(0, SeqCst);
        }
        self.set_lent_to(c, Some(t));
        self.take_call(c, t);
        self.note_involved(c);
        self.note_involved(t);
        self.retime(t);
    }

    /// Thread `t` is on its own context again: what a core reads of it says
    /// so. `ready` if it wants the CPU. `t`'s lock is held, or it cannot run.
    fn restore(&self, t: usize, ready: bool) {
        self.placements[t].store(self.home(t).pack(), SeqCst);
        let mut account = self.account(t);
        if ready {
            account.wake(H::now());
        }
        self.deadlines[t].store(account.deadline(), SeqCst);
        if account.has_budget() {
            self.budgeted.fetch_or(1 << t, SeqCst);
        } else {
            self.budgeted.fetch_and(!(1 << t), SeqCst);
        }
        drop(account);
        self.retime(t);
    }

    /// Takes the server on top of account `a` off it, back to its own, and
    /// gives the account to the caller it served. `a`'s account is locked.
    /// Answers the server; it is the caller's to `restore`.
    fn pop(
        &self,
        a: usize,
        account: &mut crate::reserve::Account,
        why: Back,
        all: bool,
    ) -> Option<usize> {
        let r = self.runner(a);
        let Loan::Lent { caller, reply } = self.loan(r) else {
            return None;
        };
        // With `all`, neither is part of a loan after this, and either may go
        // on and be part of a new one as soon as the next lines have run.
        if all {
            self.loans.involved.fetch_and(!(1 << r), SeqCst);
            if caller == a {
                self.loans.involved.fetch_and(!(1 << caller), SeqCst);
            }
        }
        self.loans.runs_on[r].store(r as u8, SeqCst);
        self.loans.runner[a].store(caller as u8, SeqCst);
        self.set_loan(
            r,
            match why {
                Back::Returned => Loan::None,
                Back::Withdrawn => Loan::Withdrawn { caller, reply },
            },
        );
        // With `all` the caller goes home too, and it is not locked. As soon
        // as it has lent to nobody it can be woken and queued, so where it
        // goes is said first.
        if all {
            self.placements[caller].store(self.home(caller).pack(), SeqCst);
            if self.loans.homed.load(SeqCst) & 1 << caller != 0 {
                self.budgeted.fetch_or(1 << caller, SeqCst);
            } else {
                self.budgeted.fetch_and(!(1 << caller), SeqCst);
            }
        }
        self.set_lent_to(caller, None);
        // With `all`, one that was a caller a step ago has its own already.
        if !all {
            self.budgeted.fetch_and(!(1 << r), SeqCst);
        }
        if account.has_budget() && (!all || caller == a) {
            self.budgeted.fetch_or(1 << caller, SeqCst);
            self.deadlines[caller].store(account.deadline(), SeqCst);
        }
        Some(r)
    }

    /// Takes back the loan of caller `c`'s call, and with it every loan made
    /// on from it; or, `c` having no context, sends the server that serves it
    /// back to its own. `waits` if `c` goes on waiting for an answer, rather
    /// than being about to be woken. `by` is the thread that makes this
    /// happen, if one does.
    ///
    /// No thread's lock is held: each server's is taken as it goes back.
    pub(super) fn recall(&self, c: usize, why: Back, waits: bool) {
        self.take_back(c, why, waits, true);
    }

    /// `recall`; `settles` if the account lasts, so that a server's core that
    /// is told can charge it what it ran there. If not, all that was left of
    /// it counts as run.
    fn take_back(&self, c: usize, why: Back, waits: bool, settles: bool) {
        loop {
            let Some(server) = self.lent_to(c) else {
                return;
            };
            if let Loan::Unhomed { caller, .. } = self.loan(server)
                && caller == c
            {
                self.send_home(server);
                return;
            }
            let a = self.runs_on(c);
            let top = self.runner(a);
            // The thread before its account, as ranked.
            let thread = self.thread(top);
            let mut account = self.account(a);
            if self.lent_to(c).is_none() {
                return;
            }
            if self.runner(a) != top || self.runs_on(c) != a {
                continue;
            }
            // What its core has not charged it will, when it hears of this:
            // to this account, up to now.
            let elsewhere = thread.running && thread.last_core != H::core();
            if elsewhere && settles {
                self.owes(top, a as u8);
            } else if elsewhere {
                account.use_up(H::now());
                self.owes(top, NOBODY);
            }
            if self.pop(a, &mut account, why, false).is_none() {
                return;
            }
            let last = self.lent_to(c).is_none();
            // Nobody is ready on it until its caller is woken.
            if last && waits {
                account.block(H::now());
                // Which may have begun a period.
                self.publish(a, &account);
            }
            drop(account);
            self.went_back(top, &thread);
            drop(thread);
            self.note_involved(top);
            self.note_involved(c);
            if last {
                return;
            }
        }
    }

    /// Server `t`, popped from a loan or unhomed, is on its own context: its
    /// core, or the queue it is on, learns of it. Its lock is held.
    fn went_back(&self, t: usize, thread: &Thread<H::Context>) {
        self.restore(t, thread.alive && thread.state == State::Ready);
        if !thread.alive || thread.dying {
            return;
        }
        if thread.running {
            H::reschedule(thread.last_core);
        } else if H::dequeue(ThreadId {
            slot: t,
            generation: thread.generation,
        }) {
            self.enqueue(t, thread);
        }
    }

    /// Unhomed server `t` goes back to its own context.
    pub(super) fn send_home(&self, t: usize) {
        let thread = self.thread(t);
        let caller = {
            let _account = self.account(t);
            let Loan::Unhomed { caller, .. } = self.loan(t) else {
                return;
            };
            // What it ran as best effort on another core is not its home's.
            if thread.running && thread.last_core != H::core() {
                self.owes(t, NOBODY);
            }
            self.set_loan(t, Loan::None);
            self.set_lent_to(caller, None);
            caller
        };
        self.went_back(t, &thread);
        drop(thread);
        self.note_involved(t);
        self.note_involved(caller);
    }

    /// A caller with a context queues at the donating endpoint in `endpoint`:
    /// every server that took a call there and runs as best effort on this
    /// core goes home. **On one core only** (`docs/realtime.md` 9.4).
    pub(super) fn call_queued(&self, endpoint: u16) {
        let core = H::core();
        for t in bits(self.loans.involved.load(SeqCst)) {
            let Loan::Unhomed { endpoint: at, .. } = self.loan(t) else {
                continue;
            };
            if at != endpoint || self.thread(t).last_core != core {
                continue;
            }
            if self.home(t).core.is_none_or(|home| home == core) {
                self.send_home(t);
            }
        }
    }

    /// Server `i`, which runs, waits to receive again: its loan ends, and its
    /// caller goes on waiting.
    pub(super) fn end_loan(&self, i: usize) {
        self.leave_calls(i);
        match self.loan(i) {
            Loan::None => {}
            Loan::Withdrawn { .. } => self.set_loan(i, Loan::None),
            Loan::Lent { caller, .. } => self.recall(caller, Back::Returned, true),
            Loan::Unhomed { .. } => self.send_home(i),
        }
    }

    /// The budget of account `a`, lent, has run out: every server on it goes
    /// home, for the rest of its request. `t` is the one on top, whose lock is
    /// held, ready and on no queue; `a` is locked.
    pub(super) fn run_out(&self, t: usize, a: usize, mut account: Guard<'_, crate::reserve::Account>) {
        let owner = a;
        let mut popped = 0u64;
        while self.runner(a) != owner {
            let Some(r) = self.pop(a, &mut account, Back::Withdrawn, true) else {
                break;
            };
            popped |= 1 << r;
        }
        // Each core that runs one of them reprograms its timer.
        for r in bits(popped) {
            self.retime(r);
        }
        account.block(H::now());
        self.publish(a, &account);
        drop(account);
        #[cfg(all(test, not(loom)))]
        meanwhile::run();
        // Only `t`, whose lock is held, is touched from here on. The others
        // wait in calls, `pop` has said where each goes, and any of them may
        // have been answered, run and been lent something else by now.
        if popped & 1 << t != 0 {
            self.restore(t, true);
            self.note_involved(t);
        }
    }

    /// The context of thread slot `a` is unbound, deleted, or given another
    /// core or class: what was lent of it goes back, each server home.
    pub(super) fn recall_all(&self, a: usize) {
        while self.runner(a) != a {
            let Loan::Lent { caller, .. } = self.loan(self.runner(a)) else {
                return;
            };
            // Down to the lowest, which takes all above it along.
            let mut lowest = caller;
            while let Loan::Lent { caller, .. } = self.loan(lowest) {
                if self.runs_on(lowest) != a {
                    break;
                }
                lowest = caller;
            }
            self.take_back(lowest, Back::Withdrawn, true, false);
        }
    }

    /// The servers on account `a`, the one on top first, and how many.
    fn chain(&self, a: usize) -> ([u8; MAX_THREADS], usize) {
        let mut chain = [0u8; MAX_THREADS];
        let mut length = 0;
        let mut r = self.runner(a);
        while r != a && length < MAX_THREADS {
            let Loan::Lent { caller, .. } = self.loan(r) else {
                break;
            };
            chain[length] = r as u8;
            length += 1;
            r = caller;
        }
        (chain, length)
    }

    /// The placement or the ceiling of the owner of account `a` changed, in
    /// level only: the servers on it follow. Under the world lock.
    pub(super) fn follow(&self, a: usize) {
        loop {
            let (chain, length) = {
                let _account = self.account(a);
                self.chain(a)
            };
            // Their domains, read before the account is locked again.
            let mut ceilings = [0u16; MAX_THREADS];
            for k in 0..length {
                let domain = self.domain_of(usize::from(chain[k]));
                ceilings[k] = self.loans.ceilings[domain].load(SeqCst);
            }
            let mut changed = 0u64;
            {
                let _account = self.account(a);
                if self.chain(a) != (chain, length) {
                    continue;
                }
                let mut lent = self.home(a);
                for k in (0..length).rev() {
                    let r = usize::from(chain[k]);
                    lent.priority = lent_level(self.above(), lent.priority, ceilings[k]);
                    if self.placements[r].swap(lent.pack(), SeqCst) != lent.pack() {
                        changed |= 1 << r;
                    }
                }
            }
            for r in bits(changed) {
                let thread = self.thread(r);
                if thread.running {
                    H::reschedule(thread.last_core);
                } else if H::dequeue(ThreadId {
                    slot: r,
                    generation: thread.generation,
                }) {
                    self.enqueue(r, &thread);
                }
            }
            return;
        }
    }

    /// Thread slot `t`'s thread ends: every loan it is part of goes back.
    pub(super) fn forget_loans(&self, t: usize) {
        // What was lent of its call, or of the call it made.
        self.recall(t, Back::Withdrawn, false);
        // Every call it took and has to answer is answered `GONE`, even if
        // the reply object lives on in its domain: nobody is serving it. On
        // a loan, or one withdrawn, or as best effort.
        for c in bits(self.leave_calls(t)) {
            if self.threads.wait(c).is_some_and(|wait| wait.on == crate::ipc::Queued::Reply) {
                self.cancel(
                    c,
                    None,
                    Filter::Any,
                    &How::Wake(short([status::GONE, 0, 0, 0])),
                );
            }
        }
        match self.loan(t) {
            // It had stopped waiting already: the loan alone is left.
            Loan::Lent { caller, .. } => self.recall(caller, Back::Withdrawn, true),
            Loan::Unhomed { .. } => self.send_home(t),
            _ => {}
        }
        // What was lent of its context.
        self.recall_all(t);
        self.set_loan(t, Loan::None);
        self.note_involved(t);
        // Its slot is another's next: what its core never charged of an
        // account counts as all that was left of it.
        if let Some(owed) = Owed::unpack(self.loans.owed[t].swap(0, SeqCst))
            && owed.account != NOBODY
        {
            self.with_account(usize::from(owed.account), |account| account.use_up(H::now()));
        }
    }

    /// Thread `t` has no context any more: if it waits to receive on a
    /// donating endpoint, it is woken with `INVALID`, as a `RECEIVE` made now
    /// would be.
    pub(super) fn homeless(&self, t: usize) {
        let Some(wait) = self.threads.wait(t) else {
            return;
        };
        if wait.on != crate::ipc::Queued::Receivers
            || !self.endpoint(wait.slot).is_donating()
        {
            return;
        }
        self.cancel(
            t,
            Some(wait.epoch),
            Filter::Any,
            &How::Wake(short([status::INVALID, 0, 0, 0])),
        );
    }

    /// What `REPLY_INFO` says to thread `i` of the reply object in `slot`,
    /// bound to `caller` if to anyone.
    pub(super) fn reply_info(&self, i: usize, slot: u16, caller: Option<usize>) -> u64 {
        let Some(caller) = caller else {
            return 0;
        };
        abi::reply::BOUND
            | match self.loan(i) {
                Loan::Lent { caller: c, reply } if c == caller && reply == slot => {
                    abi::reply::LENT
                }
                Loan::Withdrawn { caller: c, reply } if c == caller && reply == slot => {
                    abi::reply::WITHDRAWN
                }
                _ => 0,
            }
    }
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Scheduler<H> {
    /// Makes the endpoint `id`, on which nobody waits yet, a donating one:
    /// what `CREATE` does with the flag, for the fuzzer's shared endpoint.
    pub fn make_donating(&self, id: ObjectId) {
        let ipc = self.global().objects.get(id).expect("an endpoint").ipc();
        assert!(ipc.0 == Kind::Endpoint, "not an endpoint");
        self.endpoint(ipc.1).set_donating();
    }

    /// The thread slot whose account thread `t` runs on.
    pub fn account_run_on(&self, t: usize) -> usize {
        self.runs_on(t)
    }

    /// Whether `t` serves a caller with no context, as best effort.
    pub fn is_unhomed(&self, t: usize) -> bool {
        matches!(self.loan(t), Loan::Unhomed { .. })
    }

    /// What holds of the loans between any two calls, for the random test and
    /// the fuzzer: panics if it does not.
    pub fn check_loans(&self) {
        for t in 0..MAX_THREADS {
            let a = self.runs_on(t);
            let loan = self.loan(t);
            // Everybody off their own account is in that account's chain.
            if a != t {
                let (chain, length) = self.chain(a);
                assert!(
                    chain[..length].contains(&(t as u8)),
                    "thread {t} runs on account {a} and is not in its chain"
                );
            }
            // A chain ends at the account's owner.
            let (chain, length) = self.chain(t);
            let mut lowest = None;
            for &r in &chain[..length] {
                assert_eq!(self.runs_on(usize::from(r)), t, "in the chain of {t}, elsewhere");
                lowest = Some(usize::from(r));
            }
            match lowest {
                Some(r) => assert!(
                    matches!(self.loan(r), Loan::Lent { caller, .. } if caller == t),
                    "the chain of account {t} does not end at its owner"
                ),
                None => assert_eq!(self.runner(t), t, "account {t} has a runner and no chain"),
            }
            match loan {
                Loan::Lent { caller, reply } => {
                    assert_ne!(a, t, "thread {t} holds a loan and runs on its own");
                    assert_eq!(self.lent_to(caller), Some(t));
                    assert_eq!(
                        self.reply_object(reply).state(),
                        ReplyState::Bound(caller),
                        "thread {t} holds a loan of a call nobody waits for"
                    );
                }
                Loan::Unhomed { caller, .. } => {
                    assert_eq!(a, t);
                    assert_eq!(self.lent_to(caller), Some(t));
                    assert!(matches!(self.thread(caller).state, State::Calling(_)));
                }
                Loan::None | Loan::Withdrawn { .. } => assert_eq!(a, t),
            }
            if let Some(server) = self.lent_to(t) {
                assert!(
                    matches!(self.loan(server), Loan::Lent { caller, .. } | Loan::Unhomed { caller, .. } if caller == t),
                    "thread {t} has lent to {server}, which does not say so"
                );
            }
            let involved = matches!(loan, Loan::Lent { .. } | Loan::Unhomed { .. })
                || self.lent_to(t).is_some();
            assert_eq!(
                self.loans.involved.load(SeqCst) & 1 << t != 0,
                involved,
                "thread {t}'s bit for the fast path"
            );
            // What a core reads of the thread is what it runs on.
            let unhomed = matches!(loan, Loan::Unhomed { .. });
            let account = *self.account(a);
            let budgeted = !unhomed && self.runner(a) == t && account.has_budget();
            let (running, state) = {
                let thread = self.thread(t);
                (thread.alive && thread.running, thread.alive.then_some(thread.state))
            };
            // Nobody is on a server's own account while it serves on
            // another's, and an account whose thread waits, off its core,
            // misses nothing.
            if a != t {
                let home = *self.account(t);
                assert!(!home.has_budget() || home.is_blocked(), "thread {t}'s home, left");
            }
            if budgeted && !running && let Some(state) = state {
                assert_eq!(
                    account.is_blocked(),
                    state != State::Ready,
                    "account {a}, thread {t} {state:?}"
                );
            }
            assert_eq!(self.budgeted(t), budgeted, "thread {t}'s budgeted bit");
            if budgeted {
                // One that waits is told its deadline as it is woken, and one a
                // core still holds as that core goes on with it, or queues it.
                if state.is_none_or(|state| state == State::Ready) && !running {
                    assert_eq!(self.deadlines[t].load(SeqCst), account.deadline(), "thread {t}'s deadline");
                }
            }
            let placed = self.placement(t);
            if unhomed {
                assert_eq!(placed, Placement::default(), "unhomed thread {t}");
            } else if let Loan::Lent { .. } = loan {
                // Only the one on top can run; the others wait in calls.
                let mut lent = self.home(a);
                let (chain, length) = self.chain(a);
                for &r in chain[..length].iter().rev() {
                    lent = self.lent_placement(lent, usize::from(r));
                    if usize::from(r) == t {
                        break;
                    }
                }
                assert_eq!(placed, lent, "thread {t} on account {a}");
            } else {
                assert_eq!(placed, self.home(t), "thread {t} at home");
            }
        }
    }
}
