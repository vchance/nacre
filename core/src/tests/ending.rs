//! The end of a domain in bounded steps (`docs/limits.md` 4.3 and 4.4): its
//! page tables are counted, not listed, and freed by a walk with a cursor, by
//! a thread of the domain's own that the kernel makes for it, or by a
//! `DESTROY` of its budget, whichever has the lock.

use super::harness::{Outcome, Part, Rig, in_parts};
use crate::cap::{ObjectId, rights};
use crate::scheduler::{BUDGET_SLOT, MAX_THREADS, NO_SLOT, TABLE_STEP, call};
use crate::space::USER_BASE;

const BUDGET: usize = 600;
const B: u64 = BUDGET_SLOT as u64;
const GIB: u64 = 1 << 30;

/// A program that has mapped one page at `MAPPINGS` places a gigabyte apart,
/// so that its address space has two tables for each, on a budget of its own:
/// the program, the budget, and what the budget had left before the program.
const MAPPINGS: u64 = 12;

/// How much a step looks at and frees: eight entries and two tables, so that
/// a small space takes many steps. Under Miri, where a step costs seconds, it
/// looks at 64 entries: the walk still takes many steps (a table has 512), and
/// the bound on what a step frees is the same.
const STEP: (usize, usize) = if cfg!(miri) { (64, 2) } else { (8, 2) };

fn wide(rig: &mut Rig, budget: ObjectId, capabilities: &[(ObjectId, u64)]) -> usize {
    let p = rig.spawn(capabilities, budget);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    for k in 0..MAPPINGS {
        let at = USER_BASE as u64 + (k + 2) * GIB;
        rig.ok(p, call::MAP, [memory, at, abi::access::READ_WRITE, 0]);
    }
    p
}

fn tables(rig: &Rig, d: usize) -> usize {
    let tables = rig.scheduler.inspect(d, |m| m.space.table_count());
    tables.unwrap_or(0)
}

fn ending(rig: &Rig, d: usize) -> bool {
    let global = rig.scheduler.global();
    global.domains[d].as_ref().is_some_and(|domain| domain.ending)
}

fn many_tables_walk(part: Part) {
    let mut rig = Rig::new(4096);
    let budget = rig.budget(BUDGET);
    let used = rig.frames_used();
    rig.scheduler.global().table_step = STEP;
    let p = wide(&mut rig, budget, &[]);
    let d = rig.domain(p);
    let before = tables(&rig, d);
    assert!(before >= 2 * MAPPINGS as usize, "{before} tables");
    let id = rig.scheduler.id(p);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    // The program is gone at once: its thread, its capabilities, its mappings.
    assert!(!rig.alive(p) || rig.scheduler.id(p) != id);
    assert!(ending(&rig, d), "the domain is still being freed");
    let first = before - tables(&rig, d);
    assert!(first <= 2 + 3, "the exit's own hold freed {first} tables");
    // A thread of the domain, with no program, does the rest.
    let u = rig.undertaker().expect("a thread to free it");
    assert_eq!(rig.domain(u), d);
    let mut steps = 0;
    loop {
        let (left, held) = (rig.left(budget), tables(&rig, d));
        let outcome = rig.step(u);
        let freed = held - tables(&rig, d);
        assert!(freed <= 2 + 3, "a step freed {freed} tables");
        assert_eq!(rig.left(budget), left + freed, "each frame is given back as it goes");
        steps += 1;
        if outcome == Outcome::Ended {
            break;
        }
        assert_eq!(outcome, Outcome::Blocked);
        assert!(ending(&rig, d));
        rig.check_part(steps, part);
        assert!(steps < 100_000, "the cursor moves on");
    }
    assert!(steps > before / 5, "{steps} steps for {before} tables");
    // Else one of the four parts would check nothing on the way.
    assert!(steps >= 16, "{steps} steps");
    assert!(!rig.alive(u), "it ends with the domain");
    assert!(rig.scheduler.global().domains[d].is_none());
    assert_eq!(rig.left(budget), BUDGET);
    assert_eq!(rig.frames_used(), used);
    rig.check();
    // The slot is as good as new.
    rig.scheduler.global().table_step = TABLE_STEP;
    let again = rig.spawn(&[], budget);
    assert_eq!(rig.call(again, call::EXIT, [0; 4]), Outcome::Ended);
    assert!(rig.undertaker().is_none(), "a small domain goes in the exit's own hold");
    assert_eq!(rig.left(budget), BUDGET);
}

