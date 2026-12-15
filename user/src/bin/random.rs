//! Reads the kernel's random number generator and its wall clock through
//! capabilities that only let it read (`docs/entropy-and-time.md`), and says
//! what it finds, for the test matrix: whether the generator is seeded, a few
//! crude checks of 4 KiB of its output, and the time.
//!
//! The checks catch a generator that is broken outright (constant, stuck
//! bits, a repeated block). They say nothing about whether its output can be
//! predicted: that rests on the construction and its seeds.
#![no_std]
#![no_main]

use user::entropy::{self, Quality};
use user::time;
use user::{Error, println, version};

/// The slots the root task puts this program's capabilities in.
const ENTROPY: u64 = 0;
const CLOCK: u64 = 1;

const BYTES: usize = 4096;
const BLOCK: usize = abi::entropy::BYTES;

user::program!(main);

fn main(_: usize) {
    let features = version().features;
    if features & abi::feature::ENTROPY == 0 || features & abi::feature::WALL_CLOCK == 0 {
        println!("random: WRONG, the kernel does not say it has entropy and time");
    }
    randomness();
    clock();
    restricted();
    println!("random: done");
}

fn randomness() {
    let mut bytes = [0u8; BYTES];
    let quality = match entropy::fill(ENTROPY, &mut bytes) {
        Ok(quality) => quality,
        Err(Error::NotReady) => {
            if bytes.iter().any(|&b| b != 0) {
                println!("random: WRONG, a refused read wrote bytes");
            }
            match entropy::fill_weak(ENTROPY, &mut bytes) {
                Ok(quality) if !quality.seeded() => quality,
                other => {
                    println!("random: WRONG, weak output gave {other:?}");
                    return;
                }
            }
        }
        Err(error) => {
            println!("random: WRONG, could not read: {error:?}");
            return;
        }
    };
    report(quality);
    // No 32-byte block twice.
    let repeated = (0..BYTES / BLOCK).any(|i| {
        (0..i).any(|j| bytes[i * BLOCK..(i + 1) * BLOCK] == bytes[j * BLOCK..(j + 1) * BLOCK])
    });
    // Monobit: the ones of 32768 bits, within five standard deviations (453)
    // of half.
    let ones: u32 = bytes.iter().map(|b| b.count_ones()).sum();
    // Chi-square of the byte values, 255 degrees of freedom: 16 expected of
    // each. Its mean is 255 and its standard deviation about 22.6.
    let mut counts = [0u32; 256];
    for &byte in &bytes {
        counts[byte as usize] += 1;
    }
    let chi: u32 = counts.iter().map(|&c| (c.abs_diff(16)).pow(2)).sum::<u32>() / 16;
    let good = !repeated && ones.abs_diff(16384) < 453 && (140..420).contains(&chi);
    println!(
        "random: {}4096 bytes: {}, {ones} ones in 32768 bits, chi-square {chi}",
        if good { "" } else { "WRONG, " },
        if repeated { "a block repeated" } else { "no block repeated" },
    );
}

fn report(quality: Quality) {
    if quality.seeded() {
        println!("random: the generator is seeded, sources {:#x}", quality.0);
    } else {
        println!("random: the generator is NOT seeded, sources {:#x}: weak output only", quality.0);
    }
    match entropy::quality(ENTROPY) {
        Ok(again) if again.seeded() == quality.seeded() => {}
        other => println!("random: WRONG, the quality now reads {other:?}"),
    }
}

fn clock() {
    let first = match time::now(CLOCK) {
        Ok(first) => first,
        Err(Error::NotReady) => {
            println!("random: no wall clock on this machine");
            return;
        }
        Err(error) => {
            println!("random: WRONG, could not read the time: {error:?}");
            return;
        }
    };
    let second = time::now(CLOCK).unwrap_or(first);
    // The wall clock is the monotonic clock plus the time at boot, so both
    // move alike, and neither goes back.
    let alike = first.wall - first.monotonic == first.boot
        && second.wall >= first.wall
        && second.wall - first.wall == second.monotonic - first.monotonic
        && user::clock() >= second.monotonic;
    if !alike || first.steps != 0 {
        println!("random: WRONG, the wall clock read {first:?} and then {second:?}");
    }
    println!(
        "random: wall clock {} s since 1970 UTC, source {}, boot at {} s",
        first.seconds(),
        first.source,
        first.boot / 1_000_000_000
    );
}

/// The capabilities only let it read.
fn restricted() {
    let refused = [
        entropy::add(ENTROPY, &[1; 8], 0) == Err(Error::NotPermitted),
        entropy::add(ENTROPY, &[1; 8], 8) == Err(Error::NotPermitted),
        time::set(CLOCK, abi::time::EARLIEST + 1) == Err(Error::NotPermitted),
        // Each names its own service.
        entropy::fill_weak(CLOCK, &mut [0; 8]) == Err(Error::NoCapability),
        time::now(ENTROPY) == Err(Error::NoCapability),
    ];
    if refused == [true; 5] {
        println!("random: a reader can neither add to the generator nor set the clock");
    } else {
        println!("random: WRONG, of five things a reader may not do, refused: {refused:?}");
    }
}
