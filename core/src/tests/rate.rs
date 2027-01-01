//! The calibration's arithmetic: what it makes of windows of the interval timer (`core/src/rate.rs`).

use crate::rate::{PIT_HZ, Rates, Verdict, Window, apart_ppm, choose, rates};

/// A window of `ticks` interval-timer ticks on a counter of `counter_hz` and an APIC timer of `apic_hz`, with `fixed` counter ticks and `fixed_apic`
/// APIC counts of cost at its ends that are not the window's (the port accesses, the late look).
fn window(ticks: u32, counter_hz: u64, apic_hz: u64, fixed: u64, fixed_apic: u64) -> Window {
    Window {
        pit_ticks: ticks,
        counter: (u128::from(ticks) * u128::from(counter_hz) / u128::from(PIT_HZ)) as u64 + fixed,
        apic: (u128::from(ticks) * u128::from(apic_hz) / u128::from(PIT_HZ)) as u64 + fixed_apic,
    }
}

const TSC: u64 = 2_300_115_000;
const APIC: u64 = 62_500_000;

fn pass(fixed: u64, fixed_apic: u64) -> Option<Rates> {
    rates(window(5_966, TSC, APIC, fixed, fixed_apic), window(23_864, TSC, APIC, fixed, fixed_apic))
}

fn within(rates: Rates, ppm: u64) -> bool {
    apart_ppm(rates.counter_hz, TSC) <= ppm && apart_ppm(rates.apic_hz, APIC) <= ppm
}

#[test]
fn a_cost_at_the_ends_cancels() {
    // 257,000 counter ticks at each end, 3,000 APIC counts: a single window of 11,932 ticks read with this cost is 1.1% out, as it was measured.
    let single = window(11_932, TSC, APIC, 257_000, 3_000);
    let wrong = u128::from(single.counter) * u128::from(PIT_HZ) / 11_932;
    assert!(apart_ppm(wrong as u64, TSC) > 10_000);
    let got = pass(257_000, 3_000).unwrap();
    assert!(within(got, 200), "{got:?}");
    // And without a cost the answer is what the clock is, to the rounding of the ticks.
    assert!(within(pass(0, 0).unwrap(), 5));
}

#[test]
fn zero_and_backward_differences_give_nothing() {
    let short = window(5_966, TSC, APIC, 0, 0);
    // Not longer in ticks, or not longer in counts.
    assert_eq!(rates(short, short), None);
    assert_eq!(rates(window(23_864, TSC, APIC, 0, 0), short), None);
    let mut long = window(23_864, TSC, APIC, 0, 0);
    long.counter = short.counter;
    assert_eq!(rates(short, long), None);
    long = window(23_864, TSC, APIC, 0, 0);
    long.apic = short.apic - 1;
    assert_eq!(rates(short, long), None);
    long = window(23_864, TSC, APIC, 0, 0);
    long.counter = short.counter - 1;
    assert_eq!(rates(short, long), None);
}

#[test]
fn a_rate_that_does_not_fit_gives_nothing_and_nothing_overflows() {
    let short = Window { pit_ticks: 1, counter: 0, apic: 0 };
    let huge = Window { pit_ticks: 2, counter: u64::MAX, apic: 1 };
    // u64::MAX counts in one tick is more than a u64 of hertz.
    assert_eq!(rates(short, huge), None);
    let big = Window { pit_ticks: u32::MAX, counter: u64::MAX, apic: u64::MAX };
    let small = Window { pit_ticks: 0, counter: 0, apic: 0 };
    // Large but fitting: no panic, a rate.
    assert!(rates(small, big).is_some());
    assert_eq!(apart_ppm(0, 0), 0);
    assert_eq!(apart_ppm(u64::MAX, 1), 999_999);
}

