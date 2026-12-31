//! AArch64, on QEMU `virt` and on Raspberry Pi hardware: what differs between
//! them comes from the device tree the boot loader passes.

mod devices;
mod exception;
mod gic;
mod local;
pub mod paging;
mod random;
mod services;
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

/// With 4 KiB pages and four levels, a page table entry names physical
/// addresses of at most 48 bits (`boot.s` sets `TCR_EL1.IPS` to what the CPU
/// has, up to that).
pub const PHYSICAL_LIMIT: usize = 1 << 48;

/// Where the console's PL011 is, as the kernel sees it: 0 until the device
/// tree has been read, when output is dropped.
static UART: AtomicUsize = AtomicUsize::new(0);
const UART_FR: usize = 0x18;
const UART_FR_TXFF: u32 = 1 << 5;

/// Whether the registers of the log's serial port are in the `pages` at
/// `base`.
pub fn console_memory(base: usize, pages: usize) -> bool {
    let uart = UART.load(Relaxed);
    uart != 0 && (base..base.saturating_add(pages.saturating_mul(4096))).contains(&(uart - DIRECT))
}

/// No I/O ports here.
pub fn console_ports(_first: u16, _count: u16) -> bool {
    false
}

/// Whether `line` is the interrupt of that port, as the device tree names it.
pub fn console_line(line: u32) -> bool {
    fdt::console_uart(paging::device_tree()).is_some_and(|(_, uart)| uart == line)
}

/// Writes of `bytes` to the serial port what its FIFO takes now.
pub fn serial_try_write(bytes: &[u8]) -> usize {
    let uart = UART.load(Relaxed);
    if uart == 0 {
        return bytes.len();
    }
    let mut taken = 0;
    for &byte in bytes {
        // SAFETY: as in `Console::write_str`.
        unsafe {
            if ((uart + UART_FR) as *const u32).read_volatile() & UART_FR_TXFF != 0 {
                break;
            }
            (uart as *mut u32).write_volatile(u32::from(byte));
        }
        taken += 1;
    }
    taken
}

/// Writes `bytes` to the serial port, waiting for room.
pub fn serial_break(bytes: &[u8]) {
    program_output(bytes);
}

/// There is no screen of its own.
pub fn screen_break() {}

/// The physical address of `address`, which is in the kernel's image.
#[cfg(feature = "shell")]
pub fn kernel_physical(address: usize) -> usize {
    address - DIRECT
}

/// Writes what a program wrote: to where the kernel's lines go, but not into
/// the kernel's log.
pub fn program_output(text: &[u8]) {
    let mut utf8 = [0; 4];
    for &byte in text {
        put_out(char::from(byte).encode_utf8(&mut utf8));
    }
}

pub struct Console;

/// One line of the kernel's log. The caller holds the console lock.
pub fn log(message: fmt::Arguments) {
    struct Pieces;
    impl fmt::Write for Pieces {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            crate::klog::keep(s);
            if !crate::klog::deferred() {
                put_out(s);
            }
            Ok(())
        }
    }
    // A failed console write has nowhere to be reported.
    let _ = fmt::Write::write_fmt(&mut Pieces, format_args!("[kernel] {message}\n"));
}

/// The port took `bytes` of what was kept: there is no screen.
pub fn port_wrote(_bytes: &[u8]) {}

pub fn screen_piece() -> bool {
    false
}

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::klog::keep(s);
        put_out(s);
        Ok(())
    }
}

