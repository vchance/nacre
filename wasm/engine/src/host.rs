//! Loading a compiled component and giving it what a policy gives. Part 2a: the monotonic clock, and the random numbers that are
//! not meant for secrets. What is not given is a plain refusal when called: every import the component has that is not defined here
//! (or by the caller) becomes a trap that names it (`define_unknown_imports_as_traps`), and the runner goes on.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use wasmtime::component::{Accessor, Component, Instance, Linker};
use wasmtime::{Engine, Error, Result, Store};

use crate::exec::{Pause, block_on};
use crate::now;

/// The interfaces given, without version. The version is the one the component names, as long as it is a 0.3 one: a component
/// built against another release of 0.3 (the release candidates have dates in them) asks for another name, and this lets it start
/// or be refused for what it is, not for a string.
const MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.3";
const INSECURE: &str = "wasi:random/insecure@0.3";
const INSECURE_SEED: &str = "wasi:random/insecure-seed@0.3";
/// The most bytes a component may ask for at once.
const MOST: u64 = 64 << 10;

/// The state of the generator for numbers that are not for secrets (`wasi:random/insecure`): splitmix64, seeded from the
/// monotonic clock and the address of a static the first time. Anyone can predict it; that is what "insecure" says. The secret
/// generator (`wasi:random/random`) is not given: it needs the capability the permission file's stage 2 lends.
static WEAK: AtomicU64 = AtomicU64::new(0);

fn weak() -> u64 {
    let mut seed = WEAK.load(Relaxed);
    if seed == 0 {
        seed = now() ^ (core::ptr::addr_of!(WEAK) as u64).rotate_left(32) | 1;
    }
    seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    WEAK.store(seed, Relaxed);
    let mut z = seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn weak_bytes(len: u64) -> Result<Vec<u8>> {
    if len > MOST {
        return Err(Error::msg("more random bytes asked for at once than the runner gives"));
    }
    let mut out = Vec::with_capacity(len as usize);
    while (out.len() as u64) < len {
        out.extend_from_slice(&weak().to_le_bytes());
    }
    out.truncate(len as usize);
    Ok(out)
}

/// The monotonic clock of `wasi:clocks` and the insecure random numbers of `wasi:random`, under the names in `imports` (those of
/// the component about to be linked). Nothing else: not the date and time, not the secret generator (they are refused when called).
pub fn add_clocks_and_random(linker: &mut Linker<()>, imports: &[String]) -> Result<()> {
    for name in imports {
        if name.starts_with(MONOTONIC) {
            let mut clock = linker.instance(name)?;
            clock.func_wrap("now", |_, (): ()| Ok((now(),)))?;
            clock.func_wrap("get-resolution", |_, (): ()| Ok((1u64,)))?;
            clock.func_wrap_concurrent("wait-until", |_: &Accessor<()>, (when,): (u64,)| {
                Box::pin(async move {
                    Pause(when).await;
                    Ok(())
                })
            })?;
            clock.func_wrap_concurrent("wait-for", |_: &Accessor<()>, (how_long,): (u64,)| {
                Box::pin(async move {
                    Pause(now().saturating_add(how_long)).await;
                    Ok(())
                })
            })?;
        } else if name.starts_with(INSECURE_SEED) {
            linker.instance(name)?.func_wrap("get-insecure-seed", |_, (): ()| Ok(((weak(), weak()),)))?;
        } else if name.starts_with(INSECURE) {
            let mut insecure = linker.instance(name)?;
            insecure.func_wrap("get-insecure-random-bytes", |_, (len,): (u64,)| Ok((weak_bytes(len)?,)))?;
            insecure.func_wrap("get-insecure-random-u64", |_, (): ()| Ok((weak(),)))?;
        }
    }
    Ok(())
}

/// A component loaded and made: its store and instance.
pub struct Loaded {
    store: Store<()>,
    instance: Instance,
    pub load_ns: u64,
    /// The names of what it imports.
    pub imports: Vec<String>,
}

/// Reads a file made by the compiler tool, gives it the clocks and random numbers and what `extra` adds, and instantiates.
/// Anything it imports that nobody gives becomes a trap when called, and is listed in `imports`.
pub fn load(engine: &Engine, bytes: &[u8], extra: &dyn Fn(&mut Linker<()>) -> Result<()>) -> Result<Loaded> {
    let start = now();
    // SAFETY: the file is the compiler tool's own, which this runner trusts as Wasmtime asks of a compiled file: it is run with
    // exactly the rights of the run, no more (docs/design-wasm-programs.md 1; it is never called sandboxed by WebAssembly).
    let component = unsafe { Component::deserialize(engine, bytes)? };
    let imports: Vec<String> = component.component_type().imports(engine).map(|(name, _)| name.to_string()).collect();
    let mut linker = Linker::<()>::new(engine);
    add_clocks_and_random(&mut linker, &imports)?;
    extra(&mut linker)?;
    linker.define_unknown_imports_as_traps(&component)?;
    let mut store = Store::new(engine, ());
    let instance = block_on(linker.instantiate_async(&mut store, &component))?;
    Ok(Loaded { store, instance, load_ns: now() - start, imports })
}

impl Loaded {
    /// Calls an export that takes nothing and gives a list of numbers.
    pub fn call_list(&mut self, name: &str) -> Result<Vec<u64>> {
        let f = self.instance.get_typed_func::<(), (Vec<u64>,)>(&mut self.store, name)?;
        let (list,) = block_on(self.store.run_concurrent(async |accessor| -> Result<(Vec<u64>,)> { f.call_concurrent(accessor, ()).await }))??;
        Ok(list)
    }

    /// Calls an export that takes a number and gives one. A trap is an `Err`: the runner goes on, a trap is a refusal.
    pub fn call_number(&mut self, name: &str, n: u32) -> Result<u32> {
        let f = self.instance.get_typed_func::<(u32,), (u32,)>(&mut self.store, name)?;
        let (r,) = block_on(self.store.run_concurrent(async |accessor| -> Result<(u32,)> { f.call_concurrent(accessor, (n,)).await }))??;
        Ok(r)
    }
}
