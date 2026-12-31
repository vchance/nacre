//! The three benchmarks, one source: compiled into the guest `calc` (run by Pulley) and into the runner
//! (native), so that the two are the same code.
#![no_std]
extern crate alloc;
use alloc::vec::Vec;

pub fn fib(n: u32) -> u64 {
    if n < 2 { n as u64 } else { fib(n - 1) + fib(n - 2) }
}

/// How many primes there are up to and including `n`.
pub fn sieve(n: u32) -> u32 {
    let n = n as usize;
    let mut is = alloc::vec![true; n + 1];
    is[0] = false;
    if n >= 1 {
        is[1] = false;
    }
    let mut i = 2;
    while i * i <= n {
        if is[i] {
            let mut j = i * i;
            while j <= n {
                is[j] = false;
                j += i;
            }
        }
        i += 1;
    }
    is.iter().filter(|&&p| p).count() as u32
}

/// Fills a buffer of `len` bytes from a generator and folds it into one number.
pub fn checksum(len: u32) -> u32 {
    let mut buffer: Vec<u8> = Vec::with_capacity(len as usize);
    let mut x: u32 = 0x9E37_79B9;
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        buffer.push(x as u8);
    }
    let mut sum = 0u32;
    for b in &buffer {
        sum = sum.rotate_left(5) ^ u32::from(*b);
    }
    sum
}

/// Recursion that cannot be turned into a loop: for the test of what a stack overflow does.
pub fn deep(n: u32) -> u32 {
    if n == 0 { 0 } else { 1 + deep(core::hint::black_box(n - 1)) }
}
