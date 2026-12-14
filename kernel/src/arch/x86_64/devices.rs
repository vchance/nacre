//! What a program may be given on x86-64 (`docs/devices.md`): the serial
//! ports' I/O ports and interrupt lines. No device memory yet: none that the
//! kernel knows cannot write memory (the HPET, for one, can, through message
//! interrupts). The kernel's own ports (interrupt controllers, interval timer)
//! and those that reach DMA (PCI configuration, the ISA DMA controller,
//! QEMU's firmware interface) are not on the list, nor is anything else.
//!
//! A domain's ports are a bitmap in the task state segment of the core that
//! runs it, loaded when the core switches to the domain.

use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::scheduler::MAX_DOMAINS;

use super::smp::MAX_CORES;
use super::{exception, ioapic};

/// The four serial ports, as (first port, count). COM1 is also the kernel's
/// console: the serial driver shares its output with the kernel, which only
/// polls its transmit side (`docs/devices.md`).
const PORTS: [(u16, u16); 4] = [(0x3f8, 8), (0x2f8, 8), (0x3e8, 8), (0x2e8, 8)];
/// Their ISA interrupt requests.
const IRQS: [u8; 2] = [4, 3];
/// The most ranges a domain can have: one per device slot.
const RANGES: usize = 32;

/// Per domain: its ranges, `first << 16 | count`, 0 for none.
static DOMAINS: [[AtomicU32; RANGES]; MAX_DOMAINS] =
    [const { [const { AtomicU32::new(0) }; RANGES] }; MAX_DOMAINS];
/// Per core: the ranges its bitmap allows now.
static LOADED: [[AtomicU32; RANGES]; MAX_CORES] =
    [const { [const { AtomicU32::new(0) }; RANGES] }; MAX_CORES];

pub fn device_memory_allowed(_base: usize, _bytes: usize) -> bool {
    false
}

pub fn interrupt_allowed(line: u32) -> bool {
    ioapic::exists(line) && IRQS.iter().any(|&irq| ioapic::isa_line(irq) == line)
}

/// COM1's interrupt line, for the serial test program.
pub fn test_serial() -> usize {
    let line = ioapic::isa_line(IRQS[0]);
    if ioapic::exists(line) { line as usize } else { 0 }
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
    let loaded = LOADED[core].each_ref().map(|r| r.load(Relaxed));
    if ranges == loaded {
        return;
    }
    loaded.into_iter().for_each(|range| permit(range, false));
    for (slot, range) in LOADED[core].iter().zip(ranges) {
        permit(range, true);
        slot.store(range, Relaxed);
    }
}

pub fn mask_line(line: u32) {
    ioapic::mask(line);
}

pub fn unmask_line(line: u32) {
    ioapic::unmask(line);
}

pub fn route_line(line: u32, core: usize) {
    if core < MAX_CORES {
        ioapic::route(line, core);
    }
}
