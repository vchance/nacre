//! Running a program at EL0.
//!
//! System calls: `svc #0` with the number in x8, eight arguments in x0 to x7,
//! and eight results, the status first, in x0 to x7.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_core::scheduler::WORDS;

use crate::trap::Trap;

use super::exception::{Frame, decode};
use super::{local, smp};

global_asm!(include_str!("user.s"));

/// A program's floating-point and SIMD registers. The kernel is built soft
/// float and never touches them, so they hold the program's values from the
/// moment it traps until `save_fp` stores them, and a core's next program
/// loads its own with `load_fp`.
#[repr(C, align(16))]
struct FpState {
    v: [u128; 32],
    fpcr: u64,
    fpsr: u64,
}

/// A program's saved registers.
pub struct Context {
    frame: Frame,
    fp: FpState,
    /// See `LOADED`.
    fp_token: u64,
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
            fp: FpState {
                v: [0; 32],
                fpcr: 0,
                fpsr: 0,
            },
            fp_token: 0,
            stack: stack as u64,
            interrupted: false,
        }
    }

    pub fn set_result(&mut self, values: [u64; WORDS]) {
        self.frame.x[..WORDS].copy_from_slice(&values);
    }

    /// Sets the first argument register, x0, and nothing else.
    pub fn set_argument(&mut self, value: u64) {
        self.frame.x[0] = value;
    }

    /// Second argument to a recovery entry.
    pub fn set_fault_cause(&mut self, cause: u64) {
        self.frame.x[1] = cause;
    }

    /// The system call is made again: `svc` is four bytes, and the frame
    /// still holds the number and the arguments.
    pub fn restart_call(&mut self) {
        self.frame.elr -= 4;
    }

    pub fn instruction_pointer(&self) -> u64 {
        self.frame.elr
    }

    pub fn stack_pointer(&self) -> u64 {
        self.stack
    }

    /// Where the program goes on when it next runs.
    pub fn set_instruction_pointer(&mut self, address: u64) {
        self.frame.elr = address;
    }
}

/// Which program's floating-point state each core's registers hold: the token
/// of the last load there. A load takes a fresh token from `NEXT` and gives it
/// to the program's context too, so the two match only if nothing else was
/// loaded on that core since, and the kernel, which never touches these
/// registers, has left them exactly as the program did. A new context's token
/// is 0, which no core holds, so its first run always loads.
static NEXT: AtomicU64 = AtomicU64::new(1);

unsafe extern "C" {
    fn enter_user(frame: *const Frame, stack: u64, save_sp: *mut u64, exception_stack: u64);
    fn leave_user(kernel_sp: u64) -> !;
    fn save_fp(state: *mut FpState);
    fn load_fp(state: *const FpState);
}

/// Runs the program until it traps.
pub fn run(context: &mut Context) -> Trap {
    let core = super::core_id();
    // `trapped` saves the registers every time, since the program may run
    // next on another core; loading them is needed only if another program's
    // were loaded here since.
    // The program running here, and the kernel stack to return to.
    let mine = local::of(core);
    if mine.fpu.load(Relaxed) != context.fp_token {
        // SAFETY: `fp` is a whole, aligned `FpState`.
        unsafe { load_fp(&raw const context.fp) };
        let token = NEXT.fetch_add(1, Relaxed);
        context.fp_token = token;
        mine.fpu.store(token, Relaxed);
    }
    let pointer: *mut Context = context;
    mine.current.store(pointer, Relaxed);
    // SAFETY: the frame returns to EL0, where the active tables decide what it
    // can reach. `trapped` brings us back here.
    unsafe {
        enter_user(
            &raw const (*pointer).frame,
            (*pointer).stack,
            mine.kernel_sp.as_ptr(),
            smp::exception_stack_top(core),
        );
    }

    let frame = &context.frame;
    if context.interrupted {
        Trap::Interrupt
    } else if (frame.esr >> 26) & 0x3f == 0x15 {
        Trap::Syscall {
            number: frame.x[8],
            args: core::array::from_fn(|i| frame.x[i]),
        }
    } else {
        Trap::Fault(decode(frame))
    }
}

/// Called for an exception from EL0: saves the program's state and returns
/// from `run`.
pub fn trapped(frame: &Frame, interrupted: bool) -> ! {
    let core = super::core_id();
    let mine = local::of(core);
    let context = mine.current.load(Relaxed);
    // SAFETY: only `run` enters EL0, and it set `CURRENT` to its live context.
    unsafe {
        save_fp(&raw mut (*context).fp);
        (*context).frame = *frame;
        (*context).interrupted = interrupted;
        asm!(
            "mrs {}, sp_el0",
            out(reg)(*context).stack,
            options(nomem, nostack)
        );
        leave_user(mine.kernel_sp.load(Relaxed))
    }
}

/// Call after writing instructions, before `invalidate_code`: cleans them to
/// the point of unification.
pub fn clean_code(address: usize, length: usize) {
    let kind: u64;
    // SAFETY: reads the cache type register; no memory.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) kind, options(nomem, nostack)) };
    // `DminLine`: the smallest data line, as a power of two of words.
    let line = 4usize << ((kind >> 16) & 0xf);
    // SAFETY: cache maintenance only; the range is the caller's mapped memory.
    unsafe {
        for at in (address & !(line - 1)..address + length).step_by(line) {
            asm!("dc cvau, {}", in(reg) at, options(nostack));
        }
        // Complete while the address still translates: the caller may remap
        // its window next.
        asm!("dsb ish", options(nostack));
    }
}

/// After `clean_code`, before any core can run what was cleaned: invalidates
/// the instruction cache of every core. By address through a window would not
/// reach the program's lines in a VIPT cache, so all of it goes.
pub fn invalidate_code() {
    // SAFETY: cache maintenance only.
    unsafe { asm!("ic ialluis", "dsb ish", "isb", options(nostack)) };
}
