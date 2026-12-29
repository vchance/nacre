//! A smoke test of timing (docs/design-tls.md 9, "constant time"): the time of the key exchange does not depend, to what a laptop's clock can
//! tell, on the private key. It runs the exchange with keys of few set bits and of many, interleaved, and compares the fastest batch of each.
//!
//! What it shows: no gross dependence (the 2x of a square-and-multiply on the bits, or a table lookup that misses the cache for some keys is
//! seen). What it does not show: that the code is constant time. A difference of a few percent is under the noise of a shared machine; a
//! leak of a cycle or two per bit is far under it; the compiler, the CPU and what else the machine runs all change it; and the test cannot
//! say anything about the code the build makes for the guest (that is the disassembly look of `scripts/ct-scan.py`, which has limits of its own).
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use nacre_tls_provider::provider;
use rustls::NamedGroup;

static BYTE: AtomicU8 = AtomicU8::new(1);

fn fill(b: &mut [u8]) -> bool {
    b.fill(BYTE.load(Ordering::Relaxed));
    true
}

/// Nanoseconds for `n` exchanges of `group` under a private key made of bytes `byte`, with the peer's share fixed.
fn batch(group: &dyn rustls::crypto::SupportedKxGroup, peer: &[u8], byte: u8, n: u32) -> u128 {
    BYTE.store(byte, Ordering::Relaxed);
    let started = Instant::now();
    for _ in 0..n {
        let kx = group.start().unwrap();
        std::hint::black_box(kx.complete(peer).unwrap());
    }
    started.elapsed().as_nanos()
}

#[test]
fn key_exchange_time_does_not_depend_on_the_key_to_what_can_be_measured() {
    let p = provider(fill);
    for group in &p.kx_groups {
        let name = group.name();
        if name != NamedGroup::X25519 && name != NamedGroup::secp256r1 {
            continue;
        }
        // The peer's share: made under yet another key.
        BYTE.store(0x33, Ordering::Relaxed);
        let peer = group.start().unwrap().pub_key().to_vec();
        let (mut low, mut high) = (u128::MAX, u128::MAX);
        for _ in 0..40 {
            low = low.min(batch(*group, &peer, 0x01, 20));
            high = high.min(batch(*group, &peer, 0x7e, 20));
        }
        let ratio = high as f64 / low as f64;
        println!("{name:?}: 20 exchanges, fastest of 40 batches: key 0x0101.. {} us, key 0x7e7e.. {} us, ratio {ratio:.3}", low / 1000, high / 1000);
        assert!((0.8..1.25).contains(&ratio), "{name:?}: the time depends on the key: ratio {ratio:.3}");
    }
}
