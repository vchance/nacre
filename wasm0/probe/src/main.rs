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

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let engine = w0_engine::engine();
    if let Ok(engine) = &engine {
        // SAFETY: not a file at all; the load must refuse it, and that is all this is for.
        let loaded = unsafe { w0_engine::load(engine, black_box(&[])) };
        black_box(&loaded);
    }
    black_box(&engine);
    loop {}
}
