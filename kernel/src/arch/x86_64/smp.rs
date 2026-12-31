//! Starting the other cores. INIT and start-up interrupts send each to a small
//! 16-bit routine in low memory (`trampoline.s`), which switches it straight to
//! 64-bit mode on the kernel's tables and calls `ap_entry`.
//!
//! There is no limit on how many: each takes its number in the order it
//! arrives and waits, without a stack, until core 0 has counted them and made
//! each one's memory (`percore`), with an unmapped page below every stack.

use core::arch::{asm, global_asm};
use core::sync::atomic::{
    AtomicU32, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed,
    Ordering::Release,
};

use super::{exception, local, timer};

/// As the first core's (`efi.rs`, which says why this size).
const STACK_SIZE: usize = 64 * 1024;

/// Cores that reached 64-bit mode.
static COUNT: AtomicU32 = AtomicU32::new(0);
/// How many cores the kernel counted and will run, core 0 included; 0 until
/// their memory is made. A core that arrives after that is not among them and
/// must not run programs: it has a number of this or more.
static GO: AtomicU32 = AtomicU32::new(0);
/// Where the stack tops of cores 1 and up are.
static STACKS: AtomicUsize = AtomicUsize::new(0);
/// The kernel's root table, for new cores.
static ROOT: AtomicU64 = AtomicU64::new(0);
/// The low page holding the start-up routine, or 0 if there is none.
static PAGE: AtomicUsize = AtomicUsize::new(0);

global_asm!(include_str!("trampoline.s"));
global_asm!(
    include_str!("smp.s"),
    count = sym COUNT,
    root = sym ROOT,
    stacks = sym STACKS,
    go = sym GO,
    entry = sym ap_entry,
);

unsafe extern "C" {
    static trampoline_start: u8;
    static trampoline_end: u8;
    static trampoline_target: u8;
    static trampoline_long: u8;
    static trampoline_entry: u8;
    fn ap_long_mode();
}

fn read_cr(number: u8) -> u64 {
    let value: u64;
    // SAFETY: reading control registers.
    unsafe {
        match number {
            0 => asm!("mov {}, cr0", out(reg) value, options(nomem, nostack)),
            _ => asm!("mov {}, cr4", out(reg) value, options(nomem, nostack)),
        }
    }
    value
}

/// Copies the start-up routine to `page`, and the root table at `root` to the
/// page after it, with what new cores need to reach the kernel's tables.
///
/// # Safety
/// Both pages must be below 1 MiB, unused, kept out of the allocator, and
/// writable at their own addresses through the active tables; the tables at
/// `root` must be complete, map the first page as code at its own address, and
/// map the kernel's code so that `entry` is `ap_long_mode`.
pub unsafe fn prepare(page: usize, root: usize, entry_at: usize) {
    let start = (&raw const trampoline_start) as usize;
    let length = (&raw const trampoline_end) as usize - start;
    let target = (&raw const trampoline_target) as usize - start;
    let long = (&raw const trampoline_long) as usize - start;
    let entry = (&raw const trampoline_entry) as usize - start;
    let copy = page + 4096;
    assert!(copy + 4096 <= 1 << 20 && length <= 4096);

    let (low, high): (u32, u32);
    // SAFETY: reading EFER.
    unsafe {
        asm!("rdmsr", in("ecx") 0xc000_0080u32, out("eax") low, out("edx") high, options(nomem, nostack))
    };
    let efer = u64::from(high) << 32 | u64::from(low);
    // No PCID; write-protect and no-execute on, as `paging::init` sets them.
    let cr4 = read_cr(4) & !(1 << 17);
    let cr0 = read_cr(0) | 1 << 16;
    let efer = (efer | 1 << 11) & !(1 << 10);

    // SAFETY: the caller's promise; every write stays inside the page.
    unsafe {
        let base = page as *mut u8;
        core::ptr::copy_nonoverlapping(start as *const u8, base, length);
        let put = |offset: usize, value: u32| (base.add(offset) as *mut u32).write_unaligned(value);
        put(34, page as u32 + 8);
        core::ptr::copy_nonoverlapping(root as *const u8, copy as *mut u8, 4096);
        put(40, copy as u32);
        put(44, cr4 as u32);
        put(48, cr0 as u32);
        put(52, efer as u32);
        put(target, (page + long) as u32);
        (base.add(entry) as *mut u64).write_unaligned(entry_at as u64);
    }
    ROOT.store(root as u64, Relaxed);
    PAGE.store(page, Relaxed);
}

/// Where `ap_long_mode` is now, before the kernel moves.
pub fn entry_address() -> usize {
    ap_long_mode as *const () as usize
}

