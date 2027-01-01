//! The local APIC: its timer, interrupts between cores, and waking cores. The
//! legacy interrupt controller is masked.
//!
//! The timer is a one-shot, armed for a time and off otherwise. With the
//! TSC-deadline mode it compares the time stamp counter with a deadline;
//! without, it counts the APIC timer's own clock down. The kernel's clock is
//! the time stamp counter, in nanoseconds. Neither frequency is known, so core
//! 0 measures both against the legacy interval timer, whose 1.19 MHz clock
//! every PC has had since the first, at start-up: windows of 5 and 20 ms, of
//! which the difference gives the rates (the costs at a window's ends cancel),
//! twice or more until two passes agree, about 55 ms in all. Values
//! that cannot be measured fall back to guesses that make slices and deadlines
//! longer or shorter, never wrong, though the clock then runs fast or slow.

use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
};

use super::local;
use super::exception::CORE_SELECTOR;
use nacre_core::rate::{Rates, Verdict, Window, apart_ppm, choose, rates};
use nacre_core::timer::scale;

pub const VECTOR: u64 = 0x20;
/// Sent by one core to make another leave the program it runs.
pub const KICK: u64 = 0xf0;
pub const SPURIOUS: u64 = 0xff;
const TSC_DEADLINE: u32 = 0x6e0;
/// Calibration windows, in ticks of the interval timer (1,193,182 Hz): a warm-up, discarded (the first port accesses of a boot are cold and
/// cost a hundred microseconds), and the short and the long window of a pass, 5 ms and 20 ms. A pass takes 25 ms.
const WARM_WINDOW: u16 = 5_966;
const SHORT_WINDOW: u16 = 5_966;
const LONG_WINDOW: u16 = 23_864;
/// At most this many passes; two that agree within `AGREE_PPM` (a tenth of a percent) end it. Normally two are enough: 5 + 50 ms.
const PASSES: usize = 4;
const AGREE_PPM: u64 = 1_000;
const WINDOWS_PER_SECOND: u64 = 100;
/// The most the counter's rate can be for `nacre_core::timer::scale` to convert exactly against a billion (2^64 / 10^9 is 18.4 GHz).
const COUNTER_HZ_MOST: u64 = 16_000_000_000;

static BASE: AtomicUsize = AtomicUsize::new(0);
static X2APIC: AtomicBool = AtomicBool::new(false);
/// Whether the timer uses the TSC-deadline mode.
static DEADLINE_MODE: AtomicBool = AtomicBool::new(false);
const NANOSECONDS: u64 = 1_000_000_000;
/// Time stamp counter ticks in a second, and APIC timer counts in a second.
/// Until measured, the guesses `calibrate` falls back to.
static TSC_HZ: AtomicU64 = AtomicU64::new(2_000_000_000);
static APIC_HZ: AtomicU64 = AtomicU64::new(62_500_000);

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

