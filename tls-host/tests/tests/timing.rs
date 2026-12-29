//! A smoke test of timing (docs/design-tls.md 9, "constant time"): the time of the key exchange does not depend, to what a laptop's clock can
//! tell, on the private key. It runs the exchange with keys of few set bits and of many, interleaved, and compares the fastest batch of each.
//!
//! What it shows: a dependence on the key of the size a deliberately leaky function has here (a loop that runs once for each set bit, the
//! `leaky` function below, ratio about 4 to 6 in the same harness, which the test requires to be seen) is not in the key exchange of these two
//! groups on this machine. What it does not show: that the code is constant time. A difference of a few percent is under the noise of a shared
//! machine; a leak of a cycle or two per bit is far under it; the compiler, the CPU and what else the machine runs all change it; and the
//! test says nothing about the code the build makes for the guest (the other half is `scripts/ct-scan.py`, which has limits of its own). A run
//! that lands outside the band is repeated, up to three times, and fails only if all three are: a loaded machine makes a bad run, and one
//! bad run is not a finding.
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use nacre_tls_provider::provider;
use rustls::NamedGroup;

static BYTE: AtomicU8 = AtomicU8::new(1);
/// One test at a time: they share the key byte, and a second one running would be noise in the first.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fill(b: &mut [u8]) -> bool {
    b.fill(BYTE.load(Ordering::Relaxed));
    true
}

/// Nanoseconds for `n` runs of `work` under a key made of bytes `byte`.
fn batch(work: &dyn Fn(), byte: u8, n: u32) -> u128 {
    BYTE.store(byte, Ordering::Relaxed);
    let started = Instant::now();
    for _ in 0..n {
        work();
    }
    started.elapsed().as_nanos()
}

/// The ratio of the fastest of 40 batches under the key `0x7e7e..` to the fastest under `0x0101..`, interleaved, with the times.
fn ratio(work: &dyn Fn(), n: u32) -> (f64, u128, u128) {
    let (mut low, mut high) = (u128::MAX, u128::MAX);
    for _ in 0..40 {
        low = low.min(batch(work, 0x01, n));
        high = high.min(batch(work, 0x7e, n));
    }
    (high as f64 / low as f64, low, high)
}

/// What the test must be able to see: work that takes as many rounds as the key has set bits.
fn leaky() {
    let key = [BYTE.load(Ordering::Relaxed); 32];
    let mut acc = 1u64;
    for byte in key {
        for bit in 0..8 {
            if byte >> bit & 1 == 1 {
                for _ in 0..200 {
                    acc = std::hint::black_box(acc.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(7));
                }
            }
        }
    }
    std::hint::black_box(acc);
}

#[test]
fn the_harness_sees_a_function_that_leaks() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (ratio, low, high) = ratio(&leaky, 50);
    println!("leaky control: key 0x0101.. {} us, key 0x7e7e.. {} us, ratio {ratio:.2}", low / 1000, high / 1000);
    assert!(ratio > 3.0, "the control that leaks the key is not seen: ratio {ratio:.2}");
}

#[test]
fn key_exchange_time_does_not_depend_on_the_key_to_what_can_be_measured() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let p = provider(fill);
    for group in &p.kx_groups {
        let name = group.name();
        if name != NamedGroup::X25519 && name != NamedGroup::secp256r1 {
            continue;
        }
        // The peer's share: made under yet another key.
        BYTE.store(0x33, Ordering::Relaxed);
        let peer = group.start().unwrap().pub_key().to_vec();
        let work = || {
            let kx = group.start().unwrap();
            std::hint::black_box(kx.complete(&peer).unwrap());
        };
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (r, low, high) = ratio(&work, 20);
            println!("{name:?}: 20 exchanges, fastest of 40 batches: key 0x0101.. {} us, key 0x7e7e.. {} us, ratio {r:.3}", low / 1000, high / 1000);
            seen.push(r);
            if (0.8..1.25).contains(&r) {
                break;
            }
        }
        assert!(seen.len() < 3 || (0.8..1.25).contains(seen.last().unwrap()), "{name:?}: the time depended on the key in three runs: {seen:?}");
    }
}
