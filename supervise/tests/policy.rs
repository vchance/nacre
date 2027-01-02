use nacre_supervise::*;
use proptest::prelude::*;

fn specs(deps: [u32; 4], max: [u32; 4]) -> [Spec; 4] {
    core::array::from_fn(|i| Spec { max_instance: max[i], depends_on: deps[i] })
}

fn chain() -> Supervisor<3> {
    // 1 depends on 0, 2 depends on 1.
    Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 1 },
        Spec { max_instance: 100, depends_on: 2 },
    ])
    .unwrap()
}

#[test]
fn backoff_values() {
    assert_eq!(backoff_ns(0), 0);
    assert_eq!(backoff_ns(1), 100 * MS);
    assert_eq!(backoff_ns(2), 200 * MS);
    assert_eq!(backoff_ns(8), 10_000 * MS);
    assert_eq!(backoff_ns(u32::MAX), BACKOFF_MAX_NS);
}

#[test]
fn first_restart_is_immediate_then_backs_off() {
    let mut s = chain();
    let p = s.died(2, 1000);
    assert_eq!(p[2], Action::Restart { instance: 1, not_before_ns: 1000, counted: true });
    s.started(2);
    let p = s.died(2, 1001);
    assert_eq!(p[2], Action::Restart { instance: 2, not_before_ns: 1001 + 100 * MS, counted: true });
}

#[test]
fn sixth_death_in_window_gives_up() {
    let mut s = chain();
    for k in 0..5 {
        let p = s.died(2, k);
        assert!(matches!(p[2], Action::Restart { .. }));
        s.started(2);
    }
    assert_eq!(s.died(2, 5)[2], Action::GiveUp(GiveUpReason::Limit));
    assert_eq!(s.state(2), Some(State::GivenUp));
    // Nothing after.
    assert_eq!(s.died(2, 6), [Action::None; 3]);
}

#[test]
fn window_slides() {
    let mut s = chain();
    for k in 0..5 {
        s.died(2, k);
        s.started(2);
    }
    // Exactly one window after the first restart it no longer counts.
    let p = s.died(2, WINDOW_NS);
    assert!(matches!(p[2], Action::Restart { .. }));
}

#[test]
fn healthy_resets_backoff_not_window() {
    let mut s = chain();
    s.died(2, 0);
    s.started(2);
    s.died(2, 1);
    s.started(2);
    s.ready(2, 2);
    let p = s.died(2, 2 + HEALTHY_NS);
    assert!(matches!(p[2], Action::Restart { not_before_ns, .. } if not_before_ns == 2 + HEALTHY_NS));
    s.started(2);
    // Window still holds 3 restarts.
    s.died(2, 3 + HEALTHY_NS);
    s.started(2);
    s.died(2, 4 + HEALTHY_NS);
    s.started(2);
    assert_eq!(s.died(2, 5 + HEALTHY_NS)[2], Action::GiveUp(GiveUpReason::Limit));
}

#[test]
fn not_healthy_if_up_less_than_60s() {
    let mut s = chain();
    s.died(2, 0);
    s.started(2);
    s.ready(2, 1);
    let p = s.died(2, 1 + HEALTHY_NS - 1);
    assert!(matches!(p[2], Action::Restart { not_before_ns, .. } if not_before_ns > 1 + HEALTHY_NS - 1));
}

#[test]
fn cascade_restarts_dependants_uncounted() {
    let mut s = chain();
    let p = s.died(0, 50);
    assert_eq!(p[0], Action::Restart { instance: 1, not_before_ns: 50, counted: true });
    assert_eq!(p[1], Action::Restart { instance: 1, not_before_ns: 50, counted: false });
    assert_eq!(p[2], Action::Restart { instance: 1, not_before_ns: 50, counted: false });
    for i in 0..3 {
        s.started(i);
    }
    // A dependant cascaded many times never gives up from cascades alone,
    // and its own backoff is untouched.
    for k in 1..50u64 {
        let p = s.died(0, 100 + k * WINDOW_NS);
        assert!(matches!(p[2], Action::Restart { counted: false, .. }));
        for i in 0..3 {
            s.started(i);
        }
    }
    let p = s.died(2, 10 * WINDOW_NS * 100);
    assert!(matches!(p[2], Action::Restart { not_before_ns, counted: true, .. } if not_before_ns == 10 * WINDOW_NS * 100));
}

#[test]
fn dependency_does_not_restart_dependee() {
    let mut s = chain();
    let p = s.died(2, 0);
    assert_eq!(p[0], Action::None);
    assert_eq!(p[1], Action::None);
}

#[test]
fn backing_off_dependant_not_replanned() {
    let mut s = chain();
    s.died(1, 0); // 1 and 2 pending
    let p = s.died(0, 1);
    assert_eq!(p[1], Action::None);
    assert_eq!(p[2], Action::None);
}

#[test]
fn giving_up_cascades_to_dependants() {
    let mut s = chain();
    for k in 0..5 {
        s.died(0, k);
        for i in 0..3 {
            s.started(i);
        }
    }
    let p = s.died(0, 5);
    assert_eq!(p[0], Action::GiveUp(GiveUpReason::Limit));
    assert_eq!(p[1], Action::GiveUp(GiveUpReason::Dependency));
    assert_eq!(p[2], Action::GiveUp(GiveUpReason::Dependency));
}

#[test]
fn instance_width_exhausts() {
    let mut s = Supervisor::new([Spec { max_instance: 2, depends_on: 0 }]).unwrap();
    assert!(matches!(s.died(0, 0)[0], Action::Restart { instance: 1, .. }));
    s.started(0);
    assert!(matches!(s.died(0, WINDOW_NS * 2)[0], Action::Restart { instance: 2, .. }));
    s.started(0);
    assert_eq!(s.died(0, WINDOW_NS * 4)[0], Action::GiveUp(GiveUpReason::InstanceSpace));
}

