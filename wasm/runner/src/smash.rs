//! A host frame that overflows its fiber stack on purpose (docs/design-wasm-programs.md section 2.2). The host function `ping`
//! of the probe component recurses until it is past the bottom of its stack, where the page below is not mapped: the fault
//! ends the domain, and the shell is back at its prompt. If this program says "survived", the guard is not there.
#![no_std]
#![no_main]
extern crate alloc;

use core::hint::black_box;

use nacre_rt::println;
use nacre_wasm_engine::load;
use nacre_wasm_engine::wasmtime::Result;
use nacre_wasm_engine::wasmtime::component::Linker;
use nacre_wasm_runner::{early, pool, setup};

static PROBE: &[u8] = include_bytes!(env!("W1_PROBE"));

nacre_rt::program!(main, early);

/// A frame of about 2 KiB, and another below it, without end.
#[inline(never)]
fn eat(depth: usize) -> usize {
    let mut frame = [0u8; 2048];
    frame[depth % 2048] = 1;
    black_box(&mut frame);
    // Far more than any stack holds: the first page below the stack ends it.
    let below = if depth < 1_000_000 { eat(depth + 1) } else { 0 };
    black_box(&frame);
    below + usize::from(frame[0])
}

fn smash() -> u32 {
    let marker = 0u8;
    let on_a_fiber = pool::depth_of(core::ptr::addr_of!(marker) as usize).is_some();
    println!("w1-smash: the host function is on a fiber stack of the pool: {on_a_fiber}");
    if let Some(guard) = pool::guard_of(core::ptr::addr_of!(marker) as usize) {
        println!("w1-smash: guard page {:#x}..{:#x}", guard.start, guard.end);
    }
    println!("w1-smash: about to overflow a host frame");
    let n = eat(0);
    println!("w1-smash WRONG: survived the overflow ({n})");
    0
}

fn give_smash(linker: &mut Linker<()>) -> Result<()> {
    linker.root().func_wrap("ping", |_, (): ()| Ok((smash(),)))
}

fn main(_: usize) {
    let engine = match setup() {
        Ok(e) => e,
        Err(e) => return println!("w1-smash WRONG: engine: {e:#}"),
    };
    // SAFETY: PROBE is the component this build was made with, compiled by our own tool (scripts/wasm-build.sh).
    let mut loaded = match unsafe { load(&engine, PROBE, None, &give_smash) } {
        Ok(l) => l,
        Err(e) => return println!("w1-smash WRONG: load: {e:#}"),
    };
    println!("w1-smash start");
    let said = loaded.call_number("dive", 1);
    println!("w1-smash WRONG: the call came back: {said:?}");
}
