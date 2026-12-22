//! TCP against itself over a seeded lossy, reordering, duplicating,
//! corrupting link (docs/design-network.md 8.2). The sweep's size is
//! `NACRE_TCP_SEEDS` (the nightly sets it high); the quick one runs on every
//! push.

mod tcp_common;
use tcp_common::*;

fn must(p: &Params) -> Report {
    match run(p) {
        Ok(r) => r,
        Err(e) => panic!("seed {} failed: {e}\nparams {p:?}", p.seed),
    }
}

/// A driver replaced under a running stack (`docs/restart-w1.md`): for a
/// while nothing crosses the link and every frame in flight is lost, in both
/// directions, with data going both ways. The connection must come through
/// with every byte intact, no reset, and no error.
#[test]
fn a_link_gap_does_not_end_the_connection() {
    for &(from, to) in &[(0u64, 300u64), (5, 1_000), (20, 3_000), (50, 8_000)] {
        for &(ab, ba) in &[(200_000usize, 100_000usize), (30_000, 0), (0, 30_000), (3, 3)] {
            let mut p = Params::clean(from + to, ab, ba);
            p.blackout = Some((from, to));
            let r = must(&p);
            // The gap opens early (the transfers last longer than 5 ms), so it costs frames.
            if from <= 5 && ab + ba > 10 {
                assert!(r.ab.lost + r.ba.lost > 0, "the gap lost nothing: {from}..{to} ms, {ab}/{ba}");
            }
        }
    }
}

#[test]
fn clean_link_sizes() {
    for &size in &[0usize, 1, 2, 535, 536, 1459, 1460, 1461, 2920, 5000, 65_535, 65_536, 200_000, 1 << 20] {
        for &back in &[0usize, 7, 100_000] {
            let r = must(&Params::clean(size as u64, size, back));
            assert_eq!(r.ab.lost + r.ba.lost, 0);
        }
    }
}

#[test]
fn clean_link_tiny_buffers() {
    for &cap in &[1usize, 2, 16, 100, 1460, 1461] {
        let mut p = Params::clean(cap as u64, 3_000, 900);
        p.rx_a = cap;
        p.tx_a = cap;
        p.rx_b = cap;
        p.tx_b = cap;
        must(&p);
    }
}

#[test]
fn window_scale_large_buffers() {
    let mut p = Params::clean(1, 3_000_000, 1_000_000);
    p.rx_a = 1 << 20;
    p.tx_a = 1 << 20;
    p.rx_b = 1 << 20;
    p.tx_b = 1 << 20;
    p.max_ms = 3_600_000;
    let r = must(&p);
    // A megabyte window at 5 ms: a few seconds of simulated time at most.
    assert!(r.ms < 120_000, "{} ms", r.ms);
}

#[test]
fn each_fault_alone() {
    let faults: [(&str, LinkCfg); 5] = [
        ("loss", LinkCfg { loss: 100, ..LinkCfg::CLEAN }),
        ("dup", LinkCfg { dup: 200, ..LinkCfg::CLEAN }),
        ("reorder", LinkCfg { reorder: 400, reorder_ms: 30, jitter_ms: 5, ..LinkCfg::CLEAN }),
        ("corrupt", LinkCfg { corrupt: 100, ..LinkCfg::CLEAN }),
        ("small queue", LinkCfg { limit: 6, delay_ms: 30, ..LinkCfg::CLEAN }),
    ];
    for (name, link) in faults {
        for seed in 0..8 {
            let mut p = Params::clean(seed, 150_000, 80_000);
            p.link = link;
            let r = match run(&p) {
                Ok(r) => r,
                Err(e) => panic!("{name} seed {seed}: {e}"),
            };
            match name {
                "loss" => assert!(r.ab.lost + r.ba.lost > 0),
                "corrupt" => assert!(r.ab.corrupted + r.ba.corrupted > 0),
                "dup" => assert!(r.ab.dups + r.ba.dups > 0),
                _ => {}
            }
        }
    }
}

#[test]
fn heavy_loss_still_delivers() {
    for seed in 0..6 {
        let mut p = Params::clean(seed, 40_000, 40_000);
        p.link = LinkCfg { loss: 200, dup: 30, corrupt: 10, reorder: 300, reorder_ms: 40, delay_ms: 50, jitter_ms: 50, limit: 30 };
        must(&p);
    }
}

#[test]
fn lossy_sweep_quick() {
    let n = std::env::var("NACRE_TCP_SEEDS_QUICK").ok().and_then(|s| s.parse().ok()).unwrap_or(150u64);
    for seed in 0..n {
        must(&Params::random(seed, 40_000));
    }
}

/// The sweep the nightly runs: `NACRE_TCP_SEEDS=100000 cargo test --release
/// -p nacre-net --test tcp_link -- --ignored lossy_sweep_long`.
#[test]
#[ignore]
fn lossy_sweep_long() {
    let n = std::env::var("NACRE_TCP_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(5_000u64);
    let first = std::env::var("NACRE_TCP_FIRST_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1_000_000u64);
    for seed in first..first + n {
        must(&Params::random(seed, 60_000));
    }
}

#[test]
#[ignore]
fn one_seed() {
    let seed = std::env::var("SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0u64);
    let p = Params::random(seed, std::env::var("MAXLEN").ok().and_then(|s| s.parse().ok()).unwrap_or(40_000));
    eprintln!("{p:?}");
    let _ = must(&p);
}
