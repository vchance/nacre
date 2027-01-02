//! Admission as the calls do it (`docs/realtime.md` 7b): what `CONTEXT_SET`
//! counts on a core and refuses, what goes with a context, and a domain's
//! share of CPU, split by `DOMAIN_CEILING` and spent at `CONTEXT_BIND`.

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::admit::{Class, CoreLoad, Limits};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, DEFAULT_HOLD_NS, NO_SLOT, NONE, call, kind, status};

const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = crate::space::USER_BASE as u64 + 0x40;
const STACK: u64 = crate::space::USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
const WHOLE: u64 = abi::sched::SHARE_WHOLE;
const LIMITS: Limits = Limits {
    hold: DEFAULT_HOLD_NS,
    reserve: abi::sched::RESERVE,
};
const OK: Outcome = Outcome::Reply([status::OK, 0, 0]);

/// A machine of two cores and a domain with one thread, `p`, which the
/// kernel started: any level, and two cores' worth of share.
fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    rig.scheduler.set_cores(2);
    let budget = rig.budget(400);
    // Slot 0 is a print capability, for the calls that write a line.
    let print = rig.service(crate::object::Service::Print);
    let p = rig.spawn(&[(print, rights::WRITE)], budget);
    (rig, p, budget)
}

/// A stopped thread of `p`'s domain, or of the domain in `domain`: its
/// capability's slot and its own.
fn thread(rig: &mut Rig, p: usize, domain: u64) -> (u64, usize) {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, domain, 0, 0])[1];
    let object = rig.object_in(p, slot).expect("a capability");
    let t = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    (slot, t)
}

/// `CONTEXT_SET` of a band context, level 1.
pub(super) fn set(rig: &mut Rig, p: usize, sc: u64, core: u64, budget: u64, period: u64) -> Outcome {
    set_at(rig, p, sc, 1, core, budget, period)
}

fn set_at(rig: &mut Rig, p: usize, sc: u64, level: u64, core: u64, budget: u64, period: u64) -> Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, level, core, budget, period, 0, 0, 0])
}

/// A context not yet set.
pub(super) fn context(rig: &mut Rig, p: usize) -> u64 {
    rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1]
}

/// What a core holding `contexts` (budget, period) has admitted.
fn load(contexts: &[(u64, u64)]) -> CoreLoad {
    let mut load = CoreLoad::EMPTY;
    for &(budget, period) in contexts {
        assert!(load.admit(Class::Band, budget, period, LIMITS));
    }
    load
}

/// The share of domain `d`: given to it, taken by what it set, given on.
fn share(rig: &Rig, d: usize) -> (u32, u32, u32) {
    let global = rig.scheduler.global();
    let domain = global.domains[d].as_ref().expect("a domain");
    (domain.share, domain.share_bound, domain.share_given)
}

