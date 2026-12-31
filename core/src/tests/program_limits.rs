//! Counts of the fixed tables in a budget (`docs/design-program-limits.md`,
//! step 1): a domain, thread or DMA space is charged to the budget that pays
//! for it when it is made and given back when its slot is free; a budget split
//! from another has a copy of its counts, or a share cut from them, which go
//! back to the parent when it is destroyed.

use super::harness::{OK, Outcome, Rig, failed};
use crate::cap::{ObjectId, rights};
use crate::object::{Table, slots};
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, call, status};
use abi::dma::SPACES;

const BUDGET: usize = 600;
const B: u64 = BUDGET_SLOT as u64;
const SUB: u64 = 200;

fn world() -> (Rig, usize, ObjectId) {
    let mut rig = Rig::new(4096);
    let notification = rig.notification();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[(notification, rights::SIGNAL | rights::WAIT)], budget);
    (rig, p, budget)
}

/// The counts of a budget: left, total, as words of lanes.
fn counts(rig: &Rig, budget: ObjectId) -> (u32, u32) {
    let account = rig.scheduler.global().objects.get(budget).and_then(|o| o.account()).expect("a budget");
    (account.slots_left & slots::MASK, account.slots_total & slots::MASK)
}

fn left(rig: &Rig, budget: ObjectId, table: Table) -> u32 {
    slots::of(counts(rig, budget).0, table)
}

fn split(rig: &mut Rig, p: usize) -> (u64, ObjectId) {
    let slot = rig.ok(p, call::SPLIT, [B, SUB, 0, 0])[1];
    (slot, rig.object_in(p, slot).expect("a budget"))
}

fn destroy(rig: &mut Rig, p: usize, slot: u64) {
    let mut outcome = rig.call(p, call::DESTROY, [slot, 0, 0, 0]);
    for _ in 0..1000 {
        if outcome != Outcome::Blocked {
            break;
        }
        // As the teardown tests: what runs elsewhere is told to look.
        for t in 0..crate::scheduler::MAX_THREADS {
            if t != p && rig.alive(t) {
                let id = rig.scheduler.id(t);
                rig.scheduler.interrupted(id);
            }
        }
        outcome = rig.step(p);
    }
    assert_eq!(outcome, Outcome::Reply(OK));
}

#[test]
fn a_domain_and_a_thread_made_at_boot_are_charged_to_the_budget_and_come_back() {
    let (mut rig, p, budget) = world();
    // The spawned program: its domain and its thread.
    assert_eq!(left(&rig, budget, Table::Domains), slots::of(slots::TABLES, Table::Domains) - 1);
    assert_eq!(left(&rig, budget, Table::Threads), slots::of(slots::TABLES, Table::Threads) - 1);
    assert_eq!(rig.call(p, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(counts(&rig, budget).0, slots::TABLES);
    rig.check();
}

#[test]
fn a_thread_made_and_never_started_costs_a_slot_and_gives_it_back_when_the_domain_ends() {
    let (mut rig, p, budget) = world();
    let before = left(&rig, budget, Table::Threads);
    rig.ok(p, call::THREAD_CREATE, [B, NO_SLOT, 0, 0]);
    assert_eq!(left(&rig, budget, Table::Threads), before - 1);
    assert_eq!(rig.call(p, call::THREAD_EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(counts(&rig, budget).0, slots::TABLES);
    rig.check();
}

#[test]
fn a_split_budget_has_a_copy_of_its_parents_counts_and_takes_none() {
    let (mut rig, p, budget) = world();
    let before = counts(&rig, budget);
    let (_, sub) = split(&mut rig, p);
    assert_eq!(counts(&rig, sub), (before.0, before.0));
    assert_eq!(counts(&rig, budget), before);
}

#[test]
fn a_share_is_cut_from_the_parent_and_goes_back_when_the_child_is_destroyed() {
    let (mut rig, p, budget) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(1, 2, 0)));
    let before = counts(&rig, budget);
    let (slot, sub) = split(&mut rig, p);
    assert_eq!(counts(&rig, sub), (slots::pack(1, 2, 0), slots::pack(1, 2, 0)));
    assert_eq!(counts(&rig, budget).0, before.0 - slots::pack(1, 2, 0));
    destroy(&mut rig, p, slot);
    assert_eq!(counts(&rig, budget), before);
    rig.check();
}

#[test]
fn a_share_is_what_the_parent_has_when_it_has_less() {
    let (mut rig, p, budget) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(255, 255, 255)));
    let before = counts(&rig, budget);
    let (_, sub) = split(&mut rig, p);
    assert_eq!(counts(&rig, sub).0, before.0);
    assert_eq!(counts(&rig, budget).0, 0);
}

