//! Holes an independent review found in stage 5 (`docs/realtime.md` 7c),
//! each through the real scheduler: what unbinding forgets, what a share
//! bounds, and the words a call does not use.

use super::harness::{Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::object::Object;
use crate::scheduler::{
    After, BUDGET_SLOT, Event, NO_SLOT, NONE, ThreadId, call, kind, status,
};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const ENTRY: u64 = USER_BASE as u64 + 0x40;
const STACK: u64 = USER_BASE as u64 + 0x10_0000;
const MS: u64 = 1_000_000;
const OK: Outcome = Outcome::Reply([status::OK, 0, 0]);

fn one() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    rig.scheduler.set_cores(4);
    let budget = rig.budget(400);
    let p = rig.spawn(&[], budget);
    (rig, p, budget)
}

fn set(rig: &mut Rig, p: usize, sc: u64, level: u64, budget: u64, period: u64) -> Outcome {
    rig.call8(p, call::CONTEXT_SET, [sc, level, 1, budget, period, 0, 0, 0])
}

fn thread(rig: &mut Rig, p: usize) -> (u64, usize) {
    let slot = rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    let object = rig.object_in(p, slot).expect("a capability");
    match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot: t, .. }) => (slot, t),
        _ => panic!("not a thread"),
    }
}

/// A thread on a reservation of 4 ms in 10, held by core 1.
fn running(rig: &mut Rig, p: usize) -> (u64, usize, ThreadId, u64) {
    let (cap, t) = thread(rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(rig, p, sc, 0, 4 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
    (cap, t, id, sc)
}

/// What core 1 does when it is told to look again: charges what has passed.
fn charge(rig: &mut Rig, id: ThreadId, ns: u64) -> u64 {
    rig.world.set_core(1);
    let event = rig.scheduler.charge(id, rig.world.now(), ns);
    rig.world.set_core(0);
    event
}

/// Unbinding a thread that runs forgets nothing: the time its core has not
/// yet charged counts, so binding it again gives no second budget.
#[test]
fn unbinding_a_running_thread_gives_no_second_budget() {
    let (mut rig, p, _) = one();
    let (cap, t, id, sc) = running(&mut rig, p);
    rig.world.advance(39 * MS / 10);
    rig.ok(p, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(charge(&mut rig, id, 39 * MS / 10), NEVER, "unbound, nothing to charge");
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.scheduler.account_of(t).left(), 0);
}

/// A domain's share bounds what it has admitted, not only what is bound at
/// once: with a tenth it admits one context of a tenth, not eight.
#[test]
fn a_share_is_charged_when_a_context_is_set() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND.into()]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let q = (0..crate::scheduler::MAX_THREADS)
        .find(|&t| rig.alive(t) && t != p)
        .expect("the child's thread");
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, 110_000, 0]);
    let mut admitted = 0;
    for _ in 0..8 {
        let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        let answer = set(&mut rig, q, sc, 0, MS, 10 * MS);
        if answer == OK {
            admitted += 1;
        } else {
            assert_eq!(answer, failed(status::NOT_ADMITTED));
        }
    }
    assert_eq!(admitted, 1);
}

