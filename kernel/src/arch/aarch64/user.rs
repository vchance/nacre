//! Running a program at EL0.
//!
//! System calls: `svc #0` with the number in x8, arguments in x0 to x3, and
//! results in x0 to x2.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, decode};
use super::smp::{self, MAX_CORES};

global_asm!(include_str!("user.s"));

/// A program's saved registers.
pub struct Context {
    frame: Frame,
    stack: u64,
    interrupted: bool,
}

impl Context {
    pub fn new(entry: usize, stack: usize, argument: usize) -> Self {
        let mut frame = Frame::ZERO;
        frame.x[0] = argument as u64;
        frame.elr = entry as u64;
        // EL0 with IRQs unmasked, so the timer can interrupt it.
        frame.spsr = 0x340;
        Context {
            frame,
            stack: stack as u64,
            interrupted: false,
        }
    }

    pub fn set_result(&mut self, values: [u64; 3]) {
        self.frame.x[..3].copy_from_slice(&values);
    }
}

/// Per core: the program running there, and the kernel stack to return to.
static CURRENT: [AtomicPtr<Context>; MAX_CORES] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CORES];
static KERNEL_SP: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

unsafe extern "C" {
    fn enter_user(frame: *const Frame, stack: u64, save_sp: *mut u64, exception_stack: u64);
    fn leave_user(kernel_sp: u64) -> !;
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    let pointer: *mut Context = context;
    let core = super::core_id();
    CURRENT[core].store(pointer, Relaxed);
    // SAFETY: the frame returns to EL0, where the active tables decide what it
    // can reach. `trapped` brings us back here.
    unsafe {
        enter_user(
            &raw const (*pointer).frame,
            (*pointer).stack,
            KERNEL_SP[core].as_ptr(),
            smp::exception_stack_top(core),
        );
    }

    let frame = &context.frame;
    if context.interrupted {
        Trap::Interrupt
    } else if (frame.esr >> 26) & 0x3f == 0x15 {
        Trap::Syscall {
            number: frame.x[8],
            args: [frame.x[0], frame.x[1], frame.x[2], frame.x[3]],
        }
    } else {
        Trap::Fault(decode(frame))
    }
}

/// Called for an exception from EL0: saves the program's state and returns
/// from `run`.
pub fn trapped(frame: &Frame, interrupted: bool) -> ! {
    let core = super::core_id();
    let context = CURRENT[core].load(Relaxed);
    // SAFETY: only `run` enters EL0, and it set `CURRENT` to its live context.
    unsafe {
        (*context).frame = *frame;
        (*context).interrupted = interrupted;
        asm!(
            "mrs {}, sp_el0",
            out(reg)(*context).stack,
            options(nomem, nostack)
        );
        leave_user(KERNEL_SP[core].load(Relaxed))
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
