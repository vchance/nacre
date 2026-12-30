//! CPU budgets (`docs/realtime.md` section 7a): what a scheduling context
//! may use of its core, as an account that is charged and replenished.
//!
//! Nothing here takes a lock, reads a clock or knows a thread: every
//! operation is given the time, and the scheduler says when a thread blocks
//! or wakes (`scheduler::budget`). So the rules can be checked against a
//! model on the host.
//!
//! An account has a budget Q and a period T. Its periods lie on a fixed grid
//! from the moment it was first given a budget. In each period its thread
//! may run for Q; what is left (`left`) falls by the time it runs, and at the
//! period's end (`deadline`) what was left is lost and the next period
//! begins with Q. A period that has ended is rolled over when the account is
//! next looked at, however many have gone by.
//!
//! A thread cannot always be stopped the moment its budget ends (the kernel
//! may be in a hold for it). What it runs past its budget is owed (`owed`)
//! and taken from the periods that follow, so over any stretch it gets no
//! more than Q a period and at most one such overrun on top (owner,
//! 2026-12-16, `docs/review-2026-12-15.md` 12h).
#![forbid(unsafe_code)]

/// "No event": the time that never comes.
pub const NEVER: u64 = u64::MAX;

/// What is counted about a context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// The times its thread was made to wait for its next period.
    pub overruns: u64,
    /// The periods that ended with budget left although its thread wanted
    /// the CPU for all of them.
    pub misses: u64,
    /// The nanoseconds charged to it.
    pub used: u64,
    /// The periods that have begun.
    pub periods: u64,
}

/// One context's account. `Account::NONE` is that of a context with no
/// budget: nothing is charged to it and it never throttles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Account {
    /// Q and T in force, in nanoseconds; both 0 for no budget.
    budget: u64,
    period: u64,
    /// Q and T from the next period on, if they were changed.
    next: Option<(u64, u64)>,
    /// What is left of Q in this period.
    left: u64,
    /// What it ran beyond its budget and has not yet paid back.
    owed: u64,
    /// When this period ends.
    deadline: u64,
    /// Its thread waits for something: it does not want the CPU.
    blocked: bool,
    /// Its thread waited at some moment of this period.
    slept: bool,
    /// Its thread is set aside until `deadline`.
    throttled: bool,
    /// A reservation, scheduled by its deadline: a thread that comes back
    /// from waiting is subject to the wake rule (`arrive`). Else a band
    /// context, on a fixed grid.
    by_deadline: bool,
    totals: Totals,
}

impl Account {
    pub const NONE: Account = Account {
        budget: 0,
        period: 0,
        next: None,
        left: 0,
        owed: 0,
        deadline: 0,
        blocked: true,
        slept: true,
        throttled: false,
        by_deadline: false,
        totals: Totals {
            overruns: 0,
            misses: 0,
            used: 0,
            periods: 0,
        },
    };

    /// The account of a context with `budget` every `period` (or none, both
    /// 0) as it is bound to a thread at `now`. Its grid starts now, unless
    /// the context was unbound having used some of a period that has not
    /// ended (`resume`, its end): then the budget is used up until then, so
    /// that unbinding and binding again gives no second budget in a period.
    pub fn bound(now: u64, budget: u64, period: u64, resume: u64) -> Account {
        let mut account = Account::NONE;
        account.set(now, budget, period);
        if account.has_budget() && now < resume {
            account.left = 0;
            account.deadline = resume;
        }
        account
    }

    /// What its context keeps as `resume` when it is unbound at `now`: the
    /// end of this period if any of its budget was used, else 0.
    ///
    /// What it owes is kept too, as whole periods: the end is put off by as
    /// many periods as paying it takes, rounded up.
    pub fn resume(&mut self, now: u64) -> u64 {
        self.roll(now);
        if self.budget != 0 && self.left < self.budget {
            let periods = self.owed.div_ceil(self.budget);
            self.deadline.saturating_add(self.period.saturating_mul(periods))
        } else {
            0
        }
    }

    /// What it ran beyond its budget and has yet to pay back.
    pub fn owed(&self) -> u64 {
        self.owed
    }

    /// Whether it has a budget at all.
    pub fn has_budget(&self) -> bool {
        self.budget != 0
    }