#[test]
fn a_core_admits_what_it_can_promise_and_refuses_the_rest() {
    let (mut rig, p, _) = one();
    let a = context(&mut rig, p);
    let b = context(&mut rig, p);
    assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
    // Counted from the call that gives the budget, bound or not.
    let first = (12 * MS, 32 * MS);
    assert_eq!(set(&mut rig, p, a, 0, first.0, first.1), OK);
    assert_eq!(rig.scheduler.load_of(0), load(&[first]));
    // 0.375 and 0.6 are more than the core less its reserve.
    assert_eq!(set(&mut rig, p, b, 0, 600 * MS, 1000 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(rig.scheduler.load_of(0), load(&[first]), "nothing changed");
    rig.ok(p, call::CONTEXT_INFO, [b, 0, 0, 0]);
    assert_eq!(rig.answer(p)[5], 0, "and it has no budget");
    // Two of every budget and a hold a context and one more must fit in the
    // shortest period: 52.3 ms do not fit in 32.
    assert_eq!(set(&mut rig, p, b, 0, 14 * MS, 32 * MS), failed(status::NOT_ADMITTED));
    // On the other core there is room.
    assert_eq!(set(&mut rig, p, b, 1, 14 * MS, 32 * MS), OK);
    assert_eq!(rig.scheduler.load_of(1), load(&[(14 * MS, 32 * MS)]));
    // Moving it back is refused, and it stays where it was, as it was.
    assert_eq!(set(&mut rig, p, b, 0, 14 * MS, 32 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(rig.scheduler.load_of(1), load(&[(14 * MS, 32 * MS)]));
    assert_eq!(rig.scheduler.load_of(0), load(&[first]));
    // Smaller, it moves: off the one core and onto the other.
    assert_eq!(set(&mut rig, p, b, 0, MS, 32 * MS), OK);
    assert_eq!(rig.scheduler.load_of(1), CoreLoad::EMPTY);
    assert_eq!(rig.scheduler.load_of(0), load(&[first, (MS, 32 * MS)]));
    // A period is counted as the power of two of milliseconds below it:
    // 31 ms as 16, in which 26.3 ms do not fit.
    assert_eq!(set(&mut rig, p, a, 0, 12 * MS, 31 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(rig.scheduler.load_of(0), load(&[first, (MS, 32 * MS)]));
    // A budget cannot be taken away; a context deleted gives back what it had.
    assert_eq!(set(&mut rig, p, b, 0, 0, 0), failed(status::INVALID));
    assert_eq!(rig.scheduler.load_of(0), load(&[first, (MS, 32 * MS)]));
    rig.ok(p, call::DELETE, [b, 0, 0, 0]);
    assert_eq!(rig.scheduler.load_of(0), load(&[first]));
    rig.ok(p, call::DELETE, [a, 0, 0, 0]);
    assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
    assert_eq!(rig.scheduler.metrics().admission_totals().0, 4);
    rig.check();
}

#[test]
fn a_period_of_one_budget_or_a_whole_core_is_never_admitted() {
    let (mut rig, p, _) = one();
    let a = context(&mut rig, p);
    for (budget, period) in [(MS, MS), (1000 * MS, 1000 * MS), (96 * MS, 100 * MS), (500 * MS, 1000 * MS)] {
        assert_eq!(set(&mut rig, p, a, 0, budget, period), failed(status::NOT_ADMITTED), "{budget} {period}");
    }
    assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
}

#[test]
fn destroying_the_budget_that_paid_for_a_context_gives_its_core_back() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::SPLIT, [B, 8, 0, 0])[1];
    let sc = rig.ok(p, call::CREATE, [child, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, sc, 1, 4 * MS, 16 * MS), OK);
    let (cap, _) = thread(&mut rig, p, NO_SLOT);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    let d = rig.domain(p);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 250_000, 0));
    assert_eq!(rig.scheduler.load_of(1), load(&[(4 * MS, 16 * MS)]));
    rig.ok(p, call::DESTROY, [child, 0, 0, 0]);
    assert_eq!(rig.scheduler.load_of(1), CoreLoad::EMPTY);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 0));
    rig.check();
}

/// More is derived from a context than one hold of a `DELETE` hands up, and the
/// thread that deletes it is stopped after the first: the core and the share
/// are free of it with the last of the others, though the slot is still taken.
#[test]
fn a_context_goes_with_its_last_usable_capability_though_a_delete_is_never_finished() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 1, 4 * MS, 16 * MS), OK);
    let (cap, _) = thread(&mut rig, p, NO_SLOT);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    let others = rig.derive_many(p, sc, rights::ALL);
    let deleter = rig.second_thread(p);
    rig.delete_and_stop(p, deleter, sc, |_| {});
    assert_eq!(rig.scheduler.load_of(1), load(&[(4 * MS, 16 * MS)]), "others hold it");
    for (q, slots) in others {
        for slot in slots {
            rig.ok(q, call::DELETE, [slot, 0, 0, 0]);
        }
    }
    assert_eq!(rig.scheduler.load_of(1), CoreLoad::EMPTY);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 0));
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    rig.check();
}

#[test]
fn a_share_is_split_off_the_giver_spent_at_set_and_returned() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (cap, _) = thread(&mut rig, p, NO_SLOT);
    let sc = context(&mut rig, p);
    // A context is paid for by whoever sets it, bound or not.
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 200_000, 0));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 200_000, 0));
    // What is given, the giver has not; what it has set, it cannot give.
    let rest = 2 * WHOLE - 200_000;
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, rest + 1, 0]), failed(status::NOT_ADMITTED));
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, 1 << 40, 0]), failed(status::INVALID));
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 300_000, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 200_000, 300_000));
    // A new budget takes the difference, or is refused and changes nothing,
    // on the core either.
    assert_eq!(set(&mut rig, p, sc, 0, 3 * MS, 10 * MS), OK);
    assert_eq!(share(&rig, d).1, 300_000);
    // A deleted context gives it back.
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 300_000));
    assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
    rig.check();
}

