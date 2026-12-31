//! Starting the other cores, the way the device tree says: through PSCI, which
//! QEMU `virt` provides at `hvc`, or through a spin table, where a core waits
//! for an address to be written, as on a Raspberry Pi 4.

use core::arch::{asm, global_asm};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use super::{DIRECT, exception, gic, local, paging, timer};
use crate::percore;
use crate::raw_cell::RawCell;
use fdt::Start;

global_asm!(
    // With LTO the two blocks that include the macros become one module, so
    // each forgets them after use.
    concat!(include_str!("macros.s"), include_str!("smp.s"), ".purgem drop_to_el1\n"),
    root = sym paging::ROOT,
);

/// Each core's kernel stack, core 0's too (`linker.ld`). Measured by painting
/// the stacks and running the test matrix: at most 26 KiB deep in a debug
/// build and 18 KiB in a release one (36 and 21 KiB on x86-64, the larger,
/// for which this size is chosen as well).
const STACK: usize = 64 * 1024;
const EXCEPTION_STACK: usize = 16 * 1024;
const CPU_ON: u64 = 0xc400_0003;

/// What a new core reads, with its MMU off, in the layout `smp.s` expects.
#[repr(C, align(64))]
struct Boot {
    stack: u64,
    exception_stack: u64,
    core: u64,
    /// The core's MPIDR affinity, and the physical address of the next
    /// `Boot`, 0 for none: how a core released from a spin table, which is told
    /// nothing, finds its own.
    mpidr: u64,
    next: u64,
}

/// The physical address of the first `Boot`, or 0.
#[unsafe(no_mangle)]
static SPIN_LIST: AtomicU64 = AtomicU64::new(0);

/// The MPIDR bits that identify a core: affinity levels 3 to 0.
const AFFINITY_MASK: u64 = 0xff_00ff_ffff;

/// What GICv2's target lists can name.
const GICV2_CORES: usize = 8;

fn mpidr() -> u64 {
    let value: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) value, options(nomem, nostack)) };
    value & AFFINITY_MASK
}

/// This core's number, which it put in `TPIDR_EL1` before anything asked.
pub fn core_id() -> usize {
    let core: usize;
    // SAFETY: reading a register that only `set_core_id` writes.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) core, options(nomem, nostack)) };
    core
}

/// Says which core this one is.
pub fn set_core_id(core: usize) {
    // SAFETY: the register holds nothing else, and programs cannot reach it.
    unsafe { asm!("msr tpidr_el1, {}", in(reg) core, options(nomem, nostack)) };
}

/// Whether the machine can run the core with this affinity other than core 0,
/// which is running this: the interrupt controller must be able to interrupt
/// it. GICv3 names a core within its group of 16 by the lowest level.
fn usable(affinity: u64) -> bool {
    affinity != mpidr() && (!gic::v3() || affinity & 0xff < 16)
}

/// How many cores the kernel will try to run, core 0 included: all the device
/// tree lists that the interrupt controller can reach, which for GICv2 is at
/// most 8.
pub fn core_count() -> usize {
    // GICv3's target list names a core within its group of 16 by the lowest
    // level: a first core past that cannot be sent an interrupt, and runs alone.
    if gic::v3() && mpidr() & 0xff >= 16 {
        let _ = writeln!(super::Console, "core 0's affinity is past 15 in its group: running one core");
        return 1;
    }
    let mut cores = 1;
    fdt::cpus(paging::device_tree(), |affinity, _| {
        if usable(affinity & AFFINITY_MASK) {
            cores += 1;
        }
    });
    if gic::v3() {
        cores
    } else {
        cores.min(GICV2_CORES)
    }
}

unsafe extern "C" {
    static __exception_stack_top: u8;
    fn secondary_entry();
    fn secondary_spin_entry();
}

/// The top of core `core`'s stack for exceptions.
pub fn exception_stack_top(core: usize) -> u64 {
    if core == 0 {
        (&raw const __exception_stack_top) as u64
    } else {
        local::of(core).exception_stack.load(Relaxed)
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

/// Makes the record of core `number`, with affinity `affinity`: its stacks,
/// and a place in the list `smp.s` searches.
fn prepare_core(boot: &RawCell<Boot>, number: usize, affinity: u64) {
    let exception_stack = percore::stack(EXCEPTION_STACK) as u64;
    local::of(number)
        .exception_stack
        .store(exception_stack, Relaxed);
    let value = Boot {
        stack: percore::stack(STACK) as u64,
        exception_stack,
        core: number as u64,
        mpidr: affinity,
        next: SPIN_LIST.load(Relaxed),
    };
    // SAFETY: only core 0 runs here, and the core that reads it has not
    // started.
    unsafe { boot.get().write(value) };
    clean(boot.get() as usize, size_of::<Boot>());
    SPIN_LIST.store(percore::physical(boot.get() as usize) as u64, Relaxed);
    clean((&raw const SPIN_LIST) as usize, size_of::<AtomicU64>());
}

/// Core 0, once: starts every other core the machine has, and returns how many
/// cores run in all. Their numbers are 0 to that, less one: a core the
/// firmware refuses to start gives its number to the next. A core released
/// from a spin table cannot report failure.
pub fn start_cores() -> usize {
    let tree = paging::device_tree();
    SMC.store(fdt::psci_smc(tree) == Some(true), Relaxed);
    let wanted = core_count();
    let mut listed = 1;
    fdt::cpus(tree, |_, _| listed += 1);
    // The affinities of core 0 among them, so one more than are needed.
    if listed > wanted + 1 {
        let _ = writeln!(
            super::Console,
            "only {wanted} of the machine's cores can be run: the interrupt controller \
             cannot reach the rest"
        );
    }
    if wanted == 1 {
        return 1;
    }
    local::prepare(wanted);
    let boots = percore::slice(wanted - 1, |_| {
        RawCell::new(Boot {
            stack: 0,
            exception_stack: 0,
            core: 0,
            mpidr: 0,
            next: 0,
        })
    });
    // Every record before any core is released: cores that share a release
    // address all wake at once.
    let mut number = 1;
    fdt::cpus(tree, |affinity, _| {
        let affinity = affinity & AFFINITY_MASK;
        if usable(affinity) && number < wanted {
            prepare_core(&boots[number - 1], number, affinity);
            number += 1;
        }
    });
    let mut cores = 1;
    let mut at = 0;
    fdt::cpus(tree, |affinity, start| {
        if !usable(affinity & AFFINITY_MASK) || at >= boots.len() {
            return;
        }
        let boot = boots[at].get();
        at += 1;
        // SAFETY: only core 0 writes a record, and the core that reads this
        // one has not started.
        unsafe {
            if (*boot).core != cores as u64 {
                // An earlier core would not start: this one takes its number.
                (*boot).core = cores as u64;
                local::of(cores)
                    .exception_stack
                    .store((*boot).exception_stack, Relaxed);
                clean(boot as usize, size_of::<Boot>());
            }
        }
        let ok = match start {
            Start::Psci => {
                psci(
                    CPU_ON,
                    affinity,
                    (secondary_entry as *const () as usize - DIRECT) as u64,
                    percore::physical(boot as usize) as u64,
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
            cores += 1;
        } else {
            let _ = writeln!(
                super::Console,
                "core with affinity {affinity:#x} did not start"
            );
        }
    });
    cores
}

#[unsafe(no_mangle)]
extern "C" fn secondary_start(core: u64) -> ! {
    set_core_id(core as usize);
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
