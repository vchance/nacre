//! Admission as the calls do it (`docs/realtime.md` 7b): what `CONTEXT_SET`
//! counts on a core and refuses, what goes with a context, and a domain's
//! share of CPU, split by `DOMAIN_CEILING` and spent at `CONTEXT_BIND`.

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::admit::{Class, CoreLoad, Limits};
use crate::cap::ObjectId;
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, DEFAULT_HOLD_NS, NO_SLOT, NONE, call, kind, status};

const B: u64 = BUDGET_SLOT as u64;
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
    let p = rig.spawn(&[], budget);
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

/// The share of domain `d`: given to it, bound, given on.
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

#[test]
fn a_share_is_split_off_the_giver_spent_at_bind_and_returned() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (cap, t) = thread(&mut rig, p, child);
    let e = rig.scheduler.domain_of(t);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    // A level and no share: no context with a budget.
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 0, 0]);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, cap, 0, 0]), failed(status::NOT_ADMITTED));
    // Nor one never set.
    let plain = context(&mut rig, p);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [plain, cap, 0, 0]), failed(status::INVALID));
    // More than the giver has is refused; what is given, the giver has not.
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, 2 * WHOLE + 1, 0]), failed(status::NOT_ADMITTED));
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, 1 << 40, 0]), failed(status::INVALID));
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 300_000, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 300_000));
    assert_eq!(share(&rig, e), (300_000, 0, 0));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(share(&rig, e), (300_000, 200_000, 0));
    // The same again takes nothing more.
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(share(&rig, e), (300_000, 200_000, 0));
    // A bound context's new budget takes the difference, or is refused and
    // changes nothing, on the core either.
    assert_eq!(set(&mut rig, p, sc, 0, 3 * MS, 10 * MS), OK);
    assert_eq!(share(&rig, e), (300_000, 300_000, 0));
    assert_eq!(set(&mut rig, p, sc, 0, 4 * MS, 10 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(rig.scheduler.load_of(0), load(&[(3 * MS, 10 * MS)]));
    assert_eq!(share(&rig, e), (300_000, 300_000, 0));
    // The share cannot be lowered below what is spent; lowered to it, the
    // rest returns to the giver.
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 5, 299_999, 0]), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
    rig.ok(p, call::DOMAIN_CEILING, [child, 5, 100_000, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 100_000));
    // Unbound, the child has it all again; the core still counts the context.
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(share(&rig, e), (100_000, 0, 0));
    assert_eq!(rig.scheduler.load_of(0), load(&[(MS, 10 * MS)]));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(share(&rig, e), (100_000, 100_000, 0));
    // The child ends: all of its share is the giver's again.
    rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 0));
    assert_eq!(rig.scheduler.load_of(0), load(&[(MS, 10 * MS)]), "the context is its maker's");
    rig.check();
}

#[test]
fn a_thread_that_ends_gives_its_domain_the_share_back() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    let (cap, _) = thread(&mut rig, p, NO_SLOT);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(share(&rig, d).1, 200_000);
    rig.ok(p, call::THREAD_STOP, [cap, 0, 0, 0]);
    assert_eq!(share(&rig, d).1, 0);
    // And a deleted context.
    let (cap, _) = thread(&mut rig, p, NO_SLOT);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(share(&rig, d).1, 200_000);
    rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
    assert_eq!(share(&rig, d).1, 0);
    assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
    rig.check();
}

#[test]
fn only_the_giver_changes_a_share_and_a_giver_that_ends_first_loses_what_it_gave() {
    let (mut rig, p, _) = one();
    let d = rig.domain(p);
    // p makes m, gives it half a core; m makes c and gives it a tenth.
    let m_cap = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let c_cap = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let (_, mt) = thread(&mut rig, p, m_cap);
    let (_, ct) = thread(&mut rig, p, c_cap);
    let (m, c) = (rig.scheduler.domain_of(mt), rig.scheduler.domain_of(ct));
    rig.ok(p, call::DOMAIN_CEILING, [m_cap, 5, 500_000, 0]);
    // As m would: the kernel's own entry, with m as the caller's domain.
    {
        let mut global = rig.scheduler.global();
        let domains = &mut global.domains;
        domains[m].as_mut().unwrap().share_given = 100_000;
        let child = domains[c].as_mut().unwrap();
        child.share = 100_000;
        child.giver = Some(m);
    }
    // p holds the capability to c, but did not give its share.
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [c_cap, 5, 50_000, 0]), failed(status::NOT_PERMITTED));
    rig.ok(p, call::DOMAIN_CEILING, [c_cap, 3, 100_000, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 500_000));
    // m ends first: p gets back what m had not given on.
    rig.ok(p, call::DOMAIN_END, [m_cap, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 100_000));
    assert_eq!(share(&rig, c), (100_000, 0, 0));
    // c has no giver now: anyone with the capability may not change it,
    // and when it ends nothing comes back.
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [c_cap, 5, 50_000, 0]), failed(status::NOT_PERMITTED));
    rig.ok(p, call::DOMAIN_END, [c_cap, 0, 0, 0]);
    assert_eq!(share(&rig, d), (2 * WHOLE as u32, 0, 100_000));
    rig.check();
}