/// The second holder pays for what it sets, and what a domain that ends had
/// set and others still hold is its giver's from then on.
#[test]
fn who_pays_for_a_context_follows_who_set_it() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (cap, t) = thread(&mut rig, p, child);
    let e = rig.scheduler.domain_of(t);
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND.into()]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    rig.ok(p, call::DOMAIN_GIVE, [child, sc, 9, rights::CONTROL.into()]);
    // With no share of its own it cannot set it, the same numbers included.
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 0, 0]);
    assert_eq!(set(&mut rig, t, 9, 0, 2 * MS, 10 * MS), failed(status::NOT_ADMITTED));
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 500_000, 0]);
    assert_eq!(set(&mut rig, t, 9, 0, 3 * MS, 10 * MS), OK);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 500_000));
    assert_eq!(share(&rig, e), (500_000, 300_000, 0));
    // A share cannot go below what is set.
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, 299_999, 0]), failed(status::NOT_ADMITTED));
    // The child ends; the context, which the parent holds too, is now paid
    // from the parent's own.
    rig.call(t, call::EXIT, [0, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 300_000, 0));
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 0));
    rig.check();
}

/// What ran ahead of its rate keeps its share until its zero-lag time, so
/// that replacing contexts gives no more than the share.
#[test]
fn a_share_is_not_free_before_the_zero_lag_time() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (cap, t) = thread(&mut rig, p, NO_SLOT);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    rig.world.advance(MS);
    rig.scheduler.charge(id, rig.world.now(), MS);
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    let other = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, other, 0, MS, 10 * MS), OK);
    assert_eq!(share(&rig, d).1, 300_000, "the deleted one is still counted");
    // Its period's end, by which it has been paid for.
    rig.world.advance(10 * MS);
    assert_eq!(set(&mut rig, p, other, 0, 2 * MS, 10 * MS), OK);
    assert_eq!(share(&rig, d).1, 200_000);
    rig.check();
}

#[test]
fn a_console_write_on_a_core_that_promised_time_is_counted() {
    let (mut rig, p, _) = one();
    rig.ok(p, call::PRINT, [0, 0, 0, 0]);
    assert_eq!(rig.scheduler.metrics().admission_totals().1, 0);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
    rig.ok(p, call::PRINT, [0, 0, 0, 0]);
    assert_eq!(rig.scheduler.metrics().admission_totals().1, 1);
}

const CONTEXTS: usize = 4;
const BUDGETS: [u64; 5] = [0, MS / 2, 2 * MS, 5 * MS, 30 * MS];
const PERIODS: [u64; 4] = [3 * MS, 10 * MS, 40 * MS, 100 * MS];

#[derive(Clone, Debug)]
enum Op {
    /// Then: a reservation, else a band context; and set by the child, else
    /// by the parent.
    Set(usize, usize, usize, usize, bool, bool),
    Bind(usize, usize),
    Unbind(usize),
    Give(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..CONTEXTS, 0..2usize, 0..BUDGETS.len(), 0..PERIODS.len(), any::<bool>(), any::<bool>())
            .prop_map(|(k, core, b, t, r, c)| Op::Set(k, core, b, t, r, c)),
        3 => (0..CONTEXTS, 0..3usize).prop_map(|(k, t)| Op::Bind(k, t)),
        1 => (0..CONTEXTS).prop_map(Op::Unbind),
        1 => (0..8u64).prop_map(|n| Op::Give(n * 100_000)),
    ]
}

/// What the model knows of a context: its core, budget, period, and the
/// thread it is bound to.
#[derive(Clone, Copy, Debug, Default)]
struct Known {
    core: usize,
    budget: u64,
    period: u64,
    thread: Option<usize>,
    reserved: bool,
    /// Whether the child's share pays, else the parent's.
    child: bool,
}

