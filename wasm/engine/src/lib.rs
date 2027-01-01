//! The engine of the runner (docs/design-wasm-programs.md): Wasmtime without `std`, Pulley, components with async. No
//! virtual memory, no signals. One thread. The clock, the wait for a deadline and the stacks of the fibers are given by the
//! program that links this (`set_hooks`, `StackSource`). What W0 measured: docs/wasi-w0-results.md.
#![no_std]

extern crate alloc;

mod cli;
mod config;
mod exec;
mod filesystem;
mod host;
mod kind;
mod path;
mod stacks;
mod text;
mod tree;
mod volume;
mod wasi1;
mod wasi1_link;

use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};

use alloc::sync::Arc;
use wasmtime::{Config, Engine, Result};

/// The runtime itself, for the programs that link the engine: one dependency, one version.
pub use wasmtime;

pub use cli::{Cli, Exit};
pub use config::{STACK_LIMIT, STACK_SIZE, config};
pub use kind::is_component;
pub use exec::{Pause, block_on};
pub use filesystem::Fs;
pub use wasi1::{Host as Wasi1, Io as Wasi1Io};
pub use wasi1_link::{Started, load_module};
pub use volume::{Entry, Errno, MOST_OPEN, Root, STEP, Stat, Volume};
pub use host::{Loaded, add_clocks_and_random, escape, load, load_with, plain};
pub use stacks::{GUARD, StackSource, Stacks};

/// One thread, so two statics: slot 0 is the runtime's, slot 1 the async components' (wasmtime-platform.h).
static TLS: [AtomicPtr<u8>; 2] = [AtomicPtr::new(null_mut()), AtomicPtr::new(null_mut())];

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    hooks();
    TLS[slot].load(Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    hooks();
    TLS[slot].store(ptr, Relaxed)
}

/// What the program that links the engine gives it: functions, not a system's. The engine runs on one thread; `thread` says which
/// (any number that is the same for one thread and differs between two), and every entry the runtime makes into the platform
/// checks that it is still that one.
pub struct Hooks {
    /// A monotonic clock in nanoseconds.
    pub now: fn() -> u64,
    /// Called when everything waits; `until` is the earliest deadline of a pause under way (`u64::MAX` if none), and the
    /// function may sleep until then.
    pub idle: fn(until: u64),
    /// The number of the thread that is running.
    pub thread: fn() -> usize,
    /// Fills the whole buffer from Nacre's generator and says `true`, or says `false` (and what is in the buffer is not used): there is no
    /// weaker source to fall back on.
    pub random: fn(&mut [u8]) -> bool,
}

static HOOKS: AtomicPtr<Hooks> = AtomicPtr::new(null_mut());
/// The thread the engine runs on: set by `set_hooks`, checked by `hooks()`.
static THREAD: AtomicUsize = AtomicUsize::new(0);

/// Gives the engine its functions, once, from the thread that will run it. A second call, or none before use, ends the program.
pub fn set_hooks(hooks: &'static Hooks) {
    let first = HOOKS.compare_exchange(null_mut(), core::ptr::from_ref(hooks).cast_mut(), Relaxed, Relaxed);
    assert!(first.is_ok(), "set_hooks twice");
    THREAD.store((hooks.thread)(), Relaxed);
}

/// The hooks, from the thread they were set on: the engine is for one thread (Wasmtime's own locks panic when two meet), and
/// a call from another thread ends the program.
pub fn hooks() -> &'static Hooks {
    let at = HOOKS.load(Relaxed);
    assert!(!at.is_null(), "set_hooks first");
    // SAFETY: stored from a `&'static Hooks` by `set_hooks`, never changed.
    let hooks = unsafe { &*at };
    assert!((hooks.thread)() == THREAD.load(Relaxed), "the engine runs on one thread only");
    hooks
}

pub fn now() -> u64 {
    (hooks().now)()
}

/// What the program does when everything waits.
pub fn idle(until: u64) {
    (hooks().idle)(until)
}

/// The configuration of the runner: [`config`], with fiber stacks from `source` (a page unmapped below each, so that an overflow
/// of a host frame ends the domain instead of writing into the heap beside it).
pub fn run_config(source: Arc<dyn StackSource>) -> Result<Config> {
    let mut config = config()?;
    config.with_host_stack(Arc::new(Stacks::new(source)));
    Ok(config)
}

pub fn engine() -> Result<Engine> {
    Engine::new(&config()?)
}
