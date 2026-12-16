//! CPU accounts (`reserve`, `docs/realtime.md` 7a) against a model that steps
//! a clock one tick at a time.

use proptest::prelude::*;

use crate::reserve::{Account, NEVER, Totals};

/// The rules, a tick at a time and with nothing lazy: at the start of every
/// tick a period that ends there is rolled over.
#[derive(Clone, Debug, Default)]
struct Model {
    budget: u64,
    period: u64,
    next: Option<(u64, u64)>,
    left: u64,
    deadline: u64,
    blocked: bool,
    slept: bool,
    throttled: bool,
    totals: Totals,
    /// What ran in the period that is running, and the most any period saw
    /// beyond its budget.
    ran: u64,
    excess: u64,
}

impl Model {
    fn boundary(&mut self, now: u64) {
        if self.budget == 0 || now != self.deadline {
            return;
        }
        if !self.slept && self.left > 0 {
            self.totals.misses += 1;
        }
        self.excess = self.excess.max(self.ran.saturating_sub(self.budget));
        self.ran = 0;
        if let Some((budget, period)) = self.next.take() {
            self.budget = budget;
            self.period = period;
        }
        self.deadline += self.period;
        self.left = self.budget;
        self.totals.periods += 1;
        self.slept = self.blocked;
        self.throttled = false;
    }

    fn set(&mut self, now: u64, budget: u64, period: u64) {
        if budget == 0 {
            *self = Model {
                blocked: self.blocked,
                slept: true,
                totals: self.totals,
                excess: self.excess,
                ..Model::default()
            };
        } else if self.budget == 0 {
            self.budget = budget;
            self.period = period;
            self.left = budget;
            self.deadline = now + period;
            self.slept = true;
            self.totals.periods += 1;
        } else {
            self.next = ((budget, period) != (self.budget, self.period)).then_some((budget, period));
            self.left = self.left.min(budget);
        }
    }

    /// The thread runs for the tick that begins at `now`.
    fn run(&mut self, now: u64) {
        if self.budget == 0 {
            return;
        }
        self.left -= 1;
        self.ran += 1;
        self.totals.used += 1;
        if self.left == 0 && now + 1 < self.deadline {
            self.throttled = true;
            self.totals.overruns += 1;
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// The thread runs for up to this many ticks, if it may.
    Run(u64),
    /// Time passes with the thread as it is.
    Pass(u64),
    Block,
    Wake,
    Set(u64, u64),
    Unset,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1..30u64).prop_map(Op::Run),
        3 => (1..30u64).prop_map(Op::Pass),
        1 => Just(Op::Block),
        2 => Just(Op::Wake),
        1 => (1..12u64, 0..12u64).prop_map(|(budget, more)| Op::Set(budget, budget + more)),
        1 => Just(Op::Unset),
    ]
}

/// The account as a careful core would see it at `now`.
fn seen(account: &Account, now: u64) -> Account {
    let mut copy = *account;
    copy.roll(now);
    copy
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 512 }))]

    /// A core that does what `charge` tells it (looks again at the event it
    /// names, sets the thread aside when the budget is spent, puts it back
    /// at its replenishment) keeps the account equal to the model at every
    /// tick, and no period sees more than its budget run.
    #[test]
    fn an_account_agrees_with_the_model(ops in prop::collection::vec(op(), 1..80)) {
        let mut account = Account::NONE;
        let mut model = Model { blocked: true, slept: true, ..Model::default() };
        let mut now = 100;
        for op in ops {
            match op {
                Op::Set(budget, period) => {
                    account.set(now, budget, period);
                    model.boundary(now);
                    model.set(now, budget, period);
                }
                Op::Unset => {
                    account.set(now, 0, 0);
                    model.set(now, 0, 0);
                }
                Op::Block => {
                    account.block(now);
                    model.boundary(now);
                    model.blocked = true;
                    model.slept = true;
                }
                Op::Wake => {
                    account.wake(now);
                    model.boundary(now);
                    model.blocked = false;
                    if account.spent() && !account.is_throttled() {
                        // Woken out of budget: set aside, as `enqueue` does.
                        account.throttle();
                        model.throttled = true;
                        model.totals.overruns += 1;
                    }
                }
                Op::Pass(ticks) => {
                    for _ in 0..ticks {
                        model.boundary(now);
                        now += 1;
                        account.replenish(now);
                    }
                    model.boundary(now);
                }
                Op::Run(ticks) => {
                    let end = now + ticks;
                    while now < end {
                        model.boundary(now);
                        let may = !model.blocked && !model.throttled;
                        if !may {
                            now += 1;
                            account.replenish(now);
                            continue;
                        }
                        // The core runs it up to its next event, and charges.
                        let event = account.charge(now, 0);
                        prop_assert!(event >= now);
                        if account.spent() {
                            prop_assert_eq!(event, now);
                            account.throttle();
                            // The model saw this when the last tick ran.
                            continue;
                        }
                        let until = event.min(end);
                        prop_assert!(until > now, "an account not spent runs");
                        for tick in now..until {
                            model.boundary(tick);
                            model.run(tick);
                        }
                        prop_assert_eq!(account.charge(until, until - now).max(until), account.event(until));
                        now = until;
                        if account.spent() {
                            account.throttle();
                        }
                    }
                    model.boundary(now);
                }
            }
            let real = seen(&account, now);
            prop_assert_eq!(real.has_budget(), model.budget != 0);
            if model.budget != 0 {
                prop_assert_eq!(real.left(), model.left, "left at {}", now);
                prop_assert_eq!(real.deadline(), model.deadline);
                prop_assert_eq!(real.is_throttled(), model.throttled);
                prop_assert_eq!(real.parameters(), model.next.unwrap_or((model.budget, model.period)));
            }
            prop_assert_eq!(real.totals(), model.totals);
            prop_assert_eq!(model.excess, 0, "a period ran more than its budget");
            prop_assert!(model.ran <= model.budget || model.budget == 0);
        }
    }

    /// A charge that comes late (the core could not stop the thread at its
    /// event) never gives the thread budget back: what is left only falls
    /// within a period, and the overshoot past a period's end is taken from
    /// the next.
    #[test]
    fn a_late_charge_is_taken_from_the_next_period(
        budget in 1..50u64, more in 0..50u64, start in 0..100u64, late in 0..40u64,
    ) {
        let period = budget + more;
        let mut account = Account::NONE;
        account.wake(start);
        account.set(start, budget, period);
        // It runs from the start to `late` past the end of its first period.
        let now = start + period + late;
        account.charge(now, period + late);
        let begun = (late / period) * period;
        prop_assert_eq!(account.deadline(), start + period + begun + period);
        prop_assert_eq!(account.left(), budget.saturating_sub(late - begun));
        prop_assert_eq!(account.totals().used, period + late);
    }
}

