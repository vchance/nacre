//! The `unsafe` of `translate` but for Wasmtime's hooks (hooks.rs): what `std` has no safe way to do, each with why.
//!
//! - A system call, to use the two objects below: `std` offers none.
//! - Mapping the input and the output, memory objects the parent handed over.
//! - A stack of the program's own for the compiler, whose recursion goes with its input and is not bounded by the 512 KiB
//!   a program is started with. Below it nothing is mapped, so running over it is a fault, not a write into the heap.
//! - A count of the heap, which needs an allocator of its own around `std`'s.

use core::arch::asm;
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// The input is mapped, and the stack, somewhere in the 512 MiB from here, in program memory (from 0x4000_0000_0000,
/// 512 GiB of it). A parent places image, stack and heap below 384 GiB and starts the mapping windows below 448 GiB
/// (`loader::place`); what a program then puts in its windows is near their start.
const INPUT_AT: usize = 0x4000_0000_0000 + (500 << 30);
const OUTPUT_AT: usize = 0x4000_0000_0000 + (502 << 30);
const STACK_AT: usize = 0x4000_0000_0000 + (501 << 30);

/// A page's offset below 512 MiB, as random as where the heap starts, which the parent draws: a start block gives a
/// program built with `std` no random bytes of its own. `which` gives each use other bits of it.
fn shift(which: u32) -> usize {
    let on_the_heap = Box::new(0u8);
    let page = (&raw const *on_the_heap) as u64 >> 12;
    let mixed = (page ^ u64::from(which)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((mixed >> 47) as usize) << 12
}
/// The most bytes of input: what the shell hands over of files.
const MOST: usize = 4 << 20;
/// The most bytes of output: what the object holds after its length, and the most of a component the runner takes.
pub const OUTPUT_MOST: usize = 4 << 20;

/// One system call: its status.
///
/// # Safety
/// The call must change no memory that something here relies on.
unsafe fn syscall(number: u64, a: u64, b: u64, c: u64) -> u64 {
    let status: u64;
    // SAFETY: the caller's; the kernel changes only the registers named.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => status,
            inlateout("rdi") a => _,
            inlateout("rsi") b => _,
            inlateout("rdx") c => _,
            inlateout("r10") 0u64 => _,
            inlateout("r8") 0u64 => _,
            inlateout("r9") 0u64 => _,
            inlateout("r12") 0u64 => _,
            inlateout("r13") 0u64 => _,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    status
}

/// Maps the input handed over in `slot`: its bytes, which nothing writes.
pub fn map_input(slot: u64) -> Result<&'static [u8], &'static str> {
    let at = INPUT_AT + shift(1);
    // SAFETY: maps at an address where nothing is; once, as `main` calls it.
    if unsafe { syscall(abi::call::MAP, slot, at as u64, 0) } != abi::status::OK {
        return Err("the input could not be mapped");
    }
    // SAFETY: the parent made the object with its length in the first eight bytes and the file after it, and the
    // capability has no right to write, so nothing changes it. The parent is trusted for the length; it is held to the
    // most a file handed over has.
    unsafe {
        let length = (at as *const u64).read() as usize;
        if length > MOST {
            return Err("the input is larger than 4 MiB, which is the most a file handed over has");
        }
        Ok(core::slice::from_raw_parts((at + 8) as *const u8, length))
    }
}

/// Maps the output handed over in `slot` and writes `bytes` to it, their length last: the shell makes the file when the
/// program ends with code 0. `bytes` are no more than [`OUTPUT_MOST`].
pub fn write_output(slot: u64, bytes: &[u8]) -> Result<(), &'static str> {
    let at = OUTPUT_AT + shift(3);
    // SAFETY: maps at an address where nothing is; once, as `main` calls it.
    if unsafe { syscall(abi::call::MAP, slot, at as u64, 0) } != abi::status::OK {
        return Err("the output could not be mapped");
    }
    // SAFETY: the parent made the object and wrote its size, header included, into its first eight bytes; it is mapped
    // with the right to write, and read by the parent only when this program has ended or its console is elsewhere, and
    // then as it finds it. The room is held to the most an output has.
    unsafe {
        let room = (at as *const u64).read().saturating_sub(8).min(OUTPUT_MOST as u64) as usize;
        if bytes.len() > room {
            return Err("the output has no room for the result");
        }
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (at + 8) as *mut u8, bytes.len());
        (at as *mut u64).write_volatile(bytes.len() as u64);
    }
    Ok(())
}

