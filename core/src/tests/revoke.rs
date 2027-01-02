//! `REVOKE` over the linked tree (`docs/revocation.md`): against the search for
//! ancestors it replaced, over random calls with a revocation's steps among
//! them, and what a revocation left in the middle does.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::cap::{self, Kind, rights};
use crate::mm::PAGE;
use crate::scheduler::{BUDGET_SLOT, MAX_DOMAINS, NONE, UNMAP_PAGES, call, status};
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const EP: u64 = 0;
const NOTIFY: u64 = 1;
const REPLY: u64 = 2;
const BUDGET: usize = 900;
const TABLE_PLACES: usize = MAX_DOMAINS * cap::SLOTS;
const AT: u64 = crate::space::USER_BASE as u64 + 0x40_0000;

/// A rig with `n` programs, each with an endpoint of their one (send, receive
/// and grant), a notification and a reply object of its own.
fn programs(n: usize) -> (Rig, Vec<usize>) {
    let mut rig = Rig::new(8192);
    let endpoint = rig.endpoint();
    let notification = rig.notification();
    let programs = (0..n)
        .map(|_| {
            let budget = rig.budget(BUDGET);
            let reply = rig.reply();
            rig.spawn(
                &[
                    (endpoint, rights::SEND | rights::RECEIVE | rights::GRANT),
                    (notification, rights::SIGNAL | rights::WAIT),
                    (reply, 0),
                ],
                budget,
            )
        })
        .collect();
    (rig, programs)
}

/// Every capability there is: id to place and parent's id.
type Nodes = BTreeMap<u64, (usize, Option<u64>)>;

fn nodes(rig: &Rig) -> Nodes {
    let all = rig.scheduler.derivations();
    let nodes: Nodes = all.iter().map(|&(at, id, parent)| (id, (at, parent))).collect();
    assert_eq!(nodes.len(), all.len(), "an id twice");
    nodes
}

/// What descends from `root`, by walking each one's parents upwards.
fn descendants(nodes: &Nodes, root: u64) -> BTreeSet<u64> {
    nodes
        .keys()
        .copied()
        .filter(|&id| {
            let mut parent = nodes[&id].1;
            while let Some(p) = parent {
                if p == root {
                    return true;
                }
                parent = nodes[&p].1;
            }
            false
        })
        .collect()
}

/// Checks `after` against `before`: what survived has its nearest surviving
/// ancestor as its parent, as deleting gives children to the parent. Returns
/// what went and what each new capability was derived from.
fn changes(before: &Nodes, after: &Nodes) -> (BTreeSet<u64>, Vec<Option<u64>>) {
    let gone: BTreeSet<u64> = before.keys().filter(|id| !after.contains_key(id)).copied().collect();
    let mut new = Vec::new();
    for (id, &(_, parent)) in after {
        let Some(&(_, mut was)) = before.get(id) else {
            new.push(parent);
            continue;
        };
        while was.is_some_and(|p| gone.contains(&p)) {
            was = before[&was.expect("checked")].1;
        }
        assert_eq!(parent, was, "capability {id}'s parent");
    }
    new.sort();
    (gone, new)
}

fn count_in_tables(nodes: &Nodes, ids: &BTreeSet<u64>) -> u64 {
    ids.iter().filter(|id| nodes[id].0 < TABLE_PLACES).count() as u64
}

fn id_in(rig: &Rig, p: usize, slot: u64) -> Option<u64> {
    rig.scheduler.capability_of(rig.domain(p), slot).map(|c| c.id)
}

