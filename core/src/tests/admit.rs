//! The admission test (`admit`, `docs/realtime.md` section 8) against a
//! simulator of one core: no set of contexts the test admits misses a
//! deadline, whatever the threads and the kernel's holds do within what the
//! test assumes; and the test as first written, which counted the hold once
//! for the core, admits a set that does miss.
//!
//! The simulator steps a clock in ticks of 100 us. It is the model of
//! section 8, not the kernel's queues (the deadline class is stage 5):
//!
//! - Band contexts run first, by level, each with a budget set back to Q
//!   every T on a fixed grid; each wants the CPU from some point in every
//!   period, so that it can spend one budget at the end of a period and the
//!   next at once.
//! - Reservations run next, earliest deadline first, always ready: a job a
//!   period, due at the period's end.
//! - Best effort runs when nothing else does.
//! - Whatever runs may begin a hold of up to L ticks, in which the core
//!   cannot switch: charged to it, and run to its end though its budget is
//!   spent, which is how a budget is overrun. What a context ran too long
//!   is taken from its next period, as `reserve` has it.
//!
//! A reservation misses when a period ends with budget left.

use proptest::prelude::*;

use crate::admit::{Class, CoreLoad, Limits};

const TICK: u64 = 100_000;

#[derive(Clone, Copy, Debug)]
struct Task {
    class: Class,
    /// In ticks.
    budget: u64,
    period: u64,
    /// When its first period begins.
    offset: u64,
}

/// A small generator, so that a case is one seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// How the threads and the kernel behave.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Holds {
    /// Holds begin at random, of random length.
    Random,
    /// Every thread begins the longest hold with one tick of budget left,
    /// and best effort whenever it runs.
    Worst,
}

/// Runs `tasks` for `ticks`; the first miss, as (task, time), if any.
fn simulate(tasks: &[Task], hold: u64, ticks: u64, holds: Holds, seed: u64) -> Option<(usize, u64)> {
    let mut random = Random(seed | 1);
    let n = tasks.len();
    let mut left = vec![0u64; n];
    // What each ran beyond its budget, to be paid from its next period.
    let mut owed = vec![0u64; n];
    // When a band context starts wanting the CPU in this period.
    let mut from = vec![0u64; n];
    // Who holds the core, and for how many more ticks. `n` is best effort.
    let mut held: Option<(usize, u64)> = None;
    for now in 0..ticks {
        for (i, task) in tasks.iter().enumerate() {
            if now >= task.offset && (now - task.offset) % task.period == 0 {
                // Budget left, and not because the period began in debt.
                if task.class == Class::Reservation && left[i] > 0 && now > task.offset {
                    return Some((i, now));
                }
                let pay = owed[i].min(task.budget);
                owed[i] -= pay;
                left[i] = task.budget - pay;
                from[i] = now
                    + match holds {
                        Holds::Random => random.below(task.period - task.budget + 1),
                        // Late in one period and at once in the next.
                        Holds::Worst if (now - task.offset) / task.period % 2 == 0 => {
                            task.period - task.budget
                        }
                        Holds::Worst => 0,
                    };
            }
        }
        let running = match held {
            Some((who, _)) => who,
            None => {
                let ready = |i: &usize| left[*i] > 0 && now >= tasks[*i].offset;
                // Band first, in the order given (its level); then the
                // earliest deadline.
                let band = (0..n).find(|i| tasks[*i].class == Class::Band && ready(i) && now >= from[*i]);
                let reservation = (0..n)
                    .filter(|i| tasks[*i].class == Class::Reservation && ready(i))
                    .min_by_key(|&i| {
                        let task = tasks[i];
                        task.offset + ((now - task.offset) / task.period + 1) * task.period
                    });
                let who = band.or(reservation).unwrap_or(n);
                let begins = match holds {
                    Holds::Random => random.below(4) == 0,
                    Holds::Worst => who == n || left[who] == 1,
                };
                if hold > 0 && begins {
                    let length = match holds {
                        Holds::Random => 1 + random.below(hold),
                        Holds::Worst => hold,
                    };
                    held = Some((who, length));
                }
                who
            }
        };
        if running < n {
            if left[running] > 0 {
                left[running] -= 1;
            } else {
                owed[running] += 1;
            }
        }
        held = match held {
            Some((who, more)) if more > 1 => Some((who, more - 1)),
            _ => None,
        };
    }
    None
}

/// Admits what the test lets in, of `wanted`, in order.
fn admitted(wanted: &[Task], limits: Limits) -> (CoreLoad, Vec<Task>) {
    let mut load = CoreLoad::EMPTY;
    let mut tasks = Vec::new();
    for &task in wanted {
        if load.admit(task.class, task.budget * TICK, task.period * TICK, limits) {
            tasks.push(task);
        }
    }
    // The band's levels first, as the simulator reads them.
    tasks.sort_by_key(|task| task.class == Class::Reservation);
    (load, tasks)
}