#[test]
fn two_agreeing_passes_are_believed_and_their_mean_is_taken() {
    let first = pass(257_000, 3_000);
    let second = pass(260_000, 3_100);
    match choose(&[first, second], 1_000) {
        Verdict::Agreed { rates, passes, ppm } => {
            assert_eq!(passes, 2);
            assert!(ppm <= 1_000);
            assert!(within(rates, 500), "{rates:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_disturbed_window_is_out_voted() {
    // The second pass had its long window held up by 5 ms (an SMI or the hypervisor): 11.5M counter ticks more.
    let disturbed = rates(window(5_966, TSC, APIC, 257_000, 3_000), window(23_864, TSC, APIC, 257_000 + 11_500_000, 3_000 + 312_000));
    let disturbed_rate = disturbed.unwrap();
    assert!(apart_ppm(disturbed_rate.counter_hz, TSC) > 10_000);
    let verdict = choose(&[pass(257_000, 3_000), disturbed, pass(258_000, 3_000)], 1_000);
    match verdict {
        Verdict::Agreed { rates, passes, .. } => {
            assert_eq!(passes, 3);
            assert!(within(rates, 500), "{rates:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn passes_that_never_agree_take_the_middle_one_and_say_so() {
    let at = |extra: u64| rates(window(5_966, TSC, APIC, 0, 0), window(23_864, TSC, APIC, extra, extra / 37));
    let passes = [at(3_000_000), at(0), at(6_000_000), at(9_000_000)];
    match choose(&passes, 1_000) {
        Verdict::Disagreed { rates, valid, passes } => {
            assert_eq!((valid, passes), (4, 4));
            // The lower of the two middle ones: sorted by counter rate these are 0, 3M, 6M, 9M extra, so 3M.
            assert_eq!(Some(rates), passes_at(3_000_000));
        }
        other => panic!("{other:?}"),
    }
}

fn passes_at(extra: u64) -> Option<Rates> {
    rates(window(5_966, TSC, APIC, 0, 0), window(23_864, TSC, APIC, extra, extra / 37))
}

#[test]
fn passes_that_gave_no_rate_are_skipped_and_none_at_all_is_unmeasured() {
    assert_eq!(choose(&[], 1_000), Verdict::Unmeasured);
    assert_eq!(choose(&[None, None], 1_000), Verdict::Unmeasured);
    // One rate and a pass that failed: nothing agrees, the one there is.
    let one = pass(0, 0);
    match choose(&[None, one], 1_000) {
        Verdict::Disagreed { rates, valid, passes } => {
            assert_eq!((Some(rates), valid, passes), (one, 1, 2));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_apic_must_agree_as_well() {
    let a = pass(0, 0).unwrap();
    let b = Rates { counter_hz: a.counter_hz, apic_hz: a.apic_hz + a.apic_hz / 50 };
    assert!(matches!(choose(&[Some(a), Some(b)], 1_000), Verdict::Disagreed { .. }));
    assert!(matches!(choose(&[Some(a), Some(b)], 30_000), Verdict::Agreed { .. }));
}

fn counters(a: u64, b: u64) -> [Option<Rates>; 2] {
    [Some(Rates { counter_hz: a, apic_hz: 62_500_000 }), Some(Rates { counter_hz: b, apic_hz: 62_500_000 })]
}

#[test]
fn the_mean_is_exact_at_the_bound() {
    // 1,000 ppm apart at a bound of 1,000: agreed, and the mean of the two, not the first.
    match choose(&counters(1_000_000, 999_000), 1_000) {
        Verdict::Agreed { rates, passes, ppm } => {
            assert_eq!((rates.counter_hz, rates.apic_hz, passes, ppm), (999_500, 62_500_000, 2, 1_000));
        }
        other => panic!("{other:?}"),
    }
    // 1,001 ppm: not agreed, and the lower of the two is the middle one.
    match choose(&counters(1_000_000, 998_999), 1_000) {
        Verdict::Disagreed { rates, valid, passes } => assert_eq!((rates.counter_hz, valid, passes), (998_999, 2, 2)),
        other => panic!("{other:?}"),
    }
    // Two odd rates: the mean rounds down.
    match choose(&counters(1_000_001, 1_000_003), 1_000) {
        Verdict::Agreed { rates, .. } => assert_eq!(rates.counter_hz, 1_000_002),
        other => panic!("{other:?}"),
    }
}