#[test]
fn an_account_with_no_budget_is_never_charged_or_spent() {
    let mut account = Account::NONE;
    assert_eq!(account.charge(50, 1_000_000), NEVER);
    assert_eq!(account.event(50), NEVER);
    assert!(!account.spent() && !account.has_budget());
    account.roll(u64::MAX);
    assert_eq!(account.totals(), Totals::default());
}

#[test]
fn a_period_with_budget_left_is_missed_only_if_the_thread_wanted_all_of_it() {
    let mut account = Account::NONE;
    account.wake(0);
    account.set(0, 10, 100);
    // The first period began as the budget was given: not a whole period.
    account.charge(105, 3);
    assert_eq!(account.totals().misses, 0);
    // The second: ready throughout, and ran 3 of 10.
    account.roll(200);
    assert_eq!(account.totals().misses, 1);
    // The third: it blocked for a while.
    account.block(210);
    account.wake(250);
    account.roll(300);
    assert_eq!(account.totals().misses, 1);
    // Three more go by unseen, ready and never run: each is missed. The
    // period it woke in is not.
    account.roll(699);
    assert_eq!(account.totals().misses, 4);
    assert_eq!(account.totals().periods, 7);
    // Used up: not a miss.
    account.charge(650, 10);
    assert!(account.spent());
    account.throttle();
    assert!(!account.replenish(699) && account.replenish(700));
    assert_eq!(account.totals().misses, 4);
    assert_eq!(account.totals().overruns, 1);
}

#[test]
fn unbinding_gives_up_what_is_left_of_a_period_that_was_used() {
    let mut account = Account::bound(1_000, 10, 100, 0);
    assert_eq!((account.left(), account.deadline()), (10, 1_100));
    // Nothing used: nothing to remember.
    assert_eq!(account.resume(1_050), 0);
    account.charge(1_060, 4);
    let resume = account.resume(1_060);
    assert_eq!(resume, 1_100);
    // Bound again in the same period: spent until it ends, then the grid
    // goes on from there.
    let mut again = Account::bound(1_070, 10, 100, resume);
    assert!(again.spent());
    assert_eq!(again.event(1_070), 1_070);
    again.wake(1_070);
    assert_eq!(again.throttle(), 1_100);
    assert!(again.replenish(1_100));
    assert_eq!((again.left(), again.deadline()), (10, 1_200));
    // Bound after it ended: a new grid.
    let later = Account::bound(1_100, 10, 100, resume);
    assert_eq!((later.left(), later.deadline()), (10, 1_200));
    // No budget: nothing.
    assert!(!Account::bound(5, 0, 0, 900).has_budget());
}

#[test]
fn a_new_budget_waits_for_the_next_period_and_cuts_what_is_left() {
    let mut account = Account::bound(0, 50, 100, 0);
    account.charge(10, 10);
    account.set(10, 80, 200);
    assert_eq!((account.left(), account.deadline()), (40, 100), "no more in this period");
    assert_eq!(account.parameters(), (80, 200));
    account.set(20, 5, 200);
    assert_eq!(account.left(), 5, "cut at once");
    account.roll(100);
    assert_eq!((account.left(), account.deadline()), (5, 300));
    // The same again changes nothing.
    account.set(110, 5, 200);
    assert_eq!((account.left(), account.deadline()), (5, 300));
}

#[test]
fn a_thread_that_is_charged_wants_the_cpu_however_it_was_woken() {
    let mut account = Account::bound(0, 10, 100, 0);
    account.block(5);
    // Handed a core directly, with no wake: taken up, and it runs a little.
    account.charge(120, 0);
    account.charge(123, 3);
    // Ready from then on, and not run again: the period it woke in is not a
    // miss, the next is.
    account.roll(200);
    assert_eq!(account.totals().misses, 0);
    account.roll(300);
    assert_eq!(account.totals().misses, 1);
}
