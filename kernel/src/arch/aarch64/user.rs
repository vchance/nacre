//! Running code at EL0, and the test programs.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, decode};

global_asm!(include_str!("user.s"));

/// A program's saved registers.
pub struct Context {
    frame: Frame,
    stack: u64,
}

impl Context {
    pub fn new(entry: usize, stack: usize, argument: usize) -> Self {
        let mut frame = Frame::ZERO;
        frame.x[0] = argument as u64;
        frame.elr = entry as u64;
        // EL0, with every interrupt masked: nothing handles them yet.
        frame.spsr = 0x3c0;
        Context { frame, stack: stack as u64 }
    }
}

static CURRENT: AtomicPtr<Context> = AtomicPtr::new(core::ptr::null_mut());

unsafe extern "C" {
    fn enter_user(frame: *const Frame, stack: u64);
    fn leave_user() -> !;
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    let pointer: *mut Context = context;
    CURRENT.store(pointer, Relaxed);
    // SAFETY: the frame returns to EL0, where the active tables decide what it
    // can reach. `trapped` brings us back here.
    unsafe { enter_user(&raw const (*pointer).frame, (*pointer).stack) };

    let frame = &context.frame;
    if (frame.esr >> 26) & 0x3f == 0x15 {
        Trap::Syscall { number: frame.x[0], argument: frame.x[1] }
    } else {
        Trap::Fault(decode(frame))
    }
}

/// Called for a synchronous exception from EL0: saves the program's state and
/// returns from `run`.
pub fn trapped(frame: &Frame) -> ! {
    let context = CURRENT.load(Relaxed);
    // SAFETY: only `run` enters EL0, and it set `CURRENT` to its live context.
    unsafe {
        (*context).frame = *frame;
        asm!("mrs {}, sp_el0", out(reg) (*context).stack, options(nomem, nostack));
        leave_user()
    }
}

/// Call after writing instructions, before running them.
pub fn sync_code(address: usize, length: usize) {
    // SAFETY: cache maintenance only; the range is the caller's mapped memory.
    unsafe {
        for line in (address & !63..address + length).step_by(64) {
            asm!("dc cvau, {}", in(reg) line, options(nostack));
        }
        asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack));
    }
}

unsafe extern "C" {
    static hello_start: u8;
    static hello_end: u8;
    static intruder_start: u8;
    static intruder_end: u8;
}

/// # Safety
/// `start..end` must be one object in the kernel image.
unsafe fn bytes(start: *const u8, end: *const u8) -> &'static [u8] {
    // SAFETY: the caller's promise.
    unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
}

/// Prints a greeting, then exits.
pub fn hello_program() -> &'static [u8] {
    // SAFETY: labels around one program in `user.s`.
    unsafe { bytes(&raw const hello_start, &raw const hello_end) }
}

/// Reads the address it is given, which should get it killed.
pub fn intruder_program() -> &'static [u8] {
    // SAFETY: as above.
    unsafe { bytes(&raw const intruder_start, &raw const intruder_end) }
}