/// Core 0, once: starts the other cores, as many as there are, and returns how
/// many cores run in all.
pub fn start_cores() -> usize {
    let page = PAGE.load(Relaxed);
    if page == 0 {
        return 1;
    }
    #[cfg(feature = "bench")]
    let mut parked: &[u32] = &[];
    let arrived = match super::acpi::other_processors(timer::boot_apic_id(), &mut []) {
        // With duplicates, which the second look drops, this is too many.
        Some(0) => 0,
        Some(listed) => {
            // SAFETY: fresh, zeroed, page-aligned memory for `listed` numbers.
            let ids = unsafe {
                core::slice::from_raw_parts_mut(
                    crate::percore::pages(listed * size_of::<u32>()).cast::<u32>(),
                    listed,
                )
            };
            let wanted = super::acpi::other_processors(timer::boot_apic_id(), ids)
                .unwrap_or(0)
                .min(listed);
            let ids = &ids[..wanted];
            // A kernel built to measure runs on one thread of each physical
            // core; the others are started afterwards, and park.
            #[cfg(feature = "bench")]
            let (ids, siblings) = super::laptop::one_thread_a_core(ids, timer::boot_apic_id());
            #[cfg(feature = "bench")]
            let wanted = ids.len();
            #[cfg(feature = "bench")]
            {
                parked = siblings;
            }
            // An APIC ID that does not fit 8 bits can only be sent to in
            // x2APIC mode.
            // `ap-stack-test` takes it wherever the CPU has it, as no firmware
            // of QEMU's leaves such a machine for the kernel to switch.
            if cfg!(feature = "ap-stack-test") || ids.iter().any(|&id| id >= 0xff) {
                timer::enable_x2apic();
            }
            timer::wake(ids, page);
            // Exactly these cores are coming; give them time, as in an
            // emulator on a busy host a started core can wait long for a thread.
            for _ in 0..1000 + wanted * 100 {
                if COUNT.load(Acquire) as usize >= wanted {
                    break;
                }
                timer::delay_us(1_000);
            }
            (COUNT.load(Acquire) as usize).min(wanted)
        }
        None => start_unlisted(page),
    };
    let cores = 1 + arrived;
    if cores > 1 {
        admit(cores);
    }
    // Started only now, each takes a number of `cores` or more and halts in
    // the kernel (`smp.s`), where it leaves its core to its other thread and
    // still answers a system management interrupt.
    #[cfg(feature = "bench")]
    if !parked.is_empty() {
        if cores == 1 {
            GO.store(1, Release);
        }
        timer::wake(parked, page);
        for _ in 0..1000 {
            if COUNT.load(Acquire) as usize >= arrived + parked.len() {
                break;
            }
            timer::delay_us(1_000);
        }
    }
    timer::report_tsc();
    cores
}

/// Makes what cores 1 to `cores - 1` keep, lets them go on, and waits for
/// each to have compared its time stamp counter with this core's.
fn admit(cores: usize) {
    local::prepare(cores);
    exception::prepare(cores);
    let stacks = crate::percore::slice(cores - 1, |_| crate::percore::stack(STACK_SIZE));
    STACKS.store(stacks.as_ptr() as usize, Relaxed);
    // After everything those cores read.
    GO.store(cores as u32, Release);
    for _ in 0..1000 + cores * 100 {
        if timer::tsc_checked() as usize >= cores - 1 {
            break;
        }
        timer::delay_us(1_000);
    }
}

/// How many cores were let go on, or 1 before that.
#[cfg(feature = "usb-report")]
pub fn admitted() -> usize {
    (GO.load(Acquire) as usize).max(1)
}

/// Whether this runs on a core's ordinary stack, not on one an exception or a
/// trap from a program switched to (`exception`), nor on the firmware's.
#[cfg(feature = "usb-report")]
pub fn on_core_stack() -> bool {
    let at: usize;
    // SAFETY: reads RSP.
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) at, options(nomem, nostack)) };
    if super::efi::on_boot_stack(at) {
        return true;
    }
    let others = admitted() - 1;
    if others == 0 {
        return false;
    }
    // SAFETY: `admit` made this many tops and stored them before it let the
    // cores go; they live for ever and are not written again.
    let tops = unsafe { core::slice::from_raw_parts(STACKS.load(Acquire) as *const usize, others) };
    tops.iter().any(|&top| (top - STACK_SIZE..=top).contains(&at))
}

/// Without ACPI nothing says how many cores there are, so start all and wait
/// for them to stop arriving. The first may take a while; a machine with one
/// core pays the full second once, at boot.
fn start_unlisted(page: usize) -> usize {
    timer::wake_others(page);
    for _ in 0..100 {
        if COUNT.load(Acquire) != 0 {
            break;
        }
        timer::delay_us(10_000);
    }
    let mut seen = u32::MAX;
    while COUNT.load(Acquire) != seen {
        seen = COUNT.load(Acquire);
        timer::delay_us(50_000);
    }
    seen as usize
}

extern "sysv64" fn ap_entry(core: u32) -> ! {
    // This core is on the kernel's tables, which name entry 1 for the screen:
    // before anything it draws.
    super::paging::set_pat();
    exception::init(core as usize);
    #[cfg(feature = "ap-stack-test")]
    if core == 1 {
        // The line also marks the build (`scripts/test-matrix.py`).
        use core::fmt::Write;
        // The mode tells the test which case it got: the kernel's, and this
        // core's own, which `start_core` has not switched over yet.
        let (kernel, own) = timer::x2apic_modes();
        let _ = writeln!(
            super::Console,
            "ap-stack-test: core 1 overflows its stack, on purpose (x2APIC: kernel {kernel}, this core {own})"
        );
        overflow(0);
    }
    super::paging::enable_core_protections();
    super::fpu::enable();
    timer::start_core(core as usize);
    timer::check_tsc();
    crate::kmain::secondary(core as usize)
}

/// With `ap-stack-test`, core 1 recurses until its stack runs into its guard page,
/// to show that the other cores' stacks are guarded too.
#[cfg(feature = "ap-stack-test")]
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let frame = core::hint::black_box([depth; 64]);
    overflow(depth + 1) + frame[0]
}
