//! The local APIC: its timer, interrupts between cores, and waking cores. The
//! legacy interrupt controller is masked.
//!
//! The APIC timer's frequency is not measured: on QEMU a tick is about 16 ms,
//! on real hardware it may be several times longer.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};

use super::smp::MAX_CORES;

pub const VECTOR: u64 = 0x20;
/// Sent by one core to make another leave the program it runs.
pub const KICK: u64 = 0xf0;
pub const SPURIOUS: u64 = 0xff;
const INITIAL_COUNT: u32 = 1_000_000;

static BASE: AtomicUsize = AtomicUsize::new(0);
static X2APIC: AtomicBool = AtomicBool::new(false);
/// Each core's APIC ID, by core number.
static IDS: [AtomicU32; MAX_CORES] = [const { AtomicU32::new(u32::MAX) }; MAX_CORES];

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

fn read(register: usize) -> u32 {
    if X2APIC.load(Relaxed) {
        read_msr(0x800 + (register >> 4) as u32) as u32
    } else {
        // SAFETY: as for `write`.
        unsafe { ((BASE.load(Relaxed) + register) as *const u32).read_volatile() }
    }
}

fn apic_id() -> u32 {
    let id = read(0x020);
    if X2APIC.load(Relaxed) { id } else { id >> 24 }
}

/// This core's number.
pub fn core_id() -> usize {
    let id = apic_id();
    IDS.iter()
        .position(|i| i.load(Relaxed) == id)
        .expect("core not started")
}

fn mask_legacy_controller() {
    for port in [0x21u16, 0xa1] {
        // SAFETY: masks every line of the two 8259 controllers.
        unsafe { asm!("out dx, al", in("dx") port, in("al") 0xffu8, options(nomem, nostack)) };
    }
}

/// Core 0, once, with interrupts off; they arrive only while a program runs.
pub fn start() {
    mask_legacy_controller();
    let apic = read_msr(0x1b) | 1 << 11;
    write_msr(0x1b, apic);
    X2APIC.store(apic & 1 << 10 != 0, Relaxed);
    let base = (apic & 0x000f_ffff_ffff_f000) as usize;
    assert!(X2APIC.load(Relaxed) || base < 1 << 32, "APIC above 4 GiB");
    BASE.store(super::DIRECT + base, Relaxed);
    start_core(0);
}

/// Every core: its timer, and its entry in the table of cores.
pub fn start_core(core: usize) {
    if X2APIC.load(Relaxed) {
        let apic = read_msr(0x1b);
        if apic & 1 << 10 == 0 {
            write_msr(0x1b, apic | 1 << 11 | 1 << 10);
        }
    }
    IDS[core].store(apic_id(), Relaxed);
    write(0x0f0, 0x100 | SPURIOUS as u32);
    // Divide by 16, periodic.
    write(0x3e0, 0x3);
    write(0x320, VECTOR as u32 | 1 << 17);
    write(0x380, INITIAL_COUNT);
}

/// Acknowledges the timer interrupt or a kick.
pub fn interrupt() {
    write(0x0b0, 0);
}

fn send(destination: u32, command: u32) {
    if X2APIC.load(Relaxed) {
        write_msr(0x830, u64::from(destination) << 32 | u64::from(command));
    } else {
        write(0x310, destination << 24);
        write(0x300, command);
        while read(0x300) & 1 << 12 != 0 {
            core::hint::spin_loop();
        }
    }
}

/// Interrupts `core`, which takes it as soon as it runs a program.
pub fn interrupt_core(core: usize) {
    // SAFETY: a barrier only, so page table writes come before the interrupt.
    unsafe { asm!("mfence", options(nostack)) };
    send(IDS[core].load(Relaxed), KICK as u32);
}

/// INIT, then two start-up interrupts pointing at `page`, to every other core.
pub fn wake_others(page: usize) {
    const ALL_BUT_SELF: u32 = 0b11 << 18;
    send(0, ALL_BUT_SELF | 0x4500);
    delay_us(10_000);
    for _ in 0..2 {
        send(0, ALL_BUT_SELF | 0x4600 | (page >> 12) as u32);
        delay_us(200);
    }
}

/// Roughly `us` microseconds: a write to port 0x80 takes about one.
pub fn delay_us(us: u32) {
    for _ in 0..us {
        // SAFETY: port 0x80 is the POST code port, there only to be written.
        unsafe { asm!("out 0x80, al", in("al") 0u8, options(nomem, nostack)) };
    }
}
