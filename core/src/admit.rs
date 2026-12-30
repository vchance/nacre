//! The admission test for CPU time (`docs/realtime.md` section 8): what one
//! core has promised, and whether it can promise more. No lock and no
//! machine in it.
//!
//! The scheduler calls it at `CONTEXT_SET` and when a context goes
//! (`scheduler::priority`); the arithmetic is checked against a simulator
//! (`tests/admit.rs`).
//!
//! The test, for one core. Each context with a budget Q and a period T is a
//! *reservation* (run earliest deadline first) or a *band* context (fixed
//! priority, above every reservation). L is the longest time the core runs
//! without being able to switch (`Limits::hold`). A thread whose budget ends
//! while the kernel cannot be interrupted runs on for up to L; what it ran
//! too long is taken from its next period (`reserve`), so over any stretch
//! a context gets its budgets and at most one L more. With
//!
//! - U the sum of (Q + L) / T over reservations and of Q / T over band
//!   contexts,
//! - B the sum of Q over band contexts and n how many of them there are,
//! - F the shortest period of a reservation on the core,
//!
//! a context is admitted if afterwards
//!
//! ```text
//! U + (2B + (n + 1) L) / F  <=  1 - reserve    (the second term only with a reservation)
//! 2B + (n + 1) L            <=  the shortest period of a band context
//! ```
//!
//! A reservation's one L is counted as a rate, L / T, which is the smaller
//! way to count it: the stretch a reservation can miss in is at least its
//! period long. A band context's cannot be (the stretch may be shorter than
//! its period), so it is counted whole.
//!
//! Sums are integers: rates in parts per million, rounded up a context, and
//! nanoseconds. The shortest periods are kept as counts in buckets of a
//! factor of two, and the floor of the lowest bucket in use stands for the
//! shortest period, so the test is a few additions whatever the number of
//! contexts, and errs on the side of refusing.
#![forbid(unsafe_code)]

/// Parts per million of a core.
pub const WHOLE: u64 = 1_000_000;

/// Period buckets: bucket `k` holds periods from `BASE << k` up to twice
/// that. Ten cover 1 ms to 1 s.
const BUCKETS: usize = 10;
const BASE: u64 = abi::sched::PERIOD_MIN_NS;

/// What the test assumes of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// L: the longest time, in nanoseconds, a core runs without being able
    /// to switch threads. Kernel holds, and the wait for a lock another core
    /// holds, since interrupts are off for both.
    pub hold: u64,
    /// What is kept from admission for best effort, parts per million.
    pub reserve: u64,
}

/// How a context with a budget is scheduled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Earliest deadline first, below the band.
    Reservation,
    /// Fixed priority, above every reservation.
    Band,
}

/// What one core has admitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreLoad {
    /// The sum of the rates of everything admitted, parts per million.
    rate: u64,
    /// The sum of Q over band contexts, nanoseconds.
    band: u64,
    /// How many reservations and band contexts have a period in each bucket.
    reservations: [u32; BUCKETS],
    bands: [u32; BUCKETS],
}

fn bucket(period: u64) -> usize {
    ((period / BASE).max(1).ilog2() as usize).min(BUCKETS - 1)
}

/// The floor of the lowest bucket in use: no period counted is shorter.
fn shortest(counts: &[u32; BUCKETS]) -> Option<u64> {
    counts.iter().position(|&n| n != 0).map(|k| BASE << k)
}

impl CoreLoad {
    pub const EMPTY: CoreLoad = CoreLoad {
        rate: 0,
        band: 0,
        reservations: [0; BUCKETS],
        bands: [0; BUCKETS],
    };

    /// What a context of `budget` every `period` counts for in the sum of
    /// rates, in parts per million, rounded up: a reservation's budget with
    /// one hold over its period, a band context's budget over its period.
    pub fn rate_of(class: Class, budget: u64, period: u64, limits: Limits) -> u64 {
        let hold = match class {
            Class::Reservation => limits.hold,
            Class::Band => 0,
        };
        ((budget + hold) * WHOLE).div_ceil(period.max(1))
    }

    /// What a context of `budget` every `period` takes of a domain's share,
    /// whatever its class: its long-run rate, parts per million, rounded up.
    pub fn share_of(budget: u64, period: u64) -> u64 {
        (budget * WHOLE).div_ceil(period.max(1))
    }

