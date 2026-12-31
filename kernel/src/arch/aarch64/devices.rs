//! What a program may be given on AArch64 (`docs/devices.md`): the registers
//! and interrupts of devices in the device tree that the kernel knows cannot
//! write memory. Everything else is refused: RAM, the interrupt controller,
//! the timer, and every device not on the list, virtio's among them. There are
//! no I/O ports.

use super::{gic, local, paging};
use crate::mm::PAGE;

/// Devices that have no way to write memory by themselves. A PL011 can raise
/// DMA requests, but only to a separate DMA controller, which is not listed.
/// The console's PL011 is among them: the serial driver shares its output with
/// the kernel, which only polls its transmit side (`docs/devices.md`).
const NO_DMA: [&[u8]; 3] = [b"arm,pl011", b"arm,pl031", b"arm,pl061"];

/// Whether `base..base + bytes` lies in the pages of one listed device's
/// registers.
pub fn device_memory_given(_base: usize, _bytes: usize) {}

pub fn device_memory_allowed(base: usize, bytes: usize) -> bool {
    let Some(last) = base.checked_add(bytes) else {
        return false;
    };
    let mut allowed = false;
    fdt::devices(paging::device_tree(), &NO_DMA, |start, size, _| {
        // The tree's words: a range that wraps, or lies on RAM, is no device.
        let Some(end) = start.checked_add(size).and_then(|end| end.checked_next_multiple_of(PAGE)) else {
            return;
        };
        // The pages given out are whole: RAM in the last page of the device is
        // given out with it.
        let first = start & !(PAGE - 1);
        allowed |= base >= first && last <= end && !on_ram(first, end - first);
    });
    allowed
}

/// Whether `start` for `size` bytes, as the device tree names it, wraps or
/// shares a byte with a range of RAM the tree lists (its `memory` nodes). A
/// device's registers are not memory.
pub fn on_ram(start: usize, size: usize) -> bool {
    let mut shared = start.checked_add(size).is_none();
    fdt::memory(paging::device_tree(), |ram, bytes| {
        shared |= fdt::ranges_meet(start, size, ram, bytes);
    });
    shared
}

pub fn interrupt_allowed(line: u32) -> bool {
    let mut allowed = false;
    fdt::devices(paging::device_tree(), &NO_DMA, |_, _, interrupts| {
        allowed |= fdt::shared_interrupts(interrupts).any(|l| l == line);
    });
    allowed && line < gic::lines()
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
    if core < local::count() {
        gic::route(line, core);
    }
}