/// This core's number: the limit of a descriptor in its own GDT, which
/// `exception::init` sets before anything asks. Reading it costs no exit
/// from a virtual machine, as reading the APIC's ID would.
pub fn core_id() -> usize {
    let core: usize;
    // SAFETY: `lsl` reads a descriptor's limit; it changes only the flags.
    unsafe {
        asm!(
            "lsl {core:e}, {selector:e}",
            core = out(reg) core,
            selector = in(reg) u32::from(CORE_SELECTOR),
            options(nostack, readonly),
        );
    }
    core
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
    // The registers of a local APIC are not memory: the base is the processor's
    // own word, and the kernel writes there (a stop, as for the address above).
    assert!(
        X2APIC.load(Relaxed) || super::efi::not_ram(base as u64, 4096),
        "APIC on RAM"
    );
    BASE.store(super::DIRECT + base, Relaxed);
    write(0x0f0, 0x100 | SPURIOUS as u32);
    calibrate();
    super::ioapic::init();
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

/// One window of `ticks` of the interval timer's channel 2, gated by port 0x61 so that it needs no interrupt, measured with the time stamp
/// counter and the APIC timer: from the stamp taken as the gate is opened to the stamp taken as the end is seen. The ends carry costs that are
/// not the window's (the port accesses; the look at the end, late by 0 to one turn of the loop, which sets how closely passes can agree); they are the same for every window, and `nacre_core::rate` takes them away by
/// using the difference of two windows. `None` if the end never comes: no such timer, as on machines that gate its clock. The wait is bounded:
/// 20,000 counter ticks for each tick of the timer is more than a 10 GHz counter needs twice over.
fn measured_window(ticks: u16) -> Option<Window> {
    // Gate off and speaker off, program channel 2 for one count, start the APIC timer's count down, gate on.
    outb(0x61, inb(0x61) & !0b11);
    outb(0x43, 0b1011_0000);
    outb(0x42, ticks as u8);
    outb(0x42, (ticks >> 8) as u8);
    write(0x380, u32::MAX);
    outb(0x61, (inb(0x61) & !0b10) | 1);
    let start = timestamp();
    let patience = u64::from(ticks) * 20_000;
    loop {
        let mut seen = inb(0x61) & 1 << 5 != 0;
        let mut end = timestamp();
        // Out of patience: look once more before giving up. A virtual processor that was not run between the read and the stamp
        // makes `end` late with `seen` still "not yet"; only a port that still says no is no timer.
        if !seen && end - start > patience {
            seen = inb(0x61) & 1 << 5 != 0;
            end = timestamp();
            if !seen {
                return None;
            }
        }
        if seen {
            // A wrong length from a hold-up is out-voted by the other passes.
            let apic = u32::MAX - read(0x390);
            return Some(Window { pit_ticks: u32::from(ticks), counter: end - start, apic: u64::from(apic) });
        }
        core::hint::spin_loop();
    }
}

/// One pass: a short window and a long one, and what they say of the rates. `Err(())` if a window did not end (no interval timer); `Ok(None)`
/// if they give no rate, or one that no clock has (a port that answers all ones "finishes" at once).
fn pass() -> Result<Option<Rates>, ()> {
    let short = measured_window(SHORT_WINDOW).ok_or(())?;
    let long = measured_window(LONG_WINDOW).ok_or(())?;
    Ok(rates(short, long).filter(|r| r.counter_hz > 100_000_000 && r.apic_hz > 0))
}

/// What the CPU says of its clocks: the time stamp counter's frequency, and the
/// crystal's, which the APIC timer counts where it is given. 0 is unknown.
fn cpuid_clocks() -> (u64, u64) {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let leaves = __cpuid(0).eax;
    if leaves >= 0x15 {
        let ratio = __cpuid_count(0x15, 0);
        if ratio.eax != 0 && ratio.ebx != 0 && ratio.ecx != 0 {
            let crystal = u64::from(ratio.ecx);
            return (
                crystal * u64::from(ratio.ebx) / u64::from(ratio.eax),
                crystal,
            );
        }
    }
    let base_mhz = if leaves >= 0x16 {
        __cpuid_count(0x16, 0).eax & 0xffff
    } else {
        0
    };
    (u64::from(base_mhz) * 1_000_000, 0)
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
    if !invariant_tsc() {
        // A failed console write has nowhere to be reported.
        let _ = writeln!(
            super::Console,
            "warning: CPU does not report an invariant TSC; the clock may drift, \
             and cores' counters may disagree"
        );
    }
    // The APIC counts down from the top at its divider of 16, in one-shot
    // mode, masked, while the windows pass.
    write(0x3e0, 0x3);
    write(0x320, 1 << 16 | VECTOR as u32);
    let began = timestamp();
    // A warm-up, discarded: the first port accesses cost a hundred microseconds more than the later ones. Then passes of a short and a long
    // window, until two agree (`nacre_core::rate`): the costs at the windows' ends cancel in the difference, and a window that a system
    // management interrupt or a hypervisor held up is out-voted.
    let mut taken = [None; PASSES];
    let mut count = 0;
    let mut timer = measured_window(WARM_WINDOW).is_some();
    while timer && count < PASSES {
        match pass() {
            Ok(rates) => taken[count] = rates,
            Err(()) => timer = false,
        }
        if timer {
            count += 1;
            if count >= 2 && matches!(choose(&taken[..count], AGREE_PPM), Verdict::Agreed { .. }) {
                break;
            }
        }
    }
    let verdict = choose(&taken[..count], AGREE_PPM);
    let measured = match verdict {
        Verdict::Agreed { rates, .. } | Verdict::Disagreed { rates, .. } => Some(rates),
        Verdict::Unmeasured => None,
    };
    let (per_second_tsc, per_second_apic) = if let Some(rates) = measured {
        (rates.counter_hz, rates.apic_hz)
    } else {
        // What the CPU says, else 2 GHz and 62.5 MHz, which is 1 GHz at divide
        // 16: wrong by a small factor on most machines, which only changes how
        // long slices and deadlines are.
        let _ = writeln!(
            super::Console,
            "warning: timer: no interval timer answered, or no window of it gave a rate: the clock's rate is what the CPU says, or a guess"
        );
        let (tsc_hz, crystal_hz) = cpuid_clocks();
        let tsc_hz = if tsc_hz != 0 { tsc_hz } else { 2_000_000_000 };
        let apic_hz = if crystal_hz != 0 {
            crystal_hz / 16
        } else {
            // Count the APIC timer against the counter instead.
            write(0x380, u32::MAX);
            let start = timestamp();
            while timestamp() - start < tsc_hz / WINDOWS_PER_SECOND {
                core::hint::spin_loop();
            }
            u64::from(u32::MAX - read(0x390)) * WINDOWS_PER_SECOND
        };
        (tsc_hz, apic_hz)
    };
    write(0x380, 0);
    // `scale` is exact while the product of its two frequencies fits a u64: a counter up to 16 GHz against a billion, an APIC timer up to
    // 2^32 Hz against a billion. Beyond that the value is cut, and the clock would run fast: say so.
    let per_second_tsc_used = per_second_tsc.clamp(1, COUNTER_HZ_MOST);
    if per_second_tsc_used != per_second_tsc {
        let _ = writeln!(super::Console, "warning: timer: the counter's {per_second_tsc} Hz is beyond what the clock can convert: {per_second_tsc_used} Hz is used, and the clock runs fast");
    }
    TSC_HZ.store(per_second_tsc_used, Relaxed);
    APIC_HZ.store(per_second_apic.clamp(1, u32::MAX.into()), Relaxed);
    let millis = scale(timestamp() - began, 1000, per_second_tsc_used);
    match verdict {
        Verdict::Agreed { passes, ppm, .. } => {
            let _ = writeln!(
                super::Console,
                "timer: counter {per_second_tsc} Hz, APIC timer {per_second_apic} Hz, from the interval timer: {passes} passes, two agree within {ppm} ppm; took {millis} ms"
            );
        }
        Verdict::Disagreed { valid, passes: _, .. } if valid < 2 => {
            let _ = writeln!(
                super::Console,
                "warning: timer: only {valid} pass of the calibration gave a rate, so none could be checked against another: counter {per_second_tsc} Hz, APIC timer {per_second_apic} Hz; the clock may be off by a percent; took {millis} ms"
            );
        }
        Verdict::Disagreed { valid, passes, .. } => {
            let _ = writeln!(
                super::Console,
                "warning: timer: no two of {passes} passes of the calibration agree within {AGREE_PPM} ppm ({valid} gave a rate): the rates of the middle one are used, \
                 counter {per_second_tsc} Hz, APIC timer {per_second_apic} Hz; the clock may be off by a percent; took {millis} ms"
            );
        }
        Verdict::Unmeasured => {}
    }
    // What the CPU says of the counter, beside what was measured; the measurement is not replaced by it (a hypervisor may say what the host has).
    if measured.is_some() {
        let (says, crystal) = cpuid_clocks();
        if says != 0 && crystal != 0 {
            let _ = writeln!(
                super::Console,
                "timer: CPUID leaf 0x15 says the counter runs at {says} Hz, {} ppm from the measurement (the measurement is used)",
                apart_ppm(says, per_second_tsc)
            );
        }
    }
}

/// Every core: its timer, off, and its entry in the table of cores.
pub fn start_core(core: usize) {
    follow_x2apic();
    local::of(core).apic_id.store(apic_id(), Relaxed);
    set_logical(core);
    write(0x0f0, 0x100 | SPURIOUS as u32);
    // Divide by 16; TSC-deadline or one-shot, and off until armed.
    write(0x3e0, 0x3);
    let mode = if DEADLINE_MODE.load(Relaxed) {
        2 << 17
    } else {
        0
    };
    write(0x320, VECTOR as u32 | mode);
    // LINT0, where the legacy controller's line comes in: masked, so that not
    // even its spurious interrupt arrives, on a vector the kernel has not set.
    write(0x350, 1 << 16);
    // The LVT write must be visible before the deadline MSR is written.
    // SAFETY: a barrier only.
    unsafe { asm!("mfence", options(nostack)) };
    disarm_timer();
    super::stop::ready(core);
}

/// What `now_ns` read, or would have, when the time stamp counter read
/// `cycles`: for a reading taken before the counter's rate was known.
pub fn ns_of_cycles(cycles: u64) -> u64 {
    scale(cycles, NANOSECONDS, TSC_HZ.load(Relaxed))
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
        local::of(core_id()).ticks.fetch_add(1, Relaxed);
    }
    end_of_interrupt();
}

