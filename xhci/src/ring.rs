//! The shared memory's layout, and the command and event rings in it
//! (`xHCI` 4.9, 6.4, 6.5).

use crate::Hw;
use crate::regs::{CRCR_RCS, ERDP_EHB};

/// Offset and length of the device context base address array: 256 pointers
/// (`xHCI` 6.1).
pub const CONTEXT_ARRAY: (usize, usize) = (0x0000, 0x0800);
/// The event ring segment table: one entry of 16 bytes (6.5).
pub const SEGMENT_TABLE: (usize, usize) = (0x0800, 0x0040);
/// The command ring: one segment.
pub const COMMAND_RING: (usize, usize) = (0x1000, COMMAND_TRBS * TRB_BYTES);
/// The scratchpad buffer array: 1 023 pointers at most (6.6). Past 512 it
/// takes a second page: table 6-1 asks for a page boundary, which an array for
/// more than 512 buffers cannot keep; it is one contiguous piece.
pub const SCRATCHPAD_ARRAY: (usize, usize) = (0x2000, 0x2000);
/// The event ring: one segment.
pub const EVENT_RING: (usize, usize) = (0x4000, EVENT_TRBS * TRB_BYTES);

const _: () = assert!(EVENT_RING.0 + EVENT_RING.1 == crate::MEMORY_BYTES);

/// The size of a TRB.
pub const TRB_BYTES: usize = 16;
/// TRBs of the command ring; the last is the link.
pub const COMMAND_TRBS: usize = 256;
/// Commands that may be on the ring at once. Far fewer than the ring holds, so
/// that the driver's record of them stays small.
pub const MAX_COMMANDS: usize = 64;
/// Places of the event ring.
pub const EVENT_TRBS: usize = 1024;

/// The place of the link TRB, and the places that hold commands.
const LINK: usize = COMMAND_TRBS - 1;

/// The TRB types used (`xHCI` 6.4.6).
pub mod trb {
    /// Link.
    pub const LINK: u32 = 6;
    /// Enable Slot command.
    pub const ENABLE_SLOT: u32 = 9;
    /// Disable Slot command.
    pub const DISABLE_SLOT: u32 = 10;
    /// Normal transfer.
    pub const NORMAL: u32 = 1;
    /// Setup stage.
    pub const SETUP: u32 = 2;
    /// Data stage.
    pub const DATA: u32 = 3;
    /// Status stage.
    pub const STATUS: u32 = 4;
    /// Address Device command.
    pub const ADDRESS_DEVICE: u32 = 11;
    /// Configure Endpoint command.
    pub const CONFIGURE_ENDPOINT: u32 = 12;
    /// Evaluate Context command.
    pub const EVALUATE_CONTEXT: u32 = 13;
    /// Reset Endpoint command.
    pub const RESET_ENDPOINT: u32 = 14;
    /// Stop Endpoint command.
    pub const STOP_ENDPOINT: u32 = 15;
    /// Set TR Dequeue Pointer command.
    pub const SET_TR_DEQUEUE: u32 = 16;
    /// No Op command.
    pub const NO_OP: u32 = 23;
    /// Transfer event.
    pub const TRANSFER_EVENT: u32 = 32;
    /// Command completion event.
    pub const COMMAND_EVENT: u32 = 33;
    /// Port status change event.
    pub const PORT_EVENT: u32 = 34;
    /// Host controller event.
    pub const HOST_EVENT: u32 = 37;
    /// Where the type is in a TRB's fourth word.
    pub const TYPE_SHIFT: u32 = 10;
    /// The cycle bit.
    pub const CYCLE: u32 = 1;
    /// A link TRB's "toggle cycle" bit.
    pub const TOGGLE: u32 = 2;
}

/// The driver's side of the command ring, which it produces.
#[derive(Debug)]
pub(crate) struct CommandRing {
    base: u64,
    /// Where the next TRB goes, and with what cycle bit.
    enqueue: usize,
    cycle: bool,
}

