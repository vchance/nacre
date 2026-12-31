//! Running a program in ring 3.
//!
//! System calls: SYSCALL with the number in rax, eight arguments in rdi, rsi,
//! rdx, r10, r8, r9, r12 and r13, and eight results, the status first, in rax,
//! rdi, rsi, rdx, r10, r8, r9 and r12. These are the registers of the System V
//! call convention, then two that it keeps for the caller, since SYSCALL itself
//! overwrites rcx and r11 (with the return address and the flags), which the
//! program must not expect to keep. r13 is not written. Every other register
//! comes back as it went.

use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_core::scheduler::WORDS;

use crate::trap::Trap;

use super::exception::{Frame, SYSTEM_CALL, USER_CODE_SELECTOR, USER_DATA_SELECTOR, decode};
use super::local;
use super::{fpu, ioapic, timer};

global_asm!(include_str!("user.s"));

/// Where a system call's arguments are, as indexes into a frame's registers.
const ARGUMENTS: [usize; WORDS] = [
    Frame::RDI,
    Frame::RSI,
    Frame::RDX,
    Frame::R10,
    Frame::R8,
    Frame::R9,
    Frame::R12,
    Frame::R13,
];

/// Where its results go: the status, then the same registers as the arguments
/// but for the last, so that the status can use rax, the register that holds
/// the call's number.
const RESULTS: [usize; WORDS] = [
    Frame::RAX,
    Frame::RDI,
    Frame::RSI,
    Frame::RDX,
    Frame::R10,
    Frame::R8,
    Frame::R9,
    Frame::R12,
];

/// A program's saved registers.
pub struct Context {
    frame: Frame,
    fpu: fpu::State,
    /// See `LOADED`.
    fpu_token: u64,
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
            fpu_token: 0,
        }
    }

    pub fn set_result(&mut self, values: [u64; WORDS]) {
        for (register, value) in RESULTS.into_iter().zip(values) {
            self.frame.registers[register] = value;
        }
    }

    /// Sets the first argument register, rdi, and nothing else.
    pub fn set_argument(&mut self, value: u64) {
        self.frame.registers[Frame::RDI] = value;
    }

    /// Second argument to a recovery entry.
    pub fn set_fault_cause(&mut self, cause: u64) {
        self.frame.registers[Frame::RSI] = cause;
    }

    /// The system call is made again: `syscall` is two bytes, and the frame
    /// still holds the number and the arguments.
    pub fn restart_call(&mut self) {
        self.frame.rip -= 2;
    }

    pub fn instruction_pointer(&self) -> u64 {
        self.frame.rip
    }

    pub fn stack_pointer(&self) -> u64 {
        self.frame.rsp
    }

    /// Where the program goes on when it next runs. The core refuses a
    /// non-canonical address only as it leaves the kernel, so the caller must
    /// give a program's address.
    pub fn set_instruction_pointer(&mut self, address: u64) {
        self.frame.rip = address;
    }
}

/// Which program's floating-point state each core's registers hold: the token
/// of the last load there. A load takes a fresh token from `NEXT` and gives it
/// to the program's context too, so the two match only if nothing else was
/// loaded on that core since, and the kernel, which never touches these
/// registers, has left them exactly as the program did. A new context's token
/// is 0, which no core holds, so its first run always loads.
static NEXT: AtomicU64 = AtomicU64::new(1);

unsafe extern "sysv64" {
    fn enter_user(frame: *const Frame, save_rsp: *mut u64);
    fn leave_user(kernel_rsp: u64) -> !;
}

/// The kernel had this core's floating-point registers used (a call into the
/// firmware): no program's state is in them now.
#[cfg(feature = "usb-report")]
pub fn forget_fpu() {
    local::of(super::core_id()).fpu.store(NEXT.fetch_add(1, Relaxed), Relaxed);
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    let core = super::core_id();
    // `save` below runs every time, since the program may run next on another
    // core; restoring is needed only if another program's state was loaded
    // here since.
    // The program running here, and the kernel stack to return to.
    let mine = local::of(core);
    if mine.fpu.load(Relaxed) != context.fpu_token {
        context.fpu.restore();
        let token = NEXT.fetch_add(1, Relaxed);
        context.fpu_token = token;
        mine.fpu.store(token, Relaxed);
    }
    let pointer: *mut Context = context;
    mine.current.store(pointer, Relaxed);
    #[cfg(feature = "rt-report")]
    crate::rtholds::unmasking();
    // SAFETY: the frame returns to ring 3, where the active tables decide what
    // it can reach. `trapped` brings us back here.
    unsafe { enter_user(&raw const (*pointer).frame, mine.kernel_rsp.as_ptr()) };
    #[cfg(feature = "rt-report")]
    match context.frame.vector {
        SYSTEM_CALL => crate::rtholds::entered_call(context.frame.registers[Frame::RAX]),
        timer::VECTOR => crate::rtholds::entered_timer(),
        timer::KICK => crate::rtholds::entered_kick(),
        vector if ioapic::line_of(vector).is_some() => crate::rtholds::entered_device(),
        _ => crate::rtholds::entered_fault(),
    }
    context.fpu.save();

    let frame = &context.frame;
    let registers = &frame.registers;
    match frame.vector {
        SYSTEM_CALL => Trap::Syscall {
            number: registers[Frame::RAX],
            args: ARGUMENTS.map(|register| registers[register]),
        },
        timer::VECTOR | timer::KICK => Trap::Interrupt,
        vector if ioapic::line_of(vector).is_some() => Trap::Interrupt,
        _ => Trap::Fault(decode(frame)),
    }
}

/// Called for an exception or interrupt from ring 3: saves the program's state
/// and returns from `run`.
pub fn trapped(frame: &Frame) -> ! {
    // SAFETY: only `run` enters ring 3, and it set `CURRENT` to its live context.
    unsafe {
        let core = super::core_id();
        let mine = local::of(core);
        (*mine.current.load(Relaxed)).frame = *frame;
        leave_user(mine.kernel_rsp.load(Relaxed))
    }
}

/// x86 keeps its instruction cache coherent by itself.
pub fn clean_code(_address: usize, _length: usize) {}

/// Nothing to do, for the same reason.
pub fn invalidate_code() {}