/// The words these calls do not use must be 0, so that they can be given a
/// meaning later.
#[test]
fn unused_argument_words_are_refused() {
    let (mut rig, p, _) = one();
    let (cap, _) = thread(&mut rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    for word in 5..8 {
        let mut args = [sc, 0, 1, MS, 10 * MS, 0, 0, 0];
        args[word] = 1;
        assert_eq!(rig.call8(p, call::CONTEXT_SET, args), failed(status::INVALID), "word {word}");
    }
    assert_eq!(rig.call(p, call::CREATE, [B, kind::CONTEXT, 0, 1]), failed(status::INVALID));
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
    assert_eq!(rig.call(p, call::CONTEXT_BIND, [sc, cap, 1, 0]), failed(status::INVALID));
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    assert_eq!(rig.call(p, call::CONTEXT_NOTIFY, [sc, NONE, 0, 1]), failed(status::INVALID));
}

/// The account is of the context's new class from the call that changes it: a
/// reservation that wakes late is due a period from then, a band context keeps
/// its grid.
#[test]
fn a_change_of_class_changes_the_wake_rule_of_a_bound_context() {
    for (from, to) in [(1, 0), (0, 1)] {
        let (mut rig, p, _) = one();
        let (cap, t) = thread(&mut rig, p);
        let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        assert_eq!(set(&mut rig, p, sc, from, 2 * MS, 10 * MS), OK);
        rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
        assert_eq!(set(&mut rig, p, sc, to, 2 * MS, 10 * MS), OK);
        let start = rig.world.now();
        let wake = rig.ok(p, call::CREATE, [B, kind::NOTIFICATION, 0, 0])[1];
        rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let id = rig.scheduler.id(t);
        assert!(rig.world.take_run(id).is_some(), "queued");
        assert!(rig.scheduler.admit(id, 1).is_some());
        let after = rig.scheduler.finish(
            id,
            crate::fake::FakeContext::default(),
            Event::Syscall { number: call::WAIT, args: [wake, 0, 0, NEVER, 0, 0, 0, 0] },
            1,
        );
        assert!(matches!(after, After::Stop));
        assert!(rig.scheduler.park(id).is_none());
        rig.world.advance(7 * MS);
        rig.ok(p, call::SIGNAL, [wake, 1, 0, 0]);
        let due = if to == 0 { start + 17 * MS } else { start + 10 * MS };
        assert_eq!(rig.scheduler.account_of(t).deadline(), due, "from level {from} to {to}");
    }
}

/// What a domain has given to a child is not there to set.
#[test]
fn what_was_given_away_cannot_be_set() {
    let (mut rig, p, _) = one();
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let whole = 4 * abi::sched::SHARE_WHOLE;
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, whole - 110_000, 0]);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, p, sc, 0, MS, 10 * MS), OK);
}

/// A child of `p` given `share`, with its thread, and the budget to make
/// things with.
fn child(rig: &mut Rig, p: usize, share: u64) -> (u64, usize) {
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let cap = rig.ok(p, call::THREAD_CREATE, [B, child, 0, 0])[1];
    rig.ok(p, call::DOMAIN_GIVE, [child, B, B, rights::SPEND.into()]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let object = rig.object_in(p, cap).expect("a capability");
    let q = match rig.scheduler.global().objects.get(object) {
        Some(&Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    rig.ok(p, call::DOMAIN_CEILING, [child, 0, share, 0]);
    (child, q)
}

/// Numbers that never had their first period have had no CPU: changing a
/// context that ran ahead again and again leaves only what ran, once, on the
/// core and in the share.
#[test]
fn changes_that_never_started_leave_nothing_behind() {
    for bound in [true, false] {
        let (mut rig, p, _) = one();
        let (_, q) = child(&mut rig, p, 21_000);
        let (cap, t) = thread(&mut rig, q);
        let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        assert_eq!(set(&mut rig, q, sc, 0, 20 * MS, 1000 * MS), OK);
        rig.ok(q, call::CONTEXT_BIND, [sc, cap, 0, 0]);
        rig.ok(q, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        let id = rig.scheduler.id(t);
        assert!(rig.world.take_run(id).is_some(), "queued");
        assert!(rig.scheduler.admit(id, 1).is_some());
        rig.world.advance(20 * MS);
        charge(&mut rig, id, 20 * MS);
        if !bound {
            rig.ok(q, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
        }
        for n in 0..60 {
            rig.world.advance(1);
            assert_eq!(set(&mut rig, q, sc, 0, (19 + n % 2) * MS, 1000 * MS), OK, "change {n}");
        }
        let own = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        assert_eq!(set(&mut rig, p, own, 0, 5 * MS, 100 * MS), OK, "bound: {bound}");
    }
}

/// A running context lowers its own rate: its core never has both.
#[test]
fn a_busy_context_can_lower_its_rate() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, sc, 0, 60 * MS, 100 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
    rig.world.advance(20 * MS);
    charge(&mut rig, id, 20 * MS);
    assert_eq!(set(&mut rig, p, sc, 0, 50 * MS, 100 * MS), OK);
    // The old rate is still the core's: 0.6, not 0.5.
    let other = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, other, 0, 40 * MS, 100 * MS), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, p, other, 0, 30 * MS, 100 * MS), OK);
}

/// A share is spent as the core counts: a reservation's kernel hold with its
/// budget.
#[test]
fn a_share_pays_for_the_kernel_hold_of_a_reservation() {
    let (mut rig, p, _) = one();
    let (domain, q) = child(&mut rig, p, 100_000);
    rig.ok(p, call::DOMAIN_CEILING, [domain, 1, 100_000, 0]);
    let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, q, sc, 0, 10_000, MS), failed(status::NOT_ADMITTED));
    assert_eq!(set(&mut rig, q, sc, 1, 10_000, MS), OK);
}

