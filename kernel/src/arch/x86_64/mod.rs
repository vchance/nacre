//! x86-64, loaded by UEFI firmware. The kernel leaves the firmware's boot
//! services early and owns the CPU's tables and page tables from then on.

mod efi;
mod exception;
mod font;
pub mod paging;
mod screen;
mod serial;
mod smp;
mod timer;
mod user;

use core::arch::asm;
use core::fmt;

pub const NAME: &str = "x86_64";
pub const ELF_MACHINE: u16 = 62;

/// Writes to both the first serial port and the screen: QEMU shows the former,
/// a PC without a serial port shows the latter.
pub struct Console;

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            serial::put(byte);
            screen::put(byte);
        }
        Ok(())
    }
}

/// Faults on purpose: one breakpoint that returns, then a fatal bad read.
#[cfg(feature = "fault-test")]
pub fn test_faults() {
    use fmt::Write;
    // SAFETY: the handler resumes after `int3`.
    unsafe { asm!("int3") };
    let _ = writeln!(Console, "resumed after breakpoint");
    // SAFETY: the address is canonical but not mapped, so the load faults and
    // never completes.
    unsafe { asm!("mov {v}, [{a}]", v = out(reg) _, a = in(reg) 0x7000_0000_0000_u64) };
}

pub use efi::free_memory;
pub use smp::{MAX_CORES, start_cores};
pub use timer::{interrupt_core, start as start_timer};
pub use user::{Context, run, sync_code};

fn core_id() -> usize {
    timer::core_id()
}

/// Where the kernel sees physical memory. For now the kernel is identity
/// mapped on x86-64.
pub const DIRECT: usize = 0;

/// Turns on the kernel's page tables; says what protects the kernel.
/// SMAP, the x86-64 counterpart of PAN, is not on yet.
#[cfg(feature = "pan-test")]
pub fn test_pan() {
    use fmt::Write;
    let _ = writeln!(Console, "no SMAP yet: nothing to test");
}

pub fn protect_memory() -> &'static str {
    paging::init();
    if paging::tagged() {
        "kernel identity mapped in every address space, as before; PCIDs"
    } else {
        "kernel identity mapped in every address space, as before; no PCIDs on this CPU"
    }
}

pub fn halt() -> ! {
    loop {
        // SAFETY: stops the core with interrupts off.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