fn task() -> impl Strategy<Value = Task> {
    (any::<bool>(), 10..120u64, 1..40u64, 0..200u64).prop_map(|(band, period, budget, offset)| Task {
        class: if band { Class::Band } else { Class::Reservation },
        budget: budget.min(period),
        period,
        offset,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 400 }))]

    /// Whatever is admitted with no reserve at all, so at the edge of the
    /// test, meets every deadline, under random holds and under the worst.
    #[test]
    fn nothing_admitted_misses_a_deadline(
        wanted in prop::collection::vec(task(), 1..9),
        hold in 0..4u64,
        seed in any::<u64>(),
    ) {
        let limits = Limits { hold: hold * TICK, reserve: 0 };
        let (load, tasks) = admitted(&wanted, limits);
        prop_assert!(load.rate() <= crate::admit::WHOLE);
        let longest = tasks.iter().map(|task| task.period).max().unwrap_or(1);
        let ticks = 200 + 12 * longest;
        for holds in [Holds::Random, Holds::Worst] {
            let missed = simulate(&tasks, hold, ticks, holds, seed);
            prop_assert_eq!(missed, None, "{:?} with {:?}", tasks, holds);
        }
    }

    /// Taking contexts out, in any order, leaves the sums as if they had
    /// never been in, and nothing that was admitted needs admitting again.
    #[test]
    fn removing_gives_back_exactly_what_admitting_took(
        wanted in prop::collection::vec(task(), 1..9),
        hold in 0..4u64,
        order in any::<u64>(),
    ) {
        let limits = Limits { hold: hold * TICK, reserve: 50_000 };
        let (mut load, mut tasks) = admitted(&wanted, limits);
        let mut random = Random(order | 1);
        while !tasks.is_empty() {
            let task = tasks.swap_remove(random.below(tasks.len() as u64) as usize);
            load.remove(task.class, task.budget * TICK, task.period * TICK, limits);
            // What is left would be admitted from nothing.
            let mut again = CoreLoad::EMPTY;
            for task in &tasks {
                prop_assert!(again.admit(task.class, task.budget * TICK, task.period * TICK, limits));
            }
            prop_assert_eq!(again, load);
        }
        prop_assert_eq!(load, CoreLoad::EMPTY);
    }
}

/// The test as `docs/realtime.md` first had it counted the hold once for the
/// core: U + U_b + (2B + L) / F <= 1 - reserve, budgets as Q. Five
/// reservations of 300 us in 2 ms and one of 100 us with a hold of 300 us
/// pass that (0.8 + 0.15), and miss: in one period each of the five can run
/// its budget and the rest of a hold. The test here counts a reservation as
/// (Q + L) / T and admits two of them.
#[test]
fn a_hold_counted_once_for_the_core_admits_a_set_that_misses() {
    let hold = 3;
    let mut six: Vec<Task> = (0..5)
        .map(|_| Task {
            class: Class::Reservation,
            budget: 3,
            period: 20,
            offset: 0,
        })
        .collect();
    six.push(Task {
        class: Class::Reservation,
        budget: 1,
        period: 20,
        offset: 0,
    });
    let utilisation: u64 = six.iter().map(|task| task.budget * 1_000_000 / task.period).sum();
    assert!(utilisation + hold * 1_000_000 / 20 <= 950_000, "the first form admits them");
    assert!(simulate(&six, hold, 400, Holds::Worst, 1).is_some(), "and they miss");
    let limits = Limits {
        hold: hold * TICK,
        reserve: 50_000,
    };
    let (_, tasks) = admitted(&six[..5], limits);
    assert_eq!(tasks.len(), 2, "0.3 each with the hold, and 0.15 for the core's");
    assert_eq!(simulate(&tasks, hold, 400, Holds::Worst, 1), None);
}

#[test]
fn what_the_test_refuses() {
    let ms = 1_000_000;
    let limits = Limits {
        hold: 100_000,
        reserve: 50_000,
    };
    let mut load = CoreLoad::EMPTY;
    // A band context alone: two budgets and two holds within its period.
    assert!(!load.admit(Class::Band, ms, 2 * ms, limits), "2 + 0.2 ms in 2 ms");
    assert!(load.admit(Class::Band, 2 * ms, 20 * ms, limits));
    assert_eq!(load.rate(), 100_000);
    // A reservation of a short period beside it pays for the band's burst:
    // (2 * 2 + 0.2) ms in 4 ms is more than a core.
    assert!(!load.admit(Class::Reservation, ms, 4 * ms, limits));
    // In 16 ms it is 0.2625 of one, and the rates 0.1 and 0.55.
    assert!(load.admit(Class::Reservation, 8 * ms + 700_000, 16 * ms, limits));
    assert_eq!(load.rate(), 650_000);
    // What is left: 0.95 - 0.65 - 0.2625 = 0.0375.
    assert!(!load.admit(Class::Reservation, 4 * ms, 100 * ms, limits));
    assert!(load.admit(Class::Reservation, 3 * ms, 100 * ms, limits));
    // The reserve is not for sale.
    let mut alone = CoreLoad::EMPTY;
    assert!(!alone.admit(Class::Reservation, 96 * ms, 100 * ms, limits));
    assert!(alone.admit(Class::Reservation, 94 * ms, 100 * ms, limits));
    // A domain's share is the long-run rate, without the hold.
    assert_eq!(CoreLoad::share_of(2 * ms, 20 * ms), 100_000);
}