    /// Takes out of this sum another, all of whose contexts are in it.
    fn subtract(&mut self, other: &CoreLoad) {
        self.rate -= other.rate;
        self.band -= other.band;
        for k in 0..BUCKETS {
            self.reservations[k] -= other.reservations[k];
            self.bands[k] -= other.bands[k];
        }
    }

    /// The sum of the rates admitted, parts per million.
    pub fn rate(&self) -> u64 {
        self.rate
    }

    fn holds(&self, limits: Limits) -> bool {
        let bands: u64 = self.bands.iter().map(|&n| u64::from(n)).sum();
        let burst = 2 * self.band + (bands + 1) * limits.hold;
        let whole = WHOLE.saturating_sub(limits.reserve);
        if self.rate > whole {
            return false;
        }
        if shortest(&self.bands).is_some_and(|period| burst > period) {
            return false;
        }
        // U + burst / F <= whole, without the division.
        shortest(&self.reservations)
            .is_none_or(|shortest| self.rate * shortest + burst * WHOLE <= whole * shortest)
    }

    /// Counts a context in, if the core can still keep every promise with
    /// it; false, and nothing changed, if not. `period` is 1 ms to 1 s and
    /// `budget` at most that, as `CONTEXT_SET` requires.
    pub fn admit(&mut self, class: Class, budget: u64, period: u64, limits: Limits) -> bool {
        let mut with = *self;
        with.rate += Self::rate_of(class, budget, period, limits);
        match class {
            Class::Reservation => with.reservations[bucket(period)] += 1,
            Class::Band => {
                with.band += budget;
                with.bands[bucket(period)] += 1;
            }
        }
        if !with.holds(limits) {
            return false;
        }
        *self = with;
        true
    }

    /// Takes out a context that `admit` counted in, with the same numbers.
    /// What is left still passes the test: every term only falls.
    pub fn remove(&mut self, class: Class, budget: u64, period: u64, limits: Limits) {
        self.subtract(&Self::of(class, budget, period, limits));
    }

    /// What counting a context that ran as `ran` needs beside one that now
    /// is `new`, on the same core: it never has both, so the larger of each
    /// term. A period's place is kept unless `new` is in it.
    pub fn excess(ran: &CoreLoad, new: &CoreLoad) -> CoreLoad {
        let mut excess = CoreLoad {
            rate: ran.rate.saturating_sub(new.rate),
            band: ran.band.saturating_sub(new.band),
            reservations: [0; BUCKETS],
            bands: [0; BUCKETS],
        };
        for k in 0..BUCKETS {
            excess.reservations[k] = ran.reservations[k].saturating_sub(new.reservations[k]);
            excess.bands[k] = ran.bands[k].saturating_sub(new.bands[k]);
        }
        excess
    }

    /// The sum that holds one context and nothing else, tested against
    /// nothing.
    pub fn of(class: Class, budget: u64, period: u64, limits: Limits) -> CoreLoad {
        let mut one = CoreLoad::EMPTY;
        one.rate = Self::rate_of(class, budget, period, limits);
        match class {
            Class::Reservation => one.reservations[bucket(period)] = 1,
            Class::Band => {
                one.band = budget;
                one.bands[bucket(period)] = 1;
            }
        }
        one
    }
}

/// What can be counted as leaving: added to another of its kind, and taken
/// out of a sum that holds it.
pub trait Amount: Copy + Default + PartialEq {
    fn add(&mut self, other: &Self);
    fn take(&mut self, other: &Self);
}

impl Amount for u64 {
    fn add(&mut self, other: &u64) {
        *self += other;
    }

    fn take(&mut self, other: &u64) {
        *self -= other;
    }
}

impl Amount for CoreLoad {
    fn add(&mut self, other: &CoreLoad) {
        self.rate += other.rate;
        self.band += other.band;
        for k in 0..BUCKETS {
            self.reservations[k] += other.reservations[k];
            self.bands[k] += other.bands[k];
        }
    }

    fn take(&mut self, other: &CoreLoad) {
        self.subtract(other);
    }
}

/// One of the two sums of what is leaving: what it holds, until when, and the
/// name (`Leaving::push`) by which what was put in can be taken back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Part<T> {
    amount: T,
    until: u64,
    tag: u32,
}

