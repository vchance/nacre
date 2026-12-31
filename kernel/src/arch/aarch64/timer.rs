//! The generic timer's virtual timer, and interrupts between cores.
//!
//! Time is the virtual counter, `CNTVCT`, which runs at `CNTFRQ` and does not
//! stop; the kernel's clock is that in nanoseconds. The timer compares the
//! counter with a deadline, so it is a one-shot: it interrupts once, at the time
//! it was armed for, and is off otherwise.

use core::arch::asm;
use core::sync::atomic::Ordering::Relaxed;

use super::{gic, local};
use nacre_core::timer::scale;

const TIMER_INTERRUPT: u32 = 27;
const KICK: u32 = 0;

const NANOSECONDS: u64 = 1_000_000_000;

/// Counter ticks in a second.
fn frequency() -> u64 {
    let frequency: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack)) };
    // Some firmware leaves it 0; every time here divides by it, so the
    // machine says so and stops rather than divide by zero.
    assert!(frequency != 0, "CNTFRQ_EL0 is 0: the firmware did not give the counter's frequency");
    frequency
}

/// The counter, in nanoseconds since it started.
pub fn now_ns() -> u64 {
    let ticks: u64;
    // SAFETY: reading a register. Not ordered against earlier instructions,
    // which is as precise as a clock read needs to be.
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack)) };
    scale(ticks, NANOSECONDS, frequency())
}

/// Core 0, once, with interrupts masked; they arrive only while a program runs.
pub fn start() {
    gic::init();
    start_core(0);
}

/// Every core: its share of the interrupt controller. The timer stays off.
pub fn start_core(core: usize) {
    gic::start_core(core, &[TIMER_INTERRUPT, KICK]);
    disarm_timer();
}

/// Sets the timer to interrupt at `at`, a time on the clock `now_ns` reads; a
/// time that has passed interrupts at once. Replaces whatever it was set for.
pub fn arm_timer(at: u64) {
    // SAFETY: timer registers only.
    unsafe {
        asm!(
            "msr cntv_cval_el0, {deadline}",
            "msr cntv_ctl_el0, {enable}",
            "isb",
            deadline = in(reg) scale(at, frequency(), NANOSECONDS),
            enable = in(reg) 1u64,
            options(nostack),
        );
    }
}

/// Cancels the timer; a core that sleeps must not wake for it, unless it set
/// it for something.
pub fn disarm_timer() {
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
        disarm_timer();
        local::of(super::core_id()).ticks.fetch_add(1, Relaxed);
    } else if id >= 32 {
        // A device's: masked until its driver says it has dealt with it, so
        // it cannot interrupt again and again; delivered by the run loop.
        gic::mask(id);
        crate::irq::fired(super::core_id(), id);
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

/// Takes the interrupts pending now, without sleeping: for work that runs in
/// the kernel, which a program's running would otherwise let in.
pub fn poll_interrupts() {
    while acknowledge() {}
}

/// How many times the timer interrupted `core`.
pub fn ticks(core: usize) -> u64 {
    local::of(core).ticks.load(Relaxed)
}

/// Interrupts `core`, which takes it as soon as it runs a program, or wakes
/// from `idle`.
pub fn interrupt_core(core: usize) {
    gic::send(core, KICK);
}

pub use gic::{kick_fence, kick_group};

/// Kicks a group of cores `kick_group` gave.
pub fn kick_write(group: u64, bits: u64) {
    gic::kick_write(KICK, group, bits);
}
