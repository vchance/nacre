//! The local APIC: its timer, interrupts between cores, and waking cores. The
//! legacy interrupt controller is masked.
//!
//! The timer is a one-shot, armed for a time and off otherwise. With the
//! TSC-deadline mode it compares the time stamp counter with a deadline;
//! without, it counts the APIC timer's own clock down. The kernel's clock is
//! the time stamp counter, in nanoseconds. Neither frequency is known, so core
//! 0 measures both against the legacy interval timer, whose 1.19 MHz clock
//! every PC has had since the first, over a centisecond at start-up. Values
//! that cannot be measured fall back to guesses that make slices and deadlines
//! longer or shorter, never wrong, though the clock then runs fast or slow.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

use super::smp::MAX_CORES;
use nacre_core::timer::scale;

pub const VECTOR: u64 = 0x20;
/// Sent by one core to make another leave the program it runs.
pub const KICK: u64 = 0xf0;
pub const SPURIOUS: u64 = 0xff;
const TSC_DEADLINE: u32 = 0x6e0;
/// Calibration window: 1/100 s of the interval timer's clock.
const PIT_WINDOW: u16 = 11_932;
const WINDOWS_PER_SECOND: u64 = 100;

static BASE: AtomicUsize = AtomicUsize::new(0);
static X2APIC: AtomicBool = AtomicBool::new(false);
/// Each core's APIC ID, by core number.
static IDS: [AtomicU32; MAX_CORES] = [const { AtomicU32::new(u32::MAX) }; MAX_CORES];
/// Whether the timer uses the TSC-deadline mode.
static DEADLINE_MODE: AtomicBool = AtomicBool::new(false);
const NANOSECONDS: u64 = 1_000_000_000;
/// Time stamp counter ticks in a second, and APIC timer counts in a second.
/// Until measured, the guesses `calibrate` falls back to.
static TSC_HZ: AtomicU64 = AtomicU64::new(2_000_000_000);
static APIC_HZ: AtomicU64 = AtomicU64::new(62_500_000);
/// Per core: how many times the timer interrupted.
static TICKS: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(0) }; MAX_CORES];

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
    write(0x0f0, 0x100 | SPURIOUS as u32);
    calibrate();
    start_core(0);
}

fn timestamp() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reads the time stamp counter.
    unsafe { asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack)) };
    u64::from(high) << 32 | u64::from(low)
}

fn outb(port: u16, value: u8) {
    // SAFETY: only the interval timer's and its gate's ports are written.
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
}

fn inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: only the gate's port is read.
    unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
    value
}