/// Whether the local APICs run in x2APIC mode.
pub fn x2apic() -> bool {
    X2APIC.load(Relaxed)
}

pub fn end_of_interrupt() {
    write(0x0b0, 0);
}

/// Core `core`'s APIC ID.
pub fn apic_id_of(core: usize) -> u32 {
    local::of(core).apic_id.load(Relaxed)
}

/// Sleeps until an interrupt. `sti` takes effect after the next instruction,
/// so an interrupt cannot come between it and `hlt`, and one that came before
/// is taken at once and ends the sleep: a kick sent after the caller's last
/// look for work is not missed. The handler returns here, in the kernel.
pub fn idle() {
    #[cfg(feature = "rt-report")]
    crate::rtholds::unmasking();
    // SAFETY: the handlers for every vector that can arrive are installed and
    // do not touch kernel state; interrupts are masked again on return.
    unsafe { asm!("sti", "hlt", "cli", options(nomem, nostack)) };
    #[cfg(feature = "rt-report")]
    crate::rtholds::woke();
    #[cfg(feature = "usb-report")]
    super::progress::test_panic();
}

/// Takes the interrupts pending now, without sleeping: for work that runs in
/// the kernel, which a program's running would otherwise let in. An interrupt
/// is taken after the instruction that follows `sti`.
pub fn poll_interrupts() {
    #[cfg(feature = "rt-report")]
    crate::rtholds::unmasking();
    // SAFETY: as for `idle`.
    unsafe { asm!("sti", "nop", "cli", options(nomem, nostack)) };
}

