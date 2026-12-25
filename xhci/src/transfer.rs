//! A transfer ring, which the driver produces (`xHCI` 4.9.2): one page, one
//! segment, the last TRB a link back to the start.

use crate::Hw;
use crate::ring::{TRB_BYTES, trb};

/// TRBs of a transfer ring; the last is the link.
pub(crate) const TRBS: usize = 256;
/// Places that hold transfers.
pub(crate) const PLACES: usize = TRBS - 1;
/// TRBs that are pushed at once, at most: a control transfer whose data lies
/// across a 64 KiB line has a setup, two data and a status TRB.
pub(crate) const TD_MAX: usize = 4;

/// The chain bit.
pub(crate) const CHAIN: u32 = 1 << 4;
/// Interrupt on short packet.
pub(crate) const ISP: u32 = 1 << 2;
/// Interrupt on completion.
pub(crate) const IOC: u32 = 1 << 5;
/// Immediate data.
pub(crate) const IDT: u32 = 1 << 6;
/// The direction of a data or status stage: device to host.
pub(crate) const DIR_IN: u32 = 1 << 16;
/// Where a setup stage says its transfer type: 0 no data, 2 out, 3 in.
pub(crate) const TRT_SHIFT: u32 = 16;

/// One TRB without its cycle bit.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Trb {
    pub parameter: u64,
    pub status: u32,
    pub control: u32,
}

/// The driver's side of one ring.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ring {
    /// Offset of the ring's page in the shared memory.
    at: usize,
    enqueue: u8,
    cycle: bool,
}

impl Ring {
    /// Zeroes the page at `at`, but for the link, and starts at its beginning
    /// with cycle state 1. Only for a ring the controller is not reading.
    pub(crate) fn new(hw: &mut impl Hw, memory: u64, at: usize) -> Ring {
        crate::zero(hw, at, TRBS * TRB_BYTES);
        let base = memory + at as u64;
        let link = at + PLACES * TRB_BYTES;
        hw.store(link, base as u32);
        hw.store(link + 4, (base >> 32) as u32);
        Ring {
            at,
            enqueue: 0,
            cycle: true,
        }
    }

    /// The `TR Dequeue Pointer` value, with `DCS`, that names the next TRB.
    pub(crate) fn dequeue(&self, memory: u64) -> u64 {
        let next = memory + (self.at + usize::from(self.enqueue) * TRB_BYTES) as u64;
        next | u64::from(self.cycle)
    }

    /// The place a transfer event's TRB pointer names, if it is a place of
    /// this ring.
    pub(crate) fn index(&self, memory: u64, pointer: u64) -> Option<u8> {
        let offset = pointer.checked_sub(memory + self.at as u64)?;
        let index = usize::try_from(offset / TRB_BYTES as u64).ok()?;
        (offset % TRB_BYTES as u64 == 0 && index < PLACES).then_some(index as u8)
    }

    /// Puts TRBs on the ring, at most [`TD_MAX`], and gives them to the
    /// controller, the first one last so that it sees all of them or none.
    /// Returns where the first went. The caller keeps count of the room.
    pub(crate) fn push(&mut self, hw: &mut impl Hw, memory: u64, trbs: &[Trb]) -> u8 {
        let first = self.enqueue;
        let mut first_word = (0, 0);
        for (number, item) in trbs.iter().take(TD_MAX).enumerate() {
            let at = self.at + usize::from(self.enqueue) * TRB_BYTES;
            hw.store(at, item.parameter as u32);
            hw.store(at + 4, (item.parameter >> 32) as u32);
            hw.store(at + 8, item.status);
            let word = item.control | u32::from(self.cycle);
            if number == 0 {
                first_word = (at + 12, word);
            } else {
                hw.release();
                hw.store(at + 12, word);
            }
            self.enqueue += 1;
            if usize::from(self.enqueue) == PLACES {
                // A link inside a TD is chained (4.11.5.1).
                let chain = item.control & CHAIN;
                let base = memory + self.at as u64;
                let link = self.at + PLACES * TRB_BYTES;
                hw.store(link, base as u32);
                hw.store(link + 4, (base >> 32) as u32);
                hw.release();
                let control = trb::LINK << trb::TYPE_SHIFT | trb::TOGGLE | chain;
                hw.store(link + 12, control | u32::from(self.cycle));
                self.enqueue = 0;
                self.cycle = !self.cycle;
            }
        }
        hw.release();
        hw.store(first_word.0, first_word.1);
        first
    }
}

/// `TD Size` (`xHCI` 4.11.2.4): packets that remain after this TRB, at most 31.
/// The caller gives 0 to the last TRB.
pub(crate) fn td_size(total: u32, up_to_here: u32, packet: u16) -> u32 {
    let packet = u32::from(packet.max(1));
    total
        .div_ceil(packet)
        .saturating_sub(up_to_here / packet)
        .min(31)
}
