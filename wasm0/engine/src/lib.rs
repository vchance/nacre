//! The engine of W0: Wasmtime without `std`, Pulley, components with async. No virtual memory, no signals.
//! One thread. The clock and the wait for a deadline are given by the program that links this (`set_hooks`).
#![no_std]
extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::future::Future;
use core::hint::black_box;
use core::pin::{Pin, pin};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};
use core::task::{Context, Poll, Waker};

use wasmtime::component::{Accessor, Component, Instance, Linker};
use wasmtime::{Config, Engine, Result, Store};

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

fn idle(until: u64) {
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

/// Wakers of the pauses under way, with their deadlines. One thread only: `Pause::poll` and `block_on` never run
/// at the same moment, so nothing else touches the list.
struct Timers(core::cell::UnsafeCell<Vec<(u64, Waker)>>);
// SAFETY: see above; the engine runs on one thread.
unsafe impl Sync for Timers {}
static TIMERS: Timers = Timers(core::cell::UnsafeCell::new(Vec::new()));

/// Wakes every pause whose time has come; true if there was one.
fn wake_due() -> bool {
    let now = now();
    // SAFETY: one thread, and not inside `Pause::poll`.
    let timers = unsafe { &mut *TIMERS.0.get() };
    let mut woke = false;
    let mut i = 0;
    while i < timers.len() {
        if timers[i].0 <= now {
            timers.swap_remove(i).1.wake();
            woke = true;
        } else {
            i += 1;
        }
    }
    woke
}

/// Runs a future to its end on this thread. When it waits, wakes what is due, or else calls `idle`.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        if !wake_due() {
            // SAFETY: one thread, and not inside `Pause::poll`.
            let until = unsafe { &*TIMERS.0.get() }.iter().map(|t| t.0).min().unwrap_or(u64::MAX);
            idle(until);
        }
    }
}

struct Pause(u64);

impl Future for Pause {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if now() >= self.0 {
            return Poll::Ready(());
        }
        // SAFETY: one thread, and not inside `wake_due`.
        unsafe { &mut *TIMERS.0.get() }.push((self.0, cx.waker().clone()));
        Poll::Pending
    }
}

/// A component loaded and made: its store and instance.
pub struct Loaded {
    store: Store<()>,
    instance: Instance,
    pub load_ns: u64,
    pub imports: Vec<String>,
}

/// Reads a file made by `w0-compile`, links our `pause`, and instantiates. Anything the component imports that we
/// do not give becomes a trap when called, and is listed in `imports`.
pub fn load(engine: &Engine, bytes: &[u8]) -> Result<Loaded> {
    let start = now();
    // SAFETY: the file is the compiler tool's own, which this runner trusts as Wasmtime asks (design-wasi.md 2).
    let component = unsafe { Component::deserialize(engine, bytes)? };
    let imports = component.component_type().imports(engine).map(|(name, _)| name.to_string()).collect();
    let mut linker = Linker::<()>::new(engine);
    linker.root().func_wrap_concurrent("pause", |_accessor: &Accessor<()>, (ms,): (u32,)| {
        Box::pin(async move {
            Pause(now() + u64::from(ms) * 1_000_000).await;
            Ok(())
        })
    })?;
    linker.define_unknown_imports_as_traps(&component)?;
    let mut store = Store::new(engine, ());
    let instance = block_on(linker.instantiate_async(&mut store, &component))?;
    Ok(Loaded { store, instance, load_ns: now() - start, imports })
}

pub struct CalcParams {
    pub fib: u32,
    pub sieve: u32,
    pub checksum: u32,
}

pub struct CalcReport {
    pub add: u32,
    pub add_ns: u64,
    /// Results of fib, sieve, checksum, from Pulley and native.
    pub pulley: [u64; 3],
    pub native: [u64; 3],
    pub pulley_ns: [u64; 3],
    pub native_ns: [u64; 3],
}

pub struct WaitReport {
    pub first: u32,
    pub elapsed_ns: u64,
}

impl Loaded {
    pub fn run_calc(&mut self, p: &CalcParams) -> Result<CalcReport> {
        let add = self.instance.get_typed_func::<(u32, u32), (u32,)>(&mut self.store, "add")?;
        let fib = self.instance.get_typed_func::<(u32,), (u64,)>(&mut self.store, "fib")?;
        let sieve = self.instance.get_typed_func::<(u32,), (u32,)>(&mut self.store, "sieve")?;
        let checksum = self.instance.get_typed_func::<(u32,), (u32,)>(&mut self.store, "checksum")?;
        let (fib_n, sieve_n, sum_n) = (p.fib, p.sieve, p.checksum);
        let (added, add_ns, pulley, pulley_ns) = block_on(self.store.run_concurrent(async |accessor| -> Result<(u32, u64, [u64; 3], [u64; 3])> {
            let t = now();
            let (added,) = add.call_concurrent(accessor, (2, 3)).await?;
            let add_ns = now() - t;
            let t = now();
            let (f,) = fib.call_concurrent(accessor, (fib_n,)).await?;
            let t1 = now();
            let (s,) = sieve.call_concurrent(accessor, (sieve_n,)).await?;
            let t2 = now();
            let (c,) = checksum.call_concurrent(accessor, (sum_n,)).await?;
            let t3 = now();
            Ok((added, add_ns, [f, u64::from(s), u64::from(c)], [t1 - t, t2 - t1, t3 - t2]))
        }))??;
        let t = now();
        let f = w0_bench::fib(black_box(fib_n));
        let t1 = now();
        let s = w0_bench::sieve(black_box(sieve_n));
        let t2 = now();
        let c = w0_bench::checksum(black_box(sum_n));
        let t3 = now();
        Ok(CalcReport {
            add: added,
            add_ns,
            pulley,
            native: [black_box(f), u64::from(black_box(s)), u64::from(black_box(c))],
            pulley_ns,
            native_ns: [t1 - t, t2 - t1, t3 - t2],
        })
    }

    /// Calls an export that must fail, and says how it failed. The runner goes on: a trap is a refusal.
    pub fn run_failing(&mut self, name: &str, deep: Option<u32>) -> Result<String> {
        let leave = self.instance.get_typed_func::<(), ()>(&mut self.store, "leave");
        let down = self.instance.get_typed_func::<(u32,), (u32,)>(&mut self.store, "deep");
        let said = match deep {
            None => {
                let f = leave?;
                block_on(self.store.run_concurrent(async |accessor| -> Result<()> { f.call_concurrent(accessor, ()).await }))
            }
            Some(n) => {
                let f = down?;
                block_on(self.store.run_concurrent(async |accessor| -> Result<()> { f.call_concurrent(accessor, (n,)).await.map(|_| ()) }))
            }
        };
        Ok(match said {
            Ok(Ok(())) => format!("{name}: returned, which is wrong"),
            Ok(Err(e)) | Err(e) => format!("{name}: refused: {e:#}"),
        })
    }

    pub fn run_wait(&mut self) -> Result<WaitReport> {
        let run = self.instance.get_typed_func::<(), (u32,)>(&mut self.store, "run")?;
        let (first, elapsed_ns) = block_on(self.store.run_concurrent(async |accessor| -> Result<(u32, u64)> {
            let t = now();
            let (v,) = run.call_concurrent(accessor, ()).await?;
            Ok((v, now() - t))
        }))??;
        Ok(WaitReport { first, elapsed_ns })
    }
}