/// Whether the program's budget pays for `bytes` more, now: asked by making an object of that size and giving it back.
pub fn memory_for(bytes: usize) -> bool {
    let Some(slot) = new_object(bytes.div_ceil(4096)) else { return false };
    // SAFETY: the object is mapped nowhere.
    unsafe { syscall(abi::call::DELETE, slot, 0, 0) };
    true
}

/// A new memory object of `pages` pages, if the budget pays for it: its slot.
fn new_object(pages: usize) -> Option<u64> {
    // A free place in the table: what the parent gave is at its start, and `std`'s heap takes from its end.
    for slot in 16..abi::BUDGET_SLOT as u64 {
        // SAFETY: makes a memory object and maps nothing.
        match unsafe { syscall(abi::call::ALLOCATE, abi::BUDGET_SLOT as u64, pages as u64, slot) } {
            abi::status::OK => return Some(slot),
            abi::status::OCCUPIED => {}
            _ => return None,
        }
    }
    None
}

/// Runs `work` on a stack of `pages` pages of its own; what it gives and the bytes of the stack it went down to. `None` if
/// the program's budget does not pay for the stack.
pub fn on_stack<R, F: FnOnce() -> R>(pages: usize, work: F) -> Option<(R, usize)> {
    let slot = new_object(pages)?;
    let bottom = STACK_AT + shift(2);
    // SAFETY: maps new memory where nothing is, with nothing below it.
    if unsafe { syscall(abi::call::MAP, slot, bottom as u64, 0) } != abi::status::OK {
        return None;
    }

    struct Run<F, R> {
        work: Option<F>,
        out: Option<R>,
    }
    extern "C" fn enter<F: FnOnce() -> R, R>(run: *mut Run<F, R>) {
        // SAFETY: `on_stack`'s own, which waits for this to return.
        let run = unsafe { &mut *run };
        run.out = run.work.take().map(|work| work());
    }
    let mut run = Run { work: Some(work), out: None };
    let top = bottom + pages * 4096;
    // SAFETY: the new stack is mapped, writable and aligned at its top, and used by nothing else. `r15`, which a call
    // keeps, holds the old stack. A panic ends the program (`panic=abort`), so nothing unwinds across the change.
    unsafe {
        asm!(
            "mov r15, rsp",
            "mov rsp, {top}",
            "call {enter}",
            "mov rsp, r15",
            top = in(reg) top,
            enter = in(reg) enter::<F, R> as extern "C" fn(*mut Run<F, R>),
            in("rdi") &raw mut run,
            out("r15") _,
            clobber_abi("C"),
        );
    }
    // A new object is all zero: what is not is what was written.
    // SAFETY: mapped above, and nothing runs on it any more.
    let stack = unsafe { core::slice::from_raw_parts(bottom as *const u8, pages * 4096) };
    let deepest = stack.len() - stack.iter().position(|&byte| byte != 0).unwrap_or(stack.len());
    run.out.map(|out| (out, deepest))
}

static HEAP_NOW: AtomicUsize = AtomicUsize::new(0);
static HEAP_PEAK: AtomicUsize = AtomicUsize::new(0);

/// The most bytes of the heap asked for at once.
pub fn heap_peak() -> usize {
    HEAP_PEAK.load(Relaxed)
}

/// Memory that runs out in the middle of the work: said in a sentence and ended with 2, where `std` would end the program
/// by a fault. Nothing here asks the heap for anything.
fn out_of_memory() -> ! {
    let said = b"translate: the memory ran out before the work was done: give it more (--mem), if the shell has it\n";
    let _ = std::io::stderr().write_all(said);
    std::process::exit(2)
}

struct Counted;

// SAFETY: `std`'s allocator, with a count.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's.
        let block = unsafe { System.alloc(layout) };
        if block.is_null() {
            out_of_memory();
        }
        let now = HEAP_NOW.fetch_add(layout.size(), Relaxed) + layout.size();
        HEAP_PEAK.fetch_max(now, Relaxed);
        block
    }
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        HEAP_NOW.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller's.
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static HEAP: Counted = Counted;
