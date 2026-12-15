//! Base address registers.

use crate::{ConfigRead, ConfigWrite, Function, Header, reg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    Io,
    Memory32 {
        prefetchable: bool,
    },
    /// Takes this register and the next.
    Memory64 {
        prefetchable: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub kind: BarKind,
    /// The PCI address in the register, which need not be the CPU's (see
    /// [`crate::Window`]). Zero if none was assigned.
    pub address: u64,
    /// A power of two. `None` if it was not measured.
    pub size: Option<u64>,
}

/// By register number; the second register of a 64-bit BAR is `None`.
pub type Bars = [Option<Bar>; 6];

fn count(header: Header) -> usize {
    match header {
        Header::Endpoint { .. } => 6,
        Header::Bridge { .. } => 2,
        Header::Other(_) => 0,
    }
}

fn offset(index: usize) -> u16 {
    reg::BAR0 + 4 * index as u16
}

/// What the low bits of a BAR say, or `None` for a reserved type.
fn kind(low: u32) -> Option<BarKind> {
    let prefetchable = low & 8 != 0;
    match (low & 1, low >> 1 & 3) {
        (1, _) => Some(BarKind::Io),
        // Type 1 is the old "below 1 MiB", a 32-bit register all the same.
        (_, 0 | 1) => Some(BarKind::Memory32 { prefetchable }),
        (_, 2) => Some(BarKind::Memory64 { prefetchable }),
        _ => None,
    }
}

/// The address bits of a BAR's low register.
fn address_bits(kind: BarKind) -> u32 {
    if kind == BarKind::Io { !3 } else { !0xf }
}

/// The BARs as they stand, without sizes and without writing anything. A
/// register that reads zero is left out, as unimplemented or unassigned: only
/// [`size_bars`] can tell the two apart. So is a 64-bit BAR with no next
/// register.
pub fn read_bars(config: &impl ConfigRead, function: &Function) -> Bars {
    let mut bars = [None; 6];
    let count = count(function.header);
    let mut index = 0;
    while index < count {
        let low = config.read(function.address, offset(index));
        let at = index;
        index += 1;
        let Some(kind) = kind(low) else { continue };
        let mut address = u64::from(low & address_bits(kind));
        if matches!(kind, BarKind::Memory64 { .. }) {
            if index == count {
                continue;
            }
            address |= u64::from(config.read(function.address, offset(index))) << 32;
            index += 1;
        }
        if low != 0 || address != 0 {
            bars[at] = Some(Bar {
                kind,
                address,
                size: None,
            });
        }
    }
    bars
}

/// Writes all ones to a register, reads what stuck, and puts it back.
fn probe(config: &mut impl ConfigWrite, function: &Function, index: usize) -> (u32, u32) {
    let at = function.address;
    let was = config.read(at, offset(index));
    config.write(at, offset(index), u32::MAX);
    let stuck = config.read(at, offset(index));
    config.write(at, offset(index), was);
    (was, stuck)
}

/// The BARs with their sizes: for each, all ones are written, the bits that
/// stick are read and the old value is written back. Memory and I/O decoding
/// are off meanwhile and the command register is restored after. A BAR whose
/// bits are not a run of ones from the top is left out.
///
/// # When not to call this on live hardware
///
/// It is memory-safe, but it changes registers of a device:
///
/// - While it runs, the function answers no memory or I/O access, and a
///   bridge forwards none: everything behind it goes dark, too. Nothing may
///   be using it, on any core, in an interrupt handler or by firmware (SMM).
///   That includes a serial port or a framebuffer the kernel is printing to,
///   and the bridges above it.
/// - A host bridge's decoding is left on, as turning it off can cut off the
///   machine's memory; its registers are still briefly wrong.
/// - It must not race another access to the same function's configuration
///   space.
/// - A device doing DMA to another device's BAR, or to this one, sees it
///   vanish. Do this before bus mastering is turned on.
///
/// The intended time is at boot, once, before drivers. Where that does not
/// hold, use [`read_bars`].
pub fn size_bars(config: &mut impl ConfigWrite, function: &Function) -> Bars {
    const DECODE: u32 = 1 | 2;
    let mut bars = [None; 6];
    let count = count(function.header);
    if count == 0 {
        return bars;
    }
    let at = function.address;
    // The high half is the status register, whose bits are cleared by writing
    // ones: zeros leave it alone.
    let command = config.read(at, reg::COMMAND) & 0xffff;
    // An absent function reads all ones; do not write that back.
    if command == 0xffff {
        return bars;
    }
    let host_bridge = function.class >> 8 == 0x0600;
    if !host_bridge && command & DECODE != 0 {
        config.write(at, reg::COMMAND, command & !DECODE);
    }
    let mut index = 0;
    while index < count {
        let slot = index;
        index += 1;
        // The type bits are read-only, so the old value tells them.
        let Some(kind) = kind(config.read(at, offset(slot))) else {
            continue;
        };
        let wide = matches!(kind, BarKind::Memory64 { .. });
        if wide && index == count {
            continue;
        }
        let (low, low_stuck) = probe(config, function, slot);
        let (high, high_stuck) = if wide {
            index += 1;
            probe(config, function, slot + 1)
        } else {
            (0, 0)
        };
        let mut mask = u64::from(low_stuck & address_bits(kind));
        if wide {
            mask |= u64::from(high_stuck) << 32;
        }
        if mask == 0 {
            continue;
        }
        if !wide {
            // An I/O BAR may implement only 16 bits.
            if kind == BarKind::Io && mask >> 16 == 0 {
                mask |= 0xffff_0000;
            }
            mask |= 0xffff_ffff_0000_0000;
        }
        let size = mask & mask.wrapping_neg();
        if mask != !(size - 1) {
            continue;
        }
        bars[slot] = Some(Bar {
            kind,
            address: u64::from(high) << 32 | u64::from(low & address_bits(kind)),
            size: Some(size),
        });
    }
    if !host_bridge && command & DECODE != 0 {
        config.write(at, reg::COMMAND, command);
    }
    bars
}
