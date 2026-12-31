//! Loading a compiled component and giving it what a policy gives. Part 2a: the monotonic clock, and the random numbers that are
//! not meant for secrets. What is not given is a plain refusal when called: every import the component has that is not defined here
//! (or by the caller) becomes a trap that names it (`define_unknown_imports_as_traps`), and the runner goes on.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use wasmtime::component::{Accessor, Component, Instance, Linker};
use wasmtime::{Engine, Error, Result, Store};

use crate::cli::{Cli, Exit, add_cli};
use crate::filesystem::{Fs, add_filesystem};
use crate::exec::{Pause, block_on};
use crate::now;

/// The interfaces given, without version. The version is the one the component names, as long as it is a 0.3 one: a component
/// built against another release of 0.3 (the release candidates have dates in them) asks for another name, and this lets it start
/// or be refused for what it is, not for a string.
const MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.3.";
const INSECURE: &str = "wasi:random/insecure@0.3.";
const INSECURE_SEED: &str = "wasi:random/insecure-seed@0.3.";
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
                    Pause::new(when).await;
                    Ok(())
                })
            })?;
            clock.func_wrap_concurrent("wait-for", |_: &Accessor<()>, (how_long,): (u64,)| {
                Box::pin(async move {
                    Pause::new(now().saturating_add(how_long)).await;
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
    /// The name it exports `wasi:cli/run` under, if it does: a command.
    run_name: Option<String>,
}

/// Reads a file made by the compiler tool, gives it the clocks and random numbers and what `extra` adds, and instantiates.
/// Anything it imports that nobody gives becomes a trap when called, and is listed in `imports`.
///
/// # Safety
/// `bytes` must be a file made by our compiler tool (`nacre_wasm_engine::config`, Pulley), or one a person chose to trust:
/// Wasmtime runs it as native code is run, with all the rights of the program, and checks nothing of it
/// (docs/design-wasm-programs.md section 1). It is not sandboxed by WebAssembly.
pub unsafe fn load(engine: &Engine, bytes: &[u8], cli: Option<&Arc<Cli>>, extra: &dyn Fn(&mut Linker<()>) -> Result<()>) -> Result<Loaded> {
    // SAFETY: the caller's.
    unsafe { load_with(engine, bytes, cli, None, extra) }
}

/// As [`load`], and gives the component `wasi:filesystem` over the folders of `fs`, if there are any.
///
/// # Safety
/// As [`load`].
pub unsafe fn load_with(
    engine: &Engine,
    bytes: &[u8],
    cli: Option<&Arc<Cli>>,
    fs: Option<&Arc<Fs>>,
    extra: &dyn Fn(&mut Linker<()>) -> Result<()>,
) -> Result<Loaded> {
    let start = now();
    // SAFETY: the caller's: the file is trusted as a native program is.
    let component = unsafe { Component::deserialize(engine, bytes)? };
    let imports: Vec<String> = component.component_type().imports(engine).map(|(name, _)| name.to_string()).collect();
    let mut linker = Linker::<()>::new(engine);
    add_clocks_and_random(&mut linker, &imports)?;
    if let Some(cli) = cli {
        add_cli(&mut linker, &imports, cli)?;
    }
    if let Some(fs) = fs {
        add_filesystem(&mut linker, &imports, fs)?;
    }
    let run_name = component.component_type().exports(engine).map(|(name, _)| name).find(|name| name.starts_with("wasi:cli/run@0.3.")).map(ToString::to_string);
    extra(&mut linker)?;
    linker.define_unknown_imports_as_traps(&component)?;
    let mut store = Store::new(engine, ());
    // TEMPORARY (to see which names a component that cannot be linked imports): the list is added to what is said.
    let made = block_on(linker.instantiate_async(&mut store, &component))?;
    let instance = match made {
        Ok(instance) => instance,
        Err(e) if e.root_cause().downcast_ref::<Exit>().is_some() => return Err(e),
        Err(e) => {
            let list: Vec<&str> = imports.iter().filter(|n| n.starts_with("wasi:filesystem")).map(String::as_str).collect();
            return Err(Error::msg(alloc::format!("{} [imports {}]", e.root_cause(), list.join(" "))));
        }
    };
    Ok(Loaded { store, instance, load_ns: now() - start, imports, run_name })
}

impl Loaded {
    /// Runs a command: the component's `wasi:cli/run`. Gives the exit status (0 for `ok`, 1 for `error`, or the code of
    /// `exit-with-code`). A trap, or a component that is no command, is an `Err`: a refusal, for [`plain`] to say.
    pub fn run_command(&mut self) -> Result<u32> {
        let name = self.run_name.clone().ok_or_else(|| Error::msg("the component has no `wasi:cli/run`: it is not a command"))?;
        let missing = || Error::msg("the component's `wasi:cli/run` has no `run`");
        let instance = self.instance.get_export_index(&mut self.store, None, &name).ok_or_else(missing)?;
        let run = self.instance.get_export_index(&mut self.store, Some(&instance), "run").ok_or_else(missing)?;
        let f = self.instance.get_typed_func::<(), (core::result::Result<(), ()>,)>(&mut self.store, &run)?;
        let said = block_on(self.store.run_concurrent(async |accessor| -> Result<(core::result::Result<(), ()>,)> {
            f.call_concurrent(accessor, ()).await
        }));
        match said.and_then(|r| r).and_then(|r| r) {
            Ok((result,)) => Ok(u32::from(result.is_err())),
            Err(e) => match e.root_cause().downcast_ref::<Exit>() {
                Some(Exit(code)) => Ok(*code),
                None => Err(e),
            },
        }
    }

    /// Calls an export that takes nothing and gives a list of numbers.
    pub fn call_list(&mut self, name: &str) -> Result<Vec<u64>> {
        let f = self.instance.get_typed_func::<(), (Vec<u64>,)>(&mut self.store, name)?;
        let (list,) = block_on(self.store.run_concurrent(async |accessor| -> Result<(Vec<u64>,)> { f.call_concurrent(accessor, ()).await }))???;
        Ok(list)
    }

    /// Calls an export that takes a number and gives one. A trap is an `Err`: the runner goes on, a trap is a refusal.
    pub fn call_number(&mut self, name: &str, n: u32) -> Result<u32> {
        let f = self.instance.get_typed_func::<(u32,), (u32,)>(&mut self.store, name)?;
        let (r,) = block_on(self.store.run_concurrent(async |accessor| -> Result<(u32,)> { f.call_concurrent(accessor, (n,)).await }))???;
        Ok(r)
    }
}

pub use crate::text::escape;

/// An error as one plain line for a person: for an import that was not given, what the component asked for; for a trap, its
/// reason; no backtrace. Escaped (see [`escape`]).
pub fn plain(e: &Error) -> String {
    crate::text::line(&alloc::format!("{}", e.root_cause()))
}
