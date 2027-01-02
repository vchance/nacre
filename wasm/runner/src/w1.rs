//! Part 2a of the runner (docs/design-wasm-programs.md): the clocks and the random numbers a component is given, what a component
//! gets for what it is not given, and the depth of the host's frames on a fiber stack, measured. The test components are
//! built by `scripts/wasm-build.sh`; this program is for the test image, started by `run --mem 12M /bin/w1`.
#![no_std]
#![no_main]
extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nacre_rt::{clock, println};
use nacre_wasm_engine::wasmtime::{Engine, Result};
use nacre_wasm_engine::wasmtime::component::Linker;
use nacre_wasm_engine::{Loaded, load, plain};
use nacre_wasm_runner::{early, pool, setup};

static PROBE: &[u8] = include_bytes!(env!("W1_PROBE"));

nacre_rt::program!(main, early);

/// The deepest a host function was called from, in bytes below the top of its fiber stack.
static DEEPEST: AtomicUsize = AtomicUsize::new(0);

/// The host function `ping`: says whether it runs on a fiber stack of the pool, and how deep.
fn ping() -> u32 {
    let marker = 0u8;
    match pool::depth_of(core::ptr::addr_of!(marker) as usize) {
        Some(depth) => {
            DEEPEST.fetch_max(depth, Relaxed);
            1
        }
        None => 0,
    }
}

fn give_ping(linker: &mut Linker<()>) -> Result<()> {
    linker.root().func_wrap("ping", |_, (): ()| Ok((ping(),)))
}

fn wrong(what: &str, detail: impl core::fmt::Display) {
    println!("w1 WRONG: {what}: {detail}");
}

fn clocks(loaded: &mut Loaded) {
    let before = clock();
    let list = match loaded.call_list("clocks") {
        Ok(l) => l,
        Err(e) => return wrong("clocks", alloc::format!("{e:#}")),
    };
    let after = clock();
    let [t0, t1, t2] = list[..] else { return wrong("clocks", alloc::format!("{} readings, not 3", list.len())) };
    if !(before <= t0 && t0 <= t1 && t1 + 20_000_000 <= t2 && t2 <= after) {
        return wrong("clocks", alloc::format!("readings {t0} {t1} {t2} outside {before}..{after}, or the 20 ms wait was short"));
    }
    println!("w1 clocks ok: the guest waited {} us for 20000 asked; the call took {} us", (t2 - t1) / 1000, (after - before) / 1000);
}

fn random(loaded: &mut Loaded) {
    let (a, b) = match (loaded.call_list("random"), loaded.call_list("random")) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return wrong("random", alloc::format!("{e:#}")),
    };
    let lengths = |v: &[u64]| v.len() == 9 && v[4] == 16 && v[6] == 16 && v[7] == 0 && v[8] == 64 << 10;
    if !lengths(&a) || !lengths(&b) {
        return wrong("random", alloc::format!("{a:?} {b:?}: not 9 numbers with the lengths 16, 16, 0 and 65536 (a short read)"));
    }
    let mut all: Vec<u64> = [0, 1, 2, 3, 5].iter().flat_map(|&i| [a[i], b[i]]).collect();
    all.sort_unstable();
    all.dedup();
    if all.len() < 10 {
        return wrong("random", alloc::format!("{} different of 10", all.len()));
    }
    println!("w1 random ok: ten numbers, all different, and the lengths asked and given (16, 0, and 100 KiB cut to 64 KiB)");
}

fn dive(loaded: &mut Loaded) {
    for n in [0u32, 100, 1000, 4000] {
        DEEPEST.store(0, Relaxed);
        match loaded.call_number("dive", n) {
            Ok(1) => println!("w1 dive {n}: the host function ran on a fiber stack, {} bytes below its top", DEEPEST.load(Relaxed)),
            Ok(other) => return wrong("dive", alloc::format!("{n}: the host function was not on a fiber stack of the pool ({other})")),
            Err(e) => return wrong("dive", alloc::format!("{n}: {}", plain(&e))),
        }
    }
    let high = pool::high_water();
    println!("w1 depth ok: a fiber stack has {} bytes of which at most {high} were written", pool::STACK_BYTES);
}

/// A trap ends the instance, so each of these two runs a new one. The runner goes on after it: a trap is a refusal.
fn refusal(engine: &Engine) {
    // The date and time are not given: the component asked for them, and what it gets is a trap.
    // SAFETY: as in `main`: the probe of this build.
    let loaded = unsafe { load(engine, PROBE, None, &give_ping) };
    let Ok(mut loaded) = loaded else { return wrong("refusal", "load") };
    match loaded.call_number("wall", 0) {
        Ok(v) => wrong("refusal", alloc::format!("the date and time were given ({v})")),
        Err(e) => println!("w1 refusal ok: {}", plain(&e)),
    }
}

fn overflow(engine: &Engine) {
    // The guest's own stack is limited (256 KiB): far past it is a trap in the guest, not a fault of the program.
    // SAFETY: as in `main`: the probe of this build.
    let loaded = unsafe { load(engine, PROBE, None, &give_ping) };
    let Ok(mut loaded) = loaded else { return wrong("overflow", "load") };
    match loaded.call_number("dive", 1_000_000) {
        Ok(v) => wrong("overflow", alloc::format!("a recursion of a million levels returned {v}")),
        Err(e) => println!("w1 overflow ok: the guest's stack ran out and the runner went on: {}", plain(&e)),
    }
}

fn main(argument: usize) {
    // SAFETY: the shell starts this program with a start block or with 0.
    let block = unsafe { nacre_wasm_runner::start::adopt(argument) };
    // The generator the shell gave it (`start::kind::ENTROPY`): the random numbers of the component are Nacre's and nothing else.
    nacre_wasm_runner::command::give_generator(block.as_ref());
    let start = clock();
    println!("w1 start; the probe is {} bytes", PROBE.len());
    let engine = match setup() {
        Ok(e) => e,
        Err(e) => return wrong("engine", alloc::format!("{e:#}")),
    };
    // SAFETY: PROBE is the component this build was made with, compiled by our own tool (scripts/wasm-build.sh).
    let mut loaded = match unsafe { load(&engine, PROBE, None, &give_ping) } {
        Ok(l) => l,
        Err(e) => return wrong("load", alloc::format!("{e:#}")),
    };
    let imports: Vec<&str> = loaded.imports.iter().map(String::as_str).collect();
    println!("w1 loaded in {} us; imports {imports:?}", loaded.load_ns / 1000);
    clocks(&mut loaded);
    random(&mut loaded);
    dive(&mut loaded);
    // The engine runs from `PROBE` where it is (`load`) and keeps its code by address: the next load of the same bytes
    // needs this one gone.
    drop(loaded);
    refusal(&engine);
    overflow(&engine);
    println!("w1 all done in {} ms; heap mapped {} KiB", (clock() - start) / 1_000_000, nacre_rt::heap::mapped() / 1024);
}