/// What a context that ran ahead of its rate has left behind: still counted
/// until its zero-lag time (`docs/realtime.md` 7c), when the rate it was
/// promised has caught up with what it had.
///
/// Two sums, not a list, so that it is bounded and always drains. `going`
/// has a time that nothing more is added to, and `coming` takes what arrives
/// meanwhile, with the latest of its times; when `going` leaves, `coming`
/// takes its place. So an amount is counted until its own time or later,
/// and no longer than twice the longest time any was given ahead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Leaving<T> {
    going: Part<T>,
    coming: Part<T>,
    /// The last tag given out; 0 names nothing.
    last: u32,
}

impl<T: Amount> Leaving<T> {
    /// Counts `amount` as leaving at `until`, and answers the tag of the sum
    /// it is in; 0 for nothing.
    pub fn push(&mut self, until: u64, amount: T) -> u32 {
        if amount == T::default() {
            return 0;
        }
        let empty = self.going.amount == T::default();
        let part = if empty { &mut self.going } else { &mut self.coming };
        if part.amount == T::default() {
            self.last = self.last.checked_add(1).unwrap_or(1);
            *part = Part {
                amount,
                until,
                tag: self.last,
            };
        } else {
            part.amount.add(&amount);
            part.until = part.until.max(until);
        }
        part.tag
    }

    /// Takes `amount`, which `push` answered `tag` for, out of what is
    /// leaving; false if it has left already.
    pub fn retract(&mut self, tag: u32, amount: T) -> bool {
        if tag == 0 {
            return false;
        }
        let part = if self.going.tag == tag {
            &mut self.going
        } else if self.coming.tag == tag {
            &mut self.coming
        } else {
            return false;
        };
        if part.amount == T::default() {
            return false;
        }
        part.amount.take(&amount);
        if part.amount == T::default() {
            *part = Part::default();
        }
        self.close_up();
        true
    }

    fn close_up(&mut self) {
        if self.going.amount == T::default() {
            self.going = core::mem::take(&mut self.coming);
        }
    }

    /// What has left by `now`, which is taken out.
    pub fn drain(&mut self, now: u64) -> T {
        let mut gone = T::default();
        for _ in 0..2 {
            if self.going.amount != T::default() && now >= self.going.until {
                gone.add(&self.going.amount);
                self.going = Part::default();
                self.close_up();
            }
        }
        gone
    }

    /// All that is still counted.
    pub fn total(&self) -> T {
        let mut total = self.going.amount;
        total.add(&self.coming.amount);
        total
    }

    /// Takes what another counts into this one, each at its own time.
    pub fn take_over(&mut self, other: &Leaving<T>) {
        self.push(other.going.until, other.going.amount);
        self.push(other.coming.until, other.coming.amount);
    }
}

/// What one core has promised: `load`, which the test reads, and what of it
/// is only leaving.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    load: CoreLoad,
    leaving: Leaving<CoreLoad>,
}

impl Ledger {
    pub const EMPTY: Ledger = Ledger {
        load: CoreLoad::EMPTY,
        leaving: Leaving {
            going: Part {
                amount: CoreLoad::EMPTY,
                until: 0,
                tag: 0,
            },
            coming: Part {
                amount: CoreLoad::EMPTY,
                until: 0,
                tag: 0,
            },
            last: 0,
        },
    };

    /// What is counted at `now`.
    pub fn load(&mut self, now: u64) -> CoreLoad {
        let gone = self.leaving.drain(now);
        self.load.subtract(&gone);
        self.load
    }

    /// As `CoreLoad::admit`, beside what is counted at `now`.
    pub fn admit(&mut self, now: u64, class: Class, budget: u64, period: u64, limits: Limits) -> bool {
        self.load(now);
        self.load.admit(class, budget, period, limits)
    }

    /// Takes out at once a context that `admit` counted.
    pub fn remove(&mut self, now: u64, class: Class, budget: u64, period: u64, limits: Limits) {
        self.load(now);
        self.load.remove(class, budget, period, limits);
    }

    /// Counts `amount` till `until`, tested against nothing: it is no more
    /// than what was just taken out. Answers its tag (`Leaving::push`).
    pub fn linger(&mut self, now: u64, until: u64, amount: CoreLoad) -> u32 {
        self.load(now);
        if until <= now {
            return 0;
        }
        self.load.add(&amount);
        self.leaving.push(until, amount)
    }

    /// Takes out at once what `linger` answered `tag` for, if it has not
    /// left already.
    pub fn retract(&mut self, now: u64, tag: u32, amount: CoreLoad) {
        self.load(now);
        if self.leaving.retract(tag, amount) {
            self.load.subtract(&amount);
        }
    }
}
