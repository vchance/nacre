//! The admission test for CPU time (`docs/realtime.md` section 8): what one
//! core has promised, and whether it can promise more. No lock and no
//! machine in it.
//!
//! Not yet called by the kernel: stage 4 of `docs/realtime.md` section 5
//! (admission) is not built. This is its arithmetic, here so that it can be
//! checked against a simulator before anything depends on it
//! (`tests/admit.rs`), which the plan asked for.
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
        self.rate -= Self::rate_of(class, budget, period, limits);
        match class {
            Class::Reservation => self.reservations[bucket(period)] -= 1,
            Class::Band => {
                self.band -= budget;
                self.bands[bucket(period)] -= 1;
            }
        }
    }
}
