//! The `unsafe` of `translate` but for Wasmtime's hooks (hooks.rs): what `std` has no safe way to do, each with why.
//!
//! - A system call, to use the two objects below: `std` offers none.
//! - Mapping the input, a memory object the parent handed over.
//! - A stack of the program's own for the compiler, whose recursion goes with its input and is not bounded by the 512 KiB
//!   a program is started with. Below it nothing is mapped, so running over it is a fault, not a write into the heap.
//! - A count of the heap, which needs an allocator of its own around `std`'s.

use core::arch::asm;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Where the input and the stack are mapped: in program memory (from 0x4000_0000_0000, 512 GiB of it), above where a
/// parent places anything (`loader::place`: image, stack, heap, and mapping windows that start below 448 GiB).
const INPUT_AT: usize = 0x4000_0000_0000 + (500 << 30);
const STACK_AT: usize = 0x4000_0000_0000 + (501 << 30);
/// The most bytes of input: what the shell hands over of files.
const MOST: usize = 4 << 20;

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
    // SAFETY: maps at an address where nothing is; once, as `main` calls it.
    if unsafe { syscall(abi::call::MAP, slot, INPUT_AT as u64, 0) } != abi::status::OK {
        return Err("the input could not be mapped");
    }
    // SAFETY: the parent made the object with its length in the first eight bytes and the file after it, and the
    // capability has no right to write, so nothing changes it. The parent is trusted for the length; it is held to the
    // most a file handed over has.
    unsafe {
        let length = (INPUT_AT as *const u64).read() as usize;
        Ok(core::slice::from_raw_parts((INPUT_AT + 8) as *const u8, length.min(MOST)))
    }
}

/// Runs `work` on a stack of `pages` pages of its own; what it gives and the bytes of the stack it went down to. `None` if
/// the program's budget does not pay for the stack.
pub fn on_stack<R, F: FnOnce() -> R>(pages: usize, work: F) -> Option<(R, usize)> {
    // A free place in the table: what the parent gave is at its start, and `std`'s heap takes from its end.
    let slot = (16..abi::BUDGET_SLOT as u64).find(|&slot| {
        // SAFETY: makes a memory object and maps nothing.
        match unsafe { syscall(abi::call::ALLOCATE, abi::BUDGET_SLOT as u64, pages as u64, slot) } {
            abi::status::OK => true,
            _ => false,
        }
    })?;
    // SAFETY: maps new memory where nothing is, with nothing below it.
    if unsafe { syscall(abi::call::MAP, slot, STACK_AT as u64, 0) } != abi::status::OK {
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
    let top = STACK_AT + pages * 4096;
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
    let stack = unsafe { core::slice::from_raw_parts(STACK_AT as *const u8, pages * 4096) };
    let deepest = stack.len() - stack.iter().position(|&byte| byte != 0).unwrap_or(stack.len());
    run.out.map(|out| (out, deepest))
}

static HEAP_NOW: AtomicUsize = AtomicUsize::new(0);
static HEAP_PEAK: AtomicUsize = AtomicUsize::new(0);

/// The most bytes of the heap asked for at once.
pub fn heap_peak() -> usize {
    HEAP_PEAK.load(Relaxed)
}

struct Counted;

// SAFETY: `std`'s allocator, with a count.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's.
        let block = unsafe { System.alloc(layout) };
        if !block.is_null() {
            let now = HEAP_NOW.fetch_add(layout.size(), Relaxed) + layout.size();
            HEAP_PEAK.fetch_max(now, Relaxed);
        }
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
