//! What a program may be given on x86-64 (`docs/devices.md`): the serial
//! ports' and the PS/2 keyboard controller's I/O ports and interrupt lines,
//! and as device memory the console's part of the screen. No other device
//! memory: none that the kernel knows cannot write memory (the HPET, for one,
//! can, through message interrupts). The kernel's own ports (interrupt controllers, interval timer)
//! and those that reach DMA (PCI configuration, the ISA DMA controller,
//! QEMU's firmware interface) are not on the list, nor is anything else.
//!
//! A domain's ports are a bitmap in the task state segment of the core that
//! runs it, loaded when the core switches to the domain.

use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::scheduler::MAX_DOMAINS;

use crate::mm::PAGE;

use super::local;
use super::{exception, ioapic, screen, timer};

/// The four serial ports, as (first port, count). COM1 is also the kernel's
/// console: the serial driver shares its output with the kernel, which only
/// polls its transmit side (`docs/devices.md`).
///
/// Then the i8042's data and command ports, one each. Its command port can
/// also reset the machine, so the keyboard driver is trusted not to.
const PORTS: [(u16, u16); 6] = [
    (0x3f8, 8),
    (0x2f8, 8),
    (0x3e8, 8),
    (0x2e8, 8),
    (0x60, 1),
    (0x64, 1),
];
/// Their ISA interrupt requests: the serial ports' and the keyboard's.
const IRQS: [u8; 3] = [4, 3, 1];
/// The most ranges a domain can have: one per device slot.
pub(super) const RANGES: usize = 32;

/// Per domain: its ranges, `first << 16 | count`, 0 for none.
static DOMAINS: [[AtomicU32; RANGES]; MAX_DOMAINS] =
    [const { [const { AtomicU32::new(0) }; RANGES] }; MAX_DOMAINS];

/// The console's part of the screen, whole.
fn is_console(base: usize, bytes: usize) -> bool {
    screen::console_region()
        .is_some_and(|([at, ..], pages)| base as u64 == at && bytes == pages * PAGE)
}

/// Only the console's part of the screen, whole, and a memory BAR, whole, of
/// a PCI function a program holds (`iommu`).
pub fn device_memory_allowed(base: usize, bytes: usize) -> bool {
    is_console(base, bytes) || super::iommu::bar_allowed(base, bytes)
}

pub fn device_memory_given(base: usize, bytes: usize) {
    if is_console(base, bytes) {
        screen::hand_over();
    }
}

pub fn interrupt_allowed(line: u32) -> bool {
    ioapic::exists(line) && IRQS.iter().any(|&irq| ioapic::isa_line(irq) == line)
}

pub fn has_ports() -> bool {
    true
}

pub fn ports_allowed(first: u16, count: u16) -> bool {
    let end = u32::from(first) + u32::from(count);
    PORTS
        .iter()
        .any(|&(at, n)| first >= at && end <= u32::from(at) + u32::from(n))
}

/// Records domain `domain`'s ports. A core loads them when it next enters the
/// domain after a flush, which the caller asks of every core.
pub fn set_ports(domain: usize, ranges: &[(u16, u16)]) {
    for (k, slot) in DOMAINS[domain].iter().enumerate() {
        let range = ranges.get(k).map_or(0, |&(first, count)| {
            u32::from(first) << 16 | u32::from(count)
        });
        slot.store(range, Relaxed);
    }
}

pub fn clear_ports(domain: usize) {
    set_ports(domain, &[]);
}

/// Makes `core`, which this runs on, allow domain `domain`'s ports and no
/// others.
pub fn load_ports(core: usize, domain: usize) {
    let permit = |range: u32, allow| {
        if range != 0 {
            exception::permit_ports(core, (range >> 16) as u16, range as u16, allow);
        }
    };
    let ranges = DOMAINS[domain].each_ref().map(|r| r.load(Relaxed));
    // The ranges this core's bitmap allows now.
    let bitmap = &local::of(core).ports;
    let loaded = bitmap.each_ref().map(|r| r.load(Relaxed));
    if ranges == loaded {
        return;
    }
    loaded.into_iter().for_each(|range| permit(range, false));
    for (slot, range) in bitmap.iter().zip(ranges) {
        permit(range, true);
        slot.store(range, Relaxed);
    }
}

pub fn mask_line(line: u32) {
    ioapic::mask(line);
    super::iommu::mask_message(line, true);
}

pub fn unmask_line(line: u32) {
    ioapic::unmask(line);
    super::iommu::mask_message(line, false);
}

pub fn route_line(line: u32, core: usize) {
    if core < local::count() {
        ioapic::route(line, core);
        super::iommu::route_message(line, timer::apic_id_of(core));
    }
}
