use nacre_report::hist::{bucket, quantile, upper, BUCKETS};

#[test]
fn a_time_is_in_a_bucket_that_reaches_it_and_is_at_most_a_sixteenth_above() {
    let mut last = 0;
    for ns in (0..100_000u64).chain((0..34).flat_map(|p| [(1u64 << p) - 1, 1 << p, (1 << p) + 1])) {
        let top = upper(bucket(ns));
        assert!(top >= ns, "{ns} in a bucket to {top}");
        assert!(top <= ns + ns / 16, "{ns} in a bucket to {top}");
    }
    for index in 0..BUCKETS - 1 {
        assert_eq!(bucket(upper(index)), index);
        assert!(index == 0 || upper(index) > last);
        last = upper(index);
    }
    assert_eq!(bucket(u64::MAX), BUCKETS - 1);
}

#[test]
fn quantiles_of_known_samples() {
    let mut counts = [0u64; BUCKETS];
    for ns in 1..=1000u64 {
        counts[bucket(ns * 1000)] += 1;
    }
    let at = |per_mille| quantile(counts.iter().copied(), 1000, per_mille, 1_000_000);
    for (per_mille, exact) in [(500, 500_000), (990, 990_000), (999, 999_000)] {
        let got = at(per_mille);
        assert!(got >= exact && got <= exact + exact / 16, "{per_mille}: {got}");
    }
    assert_eq!(at(1000), 1_000_000);
    assert_eq!(quantile(counts.iter().copied(), 0, 500, 0), 0);
    // A sample past the last bucket: the largest is all that is known.
    let mut far = [0u64; BUCKETS];
    far[bucket(u64::MAX)] = 1;
    assert_eq!(quantile(far.iter().copied(), 1, 500, 99_000_000_000), 99_000_000_000);
}