/// A thread bound from another core after its core charged it, and before it
/// let it go, has only what it ran before the bind for nothing.
#[test]
fn a_bind_forgives_only_what_ran_before_it() {
    let (mut rig, p, _) = one();
    let (cap, t) = thread(&mut rig, p);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, sc, 0, 4 * MS, 10 * MS), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.world.advance(3 * MS);
    charge(&mut rig, id, 5 * MS);
    assert_eq!(rig.scheduler.account_of(t).left(), MS);
}

/// What a core charges after a change it was not yet told of is charged.
#[test]
fn a_change_takes_as_the_old_budget_only_what_ran_before_it() {
    let (mut rig, p, _) = one();
    let (_, t, id, sc) = running(&mut rig, p);
    let start = rig.world.now();
    rig.world.advance(MS);
    charge(&mut rig, id, MS);
    assert_eq!(set(&mut rig, p, sc, 0, 2 * MS, 10 * MS), OK);
    rig.world.advance(2 * MS);
    charge(&mut rig, id, 2 * MS);
    // The 2 ms run since the change is of the new numbers, not the old
    // period's: the old one, with its 1 ms run, was done at 2.5 ms, so the
    // new one began here, at 3 ms, and the 2 ms use it up.
    let account = rig.scheduler.account_of(t);
    assert_eq!((account.left(), account.deadline() - start), (0, 13 * MS));
}

/// A domain that ends while another, ending in several holds, has its
/// capability to a context marked: the context is still found, and paid by
/// the giver, who has it back when it goes. And in the other order.
#[test]
fn a_context_being_deleted_still_changes_payer() {
    for between in [true, false] {
        let (mut rig, p, _) = one();
        let d = rig.domain(p);
        let (c, q) = child(&mut rig, p, 500_000);
        let (other, last) = child(&mut rig, p, 0);
        // More than one hold removes, on both sides of the context's place.
        for slot in (0..5).chain(40..45) {
            rig.ok(p, call::DOMAIN_GIVE, [other, B, slot, rights::SPEND.into()]);
        }
        let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        rig.ok(p, call::DOMAIN_GIVE, [c, sc, 9, rights::CONTROL.into()]);
        rig.ok(p, call::DOMAIN_GIVE, [other, sc, 30, rights::CONTROL.into()]);
        rig.ok(p, call::DELETE, [sc, 0, 0, 0]);
        assert_eq!(set(&mut rig, q, 9, 0, 2 * MS, 10 * MS), OK);
        // It ends itself, so that nobody waits for its holds: a capability a
        // hold, the one to the context marked being deleted until its turn.
        rig.scheduler.global().drop_step = (1, 128);
        rig.call(last, call::EXIT, [0, 0, 0, 0]);
        rig.scheduler.global().drop_step = crate::scheduler::DROP_STEP;
        if !between {
            while let Some(u) = rig.undertaker() {
                rig.finish_work(u);
            }
        }
        rig.call(q, call::EXIT, [0, 0, 0, 0]);
        while let Some(u) = rig.undertaker() {
            rig.finish_work(u);
        }
        let global = rig.scheduler.global();
        let domain = global.domains[d].as_ref().expect("p's");
        assert_eq!((domain.share_bound, domain.share_given), (0, 0), "between: {between}");
    }
}

