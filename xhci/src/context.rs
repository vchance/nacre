//! Device and input contexts (`xHCI` 6.2), of 32 or 64 bytes. The driver
//! writes input contexts; output contexts are the controller's.

use nacre_usb::Speed;
use nacre_usb::descriptor::{Endpoint, Transfer};

use crate::Hw;

/// Endpoint types of an endpoint context (6.2.3).
pub(crate) mod kind {
    pub const BULK_OUT: u32 = 2;
    pub const INTERRUPT_OUT: u32 = 3;
    pub const CONTROL: u32 = 4;
    pub const BULK_IN: u32 = 6;
    pub const INTERRUPT_IN: u32 = 7;
}

/// The device context index of an endpoint address (4.5.1). Endpoint 0 is 1.
pub(crate) fn dci(address: u8) -> u8 {
    match address & 0x0f {
        0 => 1,
        number => number * 2 + (address >> 7),
    }
}

/// What a slot context says of its device.
#[derive(Clone, Copy, Default)]
pub(crate) struct Slot {
    /// The route string (4.5.2).
    pub route: u32,
    pub speed_id: u8,
    pub root_port: u8,
    /// The highest device context index.
    pub entries: u8,
    /// A hub: its ports and its TT think time code.
    pub hub: Option<(u8, u8)>,
    /// A low- or full-speed device below a high-speed hub: that hub's slot
    /// and its port towards the device.
    pub translator: Option<(u8, u8)>,
}

/// An input context being written: a page of the shared memory.
#[derive(Clone, Copy)]
pub(crate) struct Input {
    /// Offset of the page.
    pub at: usize,
    /// Bytes of one context.
    pub bytes: usize,
}

impl Input {
    /// Zeroes it and writes the input control context's two flag words.
    pub(crate) fn begin(self, hw: &mut impl Hw, drop: u32, add: u32) {
        crate::zero(hw, self.at, 33 * self.bytes);
        hw.store(self.at, drop);
        hw.store(self.at + 4, add);
    }

    /// The slot context (6.2.2), interrupter 0.
    pub(crate) fn slot(self, hw: &mut impl Hw, slot: Slot) {
        let at = self.at + self.bytes;
        let mut first = slot.route & 0x000f_ffff | u32::from(slot.speed_id & 15) << 20;
        let mut second = u32::from(slot.root_port) << 16;
        let mut third = 0;
        if let Some((ports, think_time)) = slot.hub {
            // The hub bit; MTT is left 0, as the single translator is used.
            first |= 1 << 26;
            second |= u32::from(ports) << 24;
            third |= u32::from(think_time & 3) << 16;
        }
        if let Some((hub_slot, port)) = slot.translator {
            third |= u32::from(hub_slot) | u32::from(port) << 8;
        }
        hw.store(at, first | u32::from(slot.entries & 31) << 27);
        hw.store(at + 4, second);
        hw.store(at + 8, third);
    }

    /// The context of device context index `index`.
    pub(crate) fn endpoint(self, hw: &mut impl Hw, index: u8, words: [u32; 5]) {
        let at = self.at + (usize::from(index) + 1) * self.bytes;
        for (k, word) in words.into_iter().enumerate() {
            hw.store(at + 4 * k, word);
        }
    }
}

/// The five words of an endpoint context that the driver sets (6.2.3): `CErr`
/// 3; no streams, `Mult` and the state 0. `dequeue` has the cycle state in bit
/// 0.
fn words(
    kind: u32,
    interval: u8,
    packet: u16,
    burst: u8,
    esit: u32,
    average: u32,
    dequeue: u64,
) -> [u32; 5] {
    [
        u32::from(interval) << 16,
        3 << 1 | kind << 3 | u32::from(burst) << 8 | u32::from(packet) << 16,
        dequeue as u32,
        (dequeue >> 32) as u32,
        average & 0xffff | (esit & 0xffff) << 16,
    ]
}

/// The default control endpoint's (4.8.2.1).
pub(crate) fn control(packet: u16, dequeue: u64) -> [u32; 5] {
    words(kind::CONTROL, 0, packet, 0, 0, 8, dequeue)
}

/// The exponent of an interrupt endpoint's period in units of 125 µs (table
/// 6-12).
pub(crate) fn interval(speed: Speed, b_interval: u8) -> u8 {
    match speed {
        // Frames of 1 ms, rounded down to a power of two.
        Speed::Low | Speed::Full => {
            let microframes = u32::from(b_interval.max(1)) * 8;
            (31 - microframes.leading_zeros()).clamp(3, 10) as u8
        }
        // Already an exponent, one more than the context's.
        Speed::High | Speed::Super => b_interval.clamp(1, 16) - 1,
    }
}

/// A bulk or interrupt endpoint's, with its ring at `dequeue`. `None` for
/// another kind: none is ever configured.
pub(crate) fn transfer(speed: Speed, endpoint: &Endpoint, dequeue: u64) -> Option<[u32; 5]> {
    let packet = endpoint.packet_size;
    let is_in = endpoint.is_in();
    match endpoint.transfer {
        Transfer::Bulk => {
            let burst = match speed {
                Speed::Super => endpoint.max_burst.min(15),
                _ => 0,
            };
            let kind = if is_in { kind::BULK_IN } else { kind::BULK_OUT };
            Some(words(kind, 0, packet, burst, 0, 3072, dequeue))
        }
        Transfer::Interrupt => {
            let burst = match speed {
                Speed::Super => endpoint.max_burst.min(15),
                Speed::High => endpoint.additional.min(2),
                _ => 0,
            };
            let most = u32::from(packet) * (u32::from(burst) + 1);
            // What the companion reserves, which `usb` has cut to what is
            // possible; without one, the whole of it.
            let said = u32::from(endpoint.bytes_per_interval);
            let esit = match speed {
                Speed::Super if said != 0 => said.min(most),
                _ => most,
            }
            .min(0xc000);
            let kind = if is_in {
                kind::INTERRUPT_IN
            } else {
                kind::INTERRUPT_OUT
            };
            let exponent = interval(speed, endpoint.interval);
            Some(words(kind, exponent, packet, burst, esit, esit, dequeue))
        }
        Transfer::Control | Transfer::Isochronous => None,
    }
}