#[derive(Debug, Clone)]
enum Op {
    Derive(usize, u64),
    /// Derive many times, each from the last or from the first, as the bits
    /// say: a subtree longer than one batch of a revocation.
    Grow(usize, u64, u32),
    Delete(usize, u64),
    Revoke(usize, u64, bool),
    Step,
    Transfer(usize, usize, u64, bool),
    /// Make a child domain on a budget of its own.
    Child(usize),
    Give(usize, u64, u64),
    /// From the child's table back to a program's.
    Back(usize, u64, usize),
    Handler(usize, u64),
    /// Destroy the child's budget.
    Destroy(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let p = 0..3usize;
    // Slots low in the table are the ones in use.
    let slot = prop_oneof![3 => 0..8u64, 1 => 0..31u64];
    prop_oneof![
        24 => (p.clone(), slot.clone()).prop_map(|(a, s)| Op::Derive(a, s)),
        3 => (p.clone(), slot.clone()).prop_map(|(a, s)| Op::Delete(a, s)),
        2 => (p.clone(), slot.clone(), any::<bool>()).prop_map(|(a, s, w)| Op::Revoke(a, s, w)),
        5 => Just(Op::Step),
        3 => (p.clone(), slot.clone(), any::<u32>()).prop_map(|(a, s, t)| Op::Grow(a, s, t)),
        6 => (p.clone(), p.clone(), slot.clone(), any::<bool>()).prop_map(|(a, b, s, m)| Op::Transfer(a, b, s, m)),
        1 => p.clone().prop_map(Op::Child),
        4 => (p.clone(), slot.clone(), 0..8u64).prop_map(|(a, s, t)| Op::Give(a, s, t)),
        3 => (p.clone(), 0..8u64, p.clone()).prop_map(|(a, s, b)| Op::Back(a, s, b)),
        2 => (p.clone(), slot).prop_map(|(a, s)| Op::Handler(a, s)),
        1 => p.prop_map(Op::Destroy),
    ]
}

/// A program's child domain: the slots of its budget and of the domain, the ids
/// of the capabilities put there (a transfer may put others there later), and
/// the domain's number.
#[derive(Clone, Copy)]
struct Child {
    budget: u64,
    cap: u64,
    ids: [Option<u64>; 2],
    domain: usize,
}

struct Revoking {
    program: usize,
    root: u64,
    deleted: u64,
}

fn ok(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::Reply([status::OK, ..]))
}