/// `CONTEXT_INFO` and `DOMAIN_CEILING` too.
#[test]
fn the_words_of_context_info_and_domain_ceiling_must_be_zero() {
    let (mut rig, p, _) = one();
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(rig.call(p, call::CONTEXT_INFO, [sc, 1, 0, 0]), failed(status::INVALID));
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    assert_eq!(rig.call(p, call::DOMAIN_CEILING, [child, 0, 0, 1]), failed(status::INVALID));
}

/// A context of `q`'s, with a little of its budget run by the thread `cap`
/// (slot `t`) on core 2 and then new numbers: it waits, and what ran is kept
/// for it.
fn waiting(rig: &mut Rig, q: usize, cap: u64, t: usize, start: bool) -> u64 {
    let sc = rig.ok(q, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    let small = |rig: &mut Rig, budget| {
        rig.call8(q, call::CONTEXT_SET, [sc, 0, 2, budget, 1000 * MS, 0, 0, 0])
    };
    assert_eq!(small(rig, 10_000), OK);
    rig.ok(q, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    let id = rig.scheduler.id(t);
    if start {
        rig.ok(q, call::THREAD_START, [cap, ENTRY, STACK, 0]);
        assert!(rig.world.take_run(id).is_some(), "queued");
        assert!(rig.scheduler.admit(id, 2).is_some());
    }
    rig.world.advance(2_000);
    rig.world.set_core(2);
    rig.scheduler.charge(id, rig.world.now(), 2_000);
    rig.world.set_core(0);
    rig.ok(q, call::CONTEXT_BIND, [sc, NONE, 0, 0]);
    assert_eq!(small(rig, 10_001), OK);
    sc
}

/// `n` contexts of `q`'s waiting, the first `kept` of them held and the rest
/// deleted.
fn fill(rig: &mut Rig, q: usize, n: usize, kept: usize) {
    let (cap, t) = thread(rig, q);
    for k in 0..n {
        let sc = waiting(rig, q, cap, t, k == 0);
        if k >= kept {
            rig.ok(q, call::DELETE, [sc, 0, 0, 0]);
        }
    }
}

/// A context of `p`'s on core 1 that has run all of `budget`, with its
/// thread.
fn spent(rig: &mut Rig, p: usize, budget: u64, period: u64) -> (u64, usize) {
    let (cap, t) = thread(rig, p);
    let sc = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(rig, p, sc, 0, budget, period), OK);
    rig.ok(p, call::CONTEXT_BIND, [sc, cap, 0, 0]);
    rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
    let id = rig.scheduler.id(t);
    assert!(rig.world.take_run(id).is_some(), "queued");
    assert!(rig.scheduler.admit(id, 1).is_some());
    rig.world.advance(budget);
    charge(rig, id, budget);
    (sc, t)
}

/// With no room to keep what ran, it is all counted until its time: never
/// less than what ran. The room is filled by another domain's records, or by
/// the payer's own.
#[test]
fn what_ran_is_counted_when_there_is_no_room_to_keep_it() {
    for own in [false, true] {
        let (mut rig, p, _) = one();
        let (x, _) = spent(&mut rig, p, 500 * MS, 1000 * MS);
        if own {
            fill(&mut rig, p, 4, 4);
        } else {
            // Two, for the slots of one's table are too few for all 64.
            for _ in 0..2 {
                let (_, q) = child(&mut rig, p, 20_000);
                fill(&mut rig, q, 32, 32);
            }
        }
        // Either may be refused, with no room.
        set(&mut rig, p, x, 0, 500 * MS - 1, 1000 * MS);
        set(&mut rig, p, x, 0, MS, 1000 * MS);
        let other = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
        assert_eq!(set(&mut rig, p, other, 0, 90 * MS, 100 * MS), failed(status::NOT_ADMITTED), "own: {own}");
    }
}

/// A domain that has filled the room it has for this takes none of another's.
#[test]
fn one_domain_s_records_do_not_block_another() {
    let (mut rig, p, _) = one();
    let (x, _) = spent(&mut rig, p, 49 * MS, 98 * MS);
    let y = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, y, 0, 40 * MS, 100 * MS), OK);
    // Two, for the slots of one's table are too few for all 64.
    for _ in 0..2 {
        let (_, q) = child(&mut rig, p, 20_000);
        fill(&mut rig, q, 32, 32);
    }
    assert_eq!(set(&mut rig, p, x, 0, 49 * MS - 1, 98 * MS), OK, "a change of 1 ns");
    assert_eq!(set(&mut rig, p, x, 0, 10 * MS, 98 * MS), OK, "a lower rate");
}

