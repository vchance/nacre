//! Running a program in ring 3.
//!
//! System calls: `int 0x80` with the number in rax, arguments in rdi, rsi, rdx
//! and r10, and results in rax, rdx and rsi.

use core::arch::global_asm;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, SYSTEM_CALL, USER_CODE_SELECTOR, USER_DATA_SELECTOR, decode};
use super::timer;

global_asm!(include_str!("user.s"));

/// A program's saved registers.
pub struct Context {
    frame: Frame,
}

impl Context {
    pub fn new(entry: usize, stack: usize, argument: usize) -> Self {
        let mut frame = Frame::ZERO;
        frame.registers[Frame::RDI] = argument as u64;
        frame.rip = entry as u64;
        frame.cs = u64::from(USER_CODE_SELECTOR);
        // Interrupts on, so the timer can interrupt it; no port access.
        frame.rflags = 0x202;
        // As if the entry point had been called: the ABI expects the stack to
        // be 8 bytes off 16-byte alignment on entry.
        frame.rsp = stack as u64 - 8;
        frame.ss = u64::from(USER_DATA_SELECTOR);
        Context { frame }
    }

    pub fn set_result(&mut self, values: [u64; 3]) {
        self.frame.registers[Frame::RAX] = values[0];
        self.frame.registers[Frame::RDX] = values[1];
        self.frame.registers[Frame::RSI] = values[2];
    }
}

static CURRENT: AtomicPtr<Context> = AtomicPtr::new(core::ptr::null_mut());

unsafe extern "sysv64" {
    fn enter_user(frame: *const Frame);
    fn leave_user() -> !;
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    let pointer: *mut Context = context;
    CURRENT.store(pointer, Relaxed);
    // SAFETY: the frame returns to ring 3, where the active tables decide what
    // it can reach. `trapped` brings us back here.
    unsafe { enter_user(&raw const (*pointer).frame) };

    let frame = &context.frame;
    let registers = &frame.registers;
    match frame.vector {
        SYSTEM_CALL => Trap::Syscall {
            number: registers[Frame::RAX],
            args: [
                registers[Frame::RDI],
                registers[Frame::RSI],
                registers[Frame::RDX],
                registers[Frame::R10],
            ],
        },
        timer::VECTOR => Trap::Timer,
        _ => Trap::Fault(decode(frame)),
    }
}

/// Called for an exception or interrupt from ring 3: saves the program's state
/// and returns from `run`.
pub fn trapped(frame: &Frame) -> ! {
    // SAFETY: only `run` enters ring 3, and it set `CURRENT` to its live context.
    unsafe {
        (*CURRENT.load(Relaxed)).frame = *frame;
        leave_user()
    }
}

/// x86 keeps its instruction cache coherent by itself.
pub fn sync_code(_address: usize, _length: usize) {}
