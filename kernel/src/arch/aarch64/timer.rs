//! The generic timer's virtual timer, and interrupts between cores, through a
//! GICv2 as on QEMU `virt` with `gic-version=2`.

use core::arch::asm;

const DISTRIBUTOR: usize = 0x0800_0000;
const CPU_INTERFACE: usize = 0x0801_0000;
/// The GIC's registers, for the kernel's page tables.
pub const GIC: (usize, usize) = (DISTRIBUTOR, CPU_INTERFACE + 0x1_0000);

/// The EL1 virtual timer's private interrupt.
const TIMER_INTERRUPT: u32 = 27;
/// The software interrupt one core sends another.
const KICK: u32 = 0;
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

/// Core 0, once, with interrupts masked: the shared distributor, then this
/// core's part. Interrupts arrive only while a program runs.
pub fn start() {
    write(DISTRIBUTOR, 1);
    start_core();
}

/// Every core: its timer, and its banked share of the distributor and CPU
/// interface.
pub fn start_core() {
    write(DISTRIBUTOR + 0x100, 1 << TIMER_INTERRUPT | 1 << KICK);
    for id in [TIMER_INTERRUPT, KICK] {
        // SAFETY: the priority registers are byte accessible.
        unsafe { ((DISTRIBUTOR + 0x400 + id as usize) as *mut u8).write_volatile(0x80) };
    }
    // Accept every priority, then turn the CPU interface on.
    write(CPU_INTERFACE + 0x004, 0xff);
    write(CPU_INTERFACE, 1);
    rearm();
}

/// Acknowledges the pending interrupt.
pub fn interrupt() {
    let acknowledged = read(CPU_INTERFACE + 0x00c);
    let id = acknowledged & 0x3ff;
    if id == SPURIOUS {
        return;
    }
    if id == TIMER_INTERRUPT {
        rearm();
    }
    // For a software interrupt the value also names the sender: write it whole.
    write(CPU_INTERFACE + 0x010, acknowledged);
}

/// Interrupts `core`, which takes it as soon as it runs a program.
pub fn interrupt_core(core: usize) {
    // SAFETY: a barrier only, so page table writes come before the interrupt.
    unsafe { asm!("dsb ish", options(nostack)) };
    // On `virt`, a core's CPU interface number is its core number.
    write(DISTRIBUTOR + 0xf00, 1 << (16 + core) | KICK);
}
