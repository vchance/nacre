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
    for i in 0..ITERATIONS {
        total = core::hint::black_box(total.wrapping_add(i));
    }
    println!("spinner: finished");
}