    /// Q and T as last set: those of the next period, if they differ.
    pub fn parameters(&self) -> (u64, u64) {
        self.next.unwrap_or((self.budget, self.period))
    }

    pub fn left(&self) -> u64 {
        self.left
    }

    /// When this period ends; meaningless without a budget.
    pub fn deadline(&self) -> u64 {
        self.deadline
    }

    pub fn totals(&self) -> Totals {
        self.totals
    }

    pub fn is_throttled(&self) -> bool {
        self.throttled
    }

    /// Gives it the budget `budget` every `period`, or none (both 0). The
    /// first budget starts the grid at `now`. A later one takes effect at the
    /// next period, except that what is left is cut to it at once: setting
    /// never gives more time in the period that is running.
    pub fn set(&mut self, now: u64, budget: u64, period: u64) {
        if budget == 0 {
            self.roll(now);
            *self = Account {
                by_deadline: self.by_deadline,
                blocked: self.blocked,
                totals: self.totals,
                ..Account::NONE
            };
        } else if self.budget == 0 {
            self.budget = budget;
            self.period = period;
            self.next = None;
            self.left = budget;
            self.deadline = now.saturating_add(period);
            self.slept = true;
            self.throttled = false;
            self.totals.periods += 1;
        } else {
            self.roll(now);
            self.next = ((budget, period) != (self.budget, self.period)).then_some((budget, period));
            self.left = self.left.min(budget);
            // A period that began meanwhile ends the wait; the caller
            // queues the thread (`is_throttled` before and after).
            self.throttled &= self.left == 0;
        }
    }

    /// Begins the periods that have begun by `now`.
    pub fn roll(&mut self, now: u64) {
        if self.budget == 0 || now < self.deadline {
            return;
        }
        // The period that ended at `deadline`.
        if !self.slept && self.left > 0 {
            self.totals.misses += 1;
        }
        if let Some((budget, period)) = self.next.take() {
            self.budget = budget;
            self.period = period;
        }
        // Whole periods after it that have ended too: nothing ran in them, or
        // it would have been charged. If the thread wanted the CPU, each is a
        // miss, unless what it owed took the whole of that period's budget.
        let gone = (now - self.deadline) / self.period;
        let paying = (self.owed / self.budget).min(gone);
        self.owed -= paying * self.budget;
        if !self.blocked {
            self.totals.misses += gone - paying;
        }
        self.deadline = self
            .deadline
            .saturating_add(self.period.saturating_mul(gone + 1));
        // What is still owed comes out of this period.
        let pay = self.owed.min(self.budget);
        self.owed -= pay;
        self.left = self.budget - pay;
        self.totals.periods += gone + 1;
        self.slept = self.blocked;
        // `throttled` stays: a thread set aside is put back by whoever
        // asks `replenish`, `release` or `set`, and by nobody who only
        // looks (`CONTEXT_INFO` rolled an account whose period had ended
        // before its core did, the flag went, and the thread was never
        // queued again: the hosted matrix, 2026-12-16).
    }

    /// Takes `ns` of running from what is left; what is not there is owed.
    fn spend(&mut self, ns: u64) {
        let paid = ns.min(self.left);
        self.left -= paid;
        self.owed = self.owed.saturating_add(ns - paid);
    }

    /// Says which kind of context this is: a reservation or a band context.
    pub fn schedule_by_deadline(&mut self, by_deadline: bool) {
        self.by_deadline = by_deadline;
    }

    /// Whether a period that begins at `now` must replace this one: what is
    /// left of it is more than the rate allows before its end.
    fn beyond_rate(&self, now: u64) -> bool {
        u128::from(self.left) * u128::from(self.period)
            > u128::from(self.deadline.saturating_sub(now)) * u128::from(self.budget)
    }

    /// Starts a period at `now` with a full budget, if what is left of this
    /// one is more than a reservation's rate allows (`docs/realtime.md` 8):
    /// for one that a call moves or gives new numbers. True if it did. What
    /// is left is more than nothing only if nothing is owed.
    pub fn restart_if_beyond_rate(&mut self, now: u64) -> bool {
        self.roll(now);
        if !self.by_deadline || self.budget == 0 || !self.beyond_rate(now) {
            return false;
        }
        if let Some((budget, period)) = self.next.take() {
            self.budget = budget;
            self.period = period;
        }
        self.left = self.budget;
        self.deadline = now.saturating_add(self.period);
        self.slept = self.blocked;
        self.totals.periods += 1;
        true
    }

