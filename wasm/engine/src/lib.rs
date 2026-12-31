//! The engine of the runner (docs/design-wasm-programs.md): Wasmtime without `std`, Pulley, components with async. No
//! virtual memory, no signals. One thread. The clock and the wait for a deadline are given by the program that links this
//! (`set_hooks`). What W0 measured: docs/wasi-w0-results.md.
#![no_std]

use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};

use wasmtime::{Config, Engine, Result};

/// One thread, so two statics: slot 0 is the runtime's, slot 1 the async components' (wasmtime-platform.h).
static TLS: [AtomicPtr<u8>; 2] = [AtomicPtr::new(null_mut()), AtomicPtr::new(null_mut())];

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    TLS[slot].load(Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    TLS[slot].store(ptr, Relaxed)
}

static NOW: AtomicUsize = AtomicUsize::new(0);
static IDLE: AtomicUsize = AtomicUsize::new(0);

/// `now`: a monotonic clock in nanoseconds. `idle(until)`: called when everything waits; `until` is the earliest deadline
/// of a pause under way (`u64::MAX` if none), and the hook may sleep until then.
pub fn set_hooks(now: fn() -> u64, idle: fn(u64)) {
    NOW.store(now as usize, Relaxed);
    IDLE.store(idle as usize, Relaxed);
}

pub fn now() -> u64 {
    let at = NOW.load(Relaxed);
    assert!(at != 0, "set_hooks first");
    // SAFETY: stored from a `fn() -> u64` by `set_hooks`.
    let f: fn() -> u64 = unsafe { core::mem::transmute::<usize, fn() -> u64>(at) };
    f()
}

/// What the program does when everything waits.
pub fn idle(until: u64) {
    let at = IDLE.load(Relaxed);
    if at != 0 {
        // SAFETY: stored from a `fn(u64)` by `set_hooks`.
        let f: fn(u64) = unsafe { core::mem::transmute::<usize, fn(u64)>(at) };
        f(until)
    }
}

/// The one configuration, used by the compiler tool and by the runner: they must agree.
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
    config.max_wasm_stack(256 << 10);
    config.async_stack_size(512 << 10);
    Ok(config)
}

pub fn engine() -> Result<Engine> {
    Engine::new(&config()?)
}
