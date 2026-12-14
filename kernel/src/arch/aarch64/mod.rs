//! AArch64, on QEMU `virt` and on Raspberry Pi hardware: what differs between
//! them comes from the device tree the boot loader passes.

mod devices;
mod exception;
mod gic;
pub mod paging;
mod smp;
mod timer;
mod user;

use core::arch::{asm, global_asm};
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

// `.purgem`: see smp.rs.
global_asm!(concat!(include_str!("macros.s"), include_str!("boot.s"), ".purgem drop_to_el1\n"));

pub const NAME: &str = "aarch64";
pub const ELF_MACHINE: u16 = 183;

/// Where the kernel sees physical memory: the start of the upper half, which
/// TTBR1 maps. The kernel image is linked here plus its load address.
pub const DIRECT: usize = 0xffff_8000_0000_0000;

/// Where the console's PL011 is, as the kernel sees it: 0 until the device
/// tree has been read, when output is dropped.
static UART: AtomicUsize = AtomicUsize::new(0);
const UART_FR: usize = 0x18;
const UART_FR_TXFF: u32 = 1 << 5;

pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let uart = UART.load(Relaxed);
        if uart == 0 {
            return Ok(());
        }
        for byte in s.bytes() {
            // SAFETY: the device tree says a PL011 is here, and the MMU maps
            // its page as device memory, in the boot tables or the kernel's.
            unsafe {
                while ((uart + UART_FR) as *const u32).read_volatile() & UART_FR_TXFF != 0 {}
                (uart as *mut u32).write_volatile(u32::from(byte));
            }
        }
        Ok(())
    }
}

/// Starts using the PL011 at physical address `uart`, which must be mapped.
fn set_console(uart: usize) {
    UART.store(DIRECT + uart, Relaxed);
}

/// Faults on purpose: one breakpoint that returns, then a fatal bad read.
#[cfg(feature = "fault-test")]
pub fn test_faults() {
    use fmt::Write;
    // SAFETY: the handler resumes after `brk`.
    unsafe { asm!("brk #0") };
    let _ = writeln!(Console, "resumed after breakpoint");
    // SAFETY: this address is past the RAM of any machine the run script
    // starts, so the load faults and never completes.
    unsafe { asm!("ldr {v}, [{a}]", v = out(reg) _, a = in(reg) 0x4_0000_0000_u64) };
}

/// Maps a program page, makes its tables active, and reads it from the
/// kernel. With PAN on, the read faults and never completes.
#[cfg(feature = "pan-test")]
pub fn test_pan() {
    use crate::mm::Kind;
    use crate::space::{AddressSpace, USER_BASE};
    use fmt::Write;
    let mut space = AddressSpace::new().expect("out of memory");
    space
        .map(USER_BASE, Kind::Data, |bytes| bytes[0] = 42)
        .expect("out of memory");
    paging::activate(space.root(), 1, true);
    let _ = writeln!(Console, "kernel reading program memory directly");
    // SAFETY: none if PAN works; the read is the test.
    let value = unsafe { (USER_BASE as *const u8).read_volatile() };
    let _ = writeln!(Console, "read {value}: PAN did not stop the kernel");
}

/// Whether speculation could let a program read kernel memory through the
/// shared tables (Meltdown). The CPU says it cannot with CSV3; older Arm cores
/// predate that field, so cores Arm's published list of speculative processor
/// vulnerabilities gives as not affected by variant 3 are also accepted. Arm's
/// Cortex-A75 is affected, and has no CSV3, so the kernel refuses to boot on it
/// rather than carry a second page-table scheme (ARCHITECTURE.md, section 4).
/// Other cores boot with the answer as information. Qualcomm's Falkor is
/// believed affected too but is not listed here: not confirmed against Arm's
/// or Linux's lists.
pub fn meltdown() -> &'static str {
    let pfr0: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0, options(nomem, nostack)) };
    let midr: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, midr_el1", out(reg) midr, options(nomem, nostack)) };
    let implementer = midr >> 24 & 0xff;
    let part = midr >> 4 & 0xfff;
    // Cortex-A35, A53, A55, A57, A72, A73, A76, N1, A77.
    const UNAFFECTED: [u64; 9] = [
        0xd04, 0xd03, 0xd05, 0xd07, 0xd08, 0xd09, 0xd0b, 0xd0c, 0xd0d,
    ];
    if pfr0 >> 60 != 0 {
        "not affected (CSV3)"
    } else if implementer == 0x41 && UNAFFECTED.contains(&part) {
        "not affected (known core)"
    } else if implementer == 0x41 && part == 0xd0a {
        panic!("meltdown: Cortex-A75 is affected and has no CSV3; no page-table isolation");
    } else {
        "CPU does not say it is immune; no page-table isolation yet"
    }
}

pub use devices::{
    clear_ports, device_memory_allowed, device_memory_given, has_ports, interrupt_allowed,
    load_ports, mask_line, ports_allowed, route_line, set_ports, unmask_line,
};
pub use paging::free_memory;
pub use smp::{MAX_CORES, start_cores};
pub use timer::{
    arm_timer, disarm_timer, idle, interrupt_core, now_ns, poll_interrupts,
    start as start_timer, ticks,
};
pub use user::{Context, run, sync_code};

/// The number of the core this runs on, from 0. Only after `start_cores`.
pub fn core_id() -> usize {
    smp::core_id()
}

/// Turns on the kernel's page tables; says what protects the kernel.
pub fn protect_memory() -> &'static str {
    paging::init()
}

/// The device tree, for the root task to find devices in.
#[cfg(feature = "shell")]
pub fn device_tree() -> &'static [u8] {
    paging::device_tree()
}

pub fn halt() -> ! {
    loop {
        // SAFETY: `wfe` only waits for an event.
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}

#[unsafe(no_mangle)]
extern "C" fn arch_start(device_tree: usize) -> ! {
    paging::set_device_tree(device_tree);
    smp::build_core_table();
    // The boot tables map the first 4 GiB, which holds the console on `virt`
    // and the Raspberry Pi 4; without one, output is dropped.
    if let Some(uart) = fdt::uart(paging::device_tree()).filter(|&uart| uart < 4 << 30) {
        set_console(uart);
    }
    exception::init();
    crate::kmain::kmain()
}

/// The screen a console program may be given: none, as no screen is driven.
pub fn screen_for_programs() -> Option<[u64; 4]> {
    None
}

/// Nothing to take back for a crash message: it goes to the serial port only.
pub fn crash() {}
