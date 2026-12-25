//! Taking the controller over, stopping it, resetting it and setting it
//! running. Every wait has a deadline, and each step takes the controller in
//! whatever state it was left.

use crate::caps::Caps;
use crate::controller::{Controller, MAX_SLOTS};
use crate::regs::*;
use crate::ring::{CONTEXT_ARRAY, CommandRing, EventRing, SCRATCHPAD_ARRAY};
use crate::{Hw, MEMORY_ALIGN, MEMORY_BYTES, PAGE_BYTES, pause, wait, write_address};

/// How long the firmware is given to let go. The specification says it should
/// not take more than 1 s (`xHCI` 4.22.1); OpenBSD gives 5.
pub const HAND_OFF_NS: u64 = 5_000_000_000;
/// How long a halt may take. The specification allows 16 ms (5.4.1.1).
pub const HALT_NS: u64 = 100_000_000;
/// How long a controller may take to be ready, after a reset or at all.
pub const READY_NS: u64 = 1_000_000_000;
/// The wait after `HCRST` before the first access: some controllers need it
/// (EDK II's `XhciDxe` does the same).
pub const RESET_SETTLE_NS: u64 = 1_000_000;

/// Why a step of the bring-up failed. The controller is not to be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    /// Its registers read all ones.
    Gone,
    /// "Controller not ready" did not clear.
    NotReady,
    /// It did not halt. It may not be reset then (`xHCI` 5.4.1).
    NotHalted,
    /// The reset did not end.
    NotReset,
    /// It did not leave the halted state. Run/Stop has been cleared again; the
    /// memory is not free until [`halt`] succeeds.
    NotRunning,
    /// It does not use pages of 4 096 bytes.
    PageSize,
    /// The memory or a scratchpad page is not where it can be given to the
    /// controller: not aligned, or above 4 GiB for one that takes 32 bits.
    Address,
}

/// What the hand-off found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandOff {
    /// No Legacy Support capability: there is nothing to ask.
    None,
    /// The firmware does not, or no longer, own the controller.
    Released,
    /// The firmware did not let go within [`HAND_OFF_NS`]; the controller was
    /// taken. To be said in the log.
    Taken,
}

/// Takes the controller from the firmware and turns its SMIs off (`xHCI`
/// 4.22.1, 7.1).
pub fn hand_off(hw: &mut impl Hw, caps: &Caps) -> Result<HandOff, Failed> {
    let Some(at) = caps.legacy else {
        return Ok(HandOff::None);
    };
    if hw.read32(at) == u32::MAX {
        return Err(Failed::Gone);
    }
    // A byte each, so that neither side undoes the other's write (7.1.1).
    hw.write8(at + 3, 1);
    let deadline = hw.now().saturating_add(HAND_OFF_NS);
    let mut last = 0;
    wait(hw, deadline, |hw| {
        last = hw.read32(at);
        last == u32::MAX || last & LEGSUP_BIOS == 0
    });
    let outcome = if last == u32::MAX {
        return Err(Failed::Gone);
    } else if last & LEGSUP_BIOS != 0 {
        hw.write8(at + 2, 0);
        HandOff::Taken
    } else {
        HandOff::Released
    };
    let control = hw.read32(at + LEGCTLSTS);
    hw.write32(at + LEGCTLSTS, control & LEGCTL_PRESERVE | LEGCTL_STATUS);
    Ok(outcome)
}

/// The controller is halted.
#[derive(Debug, PartialEq, Eq)]
pub struct Halted(pub(crate) ());

/// Waits until `USBSTS` under `mask` reads `want`.
fn status(hw: &mut impl Hw, caps: &Caps, mask: u32, want: u32, ns: u64) -> Result<bool, Failed> {
    let at = caps.operational + USBSTS;
    let deadline = hw.now().saturating_add(ns);
    let mut last = 0;
    let done = wait(hw, deadline, |hw| {
        last = hw.read32(at);
        last == u32::MAX || last & mask == want
    });
    if last == u32::MAX {
        Err(Failed::Gone)
    } else {
        Ok(done)
    }
}

/// Stops the controller: nothing is written to it before it is ready (`xHCI`
/// 4.2), then Run/Stop is cleared and `HCHalted` waited for.
pub fn halt(hw: &mut impl Hw, caps: &Caps) -> Result<Halted, Failed> {
    if !status(hw, caps, STS_CNR, 0, READY_NS)? {
        return Err(Failed::NotReady);
    }
    let at = caps.operational + USBCMD;
    let command = hw.read32(at);
    hw.write32(
        at,
        command & !(CMD_RUN | CMD_INTE | CMD_HSEE | CMD_EWE | CMD_HCRST),
    );
    if !status(hw, caps, STS_HCH, STS_HCH, HALT_NS)? {
        return Err(Failed::NotHalted);
    }
    Ok(Halted(()))
}

/// The controller has been reset: every register is at its start.
#[derive(Debug, PartialEq, Eq)]
pub struct Reset(());