fn put_out(s: &str) {
    let uart = UART.load(Relaxed);
    if uart == 0 {
        return;
    }
    for byte in s.bytes() {
        // SAFETY: the device tree says a PL011 is here, and the MMU maps
        // its page as device memory, in the boot tables or the kernel's.
        unsafe {
            // Bounded as on a PC (`serial::put_raw`): a port that stops
            // draining loses bytes and does not hang the core.
            for _ in 0..100_000 {
                if ((uart + UART_FR) as *const u32).read_volatile() & UART_FR_TXFF == 0 {
                    break;
                }
            }
            (uart as *mut u32).write_volatile(u32::from(byte));
        }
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
    // The page is never freed: the test ends the run.
    let page = space
        .map_fresh(USER_BASE, Kind::Data, |bytes| bytes[0] = 42)
        .expect("out of memory");
    core::mem::forget(page);
    paging::activate(space.root(), 1, true);
    let _ = writeln!(Console, "kernel reading program memory directly");
    // SAFETY: none if PAN works; the read is the test.
    let value = unsafe { (USER_BASE as *const u8).read_volatile() };
    let _ = writeln!(Console, "read {value}: PAN did not stop the kernel");
}

/// Whether speculation could let a program read kernel memory through the
/// shared tables (Meltdown, "variant 3"). A core is accepted if it says it
/// cannot with CSV3 (ID_AA64PFR0_EL1 bits 63:60), or it is on a list of cores
/// that predate that field and are known unaffected. Anything else is refused:
/// the kernel has no page-table isolation (ARCHITECTURE.md, section 4), and
/// Linux, which has it, turns it on for every such core. Called on every core.
///
/// The list is Linux's `kpti_safe_list` in `unmap_kernel_at_el0`,
/// arch/arm64/kernel/cpufeature.c, with the part numbers of
/// arch/arm64/include/asm/cputype.h (torvalds/linux master at 0c2bc7e77f8a,
/// read 2026-12-14), plus Cortex-A76, Neoverse N1 and Cortex-A77, which
/// speed47/spectre-meltdown-checker gives as unaffected from Arm's advisory and
/// which report CSV3 anyway. Arm's own page was not readable when this was
/// checked.
///
/// So refused, among others: Cortex-A75 (affected by Arm's account); Qualcomm
/// Kryo 3XX Gold (0x51/0x802) and Falkor (0x51/0xc00), which Linux does not
/// list; no vendor statement about Falkor was found. Falkor v1 (0x51/0x800)
/// has the part number Linux lists as Kryo 2XX Gold, and is accepted as Linux
/// accepts it.
pub fn meltdown() -> &'static str {
    let pfr0: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0, options(nomem, nostack)) };
    let midr: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, midr_el1", out(reg) midr, options(nomem, nostack)) };
    let implementer = midr >> 24 & 0xff;
    let part = midr >> 4 & 0xfff;
    // By implementer (MIDR bits 31:24) and part number (bits 15:4).
    const UNAFFECTED: [(u64, u64); 18] = [
        // Arm: A35, A53, A55, A57, A72, A73, A76, N1, A77.
        (0x41, 0xd04),
        (0x41, 0xd03),
        (0x41, 0xd05),
        (0x41, 0xd07),
        (0x41, 0xd08),
        (0x41, 0xd09),
        (0x41, 0xd0b),
        (0x41, 0xd0c),
        (0x41, 0xd0d),
        // Broadcom: Brahma B53, Vulcan. Cavium: ThunderX2.
        (0x42, 0x100),
        (0x42, 0x516),
        (0x43, 0x0af),
        // HiSilicon TSV110. NVIDIA Carmel.
        (0x48, 0xd01),
        (0x4e, 0x004),
        // Qualcomm: Kryo 2XX Gold and Silver, 3XX Silver, 4XX Silver.
        (0x51, 0x800),
        (0x51, 0x801),
        (0x51, 0x803),
        (0x51, 0x805),
    ];
    if pfr0 >> 60 != 0 {
        "not affected (CSV3)"
    } else if UNAFFECTED.contains(&(implementer, part)) {
        "not affected (known core)"
    } else {
        panic!(
            "meltdown: this core (implementer {implementer:#x}, part {part:#x}) has no CSV3 and \
             is not known unaffected; the kernel has no page-table isolation"
        );
    }
}

pub use devices::{
    clear_ports, device_memory_allowed, device_memory_given, has_ports, interrupt_allowed,
    load_ports, mask_line, ports_allowed, route_line, set_ports, unmask_line,
};
pub use paging::{free_memory, free_ram};
pub use services::{
    boot_entropy, boot_time, boot_time_note, entropy_failures, fresh_entropy, probe_entropy,
};
pub use smp::start_cores;
pub use timer::{
    arm_timer, disarm_timer, idle, interrupt_core, kick_fence, kick_group, kick_write, now_ns,
    poll_interrupts,
    start as start_timer, ticks,
};
pub use user::{Context, clean_code, invalidate_code, run};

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
    smp::set_core_id(0);
    paging::set_device_tree(device_tree);
    // The boot tables map the first 4 GiB, which holds the console on `virt`
    // and the Raspberry Pi 4; without one, output is dropped.
    if let Some(uart) = fdt::uart(paging::device_tree()).filter(|&uart| uart < 4 << 30) {
        set_console(uart);
    }
    exception::init();
    // The tree's seeds and the clock's time (docs/entropy-and-time.md).
    services::early();
    crate::kmain::kmain()
}

/// The screen a console program may be given: none, as no screen is driven.
pub fn screen_for_programs() -> Option<[u64; 4]> {
    None
}

/// Nothing to take back for a crash message: it goes to the serial port only.
pub fn crash() {}