in_parts!(
    /// The bound of a step, and that it holds: a step frees at most the tables
    /// it may and three, gives the budget each frame as it is freed, and the
    /// domain's slot is free only at the end.
    a_domain_with_many_tables_is_freed_in_steps_by_a_thread_of_its_own,
    many_tables_walk
);

/// A boss whose budget is split for a child: the boss, the child's budget's
/// slot in the boss's table, and the budget.
fn boss(rig: &mut Rig) -> (usize, ObjectId, u64, ObjectId) {
    let top = rig.budget(BUDGET);
    let boss = rig.spawn(&[], top);
    let slot = rig.ok(boss, call::SPLIT, [B, 300, 0, 0])[1];
    let sub = rig.object_in(boss, slot).expect("a budget");
    (boss, top, slot, sub)
}

fn half_freed_walk(part: Part) {
    let mut rig = Rig::new(4096);
    let (boss, top, slot, sub) = boss(&mut rig);
    let left = rig.left(top);
    rig.scheduler.global().table_step = STEP;
    let p = wide(&mut rig, sub, &[]);
    let d = rig.domain(p);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    let u = rig.undertaker().expect("a thread to free it");
    assert_eq!(rig.step(u), Outcome::Blocked);
    assert!(ending(&rig, d));
    // Its core has put it back on its queue; the budget goes meanwhile.
    rig.paused = true;
    assert_eq!(rig.call(boss, call::DESTROY, [slot, 0, 0, 0]), Outcome::Blocked);
    let mut steps = 0;
    while tables(&rig, d) > 0 {
        assert_eq!(rig.step(boss), Outcome::Blocked);
        steps += 1;
        rig.check_part(steps, part);
        assert!(steps < 100_000);
    }
    // Else one of the four parts would check nothing on the way.
    assert!(steps >= 16, "{steps} steps");
    // The thread made to free the domain is held by its core (the harness
    // took it from the queue), so the slot is not freed under it: the
    // `DESTROY` waits, and that thread takes the last step and ends.
    assert_eq!(rig.step(boss), Outcome::Blocked);
    assert!(ending(&rig, d));
    assert_eq!(rig.step(u), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_none());
    // Its pass had come by the domain before that: it may say once more that it
    // waits, and looks again.
    let mut outcome = rig.finish_work(boss);
    if outcome == Outcome::Blocked {
        outcome = rig.finish_work(boss);
    }
    assert_eq!(outcome, Outcome::Reply([0, 0, 0]));
    assert!(!rig.exists(sub));
    assert_eq!(rig.left(top), left + 300);
    rig.check();
}

in_parts!(
    a_destroy_takes_the_steps_of_a_domain_half_freed,
    half_freed_walk
);

/// A program that destroys the budget it runs on ends, and the thread that
/// frees its domain finishes the `DESTROY` it began.
#[test]
fn a_destroy_of_ones_own_budget_is_finished_by_the_thread_that_frees_the_domain() {
    let mut rig = Rig::new(4096);
    let (_, top, _, sub) = boss(&mut rig);
    let left = rig.left(top);
    rig.scheduler.global().table_step = STEP;
    let p = wide(&mut rig, sub, &[(sub, rights::DESTROY)]);
    let d = rig.domain(p);
    assert_eq!(rig.call(p, call::DESTROY, [0, 0, 0, 0]), Outcome::Ended);
    assert!(ending(&rig, d));
    assert!(rig.exists(sub), "it pays for the domain still");
    let u = rig.undertaker().expect("a thread to free it");
    assert_eq!(rig.finish_work(u), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_none());
    assert!(!rig.exists(sub), "the budget went when its domain had");
    assert_eq!(rig.left(top), left + 300);
    rig.check();
}

