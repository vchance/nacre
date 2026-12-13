//! Waits on a notification that nobody signals, with a deadline 10 ms away,
//! and says how long it was before the kernel gave up on it. With nothing else
//! to run, which is the case once the others are done, the core sleeps through
//! the wait and must be woken by its deadline alone.
#![no_std]
#![no_main]

use user::{BUDGET, Error, clock, create_notification, println, version, wait_until};

const WAIT_NS: u64 = 10_000_000;

user::program!(main);

fn main(_: usize) {
    let v = version();
    println!("version: {}.{} features {:#x}", v.major, v.minor, v.features);
    let Ok(never) = create_notification(BUDGET) else {
        println!("clock: could not make a notification");
        return;
    };
    let start = clock();
    let result = wait_until(never, 0, start + WAIT_NS);
    let waited = clock() - start;
    match result {
        Err(Error::TimedOut) => println!("clock: timed out after {} ms", waited / 1_000_000),
        other => println!("clock: WRONG, the wait gave {other:?}"),
    }
    // A deadline that has passed times out. (That it does so without waiting is
    // for the host tests: how long a call takes here depends on the host.)
    let again = wait_until(never, 0, start);
    if again == Err(Error::TimedOut) {
        println!("clock: a deadline that has passed times out");
    } else {
        println!("clock: WRONG, a deadline in the past gave {again:?}");
    }
}
