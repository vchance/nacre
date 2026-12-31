//! W0 on Nacre (docs/plan-wasi-w0.md step 3): the engine in one program, with both test components inside it.
//! Prints numbers; touches no file, no network, nothing but the clock. Never merged without a new yes.
#![no_std]
#![no_main]
extern crate alloc;

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_rt::{BUDGET, clock, create_notification, println, wait_until};
use w0_engine::CalcParams;

static CALC: &[u8] = include_bytes!(env!("W0_CALC"));
static WAIT: &[u8] = include_bytes!(env!("W0_WAIT"));

nacre_rt::program!(main);

/// A notification nobody signals: a wait on it with a mask of 0 ends at its deadline and not before.
static NOTE: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    clock()
}

fn idle(until: u64) {
    let deadline = if until == u64::MAX { clock() + 1_000_000 } else { until };
    let _ = wait_until(NOTE.load(Relaxed), 0, deadline);
}

fn heap() -> usize {
    nacre_rt::heap::mapped() / 1024
}

fn main(_: usize) {
    let start = clock();
    println!("w0 start; the image holds calc {} bytes and wait {} bytes", CALC.len(), WAIT.len());
    match create_notification(BUDGET) {
        Ok(n) => NOTE.store(n, Relaxed),
        Err(e) => return println!("w0 WRONG: no notification: {e:?}"),
    }
    w0_engine::set_hooks(now, idle);
    let t = clock();
    let engine = match w0_engine::engine() {
        Ok(e) => e,
        Err(e) => return println!("w0 WRONG: engine: {e:#}"),
    };
    println!("w0 engine made in {} us; heap mapped {} KiB", (clock() - t) / 1000, heap());

    let mut loaded = match w0_engine::load(&engine, CALC) {
        Ok(l) => l,
        Err(e) => return println!("w0 WRONG: load calc: {e:#}"),
    };
    println!("w0 calc loaded in {} us, {} imports; heap mapped {} KiB; {} us since the program began", loaded.load_ns / 1000, loaded.imports.len(), heap(), (clock() - start) / 1000);
    let p = CalcParams { fib: 27, sieve: 300_000, checksum: 256 << 10 };
    let r = match loaded.run_calc(&p) {
        Ok(r) => r,
        Err(e) => return println!("w0 WRONG: run calc: {e:#}"),
    };
    println!("w0 calc add(2,3)={} in {} us; first answer {} us after the program began; heap mapped {} KiB", r.add, r.add_ns / 1000, (clock() - start) / 1000, heap());
    for (i, name) in ["fib(27)", "sieve(3e5)", "checksum(256K)"].into_iter().enumerate() {
        let ratio10 = r.pulley_ns[i] * 10 / r.native_ns[i].max(1);
        println!("w0 calc {name}: pulley {}={} us native {}={} us ratio {}.{}x", r.pulley[i], r.pulley_ns[i] / 1000, r.native[i], r.native_ns[i] / 1000, ratio10 / 10, ratio10 % 10);
    }
    if r.add != 5 || r.pulley != r.native {
        return println!("w0 WRONG: Pulley and native disagree");
    }
    println!("w0 calc done");
    drop(loaded);

    // A trap is a refusal, and the runner lives on.
    for (name, deep) in [("leave", None), ("deep", Some(100_000_000))] {
        let Ok(mut l) = w0_engine::load(&engine, CALC) else { return println!("w0 WRONG: load calc again") };
        match l.run_failing(name, deep) {
            Ok(said) => println!("w0 {said}"),
            Err(e) => return println!("w0 WRONG: {name}: {e:#}"),
        }
    }
    println!("w0 traps done; heap mapped {} KiB", heap());

    let mut loaded = match w0_engine::load(&engine, WAIT) {
        Ok(l) => l,
        Err(e) => return println!("w0 WRONG: load wait: {e:#}"),
    };
    println!("w0 wait loaded in {} us; heap mapped {} KiB", loaded.load_ns / 1000, heap());
    match loaded.run_wait() {
        Ok(w) => println!("w0 wait first={} (want 100) total {} ms (want about 200, not 300); heap mapped {} KiB", w.first, w.elapsed_ns / 1_000_000, heap()),
        Err(e) => return println!("w0 WRONG: run wait: {e:#}"),
    }
    println!("w0 wait done");
    println!("w0 first stack used {} KiB of 512; all done in {} ms", nacre_rt::stack::used(128) / 1024, (clock() - start) / 1_000_000);
}