#[test]
fn widths_match_r1() {
    assert_eq!(FILES_MAX_INSTANCE, 0xF_FFFF);
    assert_eq!(NET_MAX_INSTANCE, 0x7_FFFF);
}

#[test]
fn unknown_ids_are_ignored() {
    let mut s = chain();
    assert_eq!(s.died(9, 0), [Action::None; 3]);
    s.started(9);
    s.ready(9, 0);
    assert_eq!(s.state(9), None);
    assert!(Supervisor::<33>::new([Spec { max_instance: 1, depends_on: 0 }; 33]).is_none());
}

#[derive(Clone, Debug)]
enum Ev {
    Die(usize),
    Start(usize),
    Ready(usize),
}

fn ev() -> impl Strategy<Value = (u64, Ev)> {
    let dt = prop_oneof![
        Just(0u64),
        0u64..(2 * MS),
        0u64..(30_000 * MS),
        0u64..(2 * WINDOW_NS),
        Just(u64::MAX / 4)
    ];
    let e = prop_oneof![
        (0usize..4).prop_map(Ev::Die),
        (0usize..4).prop_map(Ev::Start),
        (0usize..4).prop_map(Ev::Ready),
    ];
    (dt, e)
}

fn deps() -> impl Strategy<Value = [u32; 4]> {
    proptest::array::uniform4(0u32..16)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn invariants(d in deps(), max in proptest::array::uniform4(1u32..8), evs in proptest::collection::vec(ev(), 0..200)) {
        let sp = specs(d, max);
        let mut s = Supervisor::new(sp).unwrap();
        let mut now = 0u64;
        // Reference: own restart times and levels per service.
        let mut own: [Vec<u64>; 4] = Default::default();
        let mut level = [0u32; 4];
        let mut ready_at: [Option<u64>; 4] = [None; 4];
        let mut last_inst = [0u32; 4];
        let mut given = [false; 4];
        for (dt, e) in evs {
            now = now.saturating_add(dt);
            match e {
                Ev::Start(i) => { let was = s.state(i); s.started(i); if matches!(was, Some(State::BackingOff{..})) { ready_at[i] = None; } }
                Ev::Ready(i) => {
                    let was = s.state(i);
                    s.ready(i, now);
                    if matches!(was, Some(State::Running{ ready_at_ns: None, .. })) { ready_at[i] = Some(now); }
                }
                Ev::Die(i) => {
                    let before = s.state(i).unwrap();
                    let plan = s.died(i, now);
                    if !matches!(before, State::Running{..}) {
                        prop_assert!(plan.iter().all(|a| *a == Action::None));
                        continue;
                    }
                    // Reference level.
                    if let Some(r) = ready_at[i] { if now.saturating_sub(r) >= HEALTHY_NS { level[i] = 0; } }
                    for (j, a) in plan.iter().enumerate() {
                        match *a {
                            Action::None => {}
                            Action::Restart { instance, not_before_ns, counted } => {
                                prop_assert!(!given[j]);
                                // Monotonic, within width, never repeated.
                                prop_assert!(instance > last_inst[j]);
                                prop_assert!(instance <= sp[j].max_instance);
                                last_inst[j] = instance;
                                if counted {
                                    prop_assert_eq!(j, i);
                                    // Never faster than the backoff.
                                    prop_assert!(not_before_ns >= now);
                                    prop_assert_eq!(not_before_ns, now.saturating_add(backoff_ns(level[j])));
                                    level[j] += 1;
                                    own[j].push(now);
                                    // Limit: any 6 consecutive counted restarts span a full window.
                                    let n = own[j].len();
                                    if n > MAX_RESTARTS {
                                        prop_assert!(own[j][n - 1].saturating_sub(own[j][n - 1 - MAX_RESTARTS]) >= WINDOW_NS);
                                    }
                                } else {
                                    // Dependency rule: only a transitive dependant of i, at once, no count.
                                    prop_assert!(j != i);
                                    prop_assert_eq!(not_before_ns, now);
                                }
                                ready_at[j] = None;
                            }
                            Action::GiveUp(_) => { given[j] = true; }
                            // Covered by `rewire_invariants`.
                            Action::Rewire { .. } => {}
                        }
                    }
                    // A cascade only touches dependants of i.
                    let mut set = 1u32 << i;
                    loop {
                        let mut g = set;
                        for (k, sk) in sp.iter().enumerate() { if sk.depends_on & set != 0 { g |= 1 << k; } }
                        if g == set { break; }
                        set = g;
                    }
                    for (j, a) in plan.iter().enumerate() {
                        if *a != Action::None { prop_assert!(set & (1 << j) != 0); }
                    }
                }
            }
            // Given up is final.
            for (j, g) in given.iter().enumerate() {
                if *g { prop_assert_eq!(s.state(j), Some(State::GivenUp)); }
            }
        }
    }

    #[test]
    fn deterministic(d in deps(), evs in proptest::collection::vec(ev(), 0..100)) {
        let sp = specs(d, [FILES_MAX_INSTANCE, NET_MAX_INSTANCE, 3, 3]);
        let run = || {
            let mut s = Supervisor::new(sp).unwrap();
            let mut now = 0u64;
            let mut out = Vec::new();
            for (dt, e) in &evs {
                now = now.saturating_add(*dt);
                match e {
                    Ev::Die(i) => out.push(s.died(*i, now)),
                    Ev::Start(i) => s.started(*i),
                    Ev::Ready(i) => s.ready(*i, now),
                }
            }
            out
        };
        prop_assert_eq!(run(), run());
    }

    /// No overflow or panic at the edges of time and ids.
    #[test]
    fn no_panics(t in proptest::collection::vec(prop_oneof![Just(0u64), Just(u64::MAX), any::<u64>()], 1..40), ids in proptest::collection::vec(0usize..8, 40)) {
        let mut s = Supervisor::new(specs([2, 4, 0, 1], [u32::MAX, 5, 0, 7])).unwrap();
        for (k, now) in t.iter().enumerate() {
            let id = ids[k];
            let _ = s.died(id, *now);
            s.started(id);
            s.ready(id, *now);
        }
    }
}

