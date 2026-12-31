//! Only to have a linked file whose size means something: it makes the engine and tries to load a file.
#![no_std]
#![no_main]
extern crate alloc;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::hint::black_box;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const SIZE: usize = 16 << 20;

#[repr(align(4096))]
struct Arena(UnsafeCell<[u8; SIZE]>);
// SAFETY: handed out once, by `Bump`, with an atomic counter.
unsafe impl Sync for Arena {}
static ARENA: Arena = Arena(UnsafeCell::new([0; SIZE]));
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Bump;
// SAFETY: blocks do not overlap; nothing is ever given back.
unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut at = NEXT.load(Relaxed);
        loop {
            let start = at.next_multiple_of(layout.align());
            let end = start + layout.size();
            if end > SIZE {
                return core::ptr::null_mut();
            }
            match NEXT.compare_exchange(at, end, Relaxed, Relaxed) {
                // SAFETY: inside the arena.
                Ok(_) => return unsafe { (ARENA.0.get() as *mut u8).add(start) },
                Err(now) => at = now,
            }
        }
    }
    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

#[global_allocator]
static HEAP: Bump = Bump;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn zero() -> u64 {
    0
}
fn nop(_: u64) {}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    w0_engine::set_hooks(zero, nop);
    let engine = w0_engine::engine();
    if let Ok(engine) = &engine {
        // Not a file at all: the load must refuse it. The calls are here so that their code is in the program.
        if let Ok(mut loaded) = w0_engine::load(engine, black_box(&[])) {
            black_box(loaded.run_calc(&w0_engine::CalcParams { fib: 10, sieve: 100, checksum: 100 }).is_ok());
            black_box(loaded.run_wait().is_ok());
            black_box(loaded.run_failing("x", None).is_ok());
        }
    }
    black_box(&engine);
    loop {}
}
