//! The engine of the runner (docs/design-wasm-programs.md): Wasmtime without `std`, Pulley, components with async. No
//! virtual memory, no signals. One thread. The clock, the wait for a deadline and the stacks of the fibers are given by the
//! program that links this (`set_hooks`, `StackSource`). What W0 measured: docs/wasi-w0-results.md.
#![no_std]

extern crate alloc;

mod cli;
mod exec;
mod filesystem;
mod host;
mod path;
mod stacks;
mod text;

use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};

use alloc::sync::Arc;
use wasmtime::{Config, Engine, Result};

/// The runtime itself, for the programs that link the engine: one dependency, one version.
pub use wasmtime;

pub use cli::{Cli, Exit};
pub use exec::{Pause, block_on};
pub use filesystem::{Entry, Errno, Fs, MOST_OPEN, Root, STEP, Stat, Volume};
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

/// The one configuration, used by the compiler tool and by the runner: they must agree. Fibers take their stacks from the
/// heap here; the runner uses [`run_config`] instead.
pub fn config() -> Result<Config> {
    let mut config = Config::new();
    config.target("pulley64")?;
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    // The compiler tool has virtual memory and would otherwise bake copy-on-write memory images into the file.
    config.memory_init_cow(false);
    // Without virtual memory a linear memory is heap, and the default 2 GiB "reserved for growth" would be asked of it.
    config.memory_reservation_for_growth(0);
    config.wasm_component_model_async(true);
    config.max_wasm_stack(STACK_LIMIT);
    config.async_stack_size(STACK_SIZE);
    Ok(config)
}

/// What the guest's own stack may use of a fiber stack, and the size of that stack. The rest is for the host's frames.
pub const STACK_LIMIT: usize = 256 << 10;
pub const STACK_SIZE: usize = 512 << 10;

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
