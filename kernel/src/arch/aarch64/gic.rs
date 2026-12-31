//! The interrupt controller: GICv2 through memory-mapped registers, or GICv3
//! through system registers and a redistributor per core. Which one, and
//! where, comes from the device tree.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use super::DIRECT;
use fdt::Gic;
use super::{local, paging};

const SPURIOUS: u32 = 1020;

/// 0 until `init`; then 2 or 3.
static VERSION: AtomicUsize = AtomicUsize::new(0);
static DISTRIBUTOR: AtomicUsize = AtomicUsize::new(0);
/// GICv2: the CPU interface. GICv3: the redistributor region.
static SECOND: AtomicUsize = AtomicUsize::new(0);
static SECOND_SIZE: AtomicUsize = AtomicUsize::new(0);

fn write(address: usize, value: u32) {
    // In assembly, so that a loop of these cannot become stores that also move
    // their address on: a hypervisor cannot emulate such a store to a device.
    // SAFETY: GIC registers, mapped as device memory.
    unsafe {
        core::arch::asm!("str {v:w}, [{a}]", a = in(reg) address, v = in(reg) value,
            options(nostack, preserves_flags));
    }
}

/// A byte of the registers that can be written a byte at a time, in assembly
/// as `write` is.
fn write_byte(address: usize, value: u8) {
    // SAFETY: as for `write`.
    unsafe {
        core::arch::asm!("strb {v:w}, [{a}]", a = in(reg) address, v = in(reg) u32::from(value),
            options(nostack, preserves_flags));
    }
}

/// In assembly for the same reason as `write`.
fn read(address: usize) -> u32 {
    let value: u32;
    // SAFETY: as for `write`.
    unsafe {
        core::arch::asm!("ldr {v:w}, [{a}]", a = in(reg) address, v = out(reg) value,
            options(nostack, preserves_flags));
    }
    value
}

fn read64(address: usize) -> u64 {
    // SAFETY: as for `write`.
    unsafe { (address as *const u64).read_volatile() }
}

pub fn v3() -> bool {
    VERSION.load(Relaxed) == 3
}

/// Whether registers at `start` for `size` bytes, with the end of them in the
/// direct map too, are clear of RAM in whole pages (they are mapped by pages).
fn placed(start: usize, size: usize) -> bool {
    let Some(end) = start.checked_add(size.max(1)) else {
        return false;
    };
    let Some(end) = end.checked_add(4095).map(|end| end & !4095) else {
        return false;
    };
    let first = start & !4095;
    end.checked_add(DIRECT).is_some() && !super::devices::on_ram(first, end - first)
}

/// Records where the controller is. Core 0, before the kernel's tables exist.
pub fn detect(gic: Gic) {
    // The tree's words: the controller is nowhere else, so a tree that puts it
    // on RAM or past the end of the address space stops the machine.
    let ranges: [(usize, usize); 2] = match gic {
        Gic::V2 { distributor, cpu_interface } => [(distributor, 0x1000), (cpu_interface, 0x2000)],
        Gic::V3 { distributor, redistributors } => [(distributor, 0x1_0000), redistributors],
    };
    for (start, size) in ranges {
        assert!(
            placed(start, size),
            "the interrupt controller is on RAM or past the end of the address space"
        );
    }
    // Every region of redistributors, not only the first: the cores are started
    // through all of them.
    if matches!(gic, Gic::V3 { .. }) {
        fdt::redistributors(paging::device_tree(), |start, size| {
            assert!(
                placed(start, size),
                "a redistributor region is on RAM or past the end of the address space"
            );
        });
    }
    let gic = match gic {
        Gic::V2 {
            distributor,
            cpu_interface,
        } => Gic::V2 {
            distributor: DIRECT + distributor,
            cpu_interface: DIRECT + cpu_interface,
        },
        Gic::V3 {
            distributor,
            redistributors: (start, size),
        } => Gic::V3 {
            distributor: DIRECT + distributor,
            redistributors: (DIRECT + start, size),
        },
    };
    match gic {
        Gic::V2 {
            distributor,
            cpu_interface,
        } => {
            DISTRIBUTOR.store(distributor, Relaxed);
            SECOND.store(cpu_interface, Relaxed);
            SECOND_SIZE.store(0x2000, Relaxed);
            VERSION.store(2, Relaxed);
        }
        Gic::V3 {
            distributor,
            redistributors: (start, size),
        } => {
            DISTRIBUTOR.store(distributor, Relaxed);
            SECOND.store(start, Relaxed);
            SECOND_SIZE.store(size, Relaxed);
            VERSION.store(3, Relaxed);
        }
    }
}

/// Calls `map` with the ranges the kernel must map as device memory, by
/// physical address.
pub fn regions(mut map: impl FnMut(usize, usize)) {
    let mut range = |start: usize, size: usize| {
        map(start & !0xfff, start.saturating_add(size).checked_next_multiple_of(0x1000).unwrap_or(usize::MAX & !0xfff));
    };
    let distributor = DISTRIBUTOR.load(Relaxed) - DIRECT;
    if v3() {
        range(distributor, 0x1_0000);
        fdt::redistributors(paging::device_tree(), range);
    } else {
        range(distributor, 0x1000);
        range(
            SECOND.load(Relaxed) - DIRECT,
            SECOND_SIZE.load(Relaxed),
        );
    }
}