/// A program destroys the budget above the one it runs on, and ends; its
/// domain, still being freed, is what that `DESTROY` waits for. Another program
/// destroys the smaller budget meanwhile, and so takes the domain's last step:
/// then it finishes the larger `DESTROY` too, which nobody else would.
#[test]
fn a_destroy_of_a_smaller_budget_finishes_the_larger_one_its_domain_held_up() {
    let mut rig = Rig::new(4096);
    let (boss, top, slot, outer) = boss(&mut rig);
    let left = rig.left(top);
    let inner_slot = rig.ok(boss, call::SPLIT, [slot, 200, 0, 0])[1];
    let inner = rig.object_in(boss, inner_slot).expect("a budget");
    rig.scheduler.global().table_step = STEP;
    let p = wide(&mut rig, inner, &[(outer, rights::DESTROY)]);
    let d = rig.domain(p);
    assert_eq!(rig.call(p, call::DESTROY, [0, 0, 0, 0]), Outcome::Ended);
    assert!(ending(&rig, d));
    assert!(rig.exists(outer) && rig.exists(inner), "they wait for the domain");
    // No core has taken the thread made to free it from the queue.
    assert_eq!(rig.call(boss, call::DESTROY, [inner_slot, 0, 0, 0]), Outcome::Reply([0, 0, 0]));
    assert!(rig.scheduler.global().domains[d].is_none());
    assert!(!rig.exists(inner));
    assert!(!rig.exists(outer), "the larger one is finished too");
    assert_eq!(rig.left(top), left + 300);
    rig.check();
}

#[test]
fn the_end_of_the_run_frees_a_domain_half_freed_in_one_go() {
    let mut rig = Rig::new(4096);
    let budget = rig.budget(BUDGET);
    rig.scheduler.global().table_step = STEP;
    let p = wide(&mut rig, budget, &[]);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    let u = rig.undertaker().expect("a thread to free it");
    assert_eq!(rig.step(u), Outcome::Blocked);
    rig.scheduler.end_all(format_args!("stopped"));
    assert!(rig.scheduler.global().domains.iter().all(Option::is_none));
    assert!(!rig.alive(u));
    assert_eq!(rig.left(budget), BUDGET);
    rig.check();
    rig.scheduler.clear();
    assert_eq!(rig.world.free_count(), rig.before);
}

/// A domain that never had a thread, ended while every thread slot is taken,
/// waits for one: the next thread to end leaves it a slot.
#[test]
fn a_domain_with_no_thread_and_no_free_slot_is_freed_once_a_thread_ends() {
    let mut rig = Rig::new(4096);
    let budget = rig.budget(BUDGET * 4);
    rig.scheduler.global().table_step = STEP;
    let p = rig.spawn(&[], budget);
    let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
    let child = rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1];
    for k in 0..MAPPINGS {
        let at = USER_BASE as u64 + (k + 2) * GIB;
        rig.ok(p, call::MAP_INTO, [child, memory, at, abi::access::READ_ONLY]);
    }
    // Every thread slot: programs that make threads until there are none.
    let mut makers = vec![p];
    let mut last = None;
    'full: loop {
        let maker = *makers.last().expect("one at least");
        for _ in 0..20 {
            match rig.call(maker, call::THREAD_CREATE, [B, NO_SLOT, 0, 0]) {
                Outcome::Reply([0, slot, _]) => last = Some((maker, slot)),
                _ => break 'full,
            }
        }
        match rig.try_spawn(&[], budget) {
            Ok(next) => makers.push(next),
            Err(_) => break,
        }
    }
    assert!((0..MAX_THREADS).all(|t| rig.alive(t)), "every slot is taken");
    let d = {
        let global = rig.scheduler.global();
        let found = global.domains.iter().position(|domain| {
            domain.as_ref().is_some_and(|domain| domain.object.is_some())
        });
        found.expect("the child")
    };
    rig.ok(p, call::DOMAIN_END, [child, 0, 0, 0]);
    assert!(ending(&rig, d));
    assert!(rig.undertaker().is_none(), "no slot for a thread to free it");
    // A thread that was never started is stopped: its slot is free.
    let (maker, slot) = last.expect("a thread was made");
    rig.ok(maker, call::THREAD_STOP, [slot, 0, 0, 0]);
    let u = rig.undertaker().expect("a slot is free now");
    assert_eq!(rig.finish_work(u), Outcome::Ended);
    assert!(rig.scheduler.global().domains[d].is_none());
    rig.check();
}