/// How many times the timer interrupted `core`.
pub fn ticks(core: usize) -> u64 {
    local::of(core).ticks.load(Relaxed)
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

/// Where logical sends reach `core`, which is the core this runs on
/// (`Local::logical`). In x2APIC mode the LDR is the processor's own, fixed by
/// its x2APIC ID; in xAPIC mode the kernel sets the flat model and a bit of
/// its own for each of cores 0 to 7.
fn set_logical(core: usize) {
    let logical = if X2APIC.load(Relaxed) {
        read(0x0d0)
    } else if core < 8 {
        write(0x0e0, u32::MAX);
        write(0x0d0, 1 << (24 + core));
        1 << (24 + core)
    } else {
        write(0x0d0, 0);
        0
    };
    local::of(core).logical.store(logical, Relaxed);
}

/// A send to physical ID `id` alone, as a group of `kick_group`.
const PHYSICAL: u64 = 1 << 63;

/// Which write of a shootdown's interrupts reaches `core`, and its bits in it
/// (`nacre_core::shootdown::Gather`): one write a cluster in x2APIC mode, one
/// for cores 0 to 7 in xAPIC mode, one a core otherwise.
pub fn kick_group(core: usize) -> (u64, u64) {
    let logical = local::of(core).logical.load(Relaxed);
    if logical == 0 {
        (PHYSICAL | u64::from(apic_id_of(core)), 0)
    } else if X2APIC.load(Relaxed) {
        (u64::from(logical >> 16), u64::from(logical & 0xffff))
    } else {
        (0, u64::from(logical >> 24))
    }
}

/// Sends the kick to a group `kick_group` gave. The caller has made the
/// writes it is about (page tables, the flush bits) visible first.
pub fn kick_write(group: u64, bits: u64) {
    if group & PHYSICAL != 0 {
        send(group as u32, KICK as u32);
    } else if X2APIC.load(Relaxed) {
        send((group as u32) << 16 | bits as u32, KICK as u32 | LOGICAL);
    } else {
        // The flat model's 8 bits, which `send` puts in the top byte.
        send(bits as u32, KICK as u32 | LOGICAL);
    }
}

/// Destination mode logical, in the ICR.
const LOGICAL: u32 = 1 << 11;

/// Before the first `kick_write` of a shootdown, as `interrupt_core` does
/// before each of its own.
pub fn kick_fence() {
    // SAFETY: a barrier only.
    unsafe { asm!("mfence", options(nostack)) };
}

/// Interrupts `core`, which takes it as soon as it runs a program.
pub fn interrupt_core(core: usize) {
    // SAFETY: a barrier only, so page table writes come before the interrupt.
    unsafe { asm!("mfence", options(nostack)) };
    send(apic_id_of(core), KICK as u32);
}

/// Where the kernel uses x2APIC mode, this core's APIC switched over too: it
/// takes no `send` before.
fn follow_x2apic() {
    if X2APIC.load(Relaxed) {
        let apic = read_msr(0x1b);
        if apic & 1 << 10 == 0 {
            // From a disabled APIC only by way of xAPIC mode (SDM, "x2APIC
            // State Transitions").
            if apic & 1 << 11 == 0 {
                write_msr(0x1b, apic | 1 << 11);
            }
            write_msr(0x1b, apic | 1 << 11 | 1 << 10);
        }
    }
}

/// Whether every other core that can be stopped has said it halted: what
/// `stop_others` waited for, if it came within its time.
#[cfg(feature = "usb-report")]
pub fn others_halted() -> bool {
    let me = core_id();
    (0..local::count())
        .filter(|&core| core != me && local::of(core).stoppable.load(SeqCst))
        .all(|core| local::of(core).stopped.load(SeqCst))
}

/// An NMI to every other core that can take one, and a short wait for each to
/// say it has halted (`stop`). For a crash, so nothing here waits without a
/// limit.
pub fn stop_others() {
    // Before `start` there is no APIC to send with, and no other core.
    if !X2APIC.load(Relaxed) && BASE.load(Relaxed) == 0 {
        return;
    }
    // The crash may be on a core before `start_core`.
    follow_x2apic();
    let me = core_id();
    let others = || (0..local::count()).filter(move |&core| core != me && local::of(core).stoppable.load(SeqCst));
    // SAFETY: a barrier only: the x2APIC's MSR write does not wait for stores.
    unsafe { asm!("mfence", options(nostack)) };
    for core in others() {
        send_nmi(apic_id_of(core));
    }
    // About a hundredth of a second at most: a core in system management mode takes
    // its NMI when it leaves.
    for _ in 0..10_000 {
        if others().all(|core| local::of(core).stopped.load(SeqCst)) {
            break;
        }
        delay_us(1);
    }
}

/// As `send`, but giving up on an APIC that does not take the interrupt.
fn send_nmi(destination: u32) {
    const NMI: u32 = 0x4400;
    if X2APIC.load(Relaxed) {
        write_msr(0x830, u64::from(destination) << 32 | u64::from(NMI));
    } else if destination < 0xff {
        let idle = || (0..100_000).any(|_| read(0x300) & 1 << 12 == 0);
        idle();
        write(0x310, destination << 24);
        write(0x300, NMI);
        idle();
    }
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

/// Core 0, before it wakes cores whose IDs need more than 8 bits: the APIC
/// goes into x2APIC mode, if it has one, and every core after does the same
/// (`start_core`).
pub fn enable_x2apic() {
    use core::arch::x86_64::__cpuid;
    if !X2APIC.load(Relaxed) && __cpuid(1).ecx & 1 << 21 != 0 {
        write_msr(0x1b, read_msr(0x1b) | 1 << 11 | 1 << 10);
        X2APIC.store(true, Relaxed);
        // The flat ID set in xAPIC mode is gone: the LDR is now the processor's.
        let core = super::core_id();
        set_logical(core);
        // And the ID is all 32 bits, not the 8 that `start_core` read.
        local::of(core).apic_id.store(apic_id(), Relaxed);
    }
}

/// Whether the kernel uses x2APIC mode, and whether this core's APIC is in it.
#[cfg(feature = "ap-stack-test")]
pub fn x2apic_modes() -> (bool, bool) {
    (X2APIC.load(Relaxed), read_msr(0x1b) & 1 << 10 != 0)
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

/// Roughly `us` microseconds: a write to port 0x80 takes about one. Core 0 waits
/// here for the others to start, so it answers their clock checks meanwhile.
pub fn delay_us(us: u32) {
    for _ in 0..us {
        answer_tsc_request();
        // SAFETY: port 0x80 is the POST code port, there only to be written.
        unsafe { asm!("out 0x80, al", in("al") 0u8, options(nomem, nostack)) };
    }
}

/// CPUID.80000007H:EDX bit 8: the time stamp counter runs at one rate whatever
/// the core's power state, and the CPU keeps the cores' counters together.
fn invariant_tsc() -> bool {
    use core::arch::x86_64::__cpuid;
    // The leaf is read only if the CPU lists it.
    __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & 1 << 8 != 0
}

/// How far a core's counter may be from core 0's, beyond what the measurement
/// itself cannot resolve, before the clock is called skewed: a few microseconds
/// at most, far less than a time slice.
const TSC_SKEW_LIMIT: u64 = 2_000;
const TSC_ROUNDS: usize = 16;

/// The round an application core is asking core 0 about, and the last round
/// core 0 answered with its own counter in `BOOT_TSC`.
static TSC_REQUEST: AtomicU64 = AtomicU64::new(0);
static TSC_ANSWER: AtomicU64 = AtomicU64::new(0);
static BOOT_TSC: AtomicU64 = AtomicU64::new(0);
/// Held by the one application core measuring at a time.
static TSC_BUSY: AtomicBool = AtomicBool::new(false);
/// Cores finished measuring, the largest unexplained difference seen in
/// counter ticks, and how many could not be measured.
static TSC_DONE: AtomicU32 = AtomicU32::new(0);
static TSC_WORST: AtomicU64 = AtomicU64::new(0);
static TSC_UNMEASURED: AtomicU32 = AtomicU32::new(0);

/// Core 0, in its waits: replies to a core asking for its counter.
fn answer_tsc_request() {
    let round = TSC_REQUEST.load(Acquire);
    if round != TSC_ANSWER.load(Relaxed) {
        BOOT_TSC.store(timestamp(), Relaxed);
        TSC_ANSWER.store(round, Release);
    }
}

/// How many cores have finished `check_tsc`, measured or not.
pub fn tsc_checked() -> u32 {
    TSC_DONE.load(Acquire)
}

/// Each core but 0, once started, with core 0 in its waits for cores: compares
/// this core's counter with core 0's. It asks, reads its own counter before
/// and after core 0 answers with its own, and so knows that core 0's reading
/// lies between the two; the shortest of several rounds pins down the
/// difference best. No answer in time, such as when core 0 has stopped
/// waiting, leaves the core unmeasured.
pub fn check_tsc() {
    while TSC_BUSY.swap(true, Acquire) {
        core::hint::spin_loop();
    }
    let patience = TSC_HZ.load(Relaxed) / 20;
    // The reading pair (before, after) that was quickest, and core 0's between.
    let mut best: Option<(u64, u64, u64)> = None;
    for _ in 0..TSC_ROUNDS {
        let round = TSC_REQUEST.load(Relaxed) + 1;
        let before = timestamp();
        TSC_REQUEST.store(round, Release);
        while TSC_ANSWER.load(Acquire) != round {
            if timestamp() - before > patience {
                break;
            }
            core::hint::spin_loop();
        }
        if TSC_ANSWER.load(Acquire) != round {
            break;
        }
        let after = timestamp();
        let boot = BOOT_TSC.load(Relaxed);
        if best.is_none_or(|(b, a, _)| after - before < a - b) {
            best = Some((before, after, boot));
        }
    }
    match best {
        Some((before, after, boot)) => {
            let middle = before + (after - before) / 2;
            let uncertainty = (after - before) / 2;
            let excess = boot.abs_diff(middle).saturating_sub(uncertainty);
            TSC_WORST.fetch_max(excess, Relaxed);
        }
        None => {
            TSC_UNMEASURED.fetch_add(1, Relaxed);
        }
    }
    TSC_BUSY.store(false, Release);
    TSC_DONE.fetch_add(1, Release);
}

/// Core 0, after the others started: says so if any core's counter differs.
pub fn report_tsc() {
    let worst = TSC_WORST.load(Relaxed);
    let unmeasured = TSC_UNMEASURED.load(Relaxed);
    // A failed console write has nowhere to be reported.
    if worst > TSC_SKEW_LIMIT {
        let _ = writeln!(
            super::Console,
            "warning: a core's time stamp counter differs from core 0's by at least {worst} \
             ticks; the clock is not the same on every core"
        );
    }
    if unmeasured != 0 {
        let _ = writeln!(
            super::Console,
            "warning: could not compare the time stamp counters of {unmeasured} core(s) with core 0's"
        );
    }
}
