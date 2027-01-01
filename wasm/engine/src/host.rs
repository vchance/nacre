//! Loading a compiled component and giving it what a policy gives. Part 2a: the monotonic clock, and the random numbers that are
//! and the random numbers of Nacre's generator. What is not given is a plain refusal when called: every import the component has that is not defined here
//! (or by the caller) becomes a trap that names it (`define_unknown_imports_as_traps`), and the runner goes on.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use wasmtime::component::{Accessor, Component, Instance, Linker};
use wasmtime::{Engine, Error, Result, Store};

use crate::cli::{Cli, Exit, add_cli};
use crate::filesystem::{Fs, add_filesystem};
use crate::exec::{Pause, block_on};
use crate::{hooks, now};

/// The interfaces given, without version. The version is the one the component names, as long as it is a 0.3 one: a component
/// built against another release of 0.3 (the release candidates have dates in them) asks for another name, and this lets it start
/// or be refused for what it is, not for a string.
const MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.3.";
const INSECURE: &str = "wasi:random/insecure@0.3.";
const INSECURE_SEED: &str = "wasi:random/insecure-seed@0.3.";
const RANDOM: &str = "wasi:random/random@0.3.";
/// The most bytes a component may ask for at once.
const MOST: u64 = 64 << 10;

// Every number a component gets from `wasi:random` (the secret generator and the "insecure" one; its seed too, but see `seed`) comes from Nacre's generator
// (`Hooks::random`, which fills the whole buffer or says it could not) and from nothing else, the owner's decision of 2027-01-01: no number
// that can be guessed, so if there is no generator or it fails the call is an error, a trap that names what happened.

const NO_GENERATOR: &str = "this program asked for random numbers, and Nacre has no generator ready to give them";

/// `len` bytes from the generator, whole or an error.
fn draw(len: u64) -> Result<Vec<u8>> {
    if len > MOST {
        return Err(Error::msg("more random bytes asked for at once than the runner gives"));
    }
    let mut out = alloc::vec![0u8; len as usize];
    if !(hooks().random)(&mut out) {
        return Err(Error::msg(NO_GENERATOR));
    }
    Ok(out)
}

/// The seed for a hash map (`get-insecure-seed`): the WIT says it "may even be entirely deterministic", and Rust's `std` for WASI 0.3 takes
/// its `HashMap` keys from it, so a trap here would end every component with a map on a machine with no generator. So: the generator's
/// numbers when it gives them, otherwise what `std` does for a system with no source (the addresses of a stack and a heap value), which
/// only slows down an attacker's chosen collisions and is **no secret**, as `rust-std/sys/random.rs` does for Nacre's own `std`.
fn seed() -> (u64, u64) {
    if let Ok(bytes) = draw(16) {
        if let (Ok(a), Ok(b)) = (<[u8; 8]>::try_from(&bytes[..8]), <[u8; 8]>::try_from(&bytes[8..])) {
            return (u64::from_le_bytes(a), u64::from_le_bytes(b));
        }
    }
    let stack = 0u8;
    let heap = alloc::boxed::Box::new(0u8);
    (core::ptr::from_ref(&stack).addr() as u64, core::ptr::from_ref(&*heap).addr() as u64)
}

fn draw_u64() -> Result<u64> {
    let bytes = draw(8)?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| Error::msg(NO_GENERATOR))?))
}

/// The monotonic clock of `wasi:clocks` and the random numbers of `wasi:random` (the secret generator, the insecure one and its seed, all from
/// Nacre's generator), under the names in `imports` (those of the component about to be linked). Nothing else: not the date and time.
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
            linker.instance(name)?.func_wrap("get-insecure-seed", |_, (): ()| Ok((seed(),)))?;
        } else if name.starts_with(INSECURE) {
            let mut insecure = linker.instance(name)?;
            insecure.func_wrap("get-insecure-random-bytes", |_, (len,): (u64,)| Ok((draw(len)?,)))?;
            insecure.func_wrap("get-insecure-random-u64", |_, (): ()| Ok((draw_u64()?,)))?;
        } else if name.starts_with(RANDOM) {
            let mut random = linker.instance(name)?;
            random.func_wrap("get-random-bytes", |_, (len,): (u64,)| Ok((draw(len)?,)))?;
            random.func_wrap("get-random-u64", |_, (): ()| Ok((draw_u64()?,)))?;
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
    let instance = block_on(linker.instantiate_async(&mut store, &component))??;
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
