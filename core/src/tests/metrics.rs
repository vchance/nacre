//! The counter layer (`metrics`): what is counted for threads, domains and
//! calls, summed over cores, and reset when a slot is used again.

use super::harness::{Outcome, Rig};
use crate::cap::rights;
use crate::metrics::{CALLS, CoreMetrics, FAKE_CORES as CORES, UNKNOWN_CALL, bucket};
use crate::scheduler::{call, status};

const BUDGET: usize = 300;

/// One process with an endpoint it can send to and receive from.
fn one() -> (Rig, usize) {
    let mut rig = Rig::new(4096);
    let endpoint = rig.endpoint();
    let budget = rig.budget(BUDGET);
    let p = rig.spawn(&[(endpoint, rights::SEND | rights::RECEIVE)], budget);
    (rig, p)
}

#[test]
fn system_calls_are_counted_by_number() {
    let (mut rig, p) = one();
    for _ in 0..3 {
        assert!(matches!(rig.call(p, call::CLOCK, [0; 4]), Outcome::Reply(_)));
    }
    assert!(matches!(rig.call(p, call::VERSION, [0; 4]), Outcome::Reply(_)));
    let metrics = rig.scheduler.metrics();
    assert_eq!(metrics.thread_syscalls(p, call::CLOCK), 3);
    assert_eq!(metrics.thread_syscalls(p, call::VERSION), 1);
    assert_eq!(metrics.thread_syscalls(p, call::WRITE), 0);
    let totals = metrics.thread(p);
    assert_eq!(totals.syscalls, 4);
    // The domain has the sum of its threads'.
    assert_eq!(metrics.domain(rig.domain(p)).syscalls, 4);
}

#[test]
fn a_number_that_is_not_a_call_is_counted_as_unknown() {
    let (mut rig, p) = one();
    for number in [45, 46, 99, call::RETIRED[0], u64::MAX] {
        assert_eq!(
            rig.call(p, number, [0; 4]),
            Outcome::Reply([status::INVALID, 0, 0])
        );
    }
    let metrics = rig.scheduler.metrics();
    // The retired number 2 is below the last call, so it has its own bucket;
    // the others share the last.
    assert_eq!(metrics.thread_syscalls(p, call::RETIRED[0]), 1);
    assert_eq!(metrics.thread_syscalls(p, u64::MAX), 4);
    assert_eq!(metrics.thread_syscalls(p, 99), 4);
    assert_eq!(metrics.thread(p).syscalls, 5);
    assert_eq!(bucket(call::DOMAIN_CEILING), call::DOMAIN_CEILING as usize);
    assert_eq!(bucket(call::DOMAIN_CEILING + 1), UNKNOWN_CALL);
    // `DOMAIN_NOTIFY` and `CONSOLE_WRITE` are past the region calls and have
    // buckets of their own.
    assert_eq!(bucket(call::DOMAIN_NOTIFY), UNKNOWN_CALL - 2);
    assert_eq!(bucket(call::CONSOLE_WRITE), UNKNOWN_CALL - 1);
    assert_ne!(bucket(call::DOMAIN_NOTIFY), bucket(call::REGION_UNMAP));
    assert!(UNKNOWN_CALL < CALLS);
}

#[test]
fn ipc_calls_are_counted_as_sent_and_received() {
    let (mut rig, p) = one();
    // A send with no receiver and no wait, and a receive with nothing to take
    // and no wait: both made, whatever they answer.
    rig.call8(p, call::SEND, [0, 1, crate::scheduler::NONE, 0, 0, 0, 0, 0]);
    rig.call8(p, call::RECEIVE, [0, 0, crate::scheduler::NONE, 0, 0, 0, 0, 0]);
    rig.call(p, call::CLOCK, [0; 4]);
    let totals = rig.scheduler.metrics().thread(p);
    assert_eq!((totals.ipc_sent, totals.ipc_received), (1, 1));
    assert_eq!(totals.syscalls, 3);
    let domain = rig.scheduler.metrics().domain(rig.domain(p));
    assert_eq!((domain.ipc_sent, domain.ipc_received), (1, 1));
}

#[test]
fn a_fault_is_counted() {
    let (mut rig, p) = one();
    let domain = rig.domain(p);
    assert_eq!(rig.fault(p), Outcome::Ended);
    let metrics = rig.scheduler.metrics();
    assert_eq!(metrics.thread(p).faults, 1);
    assert_eq!(metrics.domain(domain).faults, 1);
}

#[test]
fn counts_from_several_cores_are_summed_and_a_move_is_a_migration() {
    let (mut rig, p) = one();
    for core in [0, 1, 1, 2, 0] {
        rig.core = core;
        rig.call(p, call::CLOCK, [0; 4]);
    }
    let totals = rig.scheduler.metrics().thread(p);
    assert_eq!(totals.syscalls, 5);
    // It started on core 0 (where it was placed), went to 1, 2 and back.
    assert_eq!(totals.migrations, 3);
    // Each core counted its own calls, in a slot of its own.
    let metrics = rig.scheduler.metrics();
    let id = rig.scheduler.id(p);
    metrics.ran(1, id, rig.domain(p));
    assert_eq!(cores_of(metrics, rig.domain(p)), 0b10);
    metrics.ran(3, id, rig.domain(p));
    assert_eq!(cores_of(metrics, rig.domain(p)), 0b1010);
    assert_eq!(metrics.thread(p).runs, 2);
}

