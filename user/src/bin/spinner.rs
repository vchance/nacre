//! Computes without ever calling the kernel. Others still run only because the
//! timer interrupts it.
#![no_std]
#![no_main]

use user::println;

const ITERATIONS: u64 = 300_000_000;

/// What the spinner's SSE registers hold, on x86-64.
#[cfg(target_arch = "x86_64")]
const SEED: u64 = 0x5eed_0001;

user::program!(main);

fn main(_: usize) {
    println!("spinner: started, never gives up the CPU");
    // SAFETY: x86-64 has SSE2.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        user::simd::load(SEED)
    };
    let mut total = 0u64;
    // Floating-point state that must survive preemption: the other programs
    // run on this core in between and use the same registers.
    #[cfg(target_arch = "aarch64")]
    let (mut ones, mut halves) = (0.0f64, 0.5f64);
    #[cfg(target_arch = "aarch64")]
    let mut clean = true;
    for i in 0..ITERATIONS {
        total = core::hint::black_box(total.wrapping_add(i));
        #[cfg(target_arch = "aarch64")]
        {
            ones += 1.0;
            halves += 0.5;
            // Now and then: it was preempted in between (`user::userreg`).
            if i & 0xffff == 0 {
                clean &= user::userreg::clean(user::userreg::SPINNER);
                user::userreg::write(user::userreg::SPINNER);
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // Both sums are exact in a double at this size.
        let ok = ones == ITERATIONS as f64 && halves == (ITERATIONS as f64 + 1.0) * 0.5;
        println!(
            "spinner: floating point across preemption: {}",
            if ok { "intact" } else { "CORRUPTED" }
        );
        user::userreg::report("spinner", clean);
    }
    println!("spinner: finished");
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    if unsafe { user::simd::intact(SEED) } {
        println!("spinner: SIMD registers intact across preemption");
    } else {
        println!("spinner: SIMD registers CORRUPTED");
    }
}
