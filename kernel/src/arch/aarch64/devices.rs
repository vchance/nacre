//! What a program may be given on AArch64 (`docs/devices.md`): the registers
//! and interrupts of devices in the device tree that the kernel knows cannot
//! write memory. Everything else is refused: RAM, the interrupt controller,
//! the timer, and every device not on the list, virtio's among them. There are
//! no I/O ports.

use super::{fdt, gic, paging, smp};
use crate::mm::PAGE;

/// Devices that have no way to write memory by themselves. A PL011 can raise
/// DMA requests, but only to a separate DMA controller, which is not listed.
/// The console's PL011 is among them: the serial driver shares its output with
/// the kernel, which only polls its transmit side (`docs/devices.md`).
const NO_DMA: [&[u8]; 3] = [b"arm,pl011", b"arm,pl031", b"arm,pl061"];

/// Whether `base..base + bytes` lies in the pages of one listed device's
/// registers.
pub fn device_memory_allowed(base: usize, bytes: usize) -> bool {
    let mut allowed = false;
    fdt::devices(paging::device_tree(), &NO_DMA, |start, size, _| {
        let end = (start + size).next_multiple_of(PAGE);
        allowed |= base >= start & !(PAGE - 1) && base + bytes <= end;
    });
    allowed
}

/// The GIC interrupt numbers of a listed device's `interrupts` property, three
/// cells each: type, number, flags. Only shared interrupts (type 0): the
/// others belong to one core, and are the kernel's.
fn shared_interrupts(interrupts: &[u8]) -> impl Iterator<Item = u32> + '_ {
    interrupts.chunks_exact(12).filter_map(|cells| {
        let kind = u32::from_be_bytes([cells[0], cells[1], cells[2], cells[3]]);
        let number = u32::from_be_bytes([cells[4], cells[5], cells[6], cells[7]]);
        (kind == 0).then_some(number.checked_add(32)?)
    })
}

pub fn interrupt_allowed(line: u32) -> bool {
    let mut allowed = false;
    fdt::devices(paging::device_tree(), &NO_DMA, |_, _, interrupts| {
        allowed |= shared_interrupts(interrupts).any(|l| l == line);
    });
    allowed && line < gic::lines()
}

/// The console's PL011 and its interrupt, for the serial test program: the
/// page of its registers, with the interrupt number in the low bits. 0 if the
/// tree does not say both.
pub fn test_serial() -> usize {
    let tree = paging::device_tree();
    let Some(uart) = fdt::uart(tree) else {
        return 0;
    };
    let mut line = 0;
    fdt::devices(tree, &NO_DMA, |start, _, interrupts| {
        if start == uart && line == 0 {
            line = shared_interrupts(interrupts).next().unwrap_or(0) as usize;
        }
    });
    if line == 0 || line >= PAGE {
        return 0;
    }
    (uart & !(PAGE - 1)) | line
}

pub fn has_ports() -> bool {
    false
}

pub fn ports_allowed(_first: u16, _count: u16) -> bool {
    false
}

pub fn set_ports(_domain: usize, _ranges: &[(u16, u16)]) {}

pub fn clear_ports(_domain: usize) {}

pub fn load_ports(_core: usize, _domain: usize) {}

pub fn mask_line(line: u32) {
    gic::mask(line);
}

pub fn unmask_line(line: u32) {
    gic::unmask(line);
}

pub fn route_line(line: u32, core: usize) {
    if core < smp::MAX_CORES {
        gic::route(line, core);
    }
}