#[test]
fn cpu_time_accumulates_across_switches_on_the_fake_clock() {
    let (mut rig, p) = one();
    let id = rig.scheduler.id(p);
    let domain = rig.domain(p);
    // What the run loop does: charge the time since the thread was taken up
    // (or last charged) at each trap and when it is let go, on whichever core
    // runs it.
    let mut since = rig.world.now();
    for (core, ns) in [(0, 1_000), (0, 2_500), (1, 4_000), (0, 500)] {
        rig.advance(ns);
        let now = rig.world.now();
        rig.scheduler.metrics().cpu(core, id, domain, now - since);
        // Time the thread does not run is not charged to it.
        rig.advance(7_000);
        since = rig.world.now();
    }
    let metrics = rig.scheduler.metrics();
    assert_eq!(metrics.thread(p).cpu_ns, 8_000);
    assert_eq!(metrics.domain(domain).cpu_ns, 8_000);
}

#[test]
fn a_slot_used_again_starts_at_zero() {
    let (mut rig, p) = one();
    let domain = rig.domain(p);
    let old = rig.scheduler.id(p);
    rig.core = 1;
    rig.call(p, call::CLOCK, [0; 4]);
    rig.scheduler.metrics().cpu(1, old, domain, 123);
    rig.scheduler.metrics().ran(1, old, domain);
    assert_eq!(rig.scheduler.metrics().thread(p).cpu_ns, 123);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    // The new thread in the slot inherits nothing, on any core.
    let budget = rig.budget(BUDGET);
    let q = rig.spawn(&[], budget);
    assert_eq!(q, p);
    let metrics = rig.scheduler.metrics();
    assert_eq!(metrics.thread(q), Default::default());
    assert_eq!(metrics.domain(rig.domain(q)), Default::default());
    assert_eq!(cores_of(metrics, rig.domain(q)), 0);
    // A late charge for the old thread is dropped once the new one has counted
    // on that core, and the new one's counts stay.
    rig.core = 1;
    rig.call(q, call::CLOCK, [0; 4]);
    let metrics = rig.scheduler.metrics();
    metrics.cpu(1, old, domain, 999);
    assert_eq!(metrics.thread(q).cpu_ns, 0);
    assert_eq!(metrics.thread(q).syscalls, 1);
    metrics.cpu(1, rig.scheduler.id(q), rig.domain(q), 5);
    assert_eq!(metrics.thread(q).cpu_ns, 5);
}

#[test]
fn the_exit_line_says_how_the_domain_ran() {
    let (mut rig, p) = one();
    let (id, domain) = (rig.scheduler.id(p), rig.domain(p));
    let metrics = rig.scheduler.metrics();
    metrics.ran(2, id, domain);
    metrics.cpu(2, id, domain, 12_345_678);
    metrics.preempted(2, id, domain);
    metrics.preempted(2, id, domain);
    assert_eq!(rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
    assert_eq!(
        rig.world.log(),
        ["fake exited, preempted 2 times, used 12.345 ms CPU, ran on cores 2"]
    );
}

#[test]
fn the_fast_and_slow_path_counts_are_kept() {
    let (mut rig, p) = one();
    let slow = rig.scheduler.slow_calls();
    // A call that is not on the IPC path takes the global lock.
    rig.call(p, call::DELETE, [0; 4]);
    assert_eq!(rig.scheduler.slow_calls(), slow + 1);
    assert_eq!(rig.scheduler.fast_calls(), 0);
    assert_eq!(rig.scheduler.fast_replies(), 0);
    // A call that stays off it does not.
    rig.call(p, call::CLOCK, [0; 4]);
    assert_eq!(rig.scheduler.slow_calls(), slow + 1);
}

#[test]
fn a_core_counts_its_own_idle_time_interrupts_kicks_and_shootdowns() {
    let cores = CoreMetrics::leaked(8);
    cores.idle(0, 100);
    cores.idle(0, 50);
    cores.idle(1, 7);
    cores.interrupt(1);
    cores.kick(0);
    cores.kick(0);
    cores.shootdown_sent(2);
    cores.shootdown_received(1);
    assert_eq!(cores.core(0).idle_ns, 150);
    assert_eq!(cores.core(1).idle_ns, 7);
    let total = cores.total();
    assert_eq!(
        (total.idle_ns, total.interrupts, total.kicks),
        (157, 1, 2)
    );
    assert_eq!((total.shootdowns_sent, total.shootdowns_received), (1, 1));
    assert_eq!(cores.core(CORES - 1), Default::default());
}

/// The cores `domain` has run on, a bit for each.
fn cores_of(metrics: &crate::metrics::Metrics, domain: usize) -> u64 {
    metrics.domain_cores(domain).fold(0, |mask, core| mask | 1 << core)
}
