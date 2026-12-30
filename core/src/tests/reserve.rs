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
    /// Run beyond the budget and not yet paid back.
    owed: u64,
    deadline: u64,
    blocked: bool,
    slept: bool,
    throttled: bool,
    totals: Totals,
    /// The budget of every period begun, less what was lost unused at its
    /// end or cut by a new budget: what the thread was entitled to run.
    granted: u64,
    /// A reservation, which the wake rule applies to.
    server: bool,
}

impl Model {
    fn boundary(&mut self, now: u64) {
        if self.budget == 0 || now != self.deadline {
            return;
        }
        if !self.slept && self.left > 0 {
            self.totals.misses += 1;
        }
        self.granted -= self.left;
        if let Some((budget, period)) = self.next.take() {
            self.budget = budget;
            self.period = period;
        }
        self.deadline += self.period;
        // What is owed comes out of the new period first.
        let pay = self.owed.min(self.budget);
        self.owed -= pay;
        self.left = self.budget - pay;
        self.granted += self.budget;
        self.totals.periods += 1;
        self.slept = self.blocked;
        // Still paying: it stays set aside.
        self.throttled = self.throttled && self.left == 0;
    }

    /// A new period at `now` if a reservation has more left than its rate
    /// allows before its deadline, as `left / (deadline - now) > Q / T`.
    fn restart(&mut self, now: u64) {
        if !self.server || self.budget == 0 {
            return;
        }
        if self.left * self.period <= (self.deadline - now) * self.budget {
            return;
        }
        if let Some((budget, period)) = self.next.take() {
            self.budget = budget;
            self.period = period;
        }
        self.granted -= self.left;
        self.left = self.budget;
        self.granted += self.budget;
        self.deadline = now + self.period;
        self.slept = self.blocked;
        self.totals.periods += 1;
    }

    /// When a supply at the rate would have given what was had of this
    /// period.
    fn zero_lag(&self) -> u64 {
        if self.left == 0 {
            return self.deadline;
        }
        self.deadline.saturating_sub(self.left * self.period / self.budget)
    }

    /// New numbers for a bound context, from `until` on.
    fn change(&mut self, now: u64, until: u64, budget: u64, period: u64) {
        self.granted -= self.left;
        if until > now {
            self.next = Some((budget, period));
            self.left = 0;
            self.deadline = until;
            return;
        }
        self.next = None;
        (self.budget, self.period) = (budget, period);
        let pay = self.owed.min(budget);
        self.owed -= pay;
        self.left = budget - pay;
        self.granted += budget;
        self.deadline = now + period;
        self.slept = self.blocked;
        self.throttled &= self.left == 0;
        self.totals.periods += 1;
    }

    /// The thread wants the CPU again.
    fn wake(&mut self, now: u64) {
        let waited = self.blocked;
        self.blocked = false;
        if waited {
            self.restart(now);
        }
    }

    fn set(&mut self, now: u64, budget: u64, period: u64) {
        if budget == 0 {
            *self = Model {
                server: self.server,
                blocked: self.blocked,
                slept: true,
                totals: self.totals,
                ..Model::default()
            };
        } else if self.budget == 0 {
            self.budget = budget;
            self.period = period;
            self.left = budget;
            // Counted from what was used before this budget.
            self.granted = budget + self.totals.used;
            self.deadline = now + period;
            self.slept = true;
            self.totals.periods += 1;
        } else {
            self.next = ((budget, period) != (self.budget, self.period)).then_some((budget, period));
            self.granted -= self.left - self.left.min(budget);
            self.left = self.left.min(budget);
        }
    }

    /// The thread runs for a tick.
    fn run(&mut self) {
        if self.budget == 0 {
            return;
        }
        self.totals.used += 1;
        if self.left > 0 {
            self.left -= 1;
        } else {
            self.owed += 1;
        }
    }

