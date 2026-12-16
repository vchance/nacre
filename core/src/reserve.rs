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
    /// When this period ends.
    deadline: u64,
    /// Its thread waits for something: it does not want the CPU.
    blocked: bool,
    /// Its thread waited at some moment of this period.
    slept: bool,
    /// Its thread is set aside until `deadline`.
    throttled: bool,
    totals: Totals,
}

impl Account {
    pub const NONE: Account = Account {
        budget: 0,
        period: 0,
        next: None,
        left: 0,
        deadline: 0,
        blocked: true,
        slept: true,
        throttled: false,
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
    pub fn resume(&mut self, now: u64) -> u64 {
        self.roll(now);
        if self.budget != 0 && self.left < self.budget {
            self.deadline
        } else {
            0
        }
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
        // miss.
        let gone = (now - self.deadline) / self.period;
        if !self.blocked {
            self.totals.misses += gone;
        }
        self.deadline = self
            .deadline
            .saturating_add(self.period.saturating_mul(gone + 1));
        self.left = self.budget;
        self.totals.periods += gone + 1;
        self.slept = self.blocked;
        self.throttled = false;
    }

    /// Its thread ran for the `ns` that ended at `now`. Answers when its
    /// thread must next be looked at if it runs on from `now`: `event`.
    pub fn charge(&mut self, now: u64, ns: u64) -> u64 {
        if self.budget == 0 {
            return NEVER;
        }
        self.totals.used += ns;
        if now >= self.deadline {
            // What ran after the period's end is the next period's.
            let after = (now - self.deadline).min(ns);
            self.left = self.left.saturating_sub(ns - after);
            self.roll(now);
            let begun = self.deadline.saturating_sub(self.period);
            self.left = self.left.saturating_sub(after.min(now.saturating_sub(begun)));
        } else {
            self.left = self.left.saturating_sub(ns);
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

    /// If its thread is set aside and the period has ended, begins the next;
    /// true if the thread is to be put back.
    pub fn replenish(&mut self, now: u64) -> bool {
        if self.throttled && now >= self.deadline {
            self.roll(now);
            true
        } else {
            false
        }
    }

    /// Its thread stops wanting the CPU.
    pub fn block(&mut self, now: u64) {
        self.roll(now);
        self.blocked = true;
        self.slept = true;
    }

    /// Its thread wants the CPU again.
    pub fn wake(&mut self, now: u64) {
        self.roll(now);
        self.blocked = false;
    }
}