#[test]
fn takes_over_at_a_later_instance() {
    let spec = Spec { max_instance: 100, depends_on: 0 };
    let mut s = Supervisor::new_at([spec], 1).unwrap();
    assert_eq!(s.state(0), Some(State::Running { instance: 1, ready_at_ns: None }));
    // The first death restarts at once, as instance 2: never a number used.
    let p = s.died(0, 5);
    assert_eq!(p[0], Action::Restart { instance: 2, not_before_ns: 5, counted: true });
    // A first instance past the width, or the reserved top number, is refused.
    assert!(Supervisor::new_at([Spec { max_instance: 3, depends_on: 0 }], 4).is_none());
    assert!(Supervisor::new_at([Spec { max_instance: u32::MAX, depends_on: 0 }], u32::MAX).is_none());
}

#[test]
fn kill_schedule_is_deterministic_and_bounded() {
    for seed in [0u64, 1, 0xdead_beef, u64::MAX] {
        for n in 0..64 {
            let g = kills::gap(seed, n, 40);
            assert!((1..=40).contains(&g), "{seed} {n} {g}");
            assert_eq!(g, kills::gap(seed, n, 40));
            assert!(kills::skew_us(seed, n) < 5000);
        }
    }
    assert_eq!(kills::gap(7, 0, 0), 1);
    // Different seeds draw different schedules.
    let a: Vec<u64> = (0..16).map(|n| kills::gap(1, n, 1000)).collect();
    let b: Vec<u64> = (0..16).map(|n| kills::gap(2, n, 1000)).collect();
    assert_ne!(a, b);
}

#[test]
fn options_text() {
    use kills::{parse_options, Options};
    assert_eq!(parse_options(b""), Ok(None));
    assert_eq!(parse_options(b"trusted-dma=00:10.0\n"), Ok(None));
    assert_eq!(
        parse_options(b"# a comment kill-seed=1\nkill-seed=42 service-kills=5\n"),
        Ok(Some(Options { seed: 42, kills: 5, stale: false, driver: false, giveup: false }))
    );
    assert_eq!(
        parse_options(b"trusted-dma=00:10.0 kill-seed=7\r\nrestart-test=stale"),
        Ok(Some(Options { seed: 7, kills: 3, stale: true, driver: false, giveup: false }))
    );
    // Not numbers, too many, or a seed past 32 bits: an error that says so, never a guess.
    assert_eq!(
        parse_options(b"kill-seed=9 kill-target=driver restart-test=stale"),
        Ok(Some(Options { seed: 9, kills: 3, stale: true, driver: true, giveup: false }))
    );
    assert_eq!(
        parse_options(b"kill-seed=9 kill-target=giveup"),
        Ok(Some(Options { seed: 9, kills: 3, stale: false, driver: true, giveup: true }))
    );
    assert!(parse_options(b"kill-seed=9 kill-target=net").is_err());
    assert!(parse_options(b"kill-seed=x").is_err());
    assert!(parse_options(b"kill-seed=").is_err());
    assert!(parse_options(b"kill-seed=1 service-kills=6").is_err());
    assert!(parse_options(b"kill-seed=99999999999999999999").is_err());
    assert!(parse_options(b"kill-seed=4294967296").is_err());
    assert_eq!(parse_options(b"kill-seed=4294967295").map(|o| o.map(|o| o.seed)), Ok(Some(u32::MAX as u64)));
}

#[test]
fn kill_delay_is_bounded_and_varies() {
    let all: Vec<u64> = (0..32).map(|n| kills::delay_us(9, n)).collect();
    assert!(all.iter().all(|&d| d < 12_000));
    assert!(all.iter().any(|&d| d != all[0]));
}

#[test]
fn the_storage_pair_starts_at_its_own_instances_and_a_driver_death_cascades() {
    use nacre_supervise::Latch;
    // Service 0 is the driver (boot instance 0), service 1 `files` (instance 1
    // is its second start), which depends on the driver.
    let specs = [
        Spec { max_instance: 1000, depends_on: 0 },
        Spec { max_instance: FILES_MAX_INSTANCE, depends_on: 1 },
    ];
    assert!(Supervisor::<2>::new_firsts(specs, [0, FILES_MAX_INSTANCE + 1]).is_none());
    let mut policy = Supervisor::<2>::new_firsts(specs, [0, 1]).unwrap();
    assert_eq!(policy.state(0), Some(State::Running { instance: 0, ready_at_ns: None }));
    assert_eq!(policy.state(1), Some(State::Running { instance: 1, ready_at_ns: None }));
    let plan = policy.died(0, 5_000);
    assert_eq!(plan[0], Action::Restart { instance: 1, not_before_ns: 5_000, counted: true });
    assert_eq!(plan[1], Action::Restart { instance: 2, not_before_ns: 5_000, counted: false });
    // `files` dying alone does not touch the driver.
    policy.started(0);
    policy.started(1);
    let plan = policy.died(1, 9_000);
    assert_eq!(plan[0], Action::None);
    assert!(matches!(plan[1], Action::Restart { instance: 3, counted: true, .. }));
    // A driver that is given up takes `files` with it.
    let mut policy = Supervisor::<2>::new_firsts(specs, [0, 1]).unwrap();
    let mut now = 1_000;
    let mut last = [Action::None; 2];
    for _ in 0..6 {
        last = policy.died(0, now);
        policy.started(0);
        policy.started(1);
        now += 1_000;
    }
    assert_eq!(last[0], Action::GiveUp(nacre_supervise::GiveUpReason::Limit));
    assert_eq!(last[1], Action::GiveUp(nacre_supervise::GiveUpReason::Dependency));
    // The write gate's latch only moves one way.
    let mut latch = Latch::new();
    assert!(!latch.is_set());
    latch.observe(false);
    assert!(!latch.is_set());
    latch.observe(true);
    latch.observe(false);
    assert!(latch.is_set());
}

