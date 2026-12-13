//! Running a program at EL0.
//!
//! System calls: `svc #0` with the number in x8, arguments in x0 to x2, and
//! results in x0 and x1.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, decode};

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

    pub fn set_result(&mut self, values: [u64; 2]) {
        self.frame.x[0] = values[0];
        self.frame.x[1] = values[1];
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
    if context.interrupted {
        Trap::Timer
    } else if (frame.esr >> 26) & 0x3f == 0x15 {
        Trap::Syscall {
            number: frame.x[8],
            args: [frame.x[0], frame.x[1], frame.x[2]],
        }
    } else {
        Trap::Fault(decode(frame))
    }
}

/// Called for an exception from EL0: saves the program's state and returns
/// from `run`.
pub fn trapped(frame: &Frame, interrupted: bool) -> ! {
    let context = CURRENT.load(Relaxed);
    // SAFETY: only `run` enters EL0, and it set `CURRENT` to its live context.
    unsafe {
        (*context).frame = *frame;
        (*context).interrupted = interrupted;
        asm!(
            "mrs {}, sp_el0",
            out(reg)(*context).stack,
            options(nomem, nostack)
        );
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