/// Waits `PIT_WINDOW` ticks of the interval timer's channel 2, gated by port
/// 0x61 so it needs no interrupt. False if it never finishes: no such timer.
fn pit_window() -> bool {
    // Gate off and speaker off, program channel 2 for one count, gate on.
    outb(0x61, inb(0x61) & !0b11);
    outb(0x43, 0b1011_0000);
    outb(0x42, PIT_WINDOW as u8);
    outb(0x42, (PIT_WINDOW >> 8) as u8);
    outb(0x61, (inb(0x61) & !0b10) | 1);
    for _ in 0..50_000_000 {
        if inb(0x61) & 1 << 5 != 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Core 0, once: chooses the timer's mode and measures the clocks' frequencies.
fn calibrate() {
    // CPUID.1:ECX bit 24: the TSC-deadline mode.
    let ecx: u32;
    // SAFETY: cpuid; rbx is reserved by the compiler, so it is saved around it.
    unsafe {
        asm!(
            "mov {saved:r}, rbx", "cpuid", "mov rbx, {saved:r}",
            saved = out(reg) _, inout("eax") 1 => _, out("ecx") ecx, out("edx") _,
            options(nomem, nostack),
        )
    };
    DEADLINE_MODE.store(ecx & 1 << 24 != 0, Relaxed);
    // The APIC counts down from the top at its divider of 16, in one-shot
    // mode, masked, while the window passes.
    write(0x3e0, 0x3);
    write(0x320, 1 << 16 | VECTOR as u32);
    write(0x380, u32::MAX);
    let start = timestamp();
    let measured = pit_window();
    let tsc = timestamp() - start;
    let apic = u32::MAX - read(0x390);
    write(0x380, 0);
    let (per_second_tsc, per_second_apic) = if measured && tsc > 0 && apic > 0 {
        (
            tsc * WINDOWS_PER_SECOND,
            u64::from(apic) * WINDOWS_PER_SECOND,
        )
    } else {
        // 2 GHz, and 62.5 MHz, which is 1 GHz at divide 16: wrong by a small
        // factor on most machines, which only changes how long slices and deadlines are.
        (2_000_000_000, 62_500_000)
    };
    TSC_HZ.store(per_second_tsc.clamp(1, u32::MAX.into()), Relaxed);
    APIC_HZ.store(per_second_apic.clamp(1, u32::MAX.into()), Relaxed);
}

/// Every core: its timer, off, and its entry in the table of cores.
pub fn start_core(core: usize) {
    if X2APIC.load(Relaxed) {
        let apic = read_msr(0x1b);
        if apic & 1 << 10 == 0 {
            write_msr(0x1b, apic | 1 << 11 | 1 << 10);
        }
    }
    IDS[core].store(apic_id(), Relaxed);
    write(0x0f0, 0x100 | SPURIOUS as u32);
    // Divide by 16; TSC-deadline or one-shot, and off until armed.
    write(0x3e0, 0x3);
    let mode = if DEADLINE_MODE.load(Relaxed) {
        2 << 17
    } else {
        0
    };
    write(0x320, VECTOR as u32 | mode);
    // The LVT write must be visible before the deadline MSR is written.
    // SAFETY: a barrier only.
    unsafe { asm!("mfence", options(nostack)) };
    disarm_timer();
}

/// The time stamp counter, in nanoseconds since it started.
pub fn now_ns() -> u64 {
    scale(timestamp(), NANOSECONDS, TSC_HZ.load(Relaxed))
}

/// Sets the timer to interrupt at `at`, a time on the clock `now_ns` reads; a
/// time that has passed interrupts at once. Replaces whatever it was set for.
pub fn arm_timer(at: u64) {
    let tsc_hz = TSC_HZ.load(Relaxed);
    if DEADLINE_MODE.load(Relaxed) {
        // Zero would disarm it, and that time is long past.
        write_msr(TSC_DEADLINE, scale(at, tsc_hz, NANOSECONDS).max(1));
    } else {
        // The APIC counts a duration, down from what it is given, which is at
        // most what a register holds: later than that is a spurious interrupt
        // at the most, which the scheduler arms again.
        let left = at.saturating_sub(now_ns());
        let count = scale(left, APIC_HZ.load(Relaxed), NANOSECONDS);
        write(0x380, count.clamp(1, u32::MAX.into()) as u32);
    }
}

/// Cancels the timer; a core that sleeps must not wake for it, unless it set
/// it for something.
pub fn disarm_timer() {
    if DEADLINE_MODE.load(Relaxed) {
        write_msr(TSC_DEADLINE, 0);
    } else {
        write(0x380, 0);
    }
}

/// Acknowledges the timer interrupt or a kick.
pub fn interrupt(tick: bool) {
    if tick {
        TICKS[core_id()].fetch_add(1, Relaxed);
    }
    write(0x0b0, 0);
}

/// Sleeps until an interrupt. `sti` takes effect after the next instruction,
/// so an interrupt cannot come between it and `hlt`, and one that came before
/// is taken at once and ends the sleep: a kick sent after the caller's last
/// look for work is not missed. The handler returns here, in the kernel.
pub fn idle() {
    // SAFETY: the handlers for every vector that can arrive are installed and
    // do not touch kernel state; interrupts are masked again on return.
    unsafe { asm!("sti", "hlt", "cli", options(nomem, nostack)) };
}

/// How many times the timer interrupted `core`.
pub fn ticks(core: usize) -> u64 {
    TICKS[core].load(Relaxed)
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

/// The APIC ID of the core this runs on.
pub fn boot_apic_id() -> u32 {
    apic_id()
}

/// INIT, then two start-up interrupts pointing at `page`, to each of the cores
/// with these APIC IDs. Ones the mode cannot address are skipped.
pub fn wake(ids: &[u32], page: usize) {
    let x2 = X2APIC.load(Relaxed);
    let ok = |id: &u32| x2 || *id < 0xff;
    for id in ids.iter().filter(|i| ok(i)) {
        send(*id, 0x4500);
    }
    delay_us(10_000);
    for _ in 0..2 {
        for id in ids.iter().filter(|i| ok(i)) {
            send(*id, 0x4600 | (page >> 12) as u32);
        }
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