#[test]
fn the_write_right_goes_with_the_latch_whatever_set_it() {
    use nacre_supervise::Latch;
    // Answered, takes writes: the right the first range had is kept, and none
    // is made where there was none.
    let mut latch = Latch::new();
    latch.observe_report(Some(false));
    assert!(latch.write_right(true));
    assert!(!latch.write_right(false));
    // No answer, or a refusal: no later range has it, whatever answers later.
    for report in [None, Some(true)] {
        let mut latch = Latch::new();
        latch.observe_report(report);
        assert!(!latch.write_right(true), "{report:?}");
        latch.observe_report(Some(false));
        assert!(!latch.write_right(true), "{report:?}");
    }
}

#[test]
fn a_missing_report_sets_the_latch_and_unreleased_badges_are_retried() {
    use nacre_supervise::{Latch, Pending};
    let mut latch = Latch::new();
    latch.observe_report(Some(false));
    assert!(!latch.is_set());
    latch.observe_report(None);
    assert!(latch.is_set());
    latch.observe_report(Some(false));
    assert!(latch.is_set());

    // Several badges whose release timed out (a driver with queued calls from
    // the dead clients): each is tried again before every start, and only the
    // ones that now succeed are let go.
    let mut pending = Pending::new();
    for badge in [10, 11, 12, 11] {
        pending.push(badge);
    }
    assert_eq!(pending.len(), 3);
    assert_eq!(pending.retry(|b| Some(b == 11)), 2);
    let mut seen = [0u64; 4];
    let mut n = 0;
    assert_eq!(pending.retry(|b| { seen[n] = b; n += 1; Some(false) }), 2);
    assert_eq!(&seen[..n], &[10, 12]);
    // No answer: nothing more is asked, and what was not asked is kept.
    pending.push(13);
    let mut asked = 0;
    assert_eq!(pending.retry(|b| { asked += 1; if b == 10 { Some(true) } else { None } }), 2);
    assert_eq!(asked, 2);
    assert_eq!(pending.retry(|_| Some(true)), 0);
    assert!(pending.is_empty());
    for badge in 0..20 {
        pending.push(badge);
    }
    assert_eq!(pending.len(), Pending::MOST);
    pending.clear();
    assert!(pending.is_empty());
}

// ---- Rewire ----

/// 0: driver. 1: depends on 0 (the rewired dependant). 2: depends on 1.
fn rewired_chain() -> Supervisor<3> {
    let mut s = chain();
    s.set_rewirable(1, 0);
    s
}

#[test]
fn rewirable_dependant_is_rewired_not_restarted() {
    let mut s = rewired_chain();
    let p = s.died(0, 1000);
    assert_eq!(p[0], Action::Restart { instance: 1, not_before_ns: 1000, counted: true });
    assert_eq!(p[1], Action::Rewire { dependency: 0 });
    // Its dependant keeps running too, untouched.
    assert_eq!(p[2], Action::None);
    assert_eq!(s.state(1), Some(State::Running { instance: 0, ready_at_ns: None }));
    assert_eq!(s.state(2), Some(State::Running { instance: 0, ready_at_ns: None }));
}

#[test]
fn default_edges_still_cascade() {
    let mut s = chain();
    let p = s.died(0, 1000);
    assert_eq!(p[1], Action::Restart { instance: 1, not_before_ns: 1000, counted: false });
    assert_eq!(p[2], Action::Restart { instance: 1, not_before_ns: 1000, counted: false });
}

#[test]
fn rewire_is_only_for_declared_edges() {
    let mut s = chain();
    // 2 does not depend on 0, and nothing depends on itself.
    s.set_rewirable(2, 0);
    s.set_rewirable(1, 1);
    s.set_rewirable(9, 0);
    let p = s.died(0, 1000);
    assert!(matches!(p[1], Action::Restart { counted: false, .. }));
    assert!(matches!(p[2], Action::Restart { counted: false, .. }));
}

#[test]
fn rewires_do_not_count_against_the_dependant() {
    let mut s = rewired_chain();
    for k in 0..4u64 {
        let p = s.died(0, k * 10 * MS);
        assert_eq!(p[1], Action::Rewire { dependency: 0 });
        s.started(0);
        s.ready(0, k * 10 * MS);
    }
    // The dependant's own death still has its whole allowance and no backoff.
    let p = s.died(1, 500 * MS);
    assert_eq!(p[1], Action::Restart { instance: 1, not_before_ns: 500 * MS, counted: true });
}

#[test]
fn a_dependant_not_running_is_not_rewired() {
    let mut s = rewired_chain();
    s.died(1, 0);
    // 1 (and 2 with it) is backing off: nothing to rewire.
    let p = s.died(0, 1);
    assert!(matches!(p[0], Action::Restart { .. }));
    assert_eq!(p[1], Action::None);
    assert_eq!(p[2], Action::None);
}

#[test]
fn refused_rewire_falls_back_to_the_cascade() {
    let mut s = rewired_chain();
    s.died(0, 1000);
    s.started(0);
    let p = s.rewire_failed(1, 2000);
    assert_eq!(p[0], Action::None);
    assert_eq!(p[1], Action::Restart { instance: 1, not_before_ns: 2000, counted: false });
    assert_eq!(p[2], Action::Restart { instance: 1, not_before_ns: 2000, counted: false });
    // Once: a second call finds it backing off.
    assert_eq!(s.rewire_failed(1, 2001), [Action::None; 3]);
    // Not counted: the dependant's own next death starts without backoff.
    s.started(1);
    s.started(2);
    assert_eq!(s.died(1, 3000)[1], Action::Restart { instance: 2, not_before_ns: 3000, counted: true });
}