impl Known {
    fn class(&self) -> Class {
        if self.reserved { Class::Reservation } else { Class::Band }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 96 }))]

    /// Whatever is set, bound, unbound and given: every answer is what a
    /// model that adds each core up from nothing says, and so are the
    /// cores' sums and the two domains' shares afterwards.
    #[test]
    fn admission_agrees_with_a_model(ops in prop::collection::vec(op(), 1..60)) {
        let (mut rig, p, _) = one();
        let d = rig.domain(p);
        let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
        rig.ok(p, call::DOMAIN_CEILING, [child, 5, 0, 0]);
        // Threads 0 and 1 are the parent's, 2 the child's.
        let threads = [thread(&mut rig, p, NO_SLOT), thread(&mut rig, p, NO_SLOT), thread(&mut rig, p, child)];
        let e = rig.scheduler.domain_of(threads[2].1);
        let slots: Vec<u64> = (0..CONTEXTS).map(|_| context(&mut rig, p)).collect();
        rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND.into()]);
        rig.ok(p, call::THREAD_START, [threads[2].0, ENTRY, STACK, 0]);
        // The child's slot `k + 9` names context `k`.
        for (k, &slot) in slots.iter().enumerate() {
            rig.ok(p, call::DOMAIN_GIVE, [child, slot, k as u64 + 9, rights::CONTROL.into()]);
        }
        let mut known = [Known::default(); CONTEXTS];
        let mut given = 0u64;
        let whole = 2 * WHOLE;
        let rate = |k: &Known| if k.budget == 0 { 0 } else { CoreLoad::rate_of(k.class(), k.budget, k.period, LIMITS) };
        for op in ops {
            // What each domain's contexts take.
            let spent = |known: &[Known; CONTEXTS], child: bool| -> u64 {
                known.iter().filter(|c| c.child == child).map(rate).sum()
            };
            match op {
                Op::Set(k, core, b, t, reserved, by_child) => {
                    let (budget, period) = (BUDGETS[b], if BUDGETS[b] == 0 { 0 } else { PERIODS[t] });
                    let wanted = Known { core, budget, period, thread: known[k].thread, reserved, child: by_child };
                    let level = u64::from(!reserved);
                    let (who, slot) = if by_child { (threads[2].1, k as u64 + 9) } else { (p, slots[k]) };
                    // The core, without this context as it was.
                    let mut others = CoreLoad::EMPTY;
                    for (j, c) in known.iter().enumerate() {
                        if j != k && c.core == core && c.budget != 0 {
                            prop_assert!(others.admit(c.class(), c.budget, c.period, LIMITS));
                        }
                    }
                    if budget == 0 || budget > period {
                        prop_assert_eq!(set_at(&mut rig, who, slot, level, core as u64, budget, period), failed(status::INVALID));
                        continue;
                    }
                    let was = known[k];
                    let had = was.budget != 0;
                    let moved = !had
                        || (was.budget, was.period, was.core, was.reserved) != (budget, period, core, reserved);
                    let repaid = had && was.child != by_child;
                    let mut free = if by_child {
                        given - spent(&known, true)
                    } else {
                        whole - given - spent(&known, false)
                    };
                    if had && !repaid {
                        free += rate(&was);
                    }
                    let fits = !(moved || repaid)
                        || rate(&wanted) <= free && (!moved || others.admit(wanted.class(), budget, period, LIMITS));
                    let answer = set_at(&mut rig, who, slot, level, core as u64, budget, period);
                    if fits {
                        prop_assert_eq!(answer, OK);
                        known[k] = wanted;
                    } else {
                        prop_assert_eq!(answer, failed(status::NOT_ADMITTED));
                    }
                }
                Op::Bind(k, t) => {
                    let answer = rig.call(p, call::CONTEXT_BIND, [slots[k], threads[t].0, 0, 0]);
                    let taken = known.iter().enumerate().any(|(j, c)| j != k && c.thread == Some(t));
                    if known[k].budget == 0 {
                        prop_assert_eq!(answer, failed(status::INVALID));
                    } else if known[k].thread.is_some_and(|bound| bound != t) || taken {
                        prop_assert_eq!(answer, failed(status::FULL));
                    } else {
                        prop_assert_eq!(answer, OK);
                        known[k].thread = Some(t);
                    }
                }
                Op::Unbind(k) => {
                    rig.ok(p, call::CONTEXT_BIND, [slots[k], NONE, 0, 0]);
                    known[k].thread = None;
                }
                Op::Give(share) => {
                    let answer = rig.call(p, call::DOMAIN_CEILING, [child, 5, share, 0]);
                    let used = spent(&known, true);
                    let left = whole - given - spent(&known, false);
                    if share == given || (share >= used && (share < given || share - given <= left)) {
                        prop_assert_eq!(answer, OK);
                        given = share;
                    } else {
                        prop_assert_eq!(answer, failed(status::NOT_ADMITTED));
                    }
                }
            }
            for core in 0..2 {
                let mut expected = CoreLoad::EMPTY;
                for c in known.iter().filter(|c| c.core == core && c.budget != 0) {
                    prop_assert!(expected.admit(c.class(), c.budget, c.period, LIMITS));
                }
                prop_assert_eq!(rig.scheduler.load_of(core), expected);
            }
            let of = |child: bool| -> u32 { known.iter().filter(|c| c.child == child).map(rate).sum::<u64>() as u32 };
            prop_assert_eq!(share(&rig, d), (whole as u32, of(false), given as u32));
            prop_assert_eq!(share(&rig, e), (given as u32, of(true), 0));
        }
        // Everything goes: nothing is left counted anywhere.
        for (k, slot) in slots.into_iter().enumerate() {
            rig.ok(threads[2].1, call::DELETE, [k as u64 + 9, 0, 0, 0]);
            rig.ok(p, call::DELETE, [slot, 0, 0, 0]);
        }
        prop_assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
        prop_assert_eq!(rig.scheduler.load_of(1), CoreLoad::EMPTY);
        prop_assert_eq!(share(&rig, d), (whole as u32, 0, given as u32));
        rig.check();
    }
}