fn run(ops: Vec<Op>) {
    let (mut rig, p) = programs(3);
    // So that a `DELETE` takes several holds to hand up what was derived.
    rig.scheduler.global().drop_step.1 = 2;
    let mut children: [Option<Child>; 3] = [None; 3];
    let mut revoking: Option<Revoking> = None;
    for op in ops {
        let before = nodes(&rig);
        let working = revoking.as_ref().map(|r| r.program);
        let busy = |a: usize| working == Some(a);
        match op {
            Op::Derive(a, s) if !busy(a) => {
                let source = id_in(&rig, p[a], s);
                let done = ok(rig.call(p[a], call::DERIVE, [s, rights::ALL, 0, 0]));
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(gone.is_empty());
                assert_eq!(new, if done { vec![source] } else { vec![] });
            }
            Op::Grow(a, s, shape) if !busy(a) => {
                let mut from = s;
                for k in 0..24 {
                    let before = nodes(&rig);
                    let source = id_in(&rig, p[a], from);
                    let made = rig.call(p[a], call::DERIVE, [from, rights::ALL, 0, 0]);
                    let (gone, new) = changes(&before, &nodes(&rig));
                    assert!(gone.is_empty());
                    let Outcome::Reply([status::OK, slot, _]) = made else {
                        assert!(new.is_empty());
                        break;
                    };
                    assert_eq!(new, vec![source]);
                    from = if shape >> k & 1 == 0 { slot } else { s };
                }
            }
            // Its endpoint and reply object stay, so it can go on sending.
            Op::Delete(a, s) if !busy(a) && s != EP && s != REPLY => {
                let target = id_in(&rig, p[a], s);
                let done = ok(rig.call(p[a], call::DELETE, [s, 0, 0, 0]));
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(new.is_empty());
                assert_eq!(gone, target.filter(|_| done).into_iter().collect());
            }
            Op::Revoke(a, s, paused) if !busy(a) => {
                let root = id_in(&rig, p[a], s);
                let paused = paused && revoking.is_none();
                rig.paused = paused;
                let outcome = rig.call(p[a], call::REVOKE, [s, 0, 0, 0]);
                rig.paused = false;
                let after = nodes(&rig);
                let (gone, new) = changes(&before, &after);
                assert!(new.is_empty());
                let Some(root) = root else {
                    assert_eq!(outcome, failed(status::NO_CAPABILITY));
                    continue;
                };
                assert!(gone.is_subset(&descendants(&before, root)));
                let deleted = count_in_tables(&before, &gone);
                if outcome == Outcome::Blocked {
                    assert!(paused);
                    revoking = Some(Revoking { program: a, root, deleted });
                } else {
                    assert_eq!(outcome, Outcome::Reply([status::OK, deleted, 0]));
                    assert_eq!(gone, descendants(&before, root));
                }
            }
            Op::Step if revoking.is_some() => {
                let mut walk = revoking.take().expect("checked");
                let outcome = rig.step(p[walk.program]);
                let after = nodes(&rig);
                let (gone, new) = changes(&before, &after);
                assert!(new.is_empty());
                if before.contains_key(&walk.root) {
                    assert!(gone.is_subset(&descendants(&before, walk.root)));
                }
                walk.deleted += count_in_tables(&before, &gone);
                match outcome {
                    Outcome::Blocked => revoking = Some(walk),
                    Outcome::Reply([status::OK, deleted, _]) => {
                        assert_eq!(deleted, walk.deleted);
                        assert!(descendants(&after, walk.root).is_empty());
                    }
                    other => {
                        assert_eq!(other, failed(status::GONE));
                        assert!(gone.is_empty());
                    }
                }
            }
            Op::Transfer(a, b, s, moving) if a != b && !busy(a) && !busy(b) => {
                // A move takes neither what it sends and receives through.
                let moving = moving && s != EP && s != REPLY;
                let source = id_in(&rig, p[a], s);
                let flag = if moving { abi::info::MOVE } else { 0 };
                let slots = s | !0xffff;
                let sent = rig.call8(p[a], call::SEND, [EP, flag, slots, NEVER, 0, 0, 0, 0]);
                if sent != Outcome::Blocked {
                    assert_eq!(changes(&before, &nodes(&rig)), Default::default());
                    continue;
                }
                let target = EP | REPLY << 16 | 1 << 32;
                let taken = ok(rig.call(p[b], call::RECEIVE, [target, 0, NONE, 0]));
                let woken = rig.woken(p[a]).expect("the sender was answered");
                assert_eq!(taken, woken[0] == status::OK);
                let after = nodes(&rig);
                let (gone, new) = changes(&before, &after);
                assert!(gone.is_empty());
                assert_eq!(new, if taken && !moving { vec![source] } else { vec![] });
            }
            Op::Child(a) if !busy(a) && children[a].is_none() => {
                let budget = rig.call(p[a], call::SPLIT, [B, 40, 0, 0]);
                if let Outcome::Reply([status::OK, budget, _]) = budget {
                    let made = rig.call(p[a], call::DOMAIN_CREATE, [budget, 0, 0, 0]);
                    if let Outcome::Reply([status::OK, cap, _]) = made {
                        let domain = *rig.world.started().last().expect("a domain");
                        let ids = [id_in(&rig, p[a], budget), id_in(&rig, p[a], cap)];
                        children[a] = Some(Child { budget, cap, ids, domain });
                    }
                }
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(gone.is_empty() && new.iter().all(Option::is_none));
            }
            Op::Give(a, s, there) if !busy(a) => {
                let Some(child) = children[a] else { continue };
                let source = id_in(&rig, p[a], s);
                let args = [child.cap, s, there, rights::ALL, 0, 0, 0, 0];
                let done = ok(rig.call8(p[a], call::DOMAIN_GIVE, args));
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(gone.is_empty());
                assert_eq!(new, if done { vec![source] } else { vec![] });
            }
            Op::Back(a, s, b) if !busy(b) => {
                let Some(child) = children[a] else { continue };
                let source = rig.scheduler.capability_of(child.domain, s);
                let room = (0..cap::SLOTS as u64).any(|s| s != B && id_in(&rig, p[b], s).is_none());
                // A dead one is not given, and a reply cannot be derived.
                let Some(source) = source else { continue };
                if !room || matches!(source.kind, Kind::Reply | Kind::Dead) {
                    continue;
                }
                rig.scheduler.give(child.domain, s, rig.domain(p[b]), rights::ALL);
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(gone.is_empty());
                assert_eq!(new, vec![Some(source.id)]);
            }
            Op::Handler(a, s) if !busy(a) => {
                let Some(child) = children[a] else { continue };
                if id_in(&rig, p[a], child.cap) != child.ids[1] {
                    continue;
                }
                let source = id_in(&rig, p[a], s);
                let place = TABLE_PLACES + child.domain;
                let old = before.iter().find(|(_, n)| n.0 == place).map(|(&id, _)| id);
                let done = ok(rig.call(p[a], call::FAULT_HANDLER, [child.cap, s, 0, 0]));
                let (gone, new) = changes(&before, &nodes(&rig));
                assert_eq!(gone, old.filter(|_| done).into_iter().collect());
                assert_eq!(new, if done { vec![source] } else { vec![] });
            }
            Op::Destroy(a) if !busy(a) => {
                let Some(child) = children[a] else { continue };
                if id_in(&rig, p[a], child.budget) != child.ids[0] {
                    continue;
                }
                let done = ok(rig.call(p[a], call::DESTROY, [child.budget, 0, 0, 0]));
                let (gone, new) = changes(&before, &nodes(&rig));
                assert!(new.is_empty());
                let held = child.domain * cap::SLOTS..(child.domain + 1) * cap::SLOTS;
                let its: BTreeSet<u64> = before
                    .iter()
                    .filter(|(_, n)| held.contains(&n.0) || n.0 == TABLE_PLACES + child.domain)
                    .map(|(&id, _)| id)
                    .collect();
                if done {
                    assert_eq!(gone, its);
                    children[a] = None;
                } else {
                    assert!(gone.is_empty());
                }
            }
            _ => {}
        }
        rig.check();
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 96 }))]

    /// Derive, move, copy, delete, give, handle faults with, tear down and
    /// revoke at random, with a revocation's steps among the other calls: after
    /// each, the tree is what the search for ancestors says it should be.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
    fn revocation_matches_the_search_it_replaced(ops in prop::collection::vec(op(), 0..if cfg!(miri) { 40 } else { 300 })) {
        run(ops);
    }
}