#[test]
fn drivers_give_up_ends_the_dependant() {
    let mut s = rewired_chain();
    for k in 0..5 {
        s.died(0, k);
        s.started(0);
    }
    let p = s.died(0, 5);
    assert_eq!(p[0], Action::GiveUp(GiveUpReason::Limit));
    assert_eq!(p[1], Action::GiveUp(GiveUpReason::Dependency));
    assert_eq!(p[2], Action::GiveUp(GiveUpReason::Dependency));
    assert_eq!(s.state(1), Some(State::GivenUp));
    assert_eq!(s.rewire_failed(1, 6), [Action::None; 3]);
}

#[test]
fn a_dependant_with_another_cascaded_dependency_restarts() {
    // 2 depends on 0 (rewirable) and on 1, which depends on 0 (cascade): 1
    // restarts, so 2 cannot only be rewired to 0.
    let mut s = Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 1 },
        Spec { max_instance: 100, depends_on: 0b11 },
    ])
    .unwrap();
    s.set_rewirable(2, 0);
    let p = s.died(0, 10);
    assert!(matches!(p[1], Action::Restart { counted: false, .. }));
    assert!(matches!(p[2], Action::Restart { counted: false, .. }));
}

/// The network pair as root supervises it (`docs/restart-w1.md`): `net`
/// (1) depends on `vnet` (0) by a rewirable edge.
fn net_pair() -> Supervisor<2> {
    let mut s = Supervisor::<2>::new([
        Spec { max_instance: NET_MAX_INSTANCE, depends_on: 0 },
        Spec { max_instance: NET_MAX_INSTANCE, depends_on: 1 },
    ])
    .unwrap();
    s.set_rewirable(1, 0);
    s
}

#[test]
fn net_keeps_its_instance_across_rewires_and_the_fallback_is_the_next_number() {
    let mut s = net_pair();
    s.ready(0, 0);
    s.ready(1, 0);
    for k in 1..=3u32 {
        let plan = s.died(0, u64::from(k) * 1000);
        assert!(matches!(plan[0], Action::Restart { instance, counted: true, .. } if instance == k));
        assert_eq!(plan[1], Action::Rewire { dependency: 0 });
        s.started(0);
        s.rewired(1);
        assert_eq!(s.state(1), Some(State::Running { instance: 0, ready_at_ns: Some(0) }), "net's instance does not move");
    }
    // The next rewire is refused: net restarts, uncounted, as instance 1 (not 4).
    assert_eq!(s.died(0, 4000)[1], Action::Rewire { dependency: 0 });
    let plan = s.rewire_failed(1, 5000);
    assert_eq!(plan[0], Action::None);
    assert!(matches!(plan[1], Action::Restart { instance: 1, counted: false, .. }), "{plan:?}");
}

#[test]
fn net_dying_while_the_driver_backs_off_is_its_own_counted_death() {
    let mut s = net_pair();
    s.ready(0, 0);
    s.ready(1, 0);
    let plan = s.died(0, 1000);
    assert_eq!(plan[1], Action::Rewire { dependency: 0 });
    // Before the rewire is issued, net dies on its own: root calls `died`, not
    // `rewire_failed`; the restart is counted and backs off.
    let own = s.died(1, 1500);
    assert!(matches!(own[1], Action::Restart { instance: 1, counted: true, .. }), "{own:?}");
}

#[test]
fn net_at_its_limit_outlives_an_end_of_vnet() {
    let mut s = net_pair();
    s.ready(0, 0);
    for k in 0..5u64 {
        assert!(matches!(s.died(1, 1_000 + k)[1], Action::Restart { counted: true, .. }));
        s.started(1);
    }
    // Five restarts of `net` use up its limit, not `vnet`'s: the driver's end
    // rewires it, and a failed rewire is a restart that does not count.
    let plan = s.died(0, 2_000);
    assert!(matches!(plan[0], Action::Restart { counted: true, .. }), "{plan:?}");
    assert_eq!(plan[1], Action::Rewire { dependency: 0 });
    s.started(0);
    let plan = s.rewire_failed(1, 3_000);
    assert!(matches!(plan[1], Action::Restart { counted: false, .. }), "{plan:?}");
}

// ---- Rewire: cycles, several dependencies, outstanding rewires ----

#[test]
fn a_dependency_cycle_behind_the_dead_service_restarts_as_before() {
    // 1 and 2 depend on each other; 1 also on 0. Master restarted both.
    let mut s = Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 0b101 },
        Spec { max_instance: 100, depends_on: 0b010 },
    ])
    .unwrap();
    let p = s.died(0, 5);
    assert!(matches!(p[0], Action::Restart { counted: true, .. }));
    assert!(matches!(p[1], Action::Restart { counted: false, .. }));
    assert!(matches!(p[2], Action::Restart { counted: false, .. }));
    // A cycle that does not touch 0 at all is not in 0's set.
    let mut s = Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 0b100 },
        Spec { max_instance: 100, depends_on: 0b010 },
    ])
    .unwrap();
    assert_eq!(s.died(0, 5)[1..], [Action::None; 2]);
}

