//! Starting the other cores, the way the device tree says: through PSCI, which
//! QEMU `virt` provides at `hvc`, or through a spin table, where a core waits
//! for an address to be written, as on a Raspberry Pi 4.

use core::arch::{asm, global_asm};
use core::fmt::Write as _;
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use super::{DIRECT, exception, paging, timer};
use crate::mm::PAGE;
use crate::raw_cell::RawCell;
use fdt::Start;

global_asm!(
    // With LTO the two blocks that include the macros become one module, so
    // each forgets them after use.
    concat!(include_str!("macros.s"), include_str!("smp.s"), ".purgem drop_to_el1\n"),
    max = const MAX_CORES,
);

pub const MAX_CORES: usize = 8;

/// Each core's kernel stack, core 0's too (`linker.ld`). Measured by painting
/// the stacks and running the test matrix: at most 26 KiB deep in a debug
/// build and 18 KiB in a release one (36 and 21 KiB on x86-64, the larger,
/// for which this size is chosen as well).
const STACK: usize = 64 * 1024;
const EXCEPTION_STACK: usize = 16 * 1024;
const CPU_ON: u64 = 0xc400_0003;

/// One core's stacks, each with an unmapped page below it: an overflow of
/// either runs into the guard instead of into the next core's memory, and
/// faults. `paging::init` leaves the guards unmapped.
#[repr(C, align(4096))]
struct CoreStacks {
    exception_guard: [u8; PAGE],
    exception: [u8; EXCEPTION_STACK],
    stack_guard: [u8; PAGE],
    stack: [u8; STACK],
}

/// Core 0 uses the stacks from the linker script instead of entry 0.
static CORE_STACKS: RawCell<[CoreStacks; MAX_CORES]> = RawCell::new(
    [const {
        CoreStacks {
            exception_guard: [0; PAGE],
            exception: [0; EXCEPTION_STACK],
            stack_guard: [0; PAGE],
            stack: [0; STACK],
        }
    }; MAX_CORES],
);

/// The address of the pages that stay unmapped below the other cores' stacks,
/// lowest first.
pub fn guard_pages() -> impl Iterator<Item = usize> {
    (1..MAX_CORES).flat_map(|core| {
        // SAFETY: only the address is taken.
        let base = unsafe { &raw const (*CORE_STACKS.get())[core] } as usize;
        [
            base + offset_of!(CoreStacks, exception_guard),
            base + offset_of!(CoreStacks, stack_guard),
        ]
    })
}

fn stack_top(core: usize) -> u64 {
    // SAFETY: only the address is taken.
    unsafe { (&raw const (*CORE_STACKS.get())[core]).add(1) as u64 }
}

/// What a new core reads, in the layout `smp.s` expects.
#[repr(C)]
struct Boot {
    stack: u64,
    exception_stack: u64,
    core: u64,
}

/// Where `smp.s` finds a core's `Boot` when it is not told: by core number.
#[unsafe(no_mangle)]
static SECONDARY_BOOT: RawCell<[Boot; MAX_CORES]> = RawCell::new(
    [const {
        Boot {
            stack: 0,
            exception_stack: 0,
            core: 0,
        }
    }; MAX_CORES],
);

/// The MPIDR bits that identify a core: affinity levels 3 to 0.
const AFFINITY_MASK: u64 = 0xff_00ff_ffff;
const NO_CORE: u64 = u64::MAX;

/// Each core's MPIDR affinity, by core number, as `build_core_table` made it
/// from the device tree: the boot core is core 0 and the rest follow in tree
/// order. Written only by core 0: by `build_core_table`, and by `drop_core`
/// for a core that would not start, which moves entries of cores not started
/// yet only. Read without a lock, by `core_id` and by `secondary_spin_entry`.
#[unsafe(no_mangle)]
static CORE_MPIDR: [AtomicU64; MAX_CORES] = [const { AtomicU64::new(NO_CORE) }; MAX_CORES];

fn mpidr() -> u64 {
    let value: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) value, options(nomem, nostack)) };
    value & AFFINITY_MASK
}

/// This core's number: its place in `CORE_MPIDR`. 0 for a core not in it,
/// which is only ever the boot core before the table exists.
pub fn core_id() -> usize {
    let me = mpidr();
    CORE_MPIDR
        .iter()
        .position(|entry| entry.load(Relaxed) == me)
        .unwrap_or(0)
}

/// The core number of the core with this affinity, if it has one.
fn core_of(affinity: u64) -> Option<usize> {
    let affinity = affinity & AFFINITY_MASK;
    CORE_MPIDR
        .iter()
        .position(|entry| entry.load(Relaxed) == affinity)
}

/// Core 0, once, first thing: numbers the cores. Core 0 is the one running
/// this; the others, up to `MAX_CORES`, follow in the order the tree lists
/// them, whatever their affinity (on a Raspberry Pi 5 it is level 1 that
/// differs, not level 0).
pub fn build_core_table() {
    CORE_MPIDR[0].store(mpidr(), Relaxed);
    let mut next = 1;
    fdt::cpus(paging::device_tree(), |affinity, _| {
        let affinity = affinity & AFFINITY_MASK;
        if next < MAX_CORES && core_of(affinity).is_none() {
            CORE_MPIDR[next].store(affinity, Relaxed);
            next += 1;
        }
    });
}

