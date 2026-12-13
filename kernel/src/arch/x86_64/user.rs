//! Running a program in ring 3.
//!
//! System calls: SYSCALL with the number in rax, arguments in rdi, rsi, rdx
//! and r10, and results in rax, rdx and rsi. SYSCALL itself overwrites rcx and
//! r11, which the program must not expect to keep.

use core::arch::global_asm;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, SYSTEM_CALL, USER_CODE_SELECTOR, USER_DATA_SELECTOR, decode};
use super::smp::MAX_CORES;
use super::{fpu, timer};

global_asm!(include_str!("user.s"));

/// A program's saved registers.
pub struct Context {
    frame: Frame,
    fpu: fpu::State,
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
        Context {
            frame,
            fpu: fpu::State::new(),
        }
    }

    pub fn set_result(&mut self, values: [u64; 3]) {
        self.frame.registers[Frame::RAX] = values[0];
        self.frame.registers[Frame::RDX] = values[1];
        self.frame.registers[Frame::RSI] = values[2];
    }
}

/// Per core: the program running there, and the kernel stack to return to.
static CURRENT: [AtomicPtr<Context>; MAX_CORES] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CORES];
static KERNEL_RSP: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

unsafe extern "sysv64" {
    fn enter_user(frame: *const Frame, save_rsp: *mut u64);
    fn leave_user(kernel_rsp: u64) -> !;
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    context.fpu.restore();
    let pointer: *mut Context = context;
    let core = super::core_id();
    CURRENT[core].store(pointer, Relaxed);
    // SAFETY: the frame returns to ring 3, where the active tables decide what
    // it can reach. `trapped` brings us back here.
    unsafe { enter_user(&raw const (*pointer).frame, KERNEL_RSP[core].as_ptr()) };
    context.fpu.save();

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
        timer::VECTOR | timer::KICK => Trap::Interrupt,
        _ => Trap::Fault(decode(frame)),
    }
}

/// Called for an exception or interrupt from ring 3: saves the program's state
/// and returns from `run`.
pub fn trapped(frame: &Frame) -> ! {
    // SAFETY: only `run` enters ring 3, and it set `CURRENT` to its live context.
    unsafe {
        let core = super::core_id();
        (*CURRENT[core].load(Relaxed)).frame = *frame;
        leave_user(KERNEL_RSP[core].load(Relaxed))
    }
}

/// x86 keeps its instruction cache coherent by itself.
pub fn sync_code(_address: usize, _length: usize) {}