    /// Its thread, which was waiting, wants the CPU at `now`: the wake rule of
    /// the constant bandwidth server. A reservation that would have more left
    /// than its rate allows by its deadline starts a new period; one whose
    /// deadline has passed is due a period from now with what that leaves it
    /// (less than Q only if it is still paying); else it goes on as it was.
    fn arrive(&mut self, now: u64) {
        let passed = now >= self.deadline;
        self.blocked = false;
        // `slept` stays for the periods that ended while it waited.
        self.roll_waited(now);
        if !self.restart_if_beyond_rate(now) && passed {
            self.deadline = now.saturating_add(self.period);
            self.slept = false;
        }
    }

    /// `roll` for a thread that was waiting all along until `now`.
    fn roll_waited(&mut self, now: u64) {
        let blocked = core::mem::replace(&mut self.blocked, true);
        self.roll(now);
        self.blocked = blocked;
    }

    /// Its thread ran for the `ns` that ended at `now`. Answers when its
    /// thread must next be looked at if it runs on from `now`: `event`.
    pub fn charge(&mut self, now: u64, ns: u64) -> u64 {
        if self.budget == 0 {
            return NEVER;
        }
        // Handed a core without being queued: it is woken here.
        if self.by_deadline && self.blocked && ns == 0 {
            self.arrive(now);
        }
        self.totals.used += ns;
        if now >= self.deadline {
            // What ran after the period's end is the next period's.
            // If it ran through whole periods uncharged (a core that could
            // not be interrupted for longer than a period, which the model
            // of `docs/realtime.md` section 8 excludes) their budgets are
            // lost and all of it is owed by the period it ends in: the
            // thread is never the better for it. They are not misses.
            let after = (now - self.deadline).min(ns);
            self.spend(ns - after);
            let blocked = self.blocked;
            let next = self.next.map_or(self.period, |(_, period)| period);
            self.blocked |= after >= next && now - self.deadline >= next;
            self.roll(now);
            self.blocked = blocked;
            self.spend(after);
        } else {
            self.spend(ns);
        }
        // A thread that is charged runs: it wants the CPU, however it was
        // woken. (One handed its partner's core by a call is not queued, so
        // nothing else says so.)
        self.blocked = false;
        self.event(now)
    }

    /// When a thread running on it from `now` runs out of budget or reaches
    /// the end of the period, whichever is first; `now` if it is out already.
    pub fn event(&self, now: u64) -> u64 {
        if self.budget == 0 {
            NEVER
        } else {
            now.saturating_add(self.left).min(self.deadline.max(now))
        }
    }

    /// Whether the budget of this period is used up.
    pub fn spent(&self) -> bool {
        self.budget != 0 && self.left == 0
    }

    /// Its thread, out of budget, is set aside: an overrun. Answers when it
    /// is to be put back.
    pub fn throttle(&mut self) -> u64 {
        debug_assert!(self.spent() && !self.throttled);
        self.throttled = true;
        self.totals.overruns += 1;
        self.deadline
    }

    /// Its thread is no longer set aside, whatever the reason.
    pub fn release(&mut self) -> bool {
        core::mem::take(&mut self.throttled)
    }

    /// If its thread is set aside and a period with budget in it has begun
    /// (now, or when the account was last looked at), ends the wait: true
    /// if the thread is to be put back. A thread still paying for an
    /// overrun waits another period.
    pub fn replenish(&mut self, now: u64) -> bool {
        if !self.throttled {
            return false;
        }
        self.roll(now);
        self.throttled = self.left == 0;
        !self.throttled
    }

    /// Its thread stops wanting the CPU.
    pub fn block(&mut self, now: u64) {
        self.roll(now);
        self.blocked = true;
        self.slept = true;
    }

    /// Its thread wants the CPU again.
    pub fn wake(&mut self, now: u64) {
        if self.by_deadline && self.blocked && self.budget != 0 {
            self.arrive(now);
        } else {
            self.roll(now);
            self.blocked = false;
        }
    }
}