#[test]
fn two_restarted_dependencies_restart_the_dependant() {
    // 1 depends on 0; 2 depends on 0 and 1, both edges rewirable.
    let mut s = Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 0b001 },
        Spec { max_instance: 100, depends_on: 0b011 },
    ])
    .unwrap();
    s.set_rewirable(1, 0);
    s.set_rewirable(2, 0);
    s.set_rewirable(2, 1);
    let p = s.died(0, 5);
    assert_eq!(p[1], Action::Rewire { dependency: 0 });
    // 1 is rewired, not restarted: 2 has one restarted dependency, 0.
    assert_eq!(p[2], Action::Rewire { dependency: 0 });
    // With 1's edge a normal one, 1 restarts, and 2 has two: it restarts.
    let mut s = Supervisor::new([
        Spec { max_instance: 100, depends_on: 0 },
        Spec { max_instance: 100, depends_on: 0b001 },
        Spec { max_instance: 100, depends_on: 0b011 },
    ])
    .unwrap();
    s.set_rewirable(2, 0);
    s.set_rewirable(2, 1);
    let p = s.died(0, 5);
    assert!(matches!(p[1], Action::Restart { counted: false, .. }));
    assert!(matches!(p[2], Action::Restart { counted: false, .. }));
}

#[test]
fn rewire_failed_needs_an_outstanding_rewire() {
    let mut s = rewired_chain();
    // Nothing outstanding yet.
    assert_eq!(s.rewire_failed(1, 1), [Action::None; 3]);
    s.died(0, 10);
    s.started(0);
    // Settled: a late timeout does nothing.
    s.rewired(1);
    assert_eq!(s.rewire_failed(1, 20), [Action::None; 3]);
    assert_eq!(s.state(1), Some(State::Running { instance: 0, ready_at_ns: None }));
    // Outstanding, then the dependant dies of its own and restarts: stale.
    s.started(0);
    let p = s.died(0, 30);
    assert_eq!(p[1], Action::Rewire { dependency: 0 });
    s.started(0);
    let p = s.died(1, 40);
    assert!(matches!(p[1], Action::Restart { counted: true, .. }));
    assert_eq!(s.rewire_failed(1, 41), [Action::None; 3]);
    s.started(1);
    s.started(2);
    assert_eq!(s.rewire_failed(1, 42), [Action::None; 3]);
    // An unknown service is nothing.
    assert_eq!(s.rewire_failed(9, 0), [Action::None; 3]);
    s.rewired(9);
}

#[test]
fn a_second_death_supersedes_an_outstanding_rewire() {
    let mut s = rewired_chain();
    assert_eq!(s.died(0, 10)[1], Action::Rewire { dependency: 0 });
    s.started(0);
    // The dependency dies again before the rewire finished: told again.
    assert_eq!(s.died(0, 20)[1], Action::Rewire { dependency: 0 });
    s.started(0);
    // One report settles it; a second failure report is stale.
    s.rewired(1);
    assert_eq!(s.rewire_failed(1, 30), [Action::None; 3]);
    // Or, instead, one failure restarts it once.
    assert_eq!(s.died(0, 40)[1], Action::Rewire { dependency: 0 });
    s.started(0);
    let p = s.rewire_failed(1, 50);
    assert!(matches!(p[1], Action::Restart { counted: false, .. }));
    assert_eq!(s.rewire_failed(1, 51), [Action::None; 3]);
}

#[test]
fn a_cascade_restart_voids_an_outstanding_rewire() {
    // 1 is rewirable to 0 and plain to 2's... use 2 -> 1 plain, 1 -> 0 rewire.
    let mut s = rewired_chain();
    assert_eq!(s.died(0, 10)[1], Action::Rewire { dependency: 0 });
    s.started(0);
    // 1 is told to rewire; now 1 dies of its own: restarted, rewire void.
    assert!(matches!(s.died(1, 11)[1], Action::Restart { counted: true, .. }));
    s.started(1);
    s.started(2);
    assert_eq!(s.rewire_failed(1, 12), [Action::None; 3]);
}

/// A model of what the caller was told, to check the plans against.
#[derive(Clone, Debug)]
enum Rw {
    Die(usize),
    Start(usize),
    Rewired(usize),
    Failed(usize),
}

