//! x86-64, loaded by UEFI firmware. The kernel leaves the firmware's boot
//! services early and owns the CPU's tables and page tables from then on.

mod acpi;
mod devices;
mod efi;
mod exception;
mod firmware;
mod fpu;
#[cfg(feature = "hw-report")]
mod hwreport;
mod ioapic;
mod iommu;
#[cfg(feature = "bench")]
pub mod laptop;
#[cfg(any(feature = "nvme-report", feature = "usb-report"))]
pub mod nvmereport;
#[cfg(feature = "storage-bench")]
pub mod benchreport;
mod local;
mod options;
pub mod paging;
#[cfg(feature = "usb-report")]
mod progress;
#[cfg(feature = "ring-report")]
mod nvmesave;
mod random;
#[cfg(any(feature = "nvme-report", feature = "usb-report"))]
mod reporttext;
mod rtc;
mod screen;
mod serial;
mod services;
mod smp;
mod stop;
mod timer;
#[cfg(any(feature = "bench", feature = "hw-report", feature = "nvme-report", feature = "storage-bench", feature = "usb-report"))]
mod usbfile;
mod user;
#[cfg(any(feature = "bench", feature = "nvme-report", feature = "storage-bench", feature = "usb-report"))]
mod varstore;

use core::arch::asm;
use core::fmt;

pub const NAME: &str = "x86_64";
pub const ELF_MACHINE: u16 = 62;

/// The screen a console program may be given (`abi::boot`), if there is one.
pub fn screen_for_programs() -> Option<[u64; 4]> {
    screen::console_region().map(|(info, _)| info)
}

/// The text of the boot options file, empty if there is none: for the root
/// task of the `restart-test` kernel, which reads its own keys from it.
#[cfg(any(feature = "restart-test", feature = "net-restart-test", feature = "usb"))]
pub fn boot_options() -> &'static [u8] {
    options::bytes()
}

/// The options as `full`'s root task is given them.
#[cfg(feature = "full")]
pub fn root_options() -> &'static [u8] {
    options::root_bytes()
}

/// The kernel is about to report that it cannot go on: the other cores stop,
/// so that nothing draws over the report, and the screen is the kernel's.
/// The first core to get here does this; any other stops here.
pub fn crash() {
    if stop::claim() {
        timer::stop_others();
        screen::take_back();
    }
}

/// The panic has been shown: what a report build keeps of it for the next
/// boot.
pub fn panicked(_said: &core::panic::PanicInfo) {
    #[cfg(feature = "usb-report")]
    progress::panicked(_said);
}

/// Whether `line` is the interrupt of the log's serial port.
pub fn console_line(line: u32) -> bool {
    // COM1's ISA interrupt.
    line == ioapic::isa_line(4)
}

/// Whether the registers of the log's serial port are in this memory: they
/// are I/O ports here.
pub fn console_memory(_base: usize, _pages: usize) -> bool {
    false
}

/// Whether the log's serial port is among these I/O ports.
pub fn console_ports(first: u16, count: u16) -> bool {
    (first..first.saturating_add(count)).contains(&serial::PORT)
}

/// Writes of `bytes` to the serial port what it takes now.
pub fn serial_try_write(bytes: &[u8]) -> usize {
    serial::try_write(bytes)
}

/// Writes `bytes` to the serial port alone.
pub fn serial_break(bytes: &[u8]) {
    bytes.iter().for_each(|&byte| serial::put_raw(byte));
}

/// A piece of what waits for the screen (`screen::draw_piece`).
pub fn draw_screen(next: &mut u64, now: u64) -> u64 {
    screen::draw_piece(next, now)
}

/// The screen's bytes are queued, or drawn at once (`screen::defer`).
pub fn defer_screen(on: bool) {
    screen::defer(on);
}

/// The pieces of the screen drawn, and the longest in nanoseconds.
pub fn screen_pieces() -> (u64, u64) {
    screen::pieces()
}

/// Before a line of the kernel's or a program's under its name: the screen's
/// row is ended if something is on it, whatever the serial line was told.
pub fn screen_break() {
    screen::end_row();
}

/// Writes to both the first serial port and the screen: QEMU shows the former,
/// a PC without a serial port shows the latter.
pub struct Console;

/// The physical address of `address`, which is in the kernel's image, once the
/// kernel runs in its linear layout.
#[cfg(any(feature = "shell", feature = "ring-report"))]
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
    screen::flush();
}

/// Of a message: whoever calls ends it with `screen::flush`.
fn put_out(s: &str) {
    for byte in s.bytes() {
        serial::put(byte);
        screen::feed(byte);
        // The report sticks keep what they will write to the file.
        #[cfg(any(feature = "nvme-report", feature = "usb-report"))]
        nvmereport::tee(byte);
        // `nvme-save` and `rt-report` keep the report's lines for the root task.
        #[cfg(feature = "ring-report")]
        nvmesave::tee(byte);
        // The storage bench keeps its figures for the report file.
        #[cfg(feature = "storage-bench")]
        benchreport::tee(byte);
    }
}