/// A domain that ends before one it gave a share to: the part comes back to
/// its own giver when that one ends, in any order.
#[test]
fn a_share_is_not_lost_when_a_giver_ends_first() {
    for (chain, order) in [(2, [0, 1, 2]), (2, [1, 0, 2]), (3, [0, 1, 2]), (3, [1, 0, 2]), (2, [3, 3, 3])] {
        let (mut rig, p, _) = one();
        let d = rig.domain(p);
        let paid = rig.ok(p, call::SPLIT, [B, 64, 0, 0])[1];
        // Each gives the next 100 000 ppm less than it was given.
        let mut domains = vec![];
        let mut threads = vec![];
        let mut giver = p;
        for level in 0..chain {
            let domain = rig.ok(p, call::DOMAIN_CREATE, [paid, 0, 0, 0])[1];
            let cap = rig.ok(p, call::THREAD_CREATE, [paid, domain, 0, 0])[1];
            rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
            let object = rig.object_in(p, cap).expect("a capability");
            let q = match rig.scheduler.global().objects.get(object) {
                Some(&Object::Thread { slot, .. }) => slot,
                _ => panic!("not a thread"),
            };
            let share = 100_000 * (chain - level) as u64;
            if giver == p {
                rig.ok(p, call::DOMAIN_CEILING, [domain, 0, share, 0]);
            } else {
                rig.ok(p, call::DOMAIN_GIVE, [domains[level - 1], domain, 9, rights::CONTROL.into()]);
                rig.ok(giver, call::DOMAIN_CEILING, [9, 0, share, 0]);
            }
            domains.push(domain);
            threads.push(q);
            giver = q;
        }
        // A domain whose last thread exits ends.
        for &q in &threads {
            // On a core, so that DESTROY does not end its domain at once.
            rig.call(q, call::CONTEXT_INFO, [0; 4]);
        }
        if order[0] == 3 {
            let gone = rig.call(p, call::DESTROY, [paid, 0, 0, 0]);
            // Each leaves its core, the giver first.
            for &q in &threads {
                if rig.alive(q) {
                    rig.call(q, call::THREAD_EXIT, [0; 4]);
                }
            }
            if gone == Outcome::Blocked {
                rig.finish_work(p);
            }
        } else {
            for n in order.into_iter().filter(|&n| n < chain) {
                rig.call(threads[n], call::THREAD_EXIT, [0; 4]);
            }
        }
        while let Some(u) = rig.undertaker() {
            rig.finish_work(u);
        }
        let global = rig.scheduler.global();
        let domain = global.domains[d].as_ref().expect("p's");
        assert_eq!(domain.share_given, 0, "chain {chain}, order {order:?}");
    }
}

