//! Starting the other cores through PSCI, which QEMU `virt` provides at `hvc`.
//!
//! Only core 0's stack has a guard page; the others do not yet.

use core::arch::{asm, global_asm};

use super::{exception, paging, timer};

global_asm!(include_str!("smp.s"));

pub const MAX_CORES: usize = 8;

const STACK: usize = 64 * 1024;
const EXCEPTION_STACK: usize = 16 * 1024;
const CPU_ON: u64 = 0xc400_0003;

#[repr(C, align(16))]
struct Stack([u8; STACK]);

#[repr(C, align(16))]
struct ExceptionStack([u8; EXCEPTION_STACK]);

/// Core 0 uses the stacks from the linker script instead of entry 0.
static mut STACKS: [Stack; MAX_CORES] = [const { Stack([0; STACK]) }; MAX_CORES];
static mut EXCEPTION_STACKS: [ExceptionStack; MAX_CORES] =
    [const { ExceptionStack([0; EXCEPTION_STACK]) }; MAX_CORES];

/// What a new core reads before its MMU is on, in the layout `smp.s` expects.
#[repr(C)]
struct Boot {
    stack: u64,
    exception_stack: u64,
    core: u64,
    root: u64,
}

static mut BOOT: [Boot; MAX_CORES] = [const {
    Boot {
        stack: 0,
        exception_stack: 0,
        core: 0,
        root: 0,
    }
}; MAX_CORES];

unsafe extern "C" {
    static __exception_stack_top: u8;
    fn secondary_entry();
}

pub fn exception_stack_top(core: usize) -> u64 {
    if core == 0 {
        (&raw const __exception_stack_top) as u64
    } else {
        // SAFETY: only the address is taken.
        unsafe { (&raw mut EXCEPTION_STACKS[core]).add(1) as u64 }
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

fn psci(function: u64, a: u64, b: u64, c: u64) -> i64 {
    let result: u64;
    // SAFETY: a firmware call that only starts a core.
    unsafe {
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
    result as i64
}

/// Core 0, once: starts every other core the machine has, up to `MAX_CORES`,
/// and returns how many cores run in all.
pub fn start_cores() -> usize {
    let mut cores = 1;
    for core in 1..MAX_CORES {
        // SAFETY: only core 0 runs here, and core `core` has not started.
        let boot = unsafe {
            let boot = &raw mut BOOT[core];
            *boot = Boot {
                stack: (&raw mut STACKS[core]).add(1) as u64,
                exception_stack: exception_stack_top(core),
                core: core as u64,
                root: paging::kernel_root() as u64,
            };
            boot
        };
        clean(boot as usize, size_of::<Boot>());
        // On `virt`, affinity level 0 of a core's MPIDR is its core number.
        if psci(
            CPU_ON,
            core as u64,
            secondary_entry as *const () as usize as u64,
            boot as u64,
        ) != 0
        {
            break;
        }
        cores += 1;
    }
    cores
}

#[unsafe(no_mangle)]
extern "C" fn secondary_start(core: u64, root: u64) -> ! {
    exception::init();
    paging::enable(root as usize);
    timer::start_core(core as usize);
    crate::kmain::secondary(core as usize)
}
