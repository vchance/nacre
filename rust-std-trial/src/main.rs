//! `w0-compile in.wasm out.cwasm`: a component compiled for Pulley with the runner's own configuration.

#[cfg(target_os = "linux")]
mod counted {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    pub static NOW: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);
    struct Counted;
    // SAFETY: the system's allocator, with a count.
    unsafe impl GlobalAlloc for Counted {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let now = NOW.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now, Relaxed);
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
            NOW.fetch_sub(layout.size(), Relaxed);
            unsafe { System.dealloc(block, layout) }
        }
    }
    #[global_allocator]
    static HEAP: Counted = Counted;
}

fn main() -> wasmtime::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut config = wasmtime::Config::new();
    config.target("pulley64")?;
    config.signals_based_traps(false);
    config.memory_reservation(0);
    config.memory_guard_size(0);
    config.memory_init_cow(false);
    config.memory_reservation_for_growth(0);
    config.wasm_component_model_async(true);
    #[cfg(feature = "runtime")]
    {
        config.max_wasm_stack(256 << 10);
        config.async_stack_size(512 << 10);
    }
    let engine = wasmtime::Engine::new(&config)?;
    let wasm = std::fs::read(&args[1])?;
    let compiled = engine.precompile_component(&wasm)?;
    std::fs::write(&args[2], &compiled)?;
    println!("{}: {} bytes -> {}: {} bytes", args[1], wasm.len(), args[2], compiled.len());
    #[cfg(target_os = "linux")]
    println!("peak heap asked for: {} bytes", counted::PEAK.load(std::sync::atomic::Ordering::Relaxed));
    Ok(())
}
