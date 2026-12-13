//! Computes without ever calling the kernel. Others still run only because the
//! timer interrupts it.
#![no_std]
#![no_main]

use user::println;

const ITERATIONS: u64 = 300_000_000;

user::program!(main);

fn main(_: usize) {
    println!("spinner: started, never gives up the CPU");
    let mut total = 0u64;
    // Floating-point state that must survive preemption: the other programs
    // run on this core in between and use the same registers.
    #[cfg(target_arch = "aarch64")]
    let (mut ones, mut halves) = (0.0f64, 0.5f64);
    for i in 0..ITERATIONS {
        total = core::hint::black_box(total.wrapping_add(i));
        #[cfg(target_arch = "aarch64")]
        {
            ones += 1.0;
            halves += 0.5;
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
    }
    println!("spinner: finished");
}