/// One line of the kernel's log: its pieces go out as they come and the strip
/// is drawn once, at the end. The caller holds the console lock.
pub fn log(message: fmt::Arguments) {
    struct Pieces;
    impl fmt::Write for Pieces {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            crate::klog::keep(s);
            put_out(s);
            Ok(())
        }
    }
    // A failed console write has nowhere to be reported.
    let _ = fmt::Write::write_fmt(&mut Pieces, format_args!("[kernel] {message}\n"));
    screen::flush();
}

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::klog::keep(s);
        put_out(s);
        screen::flush();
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
pub use efi::{free_memory, free_ram};
pub use iommu::{
    FAULT_LINE as DMA_FAULT_LINE, fault_event as dma_fault_event, init as start_dma,
    report as dma_report,
};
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
    timer::core_id()
}

/// Where the kernel sees physical memory: the start of the upper half. The
/// kernel moves itself there at boot (`paging::init`), so its image is at
/// DIRECT plus where the firmware loaded it.
pub const DIRECT: usize = 0xffff_8000_0000_0000;

/// A page table entry names physical addresses of at most 52 bits.
pub const PHYSICAL_LIMIT: usize = 1 << 52;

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
    // The page is never freed: the test ends the run.
    let page = space
        .map_fresh(USER_BASE, Kind::Data, |bytes| bytes[0] = 42)
        .expect("out of memory");
    core::mem::forget(page);
    paging::activate(space.root(), 1, true);
    let _ = writeln!(Console, "kernel reading program memory directly");
    // SAFETY: none if SMAP works; the read is the test.
    let value = unsafe { (USER_BASE as *const u8).read_volatile() };
    let _ = writeln!(Console, "read {value}: SMAP did not stop the kernel");
}

/// Whether speculation could let a program read kernel memory through the
/// shared tables (Meltdown). AMD's and Hygon's CPUs are not affected; others
/// say so with RDCL_NO in IA32_ARCH_CAPABILITIES. Of the CPUs that do not say,
/// only the old Intel designs that do not speculate at all are accepted. The
/// kernel refuses to boot on the rest rather than carry a second page-table
/// scheme (ARCHITECTURE.md, section 4).
///
/// This follows Linux's `cpu_vuln_whitelist` and `cpu_set_bug_bits` in
/// arch/x86/kernel/cpu/common.c, with the model numbers of
/// arch/x86/include/asm/intel-family.h (torvalds/linux master at 0c2bc7e77f8a,
/// read 2026-12-14). There only AMD and Hygon are marked NO_MELTDOWN, and
/// Bonnell and Saltwell NO_SPECULATION. Silvermont, Airmont, Goldmont,
/// Goldmont Plus and Xeon Phi are not marked, so Linux isolates them unless
/// they report RDCL_NO; whether each is in fact vulnerable was not confirmed
/// from Intel.
pub fn meltdown() -> &'static str {
    use core::arch::x86_64::__cpuid_count;
    // SAFETY: CPUID, then the MSR only if CPUID lists it.
    unsafe {
        let vendor = __cpuid_count(0, 0);
        let id = (vendor.ebx, vendor.edx, vendor.ecx);
        // "AuthenticAMD".
        if id == (0x6874_7541, 0x6974_6e65, 0x444d_4163) {
            return "not affected (AMD)";
        }
        // "HygonGenuine".
        if id == (0x6f67_7948, 0x6e65_476e, 0x656e_6975) {
            return "not affected (Hygon)";
        }
        if vendor.eax >= 7 && __cpuid_count(7, 0).edx & 1 << 29 != 0 {
            let (low, _high): (u32, u32);
            asm!("rdmsr", in("ecx") 0x10a_u32, out("eax") low, out("edx") _high, options(nomem, nostack));
            if low & 1 != 0 {
                return "not affected (RDCL_NO)";
            }
        }
        let eax = __cpuid_count(1, 0).eax;
        let mut family = eax >> 8 & 0xf;
        let mut model = eax >> 4 & 0xf;
        if family == 6 || family == 0xf {
            model |= (eax >> 16 & 0xf) << 4;
        }
        if family == 0xf {
            family += eax >> 20 & 0xff;
        }
        // "GenuineIntel": the 486 and Pentium families, and the in-order Atoms
        // (Bonnell 0x1c, 0x26; Saltwell 0x27, 0x35, 0x36). Not the Pentium 4
        // (family 15), which Linux counts as affected.
        const IN_ORDER_ATOMS: [u32; 5] = [0x1c, 0x26, 0x27, 0x35, 0x36];
        if id == (0x756e_6547, 0x4965_6e69, 0x6c65_746e)
            && (family < 6 || family == 6 && IN_ORDER_ATOMS.contains(&model))
        {
            return "not affected (does not speculate)";
        }
        panic!(
            "meltdown: this CPU (family {family}, model {model:#x}) is not AMD's or Hygon's and \
             does not report RDCL_NO, so it may be affected, and the kernel has no \
             page-table isolation"
        );
    }
}

pub fn x87_pointers() -> &'static str {
    fpu::pointers()
}

pub fn protect_memory() -> &'static str {
    paging::summary()
}

/// There is none: x86-64 machines describe themselves with ACPI tables, which
/// the root task is not given (docs/devices.md).
#[cfg(feature = "shell")]
#[cfg_attr(feature = "full", allow(dead_code))]
pub fn device_tree() -> &'static [u8] {
    &[]
}

pub fn halt() -> ! {
    loop {
        // SAFETY: stops the core with interrupts off.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