/// Core 0, once, with interrupts masked: the shared distributor.
pub fn init() {
    let distributor = DISTRIBUTOR.load(Relaxed);
    if v3() {
        // Affinity routing, and group 1 interrupts on. The same bits work with
        // one security state or two.
        write(distributor, 1 << 4 | 1 << 1 | 1);
        wait_for_writes();
    } else {
        write(distributor, 1);
    }
    // Every shared interrupt off, at the priority the kernel's own have, until
    // a program binds it; on GICv3 in group 1, which the cores enable.
    for first in (32..lines()).step_by(32) {
        let word = (first / 32) as usize * 4;
        write(distributor + 0x180 + word, u32::MAX);
        if v3() {
            write(distributor + 0x080 + word, u32::MAX);
        }
    }
    for id in 32..lines() {
        write_byte(distributor + 0x400 + id as usize, 0x80);
    }
    if v3() {
        wait_for_writes();
    }
}

/// How many interrupt numbers the distributor has.
pub fn lines() -> u32 {
    let typer = read(DISTRIBUTOR.load(Relaxed) + 4);
    (32 * ((typer & 0x1f) + 1)).min(SPURIOUS)
}

/// GICv3: waits until the distributor has taken in what was written to it.
fn wait_for_writes() {
    while read(DISTRIBUTOR.load(Relaxed)) & 1 << 31 != 0 {
        core::hint::spin_loop();
    }
}

/// Stops shared interrupt `id`. The set-enable and clear-enable registers
/// change only the bits written, so cores need no lock between them.
pub fn mask(id: u32) {
    write(
        DISTRIBUTOR.load(Relaxed) + 0x180 + (id / 32) as usize * 4,
        1 << (id % 32),
    );
    if v3() {
        wait_for_writes();
    }
}

/// Lets shared interrupt `id` reach the core it is routed to.
pub fn unmask(id: u32) {
    write(
        DISTRIBUTOR.load(Relaxed) + 0x100 + (id / 32) as usize * 4,
        1 << (id % 32),
    );
}

/// Sends shared interrupt `id` to `core`.
pub fn route(id: u32, core: usize) {
    let distributor = DISTRIBUTOR.load(Relaxed);
    if v3() {
        let affinity = local::of(core).affinity.load(Relaxed) as u64 & 0xff_00ff_ffff;
        // SAFETY: the routing register of a shared interrupt, 8-byte aligned.
        unsafe {
            ((distributor + 0x6000 + 8 * id as usize) as *mut u64).write_volatile(affinity);
        }
    } else {
        let target = local::of(core).interface.load(Relaxed) as u8;
        write_byte(distributor + 0x800 + id as usize, target);
    }
}

fn mpidr() -> u64 {
    let value: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) value, options(nomem, nostack)) };
    value
}

/// Affinity levels 3 to 0, packed as GICR_TYPER reports them.
fn affinity(mpidr: u64) -> u64 {
    (mpidr >> 32 & 0xff) << 24 | (mpidr & 0xff_ffff)
}

/// The redistributor in the region at `start` of the core with affinity `me`.
fn redistributor_of(me: u64, start: usize, size: usize) -> Option<usize> {
    // Each redistributor is two 64 KiB frames, or four with virtual LPIs.
    let mut frame = start;
    while frame < start.saturating_add(size) {
        let typer = read64(frame + 0x8);
        if typer >> 32 == me {
            return Some(frame);
        }
        // The last of the region.
        if typer & 1 << 4 != 0 {
            break;
        }
        frame += if typer & 1 << 1 != 0 {
            0x4_0000
        } else {
            0x2_0000
        };
    }
    None
}