/// Derives `n` times, each from the one before, from the capability in `slot`;
/// the slots, the first derived first.
fn chain(rig: &mut Rig, p: usize, slot: u64, n: usize) -> Vec<u64> {
    let mut from = slot;
    (0..n)
        .map(|_| {
            from = rig.ok(p, call::DERIVE, [from, rights::ALL, 0, 0])[1];
            from
        })
        .collect()
}

fn signals(rig: &mut Rig, p: usize, slot: u64) -> Outcome {
    rig.call(p, call::SIGNAL, [slot, 0, 0, 0])
}

/// A `DELETE` hands what was derived from the capability to its parent a
/// number a hold. Between two holds what was derived works, handed up or not,
/// and one of each is deleted; at the end the parent has the rest.
#[test]
fn a_delete_hands_up_what_was_derived_in_steps() {
    let (mut rig, p) = programs(2);
    let middle = chain(&mut rig, p[0], NOTIFY, 1)[0];
    let (mine, theirs) = (rig.domain(p[0]), rig.domain(p[1]));
    let derived: Vec<u64> = (0..10).map(|_| rig.scheduler.give(mine, middle, theirs, rights::ALL)).collect();
    rig.scheduler.global().drop_step = (16, 4);
    rig.paused = true;
    assert_eq!(rig.call(p[0], call::DELETE, [middle, 0, 0, 0]), Outcome::Blocked);
    rig.check();
    for &slot in &derived {
        rig.ok(p[1], call::SIGNAL, [slot, 1, 0, 0]);
    }
    for slot in [derived[0], derived[9]] {
        rig.ok(p[1], call::DELETE, [slot, 0, 0, 0]);
        rig.check();
    }
    // Five are left to hand up: four, and the last with the capability itself.
    assert_eq!(rig.step(p[0]), Outcome::Blocked);
    rig.check();
    assert!(rig.object_in(p[0], middle).is_some(), "there until the last hold");
    assert_eq!(rig.step(p[0]), Outcome::Reply([status::OK, 0, 0]));
    rig.check();
    assert!(rig.object_in(p[0], middle).is_none());
    rig.paused = false;
    assert_eq!(rig.call(p[0], call::REVOKE, [NOTIFY, 0, 0, 0]), Outcome::Reply([status::OK, 8, 0]));
}

#[test]
fn a_long_revocation_is_done_in_steps_from_the_leaves() {
    let (mut rig, p) = programs(2);
    let mine = chain(&mut rig, p[0], NOTIFY, 20);
    // And 10 more below the last, in another program's table.
    let last = rig.domain(p[0]);
    let theirs = rig.scheduler.give(last, mine[19], rig.domain(p[1]), rights::ALL);
    let theirs = chain(&mut rig, p[1], theirs, 9);
    let metrics = |rig: &Rig| {
        let m = rig.scheduler.metrics();
        (m.revocations(), m.capabilities_revoked(), m.revocation_preemptions())
    };

    rig.paused = true;
    assert_eq!(rig.call(p[0], call::REVOKE, [NOTIFY, 0, 0, 0]), Outcome::Blocked);
    assert!(rig.scheduler.is_working(rig.scheduler.id(p[0])));
    assert_eq!(metrics(&rig), (1, 16, 1));
    // The deepest went first. What the walk has not reached still works, and
    // more can be derived from it, which the walk will remove too.
    assert_eq!(signals(&mut rig, p[1], theirs[8]), failed(status::NO_CAPABILITY));
    assert_eq!(signals(&mut rig, p[1], theirs[0]), failed(status::NO_CAPABILITY));
    rig.check();
    assert_eq!(rig.finish_work(p[0]), Outcome::Reply([status::OK, 30, 0]));
    assert_eq!(metrics(&rig), (1, 30, 1));
}