/// A domain that ends with numbers waiting leaves all that ran counted: its
/// places are another's, and what relied on a record there does not.
#[test]
fn a_domain_s_end_leaves_what_ran_counted() {
    let (mut rig, p, _) = one();
    let (domain, q) = child(&mut rig, p, 800_000);
    let (x, t) = spent(&mut rig, p, MS, 1000 * MS);
    rig.ok(p, call::DOMAIN_GIVE, [domain, x, 9, rights::CONTROL.into()]);
    let by_q = |rig: &mut Rig, budget| {
        rig.call8(q, call::CONTEXT_SET, [9, 0, 1, budget, 1000 * MS, 0, 0, 0])
    };
    // `x` runs 500 ms of numbers that `q` pays for, and then waits.
    rig.advance(2000 * MS);
    assert_eq!(by_q(&mut rig, 500 * MS), OK);
    rig.advance(2000 * MS);
    let id = rig.scheduler.id(t);
    rig.world.advance(500 * MS);
    charge(&mut rig, id, 500 * MS);
    assert_eq!(by_q(&mut rig, 500 * MS - 1), OK);
    // The giver, to whom `x` goes, has no room for one more.
    fill(&mut rig, p, 4, 4);
    rig.call(q, call::THREAD_EXIT, [0; 4]);
    while let Some(u) = rig.undertaker() {
        rig.finish_work(u);
    }
    assert_eq!(set(&mut rig, p, x, 0, MS, 1000 * MS), OK);
    let other = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, other, 0, 90 * MS, 100 * MS), failed(status::NOT_ADMITTED));
}

/// A domain that ends leaves what others hold counted once: its record moves
/// to the giver's places, and the larger of old and new stays counted, not
/// both.
#[test]
fn a_payer_s_end_does_not_count_a_context_twice() {
    let (mut rig, p, _) = one();
    let (domain, q) = child(&mut rig, p, 450_000);
    let (x, t) = spent(&mut rig, p, MS, 1000 * MS);
    rig.ok(p, call::DOMAIN_GIVE, [domain, x, 9, rights::CONTROL.into()]);
    let by_q = |rig: &mut Rig, budget| {
        rig.call8(q, call::CONTEXT_SET, [9, 0, 1, budget, 1000 * MS, 0, 0, 0])
    };
    rig.advance(2000 * MS);
    assert_eq!(by_q(&mut rig, 440 * MS), OK);
    let id = rig.scheduler.id(t);
    rig.world.advance(440 * MS);
    charge(&mut rig, id, 440 * MS);
    assert_eq!(by_q(&mut rig, 439 * MS), OK);
    let y = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
    assert_eq!(set(&mut rig, p, y, 0, 40 * MS, 100 * MS), OK);
    rig.call(q, call::THREAD_EXIT, [0; 4]);
    while let Some(u) = rig.undertaker() {
        rig.finish_work(u);
    }
    // 440 100 for `x`, the larger, and 401 000 for `y`.
    assert_eq!(rig.scheduler.load_of(1).rate(), 841_100);
    assert_eq!(set(&mut rig, p, y, 0, 30 * MS, 100 * MS), OK);
}

/// What one context has been set to, and what of earlier numbers has run and
/// is not yet paid for by time: `(core, rate, until)`.
#[derive(Default)]
struct Owed {
    cap: u64,
    thread: u64,
    slot: usize,
    set: Option<(usize, u64)>,
    ran: Vec<(usize, u64, u64)>,
}

/// A thread that was made and never started has its slot back when it is
/// stopped (`docs/threads.md`: `THREAD_STOP` of it frees the slot at once);
/// deleting its capability does not, until its domain ends. There are only
/// `MAX_THREADS` slots (16 under Miri), and three times that many are made.
#[test]
fn a_thread_never_started_gives_its_slot_back_when_it_is_stopped() {
    for bound in [false, true] {
        let (mut rig, p, _) = one();
        for _ in 0..crate::scheduler::MAX_THREADS * 3 {
            let (cap, _) = thread(&mut rig, p);
            if bound {
                let context = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
                assert_eq!(set(&mut rig, p, context, 0, MS, 10 * MS), OK);
                rig.ok(p, call::CONTEXT_BIND, [context, cap, 0, 0]);
                rig.ok(p, call::DELETE, [context, 0, 0, 0]);
            }
            rig.ok(p, call::THREAD_STOP, [cap, 0, 0, 0]);
            rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
        }
    }
}

/// Says where a failing run was, and what was left of the machine, when the
/// test panics (the calls inside it do not know the seed).
struct Where<'a>(&'a core::cell::Cell<[u64; 5]>);

impl Drop for Where<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let [seed, step, what, sandbox, kernel] = self.0.get();
            eprintln!("at seed {seed}, step {step}, {what}: {sandbox} frames free, {kernel} of the kernel's");
        }
    }
}

