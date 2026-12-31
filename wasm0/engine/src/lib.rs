//! The engine of W0: Wasmtime without `std`, Pulley, components with async. No virtual memory, no signals.
#![no_std]
extern crate alloc;

use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use wasmtime::component::Component;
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

pub fn engine() -> Result<Engine> {
    let mut config = Config::new();
    #[cfg(feature = "target-call")]
    config.target("pulley64")?;
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.wasm_component_model_async(true);
    Engine::new(&config)
}

/// # Safety
/// `bytes` must be a file this engine's compiler wrote: Wasmtime trusts it.
pub unsafe fn load(engine: &Engine, bytes: &[u8]) -> Result<Component> {
    unsafe { Component::deserialize(engine, bytes) }
}
