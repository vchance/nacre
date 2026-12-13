//! The local APIC timer. The legacy interrupt controller is masked.
//!
//! The APIC timer's frequency is not measured: on QEMU a tick is about 16 ms,
//! on real hardware it may be several times longer.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const VECTOR: u64 = 0x20;
pub const SPURIOUS: u64 = 0xff;
const INITIAL_COUNT: u32 = 1_000_000;

static BASE: AtomicUsize = AtomicUsize::new(0);
static X2APIC: AtomicBool = AtomicBool::new(false);

fn read_msr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reading an architectural MSR.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack))
    };
    u64::from(high) << 32 | u64::from(low)
}

fn write_msr(msr: u32, value: u64) {
    // SAFETY: only the APIC's MSRs are written.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack));
    }
}

fn write(register: usize, value: u32) {
    if X2APIC.load(Relaxed) {
        write_msr(0x800 + (register >> 4) as u32, u64::from(value));
    } else {
        // SAFETY: the APIC page, which the kernel maps below 4 GiB.
        unsafe { ((BASE.load(Relaxed) + register) as *mut u32).write_volatile(value) };
    }
}

fn mask_legacy_controller() {
    for port in [0x21u16, 0xa1] {
        // SAFETY: masks every line of the two 8259 controllers.
        unsafe { asm!("out dx, al", in("dx") port, in("al") 0xffu8, options(nomem, nostack)) };
    }
}

/// Call once, with interrupts off; they arrive only while a program runs.
pub fn start() {
    mask_legacy_controller();
    let apic = read_msr(0x1b) | 1 << 11;
    write_msr(0x1b, apic);
    X2APIC.store(apic & 1 << 10 != 0, Relaxed);
    let base = (apic & 0x000f_ffff_ffff_f000) as usize;
    assert!(X2APIC.load(Relaxed) || base < 1 << 32, "APIC above 4 GiB");
    BASE.store(base, Relaxed);

    write(0x0f0, 0x100 | SPURIOUS as u32);
    // Divide by 16, periodic.
    write(0x3e0, 0x3);
    write(0x320, VECTOR as u32 | 1 << 17);
    write(0x380, INITIAL_COUNT);
}

/// Acknowledges the timer interrupt.
pub fn interrupt() {
    write(0x0b0, 0);
}