#[test]
fn a_console_write_on_a_core_that_promised_time_is_counted() {
    let (mut rig, p, _) = one();
    rig.ok(p, call::WRITE, [0, 0, 0, 0]);
    assert_eq!(rig.scheduler.metrics().admission_totals().1, 0);
    let sc = context(&mut rig, p);
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
    rig.ok(p, call::WRITE, [0, 0, 0, 0]);
    assert_eq!(rig.scheduler.metrics().admission_totals().1, 1);
}

const CONTEXTS: usize = 4;
const BUDGETS: [u64; 5] = [0, MS / 2, 2 * MS, 5 * MS, 30 * MS];
const PERIODS: [u64; 4] = [3 * MS, 10 * MS, 40 * MS, 100 * MS];

#[derive(Clone, Debug)]
enum Op {
    /// The last: a reservation, else a band context.
    Set(usize, usize, usize, usize, bool),
    Bind(usize, usize),
    Unbind(usize),
    Give(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..CONTEXTS, 0..2usize, 0..BUDGETS.len(), 0..PERIODS.len(), any::<bool>())
            .prop_map(|(k, core, b, t, r)| Op::Set(k, core, b, t, r)),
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
        let mut known = [Known::default(); CONTEXTS];
        let mut given = 0u64;
        let whole = 2 * WHOLE;
        let rate = |k: &Known| if k.budget == 0 { 0 } else { CoreLoad::share_of(k.budget, k.period) };
        for op in ops {
            // What each domain's bound contexts take, but for context `but`.
            let bound = |known: &[Known; CONTEXTS], child: bool, but: usize| -> u64 {
                known.iter().enumerate()
                    .filter(|(k, c)| *k != but && c.thread.is_some_and(|t| (t == 2) == child))
                    .map(|(_, c)| rate(c))
                    .sum()
            };
            let room = |known: &[Known; CONTEXTS], child: bool, but: usize, given: u64| -> u64 {
                if child { given - bound(known, true, but) } else { whole - given - bound(known, false, but) }
            };
            match op {
                Op::Set(k, core, b, t, reserved) => {
                    let (budget, period) = (BUDGETS[b], if BUDGETS[b] == 0 { 0 } else { PERIODS[t] });
                    let wanted = Known { core, budget, period, thread: known[k].thread, reserved };
                    let level = u64::from(!reserved);
                    // The core, without this context as it was.
                    let mut others = CoreLoad::EMPTY;
                    for (j, c) in known.iter().enumerate() {
                        if j != k && c.core == core && c.budget != 0 {
                            prop_assert!(others.admit(c.class(), c.budget, c.period, LIMITS));
                        }
                    }
                    if budget == 0 || budget > period {
                        prop_assert_eq!(set_at(&mut rig, p, slots[k], level, core as u64, budget, period), failed(status::INVALID));
                        continue;
                    }
                    // A reservation needs a share of the caller's that covers it.
                    let granted = !reserved || rate(&wanted) <= whole - given;
                    let fits = granted && others.admit(wanted.class(), budget, period, LIMITS);
                    let shared = wanted.thread.is_none_or(|t| rate(&wanted) <= room(&known, t == 2, k, given));
                    let answer = set_at(&mut rig, p, slots[k], level, core as u64, budget, period);
                    if fits && shared {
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
                    } else if known[k].thread == Some(t) {
                        prop_assert_eq!(answer, OK);
                    } else if rate(&known[k]) > room(&known, t == 2, k, given) {
                        prop_assert_eq!(answer, failed(status::NOT_ADMITTED));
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
                    let spent = bound(&known, true, CONTEXTS);
                    let left = whole - given - bound(&known, false, CONTEXTS);
                    if share == given || (share >= spent && (share < given || share - given <= left)) {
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
            prop_assert_eq!(share(&rig, d), (whole as u32, bound(&known, false, CONTEXTS) as u32, given as u32));
            prop_assert_eq!(share(&rig, e), (given as u32, bound(&known, true, CONTEXTS) as u32, 0));
        }
        // Everything goes: nothing is left counted anywhere.
        for slot in slots {
            rig.ok(p, call::DELETE, [slot, 0, 0, 0]);
        }
        prop_assert_eq!(rig.scheduler.load_of(0), CoreLoad::EMPTY);
        prop_assert_eq!(rig.scheduler.load_of(1), CoreLoad::EMPTY);
        prop_assert_eq!(share(&rig, d), (whole as u32, 0, given as u32));
        rig.check();
    }
}
