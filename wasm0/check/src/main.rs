//! Step 1b: the no_std engine (Pulley, no virtual memory, no signals) in a Linux program that supplies the clock
//! and counts the heap. Runs the two components the compiler tool wrote. Prints; fails on a wrong answer.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;
// SAFETY: forwards to the system allocator and only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        CURRENT.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(p, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, new) };
        if !q.is_null() {
            CURRENT.fetch_sub(layout.size(), Relaxed);
            let now = CURRENT.fetch_add(new, Relaxed) + new;
            PEAK.fetch_max(now, Relaxed);
        }
        q
    }
}

#[global_allocator]
static HEAP: Counting = Counting;

static START: OnceLock<Instant> = OnceLock::new();

fn now() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn idle(until: u64) {
    let wait = until.saturating_sub(now()).clamp(10_000, 1_000_000);
    std::thread::sleep(Duration::from_nanos(wait));
}

fn kib(n: usize) -> String {
    format!("{} KiB", n / 1024)
}

fn heap(what: &str) {
    println!("heap {what}: now {}, peak {}", kib(CURRENT.load(Relaxed)), kib(PEAK.load(Relaxed)));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    now();
    w0_engine::set_hooks(now, idle);
    heap("at the start");
    let engine = w0_engine::engine().expect("engine");
    heap("engine made");

    let calc = std::fs::read(&args[1]).expect("calc.cwasm");
    println!("== calc: {} bytes compiled for Pulley", calc.len());
    PEAK.store(CURRENT.load(Relaxed), Relaxed);
    let mut loaded = w0_engine::load(&engine, &calc).expect("load calc");
    println!("imports of the component: {:?}", loaded.imports);
    println!("load (deserialize, link, instantiate): {} us", loaded.load_ns / 1000);
    heap("calc loaded, nothing run");
    let p = w0_engine::CalcParams { fib: 30, sieve: 1_000_000, checksum: 1 << 20 };
    let r = loaded.run_calc(&p).expect("run calc");
    heap("after calc");
    println!("add(2,3) = {} in {} us", r.add, r.add_ns / 1000);
    let names = ["fib(30)", "sieve(1e6)", "checksum(1MiB)"];
    for i in 0..3 {
        let ratio10 = r.pulley_ns[i] * 10 / r.native_ns[i].max(1);
        println!(
            "{}: pulley {} = {} us, native {} = {} us, ratio {}.{}x",
            names[i], r.pulley[i], r.pulley_ns[i] / 1000, r.native[i], r.native_ns[i] / 1000, ratio10 / 10, ratio10 % 10
        );
    }
    assert_eq!(r.add, 5);
    assert_eq!(r.pulley, r.native, "Pulley and native disagree");
    drop(loaded);

    // A trap is a refusal, and the runner lives on: each on an instance of its own.
    for (name, deep) in [("leave (an unlinked wasi:cli/exit)", None), ("deep(100000000) (the guest's stack)", Some(100_000_000))] {
        let mut l = w0_engine::load(&engine, &calc).expect("load calc again");
        let said = l.run_failing(name, deep).expect("run failing");
        println!("{said}");
        assert!(said.contains("refused"), "{said}");
    }
    heap("after the two refusals");

    let wait = std::fs::read(&args[2]).expect("wait.cwasm");
    println!("== wait: {} bytes compiled for Pulley", wait.len());
    PEAK.store(CURRENT.load(Relaxed), Relaxed);
    let mut loaded = w0_engine::load(&engine, &wait).expect("load wait");
    println!("imports of the component: {:?}", loaded.imports);
    println!("load: {} us", loaded.load_ns / 1000);
    heap("wait loaded, nothing run");
    let w = loaded.run_wait().expect("run wait");
    heap("after wait");
    println!("wait: first to end = {} ms (want 100), total {} ms (want about 200, not 300)", w.first, w.elapsed_ns / 1_000_000);
    assert_eq!(w.first, 100);
    assert!(w.elapsed_ns < 270_000_000, "the two pauses did not overlap");
    println!("OK");
}