fn rw_ev() -> impl Strategy<Value = Rw> {
    prop_oneof![
        3 => (0usize..4).prop_map(Rw::Die),
        3 => (0usize..4).prop_map(Rw::Start),
        2 => (0usize..4).prop_map(Rw::Rewired),
        2 => (0usize..4).prop_map(Rw::Failed),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn rewire_invariants(
        d in deps(),
        masks in proptest::array::uniform4(0u32..16),
        evs in proptest::collection::vec(rw_ev(), 0..120),
    ) {
        let sp = specs(d, [30, 30, 30, 30]);
        let mut s = Supervisor::new(sp).unwrap();
        for (j, m) in masks.iter().enumerate() {
            for k in 0..4 { if m & (1 << k) != 0 { s.set_rewirable(j, k); } }
        }
        // Dependency bits as the supervisor sees them (own bit ignored).
        let dep = |j: usize| sp[j].depends_on & 0b1111 & !(1u32 << j);
        let mut pending = [false; 4];
        let mut now = 0u64;
        for e in evs {
            now += 1;
            let before = [s.state(0).unwrap(), s.state(1).unwrap(), s.state(2).unwrap(), s.state(3).unwrap()];
            let running = |j: usize| matches!(before[j], State::Running { .. });
            let (plan, source) = match e {
                Rw::Start(i) => { s.started(i); continue; }
                Rw::Rewired(i) => { s.rewired(i); pending[i] = false; continue; }
                Rw::Die(i) => {
                    if !running(i) { prop_assert_eq!(s.died(i, now), [Action::None; 4]); continue; }
                    (s.died(i, now), i)
                }
                Rw::Failed(i) => {
                    let plan = s.rewire_failed(i, now);
                    if !pending[i] {
                        // Only after a Rewire that is still outstanding.
                        prop_assert_eq!(plan, [Action::None; 4]);
                        continue;
                    }
                    pending[i] = false;
                    match plan[i] {
                        Action::Restart { counted, not_before_ns, .. } => {
                            prop_assert!(!counted);
                            prop_assert_eq!(not_before_ns, now);
                        }
                        Action::GiveUp(GiveUpReason::InstanceSpace) => {}
                        other => prop_assert!(false, "{other:?}"),
                    }
                    (plan, i)
                }
            };
            // The service acted on is no longer awaiting a rewire.
            pending[source] = false;
            // Transitive dependants of the source.
            let mut set = 1u32 << source;
            loop {
                let mut g = set;
                for k in 0..4 { if dep(k) & set != 0 { g |= 1 << k; } }
                if g == set { break; }
                set = g;
            }
            let restarted = |k: usize| matches!(plan[k], Action::Restart { .. } | Action::GiveUp(_));
            // Restarting, or not running and so as good as restarting for what
            // depends on it.
            let hit = |k: usize| k == source || restarted(k) || (set & (1 << k) != 0 && !matches!(before[k], State::Running { .. }));
            for j in 0..4 {
                if j == source { continue; }
                match plan[j] {
                    Action::None => {
                        if set & (1 << j) != 0 && running(j) {
                            // Left alone: nothing it depends on restarted.
                            prop_assert!((0..4).all(|k| dep(j) & (1 << k) == 0 || !hit(k)));
                            prop_assert_eq!(s.state(j), Some(before[j]));
                        }
                    }
                    Action::Rewire { dependency } => {
                        prop_assert!(running(j) && set & (1 << j) != 0);
                        // One restarted dependency, a rewirable edge to it.
                        prop_assert!(dep(j) & (1 << dependency) != 0);
                        prop_assert!(masks[j] & (1 << dependency) != 0);
                        prop_assert!(hit(dependency));
                        prop_assert_eq!((0..4).filter(|&k| dep(j) & (1 << k) != 0 && hit(k)).count(), 1);
                        // Its process is untouched, and it awaits the report.
                        prop_assert_eq!(s.state(j), Some(before[j]));
                        pending[j] = true;
                    }
                    Action::Restart { counted, .. } => {
                        prop_assert!(!counted && running(j) && set & (1 << j) != 0);
                        pending[j] = false;
                    }
                    Action::GiveUp(_) => { pending[j] = false; }
                }
            }
            // A rewired dependant's dependants are untouched unless another
            // dependency of theirs restarted (or they sit in a cycle with
            // something that did, or behind one that was not running).
            for m in 0..4 {
                if m == source || !matches!(plan[m], Action::Restart { .. }) { continue; }
                let has_restarted_dep = (0..4).any(|k| dep(m) & (1 << k) != 0 && restarted(k));
                let behind_idle = (0..4).any(|k| dep(m) & (1 << k) != 0 && !matches!(before[k], State::Running { .. }) && set & (1 << k) != 0);
                // In a cycle: some member of the set it depends on is also restarted/undecided.
                let in_cycle = (0..4).any(|k| dep(m) & (1 << k) != 0 && set & (1 << k) != 0 && dep(k) & set != 0 && restarted(k));
                prop_assert!(has_restarted_dep || behind_idle || in_cycle, "m={m} plan={plan:?}");
            }
        }
    }
}

// ---- Rewire of `files` on the storage driver (docs/restart-w2.md) ----

fn storage_pair() -> Supervisor<2> {
    let specs = [
        Spec { max_instance: 1000, depends_on: 0 },
        Spec { max_instance: FILES_MAX_INSTANCE, depends_on: 1 },
    ];
    let mut s = Supervisor::<2>::new_firsts(specs, [0, 1]).unwrap();
    s.set_rewirable(1, 0);
    s
}

#[test]
fn files_keeps_its_instance_across_driver_rewires_and_the_fallback_is_the_next_number() {
    let mut s = storage_pair();
    s.ready(0, 0);
    s.ready(1, 0);
    for k in 1..=3u32 {
        let plan = s.died(0, u64::from(k) * 1000);
        assert!(matches!(plan[0], Action::Restart { instance, counted: true, .. } if instance == k));
        assert_eq!(plan[1], Action::Rewire { dependency: 0 });
        s.started(0);
        s.rewired(1);
        assert_eq!(s.state(1), Some(State::Running { instance: 1, ready_at_ns: Some(0) }), "files' instance does not move");
    }
    // The next rewire is refused: files restarts, uncounted, as instance 2.
    assert_eq!(s.died(0, 4000)[1], Action::Rewire { dependency: 0 });
    let plan = s.rewire_failed(1, 5000);
    assert_eq!(plan[0], Action::None);
    assert!(matches!(plan[1], Action::Restart { instance: 2, counted: false, .. }), "{plan:?}");
}

#[test]
fn the_driver_given_up_ends_the_rewired_files_too() {
    let mut s = storage_pair();
    let mut now = 1_000;
    let mut last = [Action::None; 2];
    for _ in 0..6 {
        last = s.died(0, now);
        s.started(0);
        now += 1_000;
    }
    assert_eq!(last[0], Action::GiveUp(nacre_supervise::GiveUpReason::Limit));
    assert_eq!(last[1], Action::GiveUp(nacre_supervise::GiveUpReason::Dependency));
}

#[test]
fn files_dying_alone_is_its_own_counted_death_not_a_rewire() {
    let mut s = storage_pair();
    s.ready(0, 0);
    let plan = s.died(1, 1000);
    assert_eq!(plan[0], Action::None);
    assert!(matches!(plan[1], Action::Restart { instance: 2, counted: true, .. }), "{plan:?}");
}

#[test]
fn files_rewire_option() {
    use nacre_supervise::{kills::parse_files_rewire, netkill::Rewire};
    assert_eq!(parse_files_rewire(b""), Ok(Rewire::On));
    assert_eq!(parse_files_rewire(b"kill-seed=3 kill-target=driver"), Ok(Rewire::On));
    assert_eq!(parse_files_rewire(b"files-rewire=off kill-target=driver\n"), Ok(Rewire::Off));
    assert_eq!(parse_files_rewire(b"files-rewire=refuse # on"), Ok(Rewire::Refuse));
    // Not the network's option.
    assert_eq!(parse_files_rewire(b"net-rewire=off"), Ok(Rewire::On));
    assert!(parse_files_rewire(b"files-rewire=").is_err());
    assert!(parse_files_rewire(b"files-rewire=maybe").is_err());
}

#[test]
fn a_files_that_gives_up_waiting_for_a_slow_driver_is_a_failed_rewire_not_a_death() {
    let mut s = storage_pair();
    s.ready(0, 0);
    s.ready(1, 0);
    // The driver dies, and its restart fails twice before one serves: files
    // waits detached the whole time.
    assert_eq!(s.died(0, 1000)[1], Action::Rewire { dependency: 0 });
    s.started(0);
    let again = s.died(0, 2000);
    assert!(matches!(again[0], Action::Restart { .. }), "{again:?}");
    s.started(0);
    // files ended waiting. The root task does not count it: the cascade's
    // restart, uncounted, and a limit of restarts that is not used up by it.
    let plan = s.rewire_failed(1, 3000);
    assert!(matches!(plan[1], Action::Restart { instance: 2, counted: false, .. }), "{plan:?}");
    s.started(1);
    s.ready(1, 3000);
    // Five more such waits, each a window apart for the driver, do not give
    // files up: they are uncounted.
    for k in 1..=5u64 {
        let at = k * 1_000_000_000_000;
        let _ = s.died(0, at);
        s.started(0);
        s.ready(0, at);
        let plan = s.rewire_failed(1, at + 500);
        assert!(matches!(plan[1], Action::Restart { counted: false, .. }), "{plan:?}");
        s.started(1);
        s.ready(1, at + 600);
    }
}

#[test]
fn a_driver_that_never_serves_is_bounded_by_the_callers_count_not_the_policys_window() {
    use nacre_supervise::{MAX_FAILED_STARTS, starts_exhausted};
    // Each start is found not to serve after most of a minute and a half; the
    // policy sees one death per start, and the early ones leave its window.
    let mut s = storage_pair();
    s.ready(0, 0);
    s.ready(1, 0);
    let mut now = 1_000_000_000u64;
    let mut plan = s.died(0, now);
    let mut failed = 0u32;
    let mut policy_alone = 0;
    for _ in 0..40 {
        let Action::Restart { not_before_ns, .. } = plan[0] else { break };
        s.started(0);
        // It did not serve.
        now = not_before_ns.max(now) + 200_000_000_000;
        failed += 1;
        policy_alone += 1;
        if starts_exhausted(failed) {
            break;
        }
        plan = s.died(0, now);
    }
    // The caller's count stops it at the limit; the policy alone had not.
    assert_eq!(failed, MAX_FAILED_STARTS);
    assert!(matches!(plan[0], Action::Restart { .. }), "the policy would have gone on: {plan:?}");
    assert_eq!(policy_alone, MAX_FAILED_STARTS);
    // And, were it not told, the policy goes on past the limit: starts spread
    // over more than its window are not counted together.
    let mut s = storage_pair();
    let mut now = 1_000_000_000u64;
    let mut restarts = 0;
    for _ in 0..30 {
        let plan = s.died(0, now);
        match plan[0] {
            Action::Restart { .. } => {
                restarts += 1;
                s.started(0);
            }
            _ => break,
        }
        now += 400_000_000_000;
    }
    assert!(restarts as u32 > MAX_FAILED_STARTS, "the policy bounded {restarts} restarts spread over its window");
}

#[test]
fn driver_stuck_names_the_request_the_first_driver_ends_itself_at() {
    use nacre_supervise::kills::{parse_driver_stuck, parse_options};
    assert_eq!(parse_driver_stuck(b""), Ok(0));
    assert_eq!(parse_driver_stuck(b"kill-seed=1 driver-stuck=7\n"), Ok(7));
    assert_eq!(parse_driver_stuck(b"# driver-stuck=9\nkill-seed=1"), Ok(0));
    assert_eq!(parse_driver_stuck(b"driver-stuck=0"), Ok(0));
    assert!(parse_driver_stuck(b"driver-stuck=65536").is_err());
    assert!(parse_driver_stuck(b"driver-stuck=x").is_err());
    assert!(parse_driver_stuck(b"driver-stuck=").is_err());
    // The word does not disturb the options that exist.
    assert!(parse_options(b"kill-seed=3 service-kills=1 kill-target=driver driver-stuck=4").unwrap().is_some());
}

#[test]
fn a_restart_that_is_nobodys_fault_is_not_counted() {
    // 1 depends on 0 and is rewired to it, 2 depends on 1.
    let mut s = chain();
    s.set_rewirable(1, 0);
    // Far more than the limit, within one window: never given up.
    for k in 1..=3 * MAX_RESTARTS as u32 {
        let now = u64::from(k);
        let p = s.restart(1, now);
        assert_eq!(p[0], Action::None);
        assert_eq!(p[1], Action::Restart { instance: k, not_before_ns: now, counted: false });
        assert_eq!(p[2], Action::Restart { instance: k, not_before_ns: now, counted: false });
        // Not while it is not running.
        assert_eq!(s.restart(1, now), [Action::None; 3]);
        s.started(1);
        s.started(2);
    }
    // Its own record is as it was: the first death restarts at once.
    let p = s.died(1, 100);
    assert!(matches!(p[1], Action::Restart { not_before_ns: 100, counted: true, .. }));
    // A rewire that was awaited is void after a restart.
    let mut s = chain();
    s.set_rewirable(1, 0);
    assert!(matches!(s.died(0, 1)[1], Action::Rewire { dependency: 0 }));
    s.restart(1, 2);
    s.started(1);
    assert_eq!(s.rewire_failed(1, 3), [Action::None; 3]);
    assert_eq!(s.restart(3, 4), [Action::None; 3]);
}