/// Every core: its banked share of the controller, with `ids` enabled at a
/// middle priority, then its CPU interface.
pub fn start_core(core: usize, ids: &[u32]) {
    if v3() {
        let me = affinity(mpidr());
        let mut found = None;
        fdt::redistributors(paging::device_tree(), |start, size| {
            found = found.or_else(|| redistributor_of(me, DIRECT + start, size));
        });
        let redistributor = found.expect("no redistributor for this core");
        local::of(core)
            .redistributor
            .store(redistributor, Relaxed);
        local::of(core).affinity.store(mpidr() as usize, Relaxed);
        // Wake it.
        write(redistributor + 0x14, read(redistributor + 0x14) & !(1 << 1));
        while read(redistributor + 0x14) & 1 << 2 != 0 {
            core::hint::spin_loop();
        }
        let sgi = redistributor + 0x1_0000;
        let mask = ids.iter().fold(0, |m, id| m | 1 << id);
        write(sgi + 0x80, read(sgi + 0x80) | mask);
        for &id in ids {
            write_byte(sgi + 0x400 + id as usize, 0x80);
        }
        write(sgi + 0x100, mask);
        // SAFETY: this core's CPU interface registers only.
        unsafe {
            asm!(
                "mrs {tmp}, S3_0_C12_C12_5",
                "orr {tmp}, {tmp}, 1",
                "msr S3_0_C12_C12_5, {tmp}",
                "isb",
                "msr S3_0_C4_C6_0, {pmr}",
                "msr S3_0_C12_C12_7, {one}",
                "isb",
                tmp = out(reg) _,
                pmr = in(reg) 0xffu64,
                one = in(reg) 1u64,
                options(nostack),
            );
        }
    } else {
        let distributor = DISTRIBUTOR.load(Relaxed);
        let cpu = SECOND.load(Relaxed);
        // The target register of the first 32 interrupts reads as this core's
        // own interface, whatever number the hardware gave it.
        let mine = read(distributor + 0x800) & 0xff;
        local::of(core)
            .interface
            .store(if mine != 0 { mine } else { 1 << core } as usize, Relaxed);
        write(distributor + 0x100, ids.iter().fold(0, |m, id| m | 1 << id));
        for &id in ids {
            write_byte(distributor + 0x400 + id as usize, 0x80);
        }
        // Accept every priority, then turn the CPU interface on.
        write(cpu + 0x004, 0xff);
        write(cpu, 1);
    }
}

/// Acknowledges the pending interrupt: its number, and the value to pass to
/// `end`. `None` if it was spurious.
pub fn acknowledge() -> Option<(u32, u64)> {
    let value = if v3() {
        let value: u64;
        // SAFETY: reading the acknowledge register.
        unsafe { asm!("mrs {}, S3_0_C12_C12_0", out(reg) value, options(nostack)) };
        value
    } else {
        u64::from(read(SECOND.load(Relaxed) + 0x00c))
    };
    let id = (value & 0xff_ffff) as u32 & if v3() { 0xff_ffff } else { 0x3ff };
    (id < SPURIOUS).then_some((id, value))
}

/// Ends an interrupt `acknowledge` returned. For a software interrupt on
/// GICv2 the value also names the sender: it is written back whole.
pub fn end(value: u64) {
    if v3() {
        // SAFETY: writing the end-of-interrupt register.
        unsafe { asm!("msr S3_0_C12_C12_1, {}", in(reg) value, options(nostack)) };
    } else {
        write(SECOND.load(Relaxed) + 0x010, value as u32);
    }
}

/// Sends software interrupt `id` to `core`.
/// Which write of a shootdown's interrupts reaches `core`, and its bits in it
/// (`nacre_core::shootdown::Gather`). GICv3: cores of one Aff3.Aff2.Aff1 share
/// a write, by their Aff0 in the target list, as `send` names them. GICv2: one
/// write, by CPU interface.
pub fn kick_group(core: usize) -> (u64, u64) {
    if v3() {
        let target = local::of(core).affinity.load(Relaxed) as u64;
        (target >> 8, 1 << (target & 0xf))
    } else {
        (0, local::of(core).interface.load(Relaxed) as u64)
    }
}

/// Sends software interrupt `id` to a group `kick_group` gave. The caller has
/// made the writes it is about visible first (`kick_fence`).
pub fn kick_write(id: u32, group: u64, bits: u64) {
    if v3() {
        // `group` is the affinity of `local::affinity` without Aff0.
        let value = (group >> 24 & 0xff) << 48
            | (group >> 8 & 0xff) << 32
            | (group & 0xff) << 16
            | u64::from(id) << 24
            | bits & 0xffff;
        // SAFETY: writing the software interrupt register.
        unsafe { asm!("msr S3_0_C12_C11_5, {}", "isb", in(reg) value, options(nostack)) };
    } else {
        write(DISTRIBUTOR.load(Relaxed) + 0xf00, (bits as u32 & 0xff) << 16 | id);
    }
}

/// Before the first `kick_write` of a shootdown, as `send` does before each.
pub fn kick_fence() {
    // SAFETY: a barrier only, so earlier writes come before the interrupts.
    unsafe { asm!("dsb ish", options(nostack)) };
}

pub fn send(core: usize, id: u32) {
    // SAFETY: a barrier only, so earlier writes come before the interrupt.
    unsafe { asm!("dsb ish", options(nostack)) };
    if v3() {
        let target = local::of(core).affinity.load(Relaxed) as u64;
        let value = (target >> 32 & 0xff) << 48
            | (target >> 16 & 0xff) << 32
            | (target >> 8 & 0xff) << 16
            | u64::from(id) << 24
            | 1 << (target & 0xf);
        // SAFETY: writing the software interrupt register.
        unsafe { asm!("msr S3_0_C12_C11_5, {}", "isb", in(reg) value, options(nostack)) };
    } else {
        // GICv2 names the target by CPU interface, which need not be the core number.
        let targets = local::of(core).interface.load(Relaxed) as u32;
        write(DISTRIBUTOR.load(Relaxed) + 0xf00, targets << 16 | id);
    }
}