/// Domains that come and go set, run, move and delete contexts at random.
/// After every step each core, and the shares together, count at least what
/// is owed: for each context the larger of what it is set to and what has
/// run, never less. Once everything has had its time they count exactly what
/// is set.
#[test]
fn what_is_owed_is_counted_through_any_order_of_changes() {
    const CONTEXTS: usize = 12;
    const CHILDREN: usize = 2;
    for seed in 1..=300u64 {
        let (mut rig, p, _) = one();
        // Only the hold matters to a rate: 100 us unless set.
        let limits = crate::admit::Limits { hold: 100_000, reserve: 0 };
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let at = core::cell::Cell::new([seed, 0, 0, 0, 0]);
        let _where = Where(&at);
        let mut low = (usize::MAX, usize::MAX);
        let mut owed: Vec<Owed> = (0..CONTEXTS).map(|_| Owed::default()).collect();
        // Each child's capability to it, and the slot of its thread.
        let mut children: [Option<(u64, u64, usize)>; CHILDREN] = [None; CHILDREN];
        let make = |rig: &mut Rig, o: &mut Owed| {
            let (thread_cap, slot) = thread(rig, p);
            let cap = rig.ok(p, call::CREATE, [B, kind::CONTEXT, 0, 0])[1];
            (o.cap, o.thread, o.slot, o.set) = (cap, thread_cap, slot, None);
        };
        for o in &mut owed {
            make(&mut rig, o);
        }
        for step in 0..300 {
            let k = random(CONTEXTS as u64) as usize;
            let c = random(CHILDREN as u64) as usize;
            // What was done, for a failure to say.
            let what = random(24);
            let (sandbox, kernel) = (rig.world.free_count(), rig.world.kernel_free_count());
            low = (low.0.min(sandbox), low.1.min(kernel));
            at.set([seed, step as u64, what, sandbox as u64, kernel as u64]);
            match what {
                // A child starts, or ends.
                0 => match children[c].take() {
                    None => {
                        let domain = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
                        let cap = rig.ok(p, call::THREAD_CREATE, [B, domain, 0, 0])[1];
                        rig.ok(p, call::THREAD_START, [cap, ENTRY, STACK, 0]);
                        let object = rig.object_in(p, cap).expect("a capability");
                        let q = match rig.scheduler.global().objects.get(object) {
                            Some(&Object::Thread { slot, .. }) => slot,
                            _ => panic!("not a thread"),
                        };
                        let share = 200_000 + random(600_000);
                        rig.ok(p, call::DOMAIN_CEILING, [domain, 0, share, 0]);
                        for (n, o) in owed.iter().enumerate() {
                            let to = 9 + n as u64;
                            rig.ok(p, call::DOMAIN_GIVE, [domain, o.cap, to, rights::CONTROL.into()]);
                        }
                        children[c] = Some((domain, cap, q));
                    }
                    Some((domain, cap, q)) => {
                        rig.call(q, call::THREAD_EXIT, [0; 4]);
                        while let Some(u) = rig.undertaker() {
                            rig.finish_work(u);
                        }
                        rig.ok(p, call::DELETE, [domain, 0, 0, 0]);
                        rig.ok(p, call::DELETE, [cap, 0, 0, 0]);
                    }
                },
                // New numbers, a new core, by any of them.
                1..=10 => {
                    let core = 1 + random(2);
                    let period = [100, 1000, 1000][random(3) as usize] * MS;
                    let budget = period / 100 * (1 + random(4));
                    let (by, cap) = match children[c] {
                        Some((_, _, q)) if random(2) != 0 => (q, 9 + k as u64),
                        _ => (p, owed[k].cap),
                    };
                    let answer = rig.call8(by, call::CONTEXT_SET, [cap, 0, core, budget, period, 0, 0, 0]);
                    if answer == OK {
                        let new = owed[k].set.is_none();
                        let rate = crate::admit::CoreLoad::rate_of(
                            crate::admit::Class::Reservation,
                            budget,
                            period,
                            limits,
                        );
                        owed[k].set = Some((core as usize, rate));
                        if new {
                            rig.ok(p, call::CONTEXT_BIND, [owed[k].cap, owed[k].thread, 0, 0]);
                        }
                    }
                }
                // Its thread runs some or all of what is left.
                11..=19 => {
                    if let Some((core, rate)) = owed[k].set {
                        let now = rig.world.now();
                        let mut account = rig.scheduler.account_of(owed[k].slot);
                        if !account.unstarted(now) && account.left() != 0 {
                            let ns = if random(4) != 0 { account.left() } else { 1 + random(account.left()) };
                            rig.world.advance(ns);
                            let id = rig.scheduler.id(owed[k].slot);
                            let now = rig.world.now();
                            rig.scheduler.charge(id, now, ns);
                            let until = rig.scheduler.account_of(owed[k].slot).zero_lag(now);
                            owed[k].ran.push((core, rate, until));
                        }
                    }
                }
                20 => rig.advance(random(100) * MS),
                // Deleted by all who hold it, and another made.
                21 => {
                    for (_, _, q) in children.iter().flatten() {
                        rig.ok(*q, call::DELETE, [9 + k as u64, 0, 0, 0]);
                    }
                    rig.ok(p, call::DELETE, [owed[k].cap, 0, 0, 0]);
                    // Stopped as well as deleted: only that gives the slot of a
                    // thread never started back (16 of them under Miri).
                    rig.ok(p, call::THREAD_STOP, [owed[k].thread, 0, 0, 0]);
                    rig.ok(p, call::DELETE, [owed[k].thread, 0, 0, 0]);
                    let mut o = core::mem::take(&mut owed[k]);
                    make(&mut rig, &mut o);
                    owed[k] = o;
                    for (domain, _, _) in children.iter().flatten() {
                        let to = 9 + k as u64;
                        rig.ok(p, call::DOMAIN_GIVE, [*domain, owed[k].cap, to, rights::CONTROL.into()]);
                    }
                }
                _ => rig.advance(MS),
            }
            let now = rig.world.now();
            let mut all = 0;
            for core in 1..=2 {
                let least: u64 = owed
                    .iter()
                    .map(|o| {
                        let ran = o.ran.iter().filter(|r| r.0 == core && r.2 > now).map(|r| r.1);
                        let set = o.set.filter(|s| s.0 == core).map(|s| s.1);
                        ran.chain(set).max().unwrap_or(0)
                    })
                    .sum();
                let counted = rig.scheduler.load_of(core).rate();
                assert!(counted >= least, "seed {seed}, step {step}, {what}: core {core} {counted} < {least}");
            }
            for o in &owed {
                let ran = o.ran.iter().filter(|r| r.2 > now).map(|r| r.1);
                all += ran.chain(o.set.map(|s| s.1)).max().unwrap_or(0);
            }
            let counted = shares(&mut rig);
            assert!(counted >= all, "seed {seed}, step {step}, {what}: shares {counted} < {all}");
        }
        eprintln!("PEAK seed {seed}: lowest free {} frames, {} of the kernel's, of {}", low.0, low.1, rig.world.total());
        rig.advance(10_000 * MS);
        for core in 1..=2 {
            let set: u64 = owed.iter().filter_map(|o| o.set.filter(|s| s.0 == core)).map(|s| s.1).sum();
            assert_eq!(rig.scheduler.load_of(core).rate(), set, "seed {seed}: core {core}");
        }
        let set: u64 = owed.iter().filter_map(|o| o.set).map(|s| s.1).sum();
        assert_eq!(shares(&mut rig), set, "seed {seed}: shares");
    }
}

/// What all domains' shares have taken by contexts, now.
fn shares(rig: &mut Rig) -> u64 {
    let now = rig.world.now();
    let global = rig.scheduler.global();
    global
        .domains
        .iter()
        .flatten()
        .map(|domain| {
            let mut leaving = domain.share_leaving;
            u64::from(domain.share_bound) - leaving.drain(now)
        })
        .sum()
}
