//! The generic timer's virtual timer, and interrupts between cores.

use core::arch::asm;

use super::gic;

/// The EL1 virtual timer's private interrupt.
const TIMER_INTERRUPT: u32 = 27;
/// The software interrupt one core sends another.
const KICK: u32 = 0;
const TICKS_PER_SECOND: u64 = 100;

fn rearm() {
    // SAFETY: timer registers only.
    unsafe {
        let frequency: u64;
        asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack));
        asm!(
            "msr cntv_tval_el0, {ticks}",
            "msr cntv_ctl_el0, {enable}",
            "isb",
            ticks = in(reg) frequency / TICKS_PER_SECOND,
            enable = in(reg) 1u64,
            options(nostack),
        );
    }
}

/// Core 0, once, with interrupts masked; they arrive only while a program runs.
pub fn start() {
    gic::init();
    start_core(0);
}

/// Every core: its timer and its share of the interrupt controller.
pub fn start_core(core: usize) {
    gic::start_core(core, &[TIMER_INTERRUPT, KICK]);
    rearm();
}

/// Acknowledges the pending interrupt.
pub fn interrupt() {
    let Some((id, value)) = gic::acknowledge() else {
        return;
    };
    if id == TIMER_INTERRUPT {
        rearm();
    }
    gic::end(value);
}

/// Interrupts `core`, which takes it as soon as it runs a program.
pub fn interrupt_core(core: usize) {
    gic::send(core, KICK);
}
