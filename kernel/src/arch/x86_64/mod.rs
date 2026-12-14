//! x86-64, loaded by UEFI firmware. The kernel leaves the firmware's boot
//! services early and owns the CPU's tables and page tables from then on.

mod acpi;
mod devices;
mod efi;
mod exception;
mod fpu;
mod ioapic;
pub mod paging;
mod screen;
mod serial;
mod smp;
mod timer;
mod user;

use core::arch::asm;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub const NAME: &str = "x86_64";
pub const ELF_MACHINE: u16 = 62;

/// The screen a console program may be given (`abi::boot`), if there is one.
pub fn screen_for_programs() -> Option<[u64; 4]> {
    screen::console_region().map(|(info, _)| info)
}

/// The kernel is about to report that it cannot go on: the other cores stop,
/// so that nothing draws over the report, and the screen is the kernel's.
/// Only the first core to get here does this.
pub fn crash() {
    static CRASHED: AtomicBool = AtomicBool::new(false);
    if !CRASHED.swap(true, Relaxed) {
        timer::stop_others();
        screen::take_back();
    }
}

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

pub use devices::{
    clear_ports, device_memory_allowed, device_memory_given, has_ports, interrupt_allowed,
    load_ports, mask_line, ports_allowed, route_line, set_ports, unmask_line,
};
pub use efi::free_memory;
pub use smp::{MAX_CORES, start_cores};
pub use timer::{
    arm_timer, disarm_timer, idle, interrupt_core, now_ns, poll_interrupts,
    start as start_timer, ticks,
};
pub use user::{Context, run, sync_code};

/// The number of the core this runs on, from 0. Only after `start_cores`.
pub fn core_id() -> usize {
    timer::core_id()
}

/// Where the kernel sees physical memory: the start of the upper half. The
/// kernel moves itself there at boot (`paging::init`), so its image is at
/// DIRECT plus where the firmware loaded it.
pub const DIRECT: usize = 0xffff_8000_0000_0000;

/// Says what protects the kernel; its tables were set up at boot, before
/// `kmain`.
/// Maps a program page, makes its tables active, and reads it from the
/// kernel. With SMAP on, the read faults and never completes.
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
    // SAFETY: none if SMAP works; the read is the test.
    let value = unsafe { (USER_BASE as *const u8).read_volatile() };
    let _ = writeln!(Console, "read {value}: SMAP did not stop the kernel");
}

/// Whether speculation could let a program read kernel memory through the
/// shared tables (Meltdown). AMD's CPUs are not affected; Intel's say they
/// are not with RDCL_NO in IA32_ARCH_CAPABILITIES. An Intel CPU that does not
/// say so, and is not one of the older designs Linux lists as unaffected, is
/// affected, and the kernel refuses to boot on it rather than carry a second
/// page-table scheme (ARCHITECTURE.md, section 4). Anything else boots, with
/// the answer as information.
pub fn meltdown() -> &'static str {
    use core::arch::x86_64::__cpuid_count;
    // SAFETY: CPUID, then the MSR only if CPUID lists it.
    unsafe {
        let vendor = __cpuid_count(0, 0);
        let id = (vendor.ebx, vendor.edx, vendor.ecx);
        if id == (0x6874_7541, 0x6974_6e65, 0x444d_4163) {
            return "not affected (AMD)";
        }
        if vendor.eax >= 7 && __cpuid_count(7, 0).edx & 1 << 29 != 0 {
            let (low, _high): (u32, u32);
            asm!("rdmsr", in("ecx") 0x10a_u32, out("eax") low, out("edx") _high, options(nomem, nostack));
            if low & 1 != 0 {
                return "not affected (RDCL_NO)";
            }
        }
        // "GenuineIntel".
        if id == (0x756e_6547, 0x4965_6e69, 0x6c65_746e) {
            let eax = __cpuid_count(1, 0).eax;
            let family = eax >> 8 & 0xf;
            let model = (eax >> 16 & 0xf) << 4 | eax >> 4 & 0xf;
            // Families other than 6 are the Pentium and earlier and the
            // Pentium 4, which do not speculate across privilege checks that
            // way. In family 6, the in-order Atoms (Bonnell, Saltwell), the
            // Silvermont and Airmont Atoms, Goldmont and Goldmont Plus, and
            // Xeon Phi are on Linux's list of CPUs without Meltdown. A model
            // number missing from here makes the kernel refuse, never boot
            // wrongly.
            const UNAFFECTED: [u32; 15] = [
                0x1c, 0x26, 0x27, 0x35, 0x36, 0x37, 0x4a, 0x4d, 0x5a, 0x5d, 0x57, 0x85, 0x5c,
                0x5f, 0x7a,
            ];
            if family != 6 {
                return "not affected (CPU predates speculation across privilege checks)";
            }
            if UNAFFECTED.contains(&model) {
                return "not affected (known core)";
            }
            panic!(
                "meltdown: this Intel CPU (family {family}, model {model:#x}) does not report \
                 RDCL_NO, so it is affected, and the kernel has no page-table isolation"
            );
        }
    }
    "CPU does not say it is immune; no page-table isolation yet"
}

pub fn protect_memory() -> &'static str {
    paging::summary()
}

/// There is none: x86-64 machines describe themselves with ACPI tables, which
/// the root task is not given (docs/devices.md).
#[cfg(feature = "shell")]
pub fn device_tree() -> &'static [u8] {
    &[]
}

pub fn halt() -> ! {
    loop {
        // SAFETY: stops the core with interrupts off.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
