//! The generic timer's virtual timer, delivered through a GICv2, as on QEMU
//! `virt` with `gic-version=2`.

use core::arch::asm;

const DISTRIBUTOR: usize = 0x0800_0000;
const CPU_INTERFACE: usize = 0x0801_0000;
/// The GIC's registers, for the kernel's page tables.
pub const GIC: (usize, usize) = (DISTRIBUTOR, CPU_INTERFACE + 0x1_0000);

/// The EL1 virtual timer's private interrupt.
const TIMER_INTERRUPT: u32 = 27;
const SPURIOUS: u32 = 1023;
const TICKS_PER_SECOND: u64 = 100;

fn write(address: usize, value: u32) {
    // SAFETY: GIC registers, mapped as device memory.
    unsafe { (address as *mut u32).write_volatile(value) };
}

fn read(address: usize) -> u32 {
    // SAFETY: as for `write`.
    unsafe { (address as *const u32).read_volatile() }
}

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

/// Call once, with interrupts masked; they arrive only while a program runs.
pub fn start() {
    write(DISTRIBUTOR, 1);
    write(DISTRIBUTOR + 0x100, 1 << TIMER_INTERRUPT);
    // SAFETY: the priority registers are byte accessible.
    unsafe { ((DISTRIBUTOR + 0x400 + TIMER_INTERRUPT as usize) as *mut u8).write_volatile(0x80) };
    // Accept every priority, then turn the CPU interface on.
    write(CPU_INTERFACE + 0x004, 0xff);
    write(CPU_INTERFACE, 1);
    rearm();
}

/// Acknowledges the pending interrupt.
pub fn interrupt() {
    let id = read(CPU_INTERFACE + 0x00c) & 0x3ff;
    if id == SPURIOUS {
        return;
    }
    if id == TIMER_INTERRUPT {
        rearm();
    }
    write(CPU_INTERFACE + 0x010, id);
}