/// Resets a halted controller (`xHCI` 4.2, 5.4.1). This does not reset USB 2
/// devices: their ports are reset one by one.
pub fn reset(hw: &mut impl Hw, caps: &Caps, _halted: Halted) -> Result<Reset, Failed> {
    let at = caps.operational + USBCMD;
    let command = hw.read32(at);
    hw.write32(at, command | CMD_HCRST);
    pause(hw, RESET_SETTLE_NS);
    let deadline = hw.now().saturating_add(READY_NS);
    let mut last = 0;
    let done = wait(hw, deadline, |hw| {
        last = hw.read32(at);
        last & CMD_HCRST == 0
    });
    if !done {
        return Err(if last == u32::MAX {
            Failed::Gone
        } else {
            Failed::NotReset
        });
    }
    let left = deadline.saturating_sub(hw.now());
    if !status(hw, caps, STS_CNR, 0, left)? {
        return Err(Failed::NotReady);
    }
    Ok(Reset(()))
}

/// Lays out the shared memory, at device address `memory`, points the reset
/// controller at it and sets it running with up to `slots` device slots and
/// interrupter 0 (`xHCI` 4.2). Bus mastering must be on from here.
///
/// From this call on, whether it succeeds or not, the shared memory and the
/// scratchpads are the controller's: they are not free until a later [`halt`]
/// succeeds (or the program's DMA space is taken away).
pub fn start(
    hw: &mut impl Hw,
    caps: &Caps,
    _reset: Reset,
    memory: u64,
    slots: u8,
) -> Result<Controller, Failed> {
    let fits = |address: u64, length: u64| {
        address
            .checked_add(length)
            .is_some_and(|end| caps.addresses_64 || end <= 1 << 32)
    };
    if memory % MEMORY_ALIGN != 0 || !fits(memory, MEMORY_BYTES as u64) {
        return Err(Failed::Address);
    }
    if u64::from(hw.read32(caps.operational + PAGESIZE)) & (PAGE_BYTES >> 12) == 0 {
        return Err(Failed::PageSize);
    }
    let slots = slots.clamp(1, caps.max_slots.min(MAX_SLOTS));
    for at in (CONTEXT_ARRAY.0..CONTEXT_ARRAY.0 + CONTEXT_ARRAY.1).step_by(4) {
        hw.store(at, 0);
    }
    // Entry 0 of the context array names the scratchpad array (4.20, 6.1).
    if caps.scratchpads > 0 {
        for page in 0..caps.scratchpads {
            let address = hw.scratchpad(page);
            if address % PAGE_BYTES != 0 || !fits(address, PAGE_BYTES) {
                return Err(Failed::Address);
            }
            let at = SCRATCHPAD_ARRAY.0 + 8 * usize::from(page);
            hw.store(at, address as u32);
            hw.store(at + 4, (address >> 32) as u32);
        }
        let array = memory + SCRATCHPAD_ARRAY.0 as u64;
        hw.store(CONTEXT_ARRAY.0, array as u32);
        hw.store(CONTEXT_ARRAY.0 + 4, (array >> 32) as u32);
    }
    let commands = CommandRing::new(hw, memory);
    let events = EventRing::new(hw, memory);
    // Everything is in memory before the controller learns where.
    hw.release();
    let operational = caps.operational;
    let config = hw.read32(operational + CONFIG);
    hw.write32(operational + CONFIG, config & !0xff | u32::from(slots));
    write_address(
        hw,
        caps,
        operational + DCBAAP,
        memory + CONTEXT_ARRAY.0 as u64,
    );
    write_address(hw, caps, operational + CRCR, commands.start_value());
    let runtime = caps.runtime;
    // Reserved bits are given back as read (5.5.2). `IMOD` has none; its upper
    // half is the controller's counter.
    let size = hw.read32(runtime + ERSTSZ);
    hw.write32(runtime + ERSTSZ, size & !0xffff | 1);
    write_address(
        hw,
        caps,
        runtime + ERDP,
        events.dequeue_address() | u64::from(ERDP_EHB),
    );
    // Writing the table's address starts the ring (4.9.4), so it is last.
    write_address(hw, caps, runtime + ERSTBA, events.table_address());
    let moderation = hw.read32(runtime + IMOD);
    hw.write32(runtime + IMOD, moderation & !0xffff | IMOD_INTERVAL);
    let interrupter = hw.read32(runtime + IMAN);
    hw.write32(runtime + IMAN, interrupter | IMAN_IE | IMAN_IP);
    let at = operational + USBCMD;
    let command = hw.read32(at) | CMD_INTE;
    hw.write32(at, command);
    hw.write32(at, command | CMD_RUN);
    if !status(hw, caps, STS_HCH, 0, HALT_NS)? {
        // Not left to start later, over memory that is taken back.
        hw.write32(at, command & !(CMD_RUN | CMD_INTE));
        return Err(Failed::NotRunning);
    }
    Ok(Controller::new(
        caps.clone(),
        slots,
        memory,
        commands,
        events,
    ))
}
