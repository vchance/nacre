//! Starting the other cores, the way the device tree says: through PSCI, which
//! QEMU `virt` provides at `hvc`, or through a spin table, where a core waits
//! for an address to be written, as on a Raspberry Pi 4.

use core::arch::{asm, global_asm};
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::fdt::Start;
use super::{DIRECT, exception, fdt, paging, timer};
use crate::mm::PAGE;

global_asm!(concat!(include_str!("macros.s"), include_str!("smp.s")));

pub const MAX_CORES: usize = 8;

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
static mut CORE_STACKS: [CoreStacks; MAX_CORES] = [const {
    CoreStacks {
        exception_guard: [0; PAGE],
        exception: [0; EXCEPTION_STACK],
        stack_guard: [0; PAGE],
        stack: [0; STACK],
    }
}; MAX_CORES];

/// The address of the pages that stay unmapped below the other cores' stacks,
/// lowest first.
pub fn guard_pages() -> impl Iterator<Item = usize> {
    (1..MAX_CORES).flat_map(|core| {
        // SAFETY: only the address is taken.
        let base = unsafe { &raw const CORE_STACKS[core] } as usize;
        [
            base + offset_of!(CoreStacks, exception_guard),
            base + offset_of!(CoreStacks, stack_guard),
        ]
    })
}

fn stack_top(core: usize) -> u64 {
    // SAFETY: only the address is taken.
    unsafe { (&raw const CORE_STACKS[core]).add(1) as u64 }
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
static mut SECONDARY_BOOT: [Boot; MAX_CORES] = [const {
    Boot {
        stack: 0,
        exception_stack: 0,
        core: 0,
    }
}; MAX_CORES];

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
        unsafe { &raw const CORE_STACKS[core].stack_guard as u64 }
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
/// and returns how many cores run in all.
pub fn start_cores() -> usize {
    let tree = paging::device_tree();
    SMC.store(fdt::psci_smc(tree) == Some(true), Relaxed);
    let mut cores = 1;
    let mut started = [false; MAX_CORES];
    fdt::cpus(tree, |affinity, start| {
        // A core's number is affinity level 0 of its MPIDR, which is how
        // `core_id` finds it. Core 0 is the one running this.
        let core = (affinity & 0xff) as usize;
        if core == 0 || core >= MAX_CORES || affinity > 0xff || started[core] {
            return;
        }
        // SAFETY: only core 0 runs here, and core `core` has not started.
        let boot = unsafe {
            let boot = &raw mut SECONDARY_BOOT[core];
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
        }
    });
    cores
}

#[unsafe(no_mangle)]
extern "C" fn secondary_start(core: u64) -> ! {
    let _ = paging::install();
    exception::init();
    timer::start_core(core as usize);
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