impl CommandRing {
    /// Lays the ring out empty: all zero but the link, which is not yet the
    /// controller's. The next command goes to its start with cycle bit 1.
    /// Only for a ring the controller is not reading.
    pub(crate) fn new(hw: &mut impl Hw, memory: u64) -> Self {
        let base = memory + COMMAND_RING.0 as u64;
        for at in (COMMAND_RING.0..COMMAND_RING.0 + COMMAND_RING.1).step_by(4) {
            hw.store(at, 0);
        }
        let link = COMMAND_RING.0 + LINK * TRB_BYTES;
        hw.store(link, base as u32);
        hw.store(link + 4, (base >> 32) as u32);
        CommandRing {
            base,
            enqueue: 0,
            cycle: true,
        }
    }

    /// The `CRCR` value for a ring just laid out. Its pointer has only bits
    /// 63:6 (`xHCI` 5.4.5), so a controller cannot be told to go on in the
    /// middle: a ring is started at its start.
    pub(crate) fn start_value(&self) -> u64 {
        self.base | u64::from(CRCR_RCS)
    }

    /// Puts a command on the ring and gives it to the controller. The caller
    /// keeps count: [`MAX_COMMANDS`] at most. Returns where it went.
    pub(crate) fn push(
        &mut self,
        hw: &mut impl Hw,
        parameter: u64,
        status: u32,
        control: u32,
    ) -> usize {
        let (index, cycle) = (self.enqueue, self.cycle);
        let at = COMMAND_RING.0 + index * TRB_BYTES;
        hw.store(at, parameter as u32);
        hw.store(at + 4, (parameter >> 32) as u32);
        hw.store(at + 8, status);
        hw.release();
        hw.store(at + 12, control | u32::from(cycle));
        self.enqueue += 1;
        if self.enqueue == LINK {
            hw.release();
            let link = trb::LINK << trb::TYPE_SHIFT | trb::TOGGLE | u32::from(cycle);
            hw.store(COMMAND_RING.0 + LINK * TRB_BYTES + 12, link);
            self.enqueue = 0;
            self.cycle = !cycle;
        }
        index
    }

    /// The place a completion's TRB pointer names, if it is a command's place.
    pub(crate) fn index(&self, pointer: u64) -> Option<usize> {
        let offset = pointer.checked_sub(self.base)?;
        let index = usize::try_from(offset / TRB_BYTES as u64).ok()?;
        (offset % TRB_BYTES as u64 == 0 && index < LINK).then_some(index)
    }
}

/// The driver's side of the event ring, which it consumes.
#[derive(Debug)]
pub(crate) struct EventRing {
    base: u64,
    table: u64,
    dequeue: usize,
    cycle: bool,
}

impl EventRing {
    /// Zeroes the ring and writes the segment table.
    pub(crate) fn new(hw: &mut impl Hw, memory: u64) -> Self {
        let base = memory + EVENT_RING.0 as u64;
        for at in (EVENT_RING.0..EVENT_RING.0 + EVENT_RING.1).step_by(4) {
            hw.store(at, 0);
        }
        let table = SEGMENT_TABLE.0;
        hw.store(table, base as u32);
        hw.store(table + 4, (base >> 32) as u32);
        hw.store(table + 8, EVENT_TRBS as u32);
        hw.store(table + 12, 0);
        EventRing {
            base,
            table: memory + table as u64,
            dequeue: 0,
            cycle: true,
        }
    }

    pub(crate) fn table_address(&self) -> u64 {
        self.table
    }

    pub(crate) fn dequeue_address(&self) -> u64 {
        self.base + (self.dequeue * TRB_BYTES) as u64
    }

    /// The `ERDP` value that says everything before the dequeue pointer is
    /// done, and clears "event handler busy".
    pub(crate) fn done_value(&self) -> u64 {
        self.dequeue_address() | u64::from(ERDP_EHB)
    }

    /// The next event, if the controller has given one.
    pub(crate) fn next(&mut self, hw: &mut impl Hw) -> Option<[u32; 4]> {
        let at = EVENT_RING.0 + self.dequeue * TRB_BYTES;
        let control = hw.load(at + 12);
        if (control & trb::CYCLE != 0) != self.cycle {
            return None;
        }
        hw.acquire();
        let event = [hw.load(at), hw.load(at + 4), hw.load(at + 8), control];
        self.dequeue += 1;
        if self.dequeue == EVENT_TRBS {
            self.dequeue = 0;
            self.cycle = !self.cycle;
        }
        Some(event)
    }
}
