//! Starting the other cores. INIT and start-up interrupts send each to a small
//! 16-bit routine in low memory (`trampoline.s`), which switches it straight to
//! 64-bit mode on the kernel's tables and calls `ap_entry`.
//!
//! Each stack has an unmapped guard page below it (`guard_pages`), so an
//! overflow faults instead of running into the next stack.

use core::arch::{asm, global_asm};
use core::sync::atomic::{
    AtomicU32, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed,
    Ordering::Release,
};

use super::{exception, timer};
use crate::raw_cell::RawCell;

pub const MAX_CORES: usize = 8;
/// As the first core's (`efi.rs`, which says why this size).
const STACK_SIZE: usize = 64 * 1024;

/// A stack and, below it, a page `paging::init` leaves unmapped.
#[repr(C, align(4096))]
struct Stack {
    guard: [u8; 4096],
    memory: [u8; STACK_SIZE],
}

/// Core k uses entry k - 1.
static STACKS: RawCell<[Stack; MAX_CORES - 1]> = RawCell::new(
    [const {
        Stack {
            guard: [0; 4096],
            memory: [0; STACK_SIZE],
        }
    }; MAX_CORES - 1],
);

/// The guard page of each other core's stack.
pub fn guard_pages() -> impl Iterator<Item = usize> {
    // SAFETY: only addresses are taken.
    (0..MAX_CORES - 1).map(|i| unsafe { (&raw const (*STACKS.get())[i].guard) as usize })
}
/// Cores that reached 64-bit mode, counting any beyond `MAX_CORES`.
static COUNT: AtomicU32 = AtomicU32::new(0);
/// How many cores the kernel counted and will run, core 0 included; 0 until
/// `start_cores` has decided. A core that arrives after that is not among
/// them and must not run programs: it has a number of this or more.
static ADMITTED: AtomicUsize = AtomicUsize::new(0);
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
    entry = sym ap_entry,
    max = const MAX_CORES,
    stride = const size_of::<Stack>(),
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

/// Core 0, once: starts the other cores, up to `MAX_CORES`, and returns how
/// many cores run in all.
pub fn start_cores() -> usize {
    let cores = count_cores();
    ADMITTED.store(cores, Release);
    cores
}

fn count_cores() -> usize {
    let page = PAGE.load(Relaxed);
    if page == 0 {
        return 1;
    }
    let mut ids = [0u32; MAX_CORES - 1];
    match super::acpi::other_processors(timer::boot_apic_id(), &mut ids) {
        Some(total) => {
            let wanted = total.min(MAX_CORES - 1);
            if wanted == 0 {
                return 1;
            }
            timer::wake(&ids[..wanted], page);
            // Exactly these cores are coming; give each a second, as in an
            // emulator on a busy host a started core can wait long for a thread.
            for _ in 0..wanted * 1000 {
                if COUNT.load(Acquire) as usize >= wanted && timer::tsc_checked() as usize >= wanted
                {
                    break;
                }
                timer::delay_us(1_000);
            }
            timer::report_tsc();
            1 + (COUNT.load(Acquire) as usize).min(wanted)
        }
        None => start_unlisted(page),
    }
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
    timer::report_tsc();
    1 + (seen as usize).min(MAX_CORES - 1)
}

extern "sysv64" fn ap_entry(core: u32) -> ! {
    exception::init(core as usize);
    #[cfg(feature = "ap-stack-test")]
    if core == 1 {
        overflow(0);
    }
    super::paging::enable_core_protections();
    super::fpu::enable();
    timer::start_core(core as usize);
    timer::check_tsc();
    // Numbers are given in order of arrival, so a core that came after the
    // wait gave up has a number past those counted: it stays parked.
    let admitted = loop {
        match ADMITTED.load(Acquire) {
            0 => core::hint::spin_loop(),
            n => break n,
        }
    };
    if core as usize >= admitted {
        super::halt();
    }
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