/// Takes core `core`, which would not start, out of the table, so that the
/// numbers of the cores that run have no gap: the kernel counts them and uses
/// 0..count. Only the entries after it move, and none of those cores has been
/// started, so no core's number changes under it.
fn drop_core(core: usize) {
    for i in core..MAX_CORES {
        let next = CORE_MPIDR
            .get(i + 1)
            .map_or(NO_CORE, |entry| entry.load(Relaxed));
        CORE_MPIDR[i].store(next, Relaxed);
    }
    clean_core_table();
}

/// Writes the table out to memory, for cores that start with their caches off.
fn clean_core_table() {
    clean(
        (&raw const CORE_MPIDR) as usize,
        size_of::<[AtomicU64; MAX_CORES]>(),
    );
}

unsafe extern "C" {
    static __exception_stack_top: u8;
    fn secondary_entry();
    fn secondary_spin_entry();
}

pub fn exception_stack_top(core: usize) -> u64 {
    if core == 0 {
        (&raw const __exception_stack_top) as u64
    } else {
        // SAFETY: only the address is taken.
        unsafe { &raw const (*CORE_STACKS.get())[core].stack_guard as u64 }
    }
}

/// Writes cached data at `address` out to memory, for a core whose MMU and
/// caches are still off.
fn clean(address: usize, length: usize) {
    // SAFETY: cache maintenance on mapped memory only.
    unsafe {
        for line in (address & !63..address + length).step_by(64) {
            asm!("dc civac, {}", in(reg) line, options(nostack));
        }
        asm!("dsb sy", options(nostack));
    }
}

/// Whether PSCI calls go to firmware at EL3 with `smc`, not to a hypervisor
/// with `hvc`.
static SMC: AtomicBool = AtomicBool::new(false);

fn psci(function: u64, a: u64, b: u64, c: u64) -> i64 {
    let result: u64;
    // SAFETY: a firmware call that only starts a core.
    unsafe {
        if SMC.load(Relaxed) {
            asm!(
                "smc #0",
                inlateout("x0") function => result,
                inlateout("x1") a => _,
                inlateout("x2") b => _,
                inlateout("x3") c => _,
                clobber_abi("C"),
                options(nostack),
            );
        } else {
            asm!(
                "hvc #0",
                inlateout("x0") function => result,
                inlateout("x1") a => _,
                inlateout("x2") b => _,
                inlateout("x3") c => _,
                clobber_abi("C"),
                options(nostack),
            );
        }
    }
    result as i64
}

/// Calls `visit` with the address where each core that waits in a spin table
/// is told to start, which the kernel must not use as memory.
pub fn spin_tables(mut visit: impl FnMut(usize)) {
    fdt::cpus(paging::device_tree(), |_, start| {
        if let Start::SpinTable(release) = start {
            visit(release);
        }
    });
}

/// Core 0, once: starts every other core the machine has, up to `MAX_CORES`,
/// and returns how many cores run in all. Their numbers are 0 to that, less
/// one: a core the firmware refuses to start gives its number to the next.
/// A core released from a spin table cannot report failure.
pub fn start_cores() -> usize {
    let tree = paging::device_tree();
    SMC.store(fdt::psci_smc(tree) == Some(true), Relaxed);
    // Cores that start with their caches off read the table from memory.
    clean_core_table();
    let mut cores = 1;
    let mut started = [false; MAX_CORES];
    fdt::cpus(tree, |affinity, start| {
        // Core 0 is the one running this, and was numbered first.
        let Some(core) = core_of(affinity).filter(|&c| c != 0 && !started[c]) else {
            return;
        };
        // SAFETY: only core 0 runs here, and core `core` has not started.
        let boot = unsafe {
            let boot = &raw mut (*SECONDARY_BOOT.get())[core];
            *boot = Boot {
                stack: stack_top(core),
                exception_stack: exception_stack_top(core),
                core: core as u64,
            };
            boot
        };
        clean(boot as usize, size_of::<Boot>());
        let ok = match start {
            Start::Psci => {
                psci(
                    CPU_ON,
                    affinity,
                    (secondary_entry as *const () as usize - DIRECT) as u64,
                    (boot as usize - DIRECT) as u64,
                ) == 0
            }
            Start::SpinTable(release) => {
                let entry = (secondary_spin_entry as *const () as usize - DIRECT) as u64;
                // SAFETY: the release address is in RAM, which is mapped, and
                // the core waiting there reads it with its caches off.
                unsafe { ((DIRECT + release) as *mut u64).write_volatile(entry) };
                clean(DIRECT + release, 8);
                // SAFETY: wakes the cores waiting for an event.
                unsafe { asm!("sev", options(nomem, nostack)) };
                true
            }
        };
        if ok {
            started[core] = true;
            cores += 1;
        } else {
            let _ = writeln!(
                super::Console,
                "core with affinity {affinity:#x} did not start"
            );
            drop_core(core);
        }
    });
    cores
}

#[unsafe(no_mangle)]
extern "C" fn secondary_start(core: u64) -> ! {
    let _ = paging::install();
    exception::init();
    timer::start_core(core as usize);
    // Each core's own registers: big and little cores differ, and the boot
    // core is not necessarily the vulnerable one.
    super::meltdown();
    #[cfg(feature = "ap-stack-test")]
    if core == 1 {
        overflow(0);
    }
    crate::kmain::secondary(core as usize)
}

/// Recurses until core 1's stack runs into its guard page.
#[cfg(feature = "ap-stack-test")]
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let frame = core::hint::black_box([depth; 64]);
    overflow(depth + 1) + frame[0]
}