#[test]
fn what_the_walk_has_not_reached_works_until_it_is_reached() {
    let (mut rig, p) = programs(2);
    let theirs = rig.scheduler.give(rig.domain(p[0]), NOTIFY, rig.domain(p[1]), rights::ALL);
    let theirs = chain(&mut rig, p[1], theirs, 25);
    rig.paused = true;
    assert_eq!(rig.call(p[0], call::REVOKE, [NOTIFY, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(signals(&mut rig, p[1], theirs[24]), failed(status::NO_CAPABILITY));
    assert_eq!(signals(&mut rig, p[1], theirs[0]), Outcome::Reply([status::OK, 0, 0]));
    let late = rig.ok(p[1], call::DERIVE, [theirs[0], rights::ALL, 0, 0])[1];
    // 26 and the late one.
    assert_eq!(rig.finish_work(p[0]), Outcome::Reply([status::OK, 27, 0]));
    for slot in [theirs[0], late] {
        assert_eq!(signals(&mut rig, p[1], slot), failed(status::NO_CAPABILITY));
    }
    assert_eq!(rig.scheduler.metrics().capabilities_revoked(), 27);
    rig.check();
}

#[test]
fn a_revocation_whose_capability_goes_answers_gone() {
    let (mut rig, p) = programs(2);
    // `p[1]` revokes through a capability that `p[0]` can revoke from it.
    let lent = rig.scheduler.give(rig.domain(p[0]), NOTIFY, rig.domain(p[1]), rights::ALL);
    chain(&mut rig, p[1], lent, 25);
    rig.paused = true;
    assert_eq!(rig.call(p[1], call::REVOKE, [lent, 0, 0, 0]), Outcome::Blocked);
    rig.paused = false;
    // Nine were left, and the one the walk goes through.
    assert_eq!(rig.ok(p[0], call::REVOKE, [NOTIFY, 0, 0, 0])[1], 10);
    assert_eq!(rig.finish_work(p[1]), failed(status::GONE));
    assert!(!rig.scheduler.is_working(rig.scheduler.id(p[1])));
    rig.check();
}

#[test]
fn a_revoker_that_is_ended_leaves_the_rest_valid() {
    let (mut rig, p) = programs(2);
    let theirs = rig.scheduler.give(rig.domain(p[0]), NOTIFY, rig.domain(p[1]), rights::ALL);
    let theirs = chain(&mut rig, p[1], theirs, 25);
    rig.paused = true;
    assert_eq!(rig.call(p[0], call::REVOKE, [NOTIFY, 0, 0, 0]), Outcome::Blocked);
    let working = rig.scheduler.id(p[0]);
    rig.scheduler.end(p[0], format_args!("ended"));
    // Its core holds it, and ends it at its next look.
    assert!(!rig.scheduler.interrupted(working));
    rig.collect();
    assert!(!rig.scheduler.alive(p[0]) && !rig.scheduler.is_working(working));
    // What is left stays, now with no parent of the revoker's: the 10 the
    // first batch did not reach.
    assert_eq!(signals(&mut rig, p[1], theirs[0]), Outcome::Reply([status::OK, 0, 0]));
    rig.paused = false;
    assert_eq!(rig.ok(p[1], call::REVOKE, [theirs[0], 0, 0, 0])[1], 8);
    rig.check();
}

#[test]
fn mappings_made_through_the_revoked_go_one_at_a_time_in_steps() {
    let (mut rig, p) = programs(1);
    let p = p[0];
    let children = [(); 2].map(|()| {
        let budget = rig.ok(p, call::SPLIT, [B, 100, 0, 0])[1];
        rig.ok(p, call::DOMAIN_CREATE, [budget, 0, 0, 0])[1]
    });
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let lower = chain(&mut rig, p, memory, 2);
    let access = abi::access::READ_ONLY;
    let mut at = AT;
    for slot in [memory, lower[0], lower[1]] {
        for child in children {
            for _ in 0..3 {
                rig.ok(p, call::MAP_INTO, [child, slot, at, access]);
                at += 4096;
            }
        }
    }
    for slot in [memory, lower[1]] {
        rig.ok(p, call::MAP, [slot, at, 0, 0]);
        at += 4096;
    }
    let mappings = |rig: &Rig| {
        // Not what the program itself was loaded into.
        let made = |m: &crate::scheduler::Mapping| m.tie != crate::scheduler::Tie::Derived(None);
        let all = (0..crate::scheduler::MAX_DOMAINS).flat_map(|d| rig.scheduler.mappings(d));
        all.filter(made).count()
    };
    assert_eq!(mappings(&rig), 20);
    rig.paused = true;
    assert_eq!(rig.call(p, call::REVOKE, [memory, 0, 0, 0]), Outcome::Blocked);
    // Below the revoked: 13 mappings and 2 capabilities. Of its own 6 that
    // others have, one went with the sixteenth action.
    assert_eq!(mappings(&rig), 6);
    rig.check();
    assert_eq!(rig.finish_work(p), Outcome::Reply([status::OK, 2, 0]));
    // The revoked capability's own mapping stays.
    assert_eq!(mappings(&rig), 1);
    rig.check();
}

#[test]
fn a_queued_capability_revoked_is_not_mistaken_for_what_takes_its_slot() {
    let (mut rig, p) = programs(2);
    let (sender, holder) = (rig.domain(p[0]), rig.domain(p[1]));
    // `p[0]` offers a capability that `p[1]` can revoke from it.
    let above = rig.scheduler.give(sender, NOTIFY, holder, rights::ALL);
    let lent = rig.scheduler.give(holder, above, sender, rights::ALL);
    let slots = lent | !0xffff;
    let sent = rig.call8(p[0], call::SEND, [EP, 0, slots, NEVER, 0, 0, 0, 0]);
    assert_eq!(sent, Outcome::Blocked);
    assert_eq!(rig.ok(p[1], call::REVOKE, [above, 0, 0, 0])[1], 1);
    // Something else takes the slot before the message is received.
    assert_eq!(rig.scheduler.give(holder, NOTIFY, sender, rights::ALL), lent);
    let target = EP | REPLY << 16 | 1 << 32;
    assert_eq!(
        rig.call(p[1], call::RECEIVE, [target, 0, NONE, 0]),
        failed(status::TIMED_OUT)
    );
    assert_eq!(rig.woken(p[0]), Some([status::GONE, 0, 0]));
    rig.check();
}

/// A program that revokes memory of `UNMAP_PAGES` pages, as much as one hold
/// unmaps, and another that was given it and mapped it twice: the rig, the
/// two, the revoker's capability and the other's.
fn lent_memory() -> (Rig, usize, usize, u64, u64) {
    let mut rig = Rig::large(8192);
    let budgets = [rig.budget(1000), rig.budget(1000)];
    let (p, x) = (rig.spawn(&[], budgets[0]), rig.spawn(&[], budgets[1]));
    let memory = rig.ok(p, call::ALLOCATE, [B, UNMAP_PAGES as u64, 0, 0])[1];
    let lent = rig.scheduler.give(rig.domain(p), memory, rig.domain(x), rights::ALL);
    for k in 0..2 {
        rig.ok(x, call::MAP, [lent, window(k), 0, 0]);
    }
    rig.paused = true;
    (rig, p, x, memory, lent)
}

/// The `k`th place for a mapping of it.
fn window(k: u64) -> u64 {
    AT + k * (UNMAP_PAGES * PAGE) as u64
}

/// The steps of `p`'s `REVOKE` of `memory`, with what `between` does in each
/// gap, up to a hundred.
fn revoke_against(rig: &mut Rig, p: usize, memory: u64, mut between: impl FnMut(&mut Rig, u64)) {
    let mut outcome = rig.call(p, call::REVOKE, [memory, 0, 0, 0]);
    let mut steps = 0;
    while outcome == Outcome::Blocked {
        assert!(steps < 100, "the REVOKE does not end");
        between(rig, steps);
        outcome = rig.step(p);
        steps += 1;
    }
    assert!(matches!(outcome, Outcome::Reply([status::OK, ..])), "{outcome:?}");
    rig.check();
}

/// Who was given memory maps it again, one call for each step of the `REVOKE`:
/// a step unmaps as many pages as the call maps.
#[test]
fn a_holder_cannot_keep_a_revoke_going_by_mapping_again() {
    let (mut rig, p, x, memory, lent) = lent_memory();
    revoke_against(&mut rig, p, memory, |rig, step| {
        let again = rig.call(x, call::MAP, [lent, window(2 + step), 0, 0]);
        assert!(matches!(again, Outcome::Reply([status::OK | status::GONE | status::NO_CAPABILITY, ..])), "{again:?}");
    });
}

/// The same with a new capability for each new mapping: two calls a step, as
/// two other cores make.
#[test]
fn a_holder_cannot_keep_a_revoke_going_by_deriving_and_mapping() {
    let (mut rig, p, x, memory, lent) = lent_memory();
    let mut newest = lent;
    revoke_against(&mut rig, p, memory, |rig, step| {
        for source in [newest, lent] {
            let made = rig.call(x, call::DERIVE, [source, rights::ALL, 0, 0]);
            if let Outcome::Reply([status::OK, slot, _]) = made {
                newest = slot;
                break;
            }
        }
        rig.call(x, call::MAP, [newest, window(2 + step), 0, 0]);
    });
}

/// A program `x` holds a capability lent from the one in `slot` of `p`, and
/// others have more below it than one hold closes. `p` revokes its own and has
/// done two holds of it: what is lent is reached, and not yet taken. The slot
/// of what is lent.
pub(super) fn reached(rig: &mut Rig, p: usize, slot: u64, x: usize) -> u64 {
    let lent = rig.scheduler.give(rig.domain(p), slot, rig.domain(x), rights::ALL);
    let (mut from, mut at) = (rig.domain(x), lent);
    for _ in 0..2 {
        let budget = rig.budget(100);
        let keeper = rig.spawn(&[], budget);
        let keeper = rig.domain(keeper);
        for _ in 0..60 {
            at = rig.scheduler.give(from, at, keeper, rights::ALL);
            from = keeper;
        }
    }
    rig.paused = true;
    assert_eq!(rig.call(p, call::REVOKE, [slot, 0, 0, 0]), Outcome::Blocked);
    assert_eq!(rig.step(p), Outcome::Blocked);
    rig.paused = false;
    lent
}

/// What `call` with `args` by `x` answers while what it names is reached, and
/// then, once the revoker has ended: `GONE`, and success.
pub(super) fn refused_until_broken_off(rig: &mut Rig, p: usize, x: usize, calls: &[(u64, [u64; 8])]) {
    for &(number, args) in calls {
        assert_eq!(rig.call8(x, number, args), failed(status::GONE), "call {number}");
        rig.check();
    }
    let revoker = rig.scheduler.id(p);
    rig.scheduler.end(p, format_args!("ended"));
    // At once: its core has not even let it go yet.
    for &(number, args) in calls {
        let done = rig.call8(x, number, args);
        assert!(ok(done), "call {number}: {done:?}");
    }
    assert!(!rig.scheduler.interrupted(revoker));
    rig.collect();
    assert!(!rig.scheduler.alive(p));
    rig.check();
}

#[test]
fn a_reached_endpoint_is_used_and_deleted_but_not_added_to_or_passed_on() {
    let (mut rig, p) = programs(3);
    let (x, y) = (p[1], p[2]);
    let budget = rig.ok(x, call::SPLIT, [B, 40, 0, 0])[1];
    let child = rig.ok(x, call::DOMAIN_CREATE, [budget, 0, 0, 0])[1];
    let lent = reached(&mut rig, p[0], EP, x);
    let target = EP | REPLY << 16 | 1 << 32;
    // Passed on, as a copy or itself: the sender hears that it is gone, and
    // still has it.
    for flag in [0, abi::info::MOVE] {
        let sent = rig.call8(x, call::SEND, [EP, flag, lent | !0xffff, NEVER, 0, 0, 0, 0]);
        assert_eq!(sent, Outcome::Blocked);
        assert_eq!(rig.call(y, call::RECEIVE, [target, 0, NONE, 0]), failed(status::TIMED_OUT));
        assert_eq!(rig.woken(x), Some([status::GONE, 0, 0]));
        assert!(id_in(&rig, x, lent).is_some());
        rig.check();
    }
    // Used: a message through it arrives.
    assert_eq!(rig.call8(x, call::SEND, [lent, 0, NONE, NEVER, 0, 0, 0, 0]), Outcome::Blocked);
    assert!(ok(rig.call(y, call::RECEIVE, [target, 0, NONE, 0])));
    assert_eq!(rig.woken(x), Some([status::OK, 0, 0]));
    let calls = [
        (call::DERIVE, [lent, rights::ALL, 0, 0, 0, 0, 0, 0]),
        (call::DOMAIN_GIVE, [child, lent, 5, rights::ALL, 0, 0, 0, 0]),
        (call::FAULT_HANDLER, [child, lent, 0, 0, 0, 0, 0, 0]),
    ];
    refused_until_broken_off(&mut rig, p[0], x, &calls);
}

#[test]
fn a_reached_capability_can_be_deleted() {
    let (mut rig, p) = programs(2);
    let lent = reached(&mut rig, p[0], NOTIFY, p[1]);
    assert_eq!(signals(&mut rig, p[1], lent), Outcome::Reply([status::OK, 0, 0]));
    rig.ok(p[1], call::DELETE, [lent, 0, 0, 0]);
    rig.check();
    // 121 were lent, and the holder took one.
    assert_eq!(rig.finish_work(p[0]), Outcome::Reply([status::OK, 120, 0]));
    rig.check();
}

#[test]
fn reached_memory_stays_mapped_and_is_mapped_no_more() {
    let (mut rig, p) = programs(2);
    let x = p[1];
    let budget = rig.ok(x, call::SPLIT, [B, 40, 0, 0])[1];
    let child = rig.ok(x, call::DOMAIN_CREATE, [budget, 0, 0, 0])[1];
    let memory = rig.ok(p[0], call::ALLOCATE, [B, 1, 0, 0])[1];
    let lent = reached(&mut rig, p[0], memory, x);
    let calls = [
        (call::MAP, [lent, AT, 0, 0, 0, 0, 0, 0]),
        (call::MAP_INTO, [child, lent, AT, abi::access::READ_ONLY, 0, 0, 0, 0]),
    ];
    refused_until_broken_off(&mut rig, p[0], x, &calls);
    assert!(rig.can_read(x, AT as usize));
}

/// Another thread of `p`'s domain, started and queued: its slot, and that of
/// `p`'s capability to it.
fn beside(rig: &mut Rig, p: usize) -> (usize, u64) {
    let cap = rig.ok(p, call::THREAD_CREATE, [B, abi::NO_SLOT, 0, 0])[1];
    let object = rig.object_in(p, cap).expect("a thread");
    let other = match rig.scheduler.global().objects.get(object) {
        Some(&crate::object::Object::Thread { slot, .. }) => slot,
        _ => panic!("not a thread"),
    };
    let base = crate::space::USER_BASE as u64;
    rig.ok(p, call::THREAD_START, [cap, base + 0x40, base + 0x10_0000, 0]);
    assert!(rig.world.take_run(rig.scheduler.id(other)).is_some(), "queued");
    (other, cap)
}

/// A revoker that `THREAD_STOP` ends while a core still holds it: what it had
/// closed is open at once, before that core lets it go.
#[test]
fn a_revoker_that_is_stopped_on_its_core_opens_what_it_closed_at_once() {
    let (mut rig, p) = programs(2);
    let (revoker, cap) = beside(&mut rig, p[0]);
    let id = rig.scheduler.id(revoker);
    assert!(rig.scheduler.admit(id, 1).is_some(), "a core holds it");
    let lent = reached(&mut rig, revoker, NOTIFY, p[1]);
    let derive = [lent, rights::ALL, 0, 0];
    assert_eq!(rig.call(p[1], call::DERIVE, derive), failed(status::GONE));
    assert_eq!(rig.call(p[0], call::THREAD_STOP, [cap, 0, 0, 0]), Outcome::Blocked);
    assert!(rig.scheduler.alive(revoker), "its core has not let it go");
    rig.ok(p[1], call::DERIVE, derive);
    assert!(!rig.scheduler.interrupted(id));
    rig.collect();
    assert_eq!(rig.woken(p[0]), Some([status::OK, 0, 0]));
    assert!(!rig.scheduler.alive(revoker));
    rig.check();
}

/// A `REVOKE` that answers `GONE` leaves what it had closed open.
#[test]
fn a_revoke_whose_capability_goes_opens_what_it_closed() {
    let (mut rig, p) = programs(2);
    // Another thread of the revoker's domain, on a core of its own.
    let (other, _) = beside(&mut rig, p[0]);

    let lent = reached(&mut rig, p[0], NOTIFY, p[1]);
    assert_eq!(rig.call(p[1], call::DERIVE, [lent, rights::ALL, 0, 0]), failed(status::GONE));
    rig.ok(other, call::DELETE, [NOTIFY, 0, 0, 0]);
    assert_eq!(rig.step(p[0]), failed(status::GONE));
    rig.ok(p[1], call::DERIVE, [lent, rights::ALL, 0, 0]);
    rig.check();
}

/// What is made from the revoked capability itself meanwhile goes too, and
/// cannot be added to from birth.
#[test]
fn what_is_made_from_the_revoked_meanwhile_is_reached_from_birth() {
    let (mut rig, p) = programs(2);
    reached(&mut rig, p[0], NOTIFY, p[1]);
    let late = rig.scheduler.give(rig.domain(p[0]), NOTIFY, rig.domain(p[1]), rights::ALL);
    assert_eq!(signals(&mut rig, p[1], late), Outcome::Reply([status::OK, 0, 0]));
    assert_eq!(rig.call(p[1], call::DERIVE, [late, rights::ALL, 0, 0]), failed(status::GONE));
    assert_eq!(rig.finish_work(p[0]), Outcome::Reply([status::OK, 122, 0]));
    assert!(descendants(&nodes(&rig), id_in(&rig, p[0], NOTIFY).unwrap()).is_empty());
    rig.check();
}