    /// Its core finds it out of budget and sets it aside.
    fn throttle(&mut self) {
        self.throttled = true;
        self.totals.overruns += 1;
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// The thread runs for up to this many ticks, if it may, and when its
    /// budget ends its core is this many ticks late in stopping it.
    Run(u64, u64),
    /// Time passes with the thread as it is.
    Pass(u64),
    Block,
    Wake,
    /// A blocked thread is handed a core without being queued.
    Handed,
    /// A call moves a bound context or gives it new numbers.
    Change(u64, u64),
    Set(u64, u64),
    Unset,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1..30u64, prop_oneof![3 => Just(0u64), 1 => 1..25u64]).prop_map(|(t, late)| Op::Run(t, late)),
        3 => (1..30u64).prop_map(Op::Pass),
        1 => Just(Op::Block),
        2 => Just(Op::Wake),
        1 => Just(Op::Handed),
        1 => (1..12u64, 0..12u64).prop_map(|(budget, more)| Op::Change(budget, budget + more)),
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
    fn an_account_agrees_with_the_model(
        ops in prop::collection::vec(op(), 1..80),
        server in any::<bool>(),
    ) {
        let mut account = Account::NONE;
        account.schedule_by_deadline(server);
        let mut model = Model { blocked: true, slept: true, server, ..Model::default() };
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
                    model.wake(now);
                    if account.spent() && !account.is_throttled() {
                        // Woken out of budget: set aside, as `enqueue` does.
                        account.throttle();
                        model.throttle();
                    }
                }
                Op::Handed => {
                    model.boundary(now);
                    if model.blocked && !model.throttled && model.budget != 0 {
                        account.charge(now, 0);
                        model.wake(now);
                        if account.spent() {
                            account.throttle();
                            model.throttle();
                        }
                    }
                }
                Op::Change(budget, period) => {
                    model.boundary(now);
                    if model.budget != 0 {
                        let until = account.zero_lag(now);
                        prop_assert_eq!(until, model.zero_lag());
                        account.change(now, until, budget, period, false);
                        model.change(now, until, budget, period);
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
                Op::Run(ticks, late) => {
                    let end = now + ticks;
                    while now < end {
                        model.boundary(now);
                        let may = !model.blocked && !model.throttled;
                        if !may {
                            now += 1;
                            account.replenish(now);
                            continue;
                        }
                        // The core takes it up, and learns its next event.
                        let event = account.charge(now, 0);
                        prop_assert!(event >= now);
                        prop_assert_eq!(account.spent(), model.budget != 0 && model.left == 0);
                        model.wake(now);
                        if account.spent() {
                            // Out before it ran (it still owes): set aside.
                            prop_assert_eq!(event, now);
                            account.throttle();
                            model.throttle();
                            continue;
                        }
                        // It runs to its event, or to the end of the turn,
                        // and past its budget's end by `late` if that came.
                        let mut until = event.min(end);
                        prop_assert!(until > now, "an account not spent runs");
                        let out = model.budget != 0 && until == now + model.left && until < model.deadline;
                        if out {
                            // Not through a whole period: see `charge`.
                            until = (until + late).min(model.deadline + model.next.map_or(model.period, |next| next.1) - 1);
                        }
                        for tick in now..until {
                            model.boundary(tick);
                            model.run();
                        }
                        account.charge(until, until - now);
                        now = until;
                        model.boundary(now);
                        prop_assert_eq!(account.spent(), model.budget != 0 && model.left == 0);
                        if account.spent() {
                            account.throttle();
                            model.throttle();
                        }
                    }
                    model.boundary(now);
                }
            }
            let real = seen(&account, now);
            prop_assert_eq!(real.has_budget(), model.budget != 0);
            if model.budget != 0 {
                prop_assert_eq!(real.left(), model.left, "left at {}", now);
                prop_assert_eq!(real.owed(), model.owed, "owed at {}", now);
                // Over any stretch: no more than was granted, but for what
                // is still owed, which is one lateness at most.
                prop_assert_eq!(model.totals.used + model.left, model.granted + model.owed);
                prop_assert_eq!(real.deadline(), model.deadline);
                prop_assert_eq!(real.is_throttled(), model.throttled);
                prop_assert_eq!(real.parameters(), model.next.unwrap_or((model.budget, model.period)));
            }
            prop_assert_eq!(real.totals(), model.totals);
        }
    }

    /// A charge that comes late (the core could not stop the thread at its
    /// event) never gives the thread budget: what it ran beyond its budgets
    /// is owed, and what is owed is exactly what it ran less what the
    /// periods begun allowed.
    #[test]
    fn a_late_charge_is_owed(
        budget in 1..50u64, more in 0..50u64, start in 0..100u64, late in 0..200u64,
    ) {
        let period = budget + more;
        // Into the second period, not through it.
        let late = late % period;
        let mut account = Account::NONE;
        account.wake(start);
        account.set(start, budget, period);
        // It runs from the start to `late` past the end of its first period.
        let now = start + period + late;
        account.charge(now, period + late);
        let begun = late / period + 2;
        prop_assert_eq!(account.deadline(), start + begun * period);
        prop_assert_eq!(account.totals().periods, begun);
        prop_assert!(account.left() == 0 || account.owed() == 0);
        prop_assert_eq!(account.left() + period + late, begun * budget + account.owed());
        // Set aside, it comes back when its debt is paid and not before:
        // a period for every budget owed.
        if account.spent() {
            account.throttle();
            let owed = account.owed();
            let mut waits = 0;
            let mut at = account.deadline();
            while !account.replenish(at) {
                at = account.deadline();
                waits += 1;
                prop_assert!(waits <= 300);
            }
            prop_assert_eq!(waits, owed / budget);
            prop_assert_eq!(account.left(), budget - owed % budget);
        }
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

#[test]
fn a_look_at_an_account_does_not_end_its_threads_wait() {
    let mut account = Account::bound(0, 2, 10, 0);
    account.wake(0);
    account.charge(2, 2);
    assert!(account.spent());
    assert_eq!(account.throttle(), 10);
    // Somebody reads it after the period's end, before the thread's core.
    account.roll(13);
    assert_eq!((account.left(), account.deadline()), (2, 20));
    assert!(account.is_throttled(), "only `replenish`, `release` and `set` end it");
    assert!(account.replenish(13));
    assert!(!account.is_throttled());
    // A new budget set in such a moment ends it too.
    let mut account = Account::bound(0, 2, 10, 0);
    account.wake(0);
    account.charge(2, 2);
    account.throttle();
    account.set(13, 1, 10);
    assert!(!account.is_throttled());
}

#[test]
fn new_numbers_start_at_the_zero_lag_time() {
    // 400 of 1000, 100 had: paid for at 250.
    let mut account = Account::bound(0, 400, 1000, 0);
    account.charge(100, 100);
    assert_eq!(account.zero_lag(100), 250);
    account.change(100, 250, 4, 10, false);
    assert!(account.spent());
    account.roll(250);
    assert_eq!((account.left(), account.deadline()), (4, 260));
    // Behind its rate: at once.
    let mut account = Account::bound(0, 400, 1000, 0);
    account.charge(100, 100);
    assert!(account.zero_lag(600) <= 600);
    account.change(600, 250, 4, 10, false);
    assert_eq!((account.left(), account.deadline()), (4, 610));
}

#[test]
fn time_run_before_the_budget_was_taken_as_used_is_owed_by_nobody() {
    let mut account = Account::bound(0, 40, 100, 0);
    account.change(30, 100, 40, 100, true);
    // What ran since the change, 1 ns, is owed all the same.
    account.charge(31, 31);
    assert_eq!((account.owed(), account.totals().used), (1, 31));
    // Only that one charge.
    account.charge(33, 2);
    assert_eq!(account.owed(), 3);
}

#[test]
fn what_is_owed_is_kept_when_unbound() {
    let mut account = Account::bound(0, 10, 100, 0);
    account.charge(35, 35);
    // 25 owed: the rest of this period and three more.
    assert_eq!(account.resume(35), 100 + 3 * 100);
}
