//! The system call, the program's first instruction and its end.

use super::{abi, consts, start};
use crate::sync::atomic::AtomicUsize;
use crate::sync::atomic::Ordering::Relaxed;

/// `rt::syscall8` for x86-64.
///
/// # Safety
/// The call must be one that changes no memory this program relies on.
pub unsafe fn syscall(number: u64, args: [u64; 8]) -> [u64; 8] {
    let mut results = [0u64; 8];
    // SAFETY: the kernel changes only the eight result registers, `rcx` and
    // `r11`.
    unsafe {
        crate::arch::asm!(
            "syscall",
            inlateout("rax") number => results[0],
            inlateout("rdi") args[0] => results[1],
            inlateout("rsi") args[1] => results[2],
            inlateout("rdx") args[2] => results[3],
            inlateout("r10") args[3] => results[4],
            inlateout("r8") args[4] => results[5],
            inlateout("r9") args[5] => results[6],
            inlateout("r12") args[6] => results[7],
            inlateout("r13") args[7] => _,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    results
}

/// What the program was started with: the address of its start block, or 0.
static ARGUMENT: AtomicUsize = AtomicUsize::new(0);
/// Where the heap starts: here, or where the parent said (`rt/src/heap.rs`,
/// `rt/src/aslr.rs`).
pub static HEAP: AtomicUsize = AtomicUsize::new(0x4040_0000_0000);
/// Where the windows start, the addresses a program maps at by choice of its own: the parent's word, or
/// `rt::mapping::Base::DEFAULT` (`loader/src/place.rs`: `user_base` and `WINDOWS`).
pub static WINDOWS: AtomicUsize = AtomicUsize::new(0x4060_0000_0000);

/// The start block, if the parent gave one that is one.
pub fn started() -> Option<start::Start<'static>> {
    let argument = ARGUMENT.load(Relaxed);
    if argument == 0 || !argument.is_multiple_of(4096) {
        return None;
    }
    // SAFETY: a parent that gives an argument gives the address of the block's
    // pages, mapped read-only for as long as the program runs (at least one).
    let first = unsafe { crate::slice::from_raw_parts(argument as *const u8, 4096) };
    let length = start::length(first).ok()?;
    // SAFETY: as above: the pages the block's length says are mapped.
    let block = unsafe { crate::slice::from_raw_parts(argument as *const u8, length) };
    start::parse(block).ok()
}

fn end() -> ! {
    // SAFETY: the program ends.
    unsafe { syscall(abi::call::EXIT, [0; 8]) };
    crate::intrinsics::abort_immediate()
}

/// Says `code` to the parent, if there is a block to say it in, and ends.
fn end_saying(code: u32) -> ! {
    if let Some(start) = started() {
        // SAFETY: the parent mapped a writable page there, for this word.
        unsafe { (start.status_address() as usize as *mut u64).write_volatile(start::said(code)) };
    }
    end()
}

/// `std::process::exit`, and what follows `main`: the low eight bits of `code`,
/// as the C library's `_exit`.
pub fn exit(code: i32) -> ! {
    super::session::close_all();
    end_saying(code as u32 & 0xff)
}

/// The exit code of a program whose version check failed
/// (`user::start::VERSION_MISMATCH`).
const VERSION_MISMATCH: u32 = 0x7fff_fe00;

#[cfg(not(test))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn _start(_argument: usize) -> ! {
    // The kernel has left room for a return address below the pointer the
    // thread was started with, as if this had been called.
    crate::arch::naked_asm!("lea rsi, [rsp + 8]", "jmp {run}", run = sym run)
}

#[cfg(not(test))]
unsafe extern "C" fn run(argument: usize, stack: *mut u8) -> ! {
    // What a parent that places its child left at the pointer: nothing is
    // there if the pointer is at a page's edge.
    if !(stack as usize).is_multiple_of(4096) {
        let mut block = [0u8; consts::BLOCK];
        // SAFETY: such a parent put `BLOCK` bytes there, mapped with the
        // stack; every frame of this program is below them.
        unsafe {
            for (i, byte) in block.iter_mut().enumerate() {
                *byte = stack.add(i).read_volatile();
            }
        }
        let word = |at: usize| u64::from_le_bytes(block[at..at + 8].try_into().unwrap_or([0; 8]));
        if word(0) == consts::MAGIC {
            HEAP.store(word(8) as usize, Relaxed);
            WINDOWS.store(word(24) as usize, Relaxed);
            // The seed in it is wiped, as `rt` does.
            // SAFETY: as above.
            unsafe {
                for i in 0..consts::BLOCK {
                    stack.add(i).write_volatile(0);
                }
            }
        }
    }
    ARGUMENT.store(argument, Relaxed);
    // SAFETY: the call reads the kernel's version and changes nothing.
    let [status, major, minor, ..] = unsafe { syscall(abi::call::VERSION, [0; 8]) };
    if status != abi::status::OK || major != abi::VERSION_MAJOR || minor < abi::VERSION_MINOR {
        end_saying(VERSION_MISMATCH);
    }
    unsafe extern "C" {
        // What the compiler makes of the program's `main`.
        fn main(argc: crate::ffi::c_int, argv: *const *const u8) -> crate::ffi::c_int;
    }
    // SAFETY: called once, on the first thread. The arguments are read from the
    // start block (`sys/args/nacre.rs`), not from these.
    let code = unsafe { main(0, crate::ptr::null()) };
    exit(code)
}
