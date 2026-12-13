//! The generic timer's virtual timer, and interrupts between cores.
//!
//! Time is the virtual counter, `CNTVCT`, which runs at `CNTFRQ` and does not
//! stop. The timer compares it with a deadline, so it is a one-shot: it
//! interrupts once, when a program's slice has run out, and is off otherwise.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::gic;
use super::smp::MAX_CORES;
use crate::arch::TIME_SLICE_US;

/// The EL1 virtual timer's private interrupt.
const TIMER_INTERRUPT: u32 = 27;
/// The software interrupt one core sends another.
const KICK: u32 = 0;
/// Per core: how many slices ended.
static TICKS: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

/// Counter ticks in one slice.
fn slice() -> u64 {
    let frequency: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack)) };
    frequency * TIME_SLICE_US / 1_000_000
}

/// Core 0, once, with interrupts masked; they arrive only while a program runs.
pub fn start() {
    gic::init();
    start_core(0);
}

/// Every core: its share of the interrupt controller. The timer stays off.
pub fn start_core(core: usize) {
    gic::start_core(core, &[TIMER_INTERRUPT, KICK]);
    disarm_slice();
}

/// Starts a slice unless one is running, or has run out and not yet been taken
/// as an interrupt. Not restarted at each system call, so a program that makes
/// them cannot keep the CPU by it.
pub fn arm_slice() {
    // SAFETY: timer registers only.
    unsafe {
        let control: u64;
        asm!("mrs {}, cntv_ctl_el0", out(reg) control, options(nomem, nostack));
        if control & 1 != 0 {
            return;
        }
        let now: u64;
        asm!("mrs {}, cntvct_el0", out(reg) now, options(nomem, nostack));
        asm!(
            "msr cntv_cval_el0, {deadline}",
            "msr cntv_ctl_el0, {enable}",
            "isb",
            deadline = in(reg) now + slice(),
            enable = in(reg) 1u64,
            options(nostack),
        );
    }
}

/// Cancels the slice; a core that sleeps must not wake for it.
pub fn disarm_slice() {
    // SAFETY: timer registers only.
    unsafe { asm!("msr cntv_ctl_el0, xzr", "isb", options(nostack)) };
}

/// Acknowledges the pending interrupt; false if there was none.
fn acknowledge() -> bool {
    let Some((id, value)) = gic::acknowledge() else {
        return false;
    };
    if id == TIMER_INTERRUPT {
        // Off, which also drops the level the timer holds the interrupt at.
        disarm_slice();
        TICKS[super::core_id()].fetch_add(1, Relaxed);
    }
    gic::end(value);
    true
}

/// Acknowledges the pending interrupt.
pub fn interrupt() {
    acknowledge();
}

/// Sleeps until an interrupt. `wfi` ends for a pending one even with
/// interrupts masked, as they are, and at once if one came earlier, so a kick
/// sent between the caller's last look for work and here is not missed. The
/// interrupts that ended it are acknowledged, or it would end at once again.
pub fn idle() {
    // SAFETY: waits for an interrupt, touching nothing.
    unsafe { asm!("wfi", options(nomem, nostack)) };
    while acknowledge() {}
}

/// How many slices ended on `core`.
pub fn ticks(core: usize) -> u64 {
    TICKS[core].load(Relaxed)
}

/// Interrupts `core`, which takes it as soon as it runs a program, or wakes
/// from `idle`.
pub fn interrupt_core(core: usize) {
    gic::send(core, KICK);
}
