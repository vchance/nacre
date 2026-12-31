//! The stacks of the fibers (docs/design-wasm-programs.md section 2.2, the condition for the runner). In a build with no virtual memory
//! Wasmtime would make a fiber stack from the heap with nothing below it. Here each is memory of its own, mapped at a place in
//! this program's windows with one page below it that is never mapped: a host frame that goes past the bottom touches that page,
//! which is a fault, and a fault ends the domain (docs/faults.md section 1). No `mprotect` is needed, because the guard is a
//! hole and not a permission.

use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::{AcqRel, Relaxed}};

use nacre_rt::mapping::Spot;
use nacre_wasm_engine::{GUARD, StackSource};

/// The fibers that may be alive at once. The runner makes one for each call that runs, and calls do not overlap in part 2a.
pub const SLOTS: usize = 8;
/// What the engine asks for (`nacre_wasm_engine::STACK_SIZE`).
pub const STACK_BYTES: usize = nacre_wasm_engine::STACK_SIZE;
/// What a slot holds: a little more than that, in case Wasmtime asks for more than the configured size.
const CAPACITY: usize = STACK_BYTES + (64 << 10);
const STRIDE: usize = GUARD + CAPACITY;
/// Where the stacks are: slot `i` at `i * STRIDE`, its guard page first.
pub const SPOT: Spot = nacre_rt::spot!(0x8000_0000, SLOTS * STRIDE);
pub const SPOTS: &[Spot] = &[SPOT];
const _: () = assert!(nacre_rt::mapping::apart(&[SPOTS, nacre_rt::SPOTS]));

static USED: AtomicU32 = AtomicU32::new(0);
static MEMORY: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static BYTES: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
/// The most any stack was seen to have written, from the bottom up: the first word that is not zero.
static HIGH: AtomicUsize = AtomicUsize::new(0);

/// The stacks of this program, for the engine.
pub struct Source;

fn written(range: &Range<usize>) -> usize {
    let words = (range.end - range.start) / 8;
    let untouched = (0..words)
        .take_while(|i| {
            let at = (range.start + i * 8) as *const u64;
            // SAFETY: the range is a mapped stack of this program, readable and aligned; what is read is below the deepest frame or
            // not looked at, and nothing else writes it while this thread reads.
            unsafe { at.read_volatile() == 0 }
        })
        .count();
    (range.end - range.start) - untouched * 8
}

impl StackSource for Source {
    fn take(&self, size: usize) -> Option<Range<usize>> {
        if size == 0 || size > CAPACITY {
            return None;
        }
        let bytes = size.next_multiple_of(4096);
        for i in 0..SLOTS {
            let bit = 1 << i;
            if USED.fetch_or(bit, AcqRel) & bit != 0 {
                continue;
            }
            let free = || {
                USED.fetch_and(!bit, AcqRel);
            };
            let memory = match nacre_rt::allocate(bytes / 4096) {
                Ok(memory) => memory,
                Err(why) => {
                    // Said, because the engine's own words (no stack to give) do not say which.
                    nacre_rt::println!(
                        "runner: a fiber stack of {} KiB could not be allocated: {why:?} (heap mapped {} KiB, stacks in use {:#x})",
                        bytes / 1024,
                        nacre_rt::heap::mapped() / 1024,
                        USED.load(Relaxed)
                    );
                    free();
                    return None;
                }
            };
            if let Err(why) = nacre_rt::map(memory, SPOT.part(i * STRIDE + GUARD, bytes)) {
                nacre_rt::println!("runner: a fiber stack could not be mapped: {why:?}");
                let _ = nacre_rt::delete(memory);
                free();
                return None;
            }
            MEMORY[i].store(memory, Relaxed);
            BYTES[i].store(bytes, Relaxed);
            let start = SPOT.here() + i * STRIDE + GUARD;
            return Some(start..start + bytes);
        }
        None
    }

    fn give(&self, range: Range<usize>) {
        let i = (range.start - GUARD - SPOT.here()) / STRIDE;
        HIGH.fetch_max(written(&range), Relaxed);
        // The object goes with its mapping, and its pages go back to the budget: the next stack is new, and zero.
        let _ = nacre_rt::delete(MEMORY[i].load(Relaxed));
        BYTES[i].store(0, Relaxed);
        USED.fetch_and(!(1 << i), AcqRel);
    }
}

/// The slot an address is in and the top of its stack, if it is on a stack of this pool that is alive.
fn stack_of(address: usize) -> Option<(usize, usize)> {
    let offset = address.checked_sub(SPOT.here())?;
    let i = offset / STRIDE;
    if i >= SLOTS {
        return None;
    }
    let bytes = BYTES[i].load(Relaxed);
    let start = SPOT.here() + i * STRIDE + GUARD;
    (bytes != 0 && address >= start && address < start + bytes).then_some((i, start + bytes))
}

/// How many bytes below the top of its stack `address` is, if it is on one: what the frames from the first of the fiber to
/// that address use.
pub fn depth_of(address: usize) -> Option<usize> {
    stack_of(address).map(|(_, top)| top - address)
}

/// The most that any stack has had written, in bytes from its top (live stacks are looked at now, the others when they went).
pub fn high_water() -> usize {
    let mut most = HIGH.load(Relaxed);
    for (i, bytes) in BYTES.iter().enumerate() {
        let bytes = bytes.load(Relaxed);
        if bytes != 0 {
            let start = SPOT.here() + i * STRIDE + GUARD;
            most = most.max(written(&(start..start + bytes)));
        }
    }
    most
}

/// The guard page below the stack that `address` is on: the one page nobody maps.
pub fn guard_of(address: usize) -> Option<Range<usize>> {
    let (i, _) = stack_of(address)?;
    let start = SPOT.here() + i * STRIDE;
    Some(start..start + GUARD)
}
