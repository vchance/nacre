wit_bindgen::generate!({ path: "../wit", world: "probe" });

use wasip3::clocks::{monotonic_clock, system_clock};
use wasip3::random::{insecure, insecure_seed, random};

struct Probe;

#[inline(never)]
fn down(n: u32) -> u32 {
    if n == 0 { ping() } else { std::hint::black_box(down(n - 1)) }
}

impl Guest for Probe {
    async fn clocks() -> Vec<u64> {
        let t0 = monotonic_clock::now();
        let t1 = monotonic_clock::now();
        monotonic_clock::wait_for(20_000_000).await;
        let t2 = monotonic_clock::now();
        vec![t0, t1, t2]
    }

    fn random() -> Vec<u64> {
        let (s0, s1) = insecure_seed::get_insecure_seed();
        let bytes = insecure::get_insecure_random_bytes(16);
        vec![
            insecure::get_insecure_random_u64(),
            insecure::get_insecure_random_u64(),
            s0,
            s1,
            bytes.len() as u64,
            random::get_random_u64(),
            random::get_random_bytes(16).len() as u64,
            // Zero is an empty list and never a trap; more than the host gives at once is a short read.
            random::get_random_bytes(0).len() as u64,
            random::get_random_bytes(100 << 10).len() as u64,
        ]
    }

    fn wall(_unused: u32) -> u32 {
        // Reaches wasi:clocks/system-clock, which the runner does not give: a trap.
        system_clock::now().seconds as u32
    }

    fn dive(n: u32) -> u32 {
        down(n)
    }
}

export!(Probe);
