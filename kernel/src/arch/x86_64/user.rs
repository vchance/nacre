//! Running code in ring 3, and the test programs.

use core::arch::global_asm;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use crate::trap::Trap;

use super::exception::{Frame, SYSTEM_CALL, USER_CODE_SELECTOR, USER_DATA_SELECTOR, decode};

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
        // Only the bit that is always set: interrupts off, no port access.
        frame.rflags = 0x2;
        frame.rsp = stack as u64;
        frame.ss = u64::from(USER_DATA_SELECTOR);
        Context { frame }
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
    if frame.vector == SYSTEM_CALL {
        Trap::Syscall {
            number: frame.registers[Frame::RAX],
            argument: frame.registers[Frame::RDI],
        }
    } else {
        Trap::Fault(decode(frame))
    }
}

/// Called for an exception from ring 3: saves the program's state and returns
/// from `run`.
pub fn trapped(frame: &Frame) -> ! {
    // SAFETY: only `run` enters ring 3, and it set `CURRENT` to its live context.
    unsafe {
        (*CURRENT.load(Relaxed)).frame = *frame;
        leave_user()
    }
}

/// x86 keeps its instruction cache coherent by itself.
pub fn sync_code(_address: usize, _length: usize) {}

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