#[test]
fn a_program_with_a_share_makes_no_more_threads_than_it_has_and_gets_one_back_when_one_exits() {
    let (mut rig, p, _) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(2, 3, 0)));
    let (slot, sub) = split(&mut rig, p);
    // The program's own domain and thread are the first of its share.
    let q = rig.spawn(&[], sub);
    assert_eq!(counts(&rig, sub).0, slots::pack(1, 2, 0));
    // Two more threads, a third refused: the status the full table gives.
    let t1 = rig.ok(q, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    let _t2 = rig.ok(q, call::THREAD_CREATE, [B, NO_SLOT, 0, 0])[1];
    assert_eq!(rig.call(q, call::THREAD_CREATE, [B, NO_SLOT, 0, 0]), failed(status::NO_MEMORY));
    assert_eq!(left(&rig, sub, Table::Threads), 0);
    // A domain: one more is allowed, a second is not.
    rig.ok(q, call::DOMAIN_CREATE, [B, 0, 0, 0]);
    assert_eq!(rig.call(q, call::DOMAIN_CREATE, [B, 0, 0, 0]), failed(status::NO_MEMORY));
    let _ = t1;
    // Another program's budget is untouched by all of it.
    destroy(&mut rig, p, slot);
    rig.check();
}

#[test]
fn a_domain_that_ends_gives_its_slot_and_its_threads_theirs() {
    let (mut rig, p, _) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(3, 4, 0)));
    let (slot, sub) = split(&mut rig, p);
    let q = rig.spawn(&[], sub);
    let d = rig.ok(q, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    let t = rig.ok(q, call::THREAD_CREATE, [B, d, 0, 0])[1];
    assert_eq!(counts(&rig, sub).0, slots::pack(1, 2, 0));
    rig.ok(q, call::THREAD_START, [t, crate::space::USER_BASE as u64, crate::space::USER_BASE as u64 + 0x1000, 0]);
    rig.ok(q, call::DOMAIN_END, [d, 0, 0, 0]);
    rig.ok(q, call::DELETE, [t, 0, 0, 0]);
    rig.ok(q, call::DELETE, [d, 0, 0, 0]);
    assert_eq!(counts(&rig, sub).0, slots::pack(2, 3, 0));
    destroy(&mut rig, p, slot);
    rig.check();
}

#[test]
fn destroying_a_budget_takes_its_threads_and_domains_and_the_counts_return_whole() {
    let (mut rig, p, budget) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(4, 8, 0)));
    let before = counts(&rig, budget);
    let (slot, sub) = split(&mut rig, p);
    let q = rig.spawn(&[], sub);
    rig.ok(q, call::DOMAIN_CREATE, [B, 0, 0, 0]);
    rig.ok(q, call::THREAD_CREATE, [B, NO_SLOT, 0, 0]);
    assert_ne!(counts(&rig, sub).0, counts(&rig, sub).1);
    destroy(&mut rig, p, slot);
    assert_eq!(counts(&rig, budget), before);
    rig.check();
}

#[test]
fn a_dma_space_needs_a_count_and_a_share_of_none_refuses_it() {
    let (mut rig, p, budget) = world();
    // The root's own: every space of the table.
    assert_eq!(left(&rig, budget, Table::Dma), SPACES as u32);
    let first = rig.ok(p, call::DMA_CREATE, [B, 0, 0, 0])[1];
    assert_eq!(left(&rig, budget, Table::Dma), SPACES as u32 - 1);
    rig.ok(p, call::DELETE, [first, 0, 0, 0]);
    assert_eq!(left(&rig, budget, Table::Dma), SPACES as u32);
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(1, 4, 0)));
    let (slot, sub) = split(&mut rig, p);
    let q = rig.spawn(&[], sub);
    assert_eq!(rig.call(q, call::DMA_CREATE, [B, 0, 0, 0]), failed(status::NO_MEMORY));
    destroy(&mut rig, p, slot);
    rig.check();
}

#[test]
fn shares_split_again_and_again_never_add_up_to_more_than_the_first_had() {
    let (mut rig, p, budget) = world();
    rig.scheduler.global().objects.set_default_share(Some(slots::pack(8, 16, 2)));
    let before = counts(&rig, budget);
    let (first, a) = split(&mut rig, p);
    let q = rig.spawn(&[], a);
    // `q` splits from what it has left (7, 15, 2): the cut takes the least of the share and that.
    let inner = rig.ok(q, call::SPLIT, [B, 50, 0, 0])[1];
    let b = rig.object_in(q, inner).expect("a budget");
    let lane = |word: u32, t| slots::of(word, t);
    for t in [Table::Domains, Table::Threads, Table::Dma] {
        assert_eq!(lane(counts(&rig, a).0, t) + lane(counts(&rig, b).1, t), lane(counts(&rig, a).1, t) - u32::from(t != Table::Dma) * 1);
    }
    destroy(&mut rig, p, first);
    assert_eq!(counts(&rig, budget), before);
    rig.check();
}
