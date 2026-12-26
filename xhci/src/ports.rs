//! The root ports, USB 2 and USB 3 (`xHCI` 4.19, 5.4.8). A port is looked at
//! once after the start, when an event names it and when one of its time limits
//! is up.

use crate::Hw;
use crate::caps::{Caps, Protocol, Usb};
use crate::regs::*;

/// How long a connection must hold before it is announced (USB 2.0's debounce
/// interval, `docs/design-usb.md` 6.3).
pub const SETTLE_NS: u64 = 100_000_000;
/// How long a port reset, or a USB 3 port's training, may take.
pub const RESET_NS: u64 = 500_000_000;
/// The wait after port power is turned on (`xHCI` 5.4.8).
pub const POWER_NS: u64 = 20_000_000;
/// How often the change bits are cleared and read again in one look.
const CLEAR_ROUNDS: usize = 4;
/// How long before a port that could not be read cleanly is looked at again:
/// its registers read all ones, or a change bit stayed set.
pub const RETRY_NS: u64 = 10_000_000;
/// After this many such looks in a row the port has failed.
const BAD_LOOKS: u8 = 10;
/// How long between the looks at a port that has failed so: no event comes
/// while a change bit stays set (`xHCI` 4.19.2).
pub const STUCK_NS: u64 = 1_000_000_000;
/// Warm resets given to a port in error before it has failed.
const WARM_TRIES: u8 = 3;
/// The ports the driver looks after. Controllers have up to about 30.
pub const MAX_PORTS: u8 = 64;

/// The speed of an enabled port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    /// 1.5 Mbit/s.
    Low,
    /// 12 Mbit/s.
    Full,
    /// 480 Mbit/s.
    High,
    /// 5 Gbit/s.
    Super,
    /// Over 5 Gbit/s.
    SuperPlus,
    /// A speed number the controller does not describe.
    Unknown,
}

impl Speed {
    /// The speed number that stands for this speed under `protocol`: what a
    /// slot context of a device behind a hub says.
    pub(crate) fn id_in(self, protocol: &Protocol) -> u8 {
        (1..=15).find(|&id| Speed::of(protocol, id) == self).unwrap_or(match self {
            Speed::Full => 1,
            Speed::Low => 2,
            Speed::High => 3,
            _ => 4,
        })
    }

    /// The speed number of `PORTSC` under `protocol`: by the capability's own
    /// table, or the default one if it has none (`xHCI` 7.2.1, 7.2.2.1.1).
    fn of(protocol: &Protocol, id: u8) -> Speed {
        if id == 0 {
            return Speed::Unknown;
        }
        let table = &protocol.psi[..usize::from(protocol.psi_count)];
        // The default numbers (7.2.2.1.1): for a controller with no table, and
        // for a number its table leaves out.
        let Some(entry) = table.iter().find(|&&entry| entry & 15 == u32::from(id)) else {
            return match (protocol.usb, id) {
                (Usb::Two, 1) => Speed::Full,
                (Usb::Two, 2) => Speed::Low,
                (Usb::Two, 3) => Speed::High,
                (Usb::Three, 4) => Speed::Super,
                (Usb::Three, 5..=7) => Speed::SuperPlus,
                _ => Speed::Unknown,
            };
        };
        let rate = u64::from(entry >> 16) * 1000u64.pow(entry >> 4 & 3);
        match rate {
            1_500_000 => Speed::Low,
            12_000_000 => Speed::Full,
            480_000_000 => Speed::High,
            // Gen 1 is 5 Gbit/s; SSIC's rates below it are SuperSpeed too.
            _ if protocol.usb == Usb::Three && rate <= 5_000_000_000 => Speed::Super,
            _ if protocol.usb == Usb::Three => Speed::SuperPlus,
            _ => Speed::Unknown,
        }
    }
}

/// Why a port failed. It stays failed until the device leaves it, or until it
/// is reset again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortFault {
    /// A reset did not end in [`RESET_NS`].
    ResetTimeout,
    /// A reset ended and the port is not enabled.
    ResetFailed,
    /// A USB 3 port did not enable itself, or stayed in error through
    /// its warm resets.
    NotEnabled,
    /// The port was disabled by the controller.
    Disabled,
    /// Over-current.
    OverCurrent,
    /// Its register would not read cleanly. A device that was announced is
    /// said to be gone, and the port is looked at again every second.
    Stuck,
}

/// A change of a port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortEvent {
    /// A device has been there for [`SETTLE_NS`]. A USB 2 port now wants
    /// [`crate::Controller::reset_port`].
    Connected {
        /// The port, from 1.
        port: u8,
        /// Its bus.
        usb: Usb,
        /// It is the device that was announced before: a warm reset of a USB 3
        /// link brought it back, without its leaving the port empty.
        again: bool,
    },
    /// The port is enabled: the device is in the default state.
    Enabled {
        /// The port.
        port: u8,
        /// Its speed.
        speed: Speed,
        /// The controller's number for it, for the slot context.
        speed_id: u8,
    },
    /// The announced device is gone, or has been replaced.
    Disconnected {
        /// The port.
        port: u8,
    },
    /// The port cannot be used.
    Failed {
        /// The port.
        port: u8,
        /// Why.
        fault: PortFault,
    },
}

/// What `PORTSC` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    /// The register as it was.
    pub raw: u32,
    /// A device is there.
    pub connected: bool,
    /// The port is enabled.
    pub enabled: bool,
    /// The port has power.
    pub powered: bool,
    /// The port's bus.
    pub usb: Usb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Empty,
    Powering(u64),
    Settling(u64),
    /// A USB 2 device that waits for its reset.
    Waiting,
    Resetting(u64),
    /// A USB 3 port with a device that is not enabled yet.
    Training(u64),
    /// A warm reset of a USB 3 port in error, and which try it is.
    Recovering(u64, u8),
    Enabled,
    Failed,
}

impl Phase {
    fn deadline(self) -> Option<u64> {
        match self {
            Phase::Powering(at)
            | Phase::Settling(at)
            | Phase::Resetting(at)
            | Phase::Training(at)
            | Phase::Recovering(at, _) => Some(at),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Port {
    phase: Phase,
    /// To be looked at.
    dirty: bool,
    /// `Connected` was said and `Disconnected` not since.
    announced: bool,
    /// Looks in a row that did not read cleanly; while there are any, the
    /// phase waits and `retry_at` is the port's only clock.
    bad: u8,
    retry_at: u64,
    /// Change bits acknowledged in those looks, still to be acted on.
    seen: u32,
    /// A warm reset is under way of a port whose device was announced.
    kept: bool,
}

impl Port {
    /// When to look at it without an event.
    fn deadline(&self) -> Option<u64> {
        match self.bad {
            0 => self.phase.deadline(),
            _ => Some(self.retry_at),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Ports {
    /// Port n at n - 1.
    ports: [Port; MAX_PORTS as usize],
    count: usize,
}

impl Ports {
    pub(crate) fn new(caps: &Caps) -> Self {
        let mut ports = [Port {
            phase: Phase::Empty,
            dirty: false,
            announced: false,
            bad: 0,
            retry_at: 0,
            seen: 0,
            kept: false,
        }; MAX_PORTS as usize];
        // Devices that were there before give no event on every controller.
        for (number, port) in (1..=caps.max_ports).zip(ports.iter_mut()) {
            port.dirty = caps.protocol(number).is_some();
        }
        Ports {
            ports,
            count: usize::from(caps.max_ports.min(MAX_PORTS)),
        }
    }

    /// A port status change event named `port`. False if there is none such.
    pub(crate) fn changed(&mut self, port: u8) -> bool {
        let index = usize::from(port).wrapping_sub(1);
        if index >= self.count {
            return false;
        }
        self.ports[index].dirty = true;
        true
    }

    pub(crate) fn status(&self, hw: &mut impl Hw, caps: &Caps, port: u8) -> Option<PortStatus> {
        let usb = caps.protocol(port)?.usb;
        let raw = hw.read32(caps.portsc(port));
        Some(PortStatus {
            raw,
            connected: raw & PORT_CCS != 0,
            enabled: raw & PORT_PED != 0,
            powered: raw & PORT_PP != 0,
            usb,
        })
    }

    pub(crate) fn next_deadline(&self) -> Option<u64> {
        self.ports[..self.count]
            .iter()
            // 0: now.
            .filter_map(|port| if port.dirty { Some(0) } else { port.deadline() })
            .min()
    }

    /// Disables a USB 2 port, so that its device no longer answers: writing 1
    /// to `PED` does that (4.19.1.1). A disconnect is still seen. A USB 3 port
    /// is left alone: disabled, it would see none.
    pub(crate) fn disable(&mut self, hw: &mut impl Hw, caps: &Caps, number: u8) {
        if caps.protocol(number).is_none_or(|p| p.usb != Usb::Two) {
            return;
        }
        let at = caps.portsc(number);
        let value = hw.read32(at);
        if value != u32::MAX && value & PORT_PED != 0 {
            hw.write32(at, value & PORT_KEEP | PORT_PED);
            self.ports[usize::from(number) - 1].phase = Phase::Failed;
        }
    }

    pub(crate) fn reset(&mut self, hw: &mut impl Hw, caps: &Caps, number: u8) -> bool {
        let Some(protocol) = caps.protocol(number) else {
            return false;
        };
        let port = &mut self.ports[usize::from(number) - 1];
        if port.bad != 0 {
            // One that was given up gets a fresh look at the next poll.
            port.dirty |= port.bad >= BAD_LOOKS;
            return false;
        }
        let at = caps.portsc(number);
        let value = hw.read32(at);
        if value == u32::MAX {
            return false;
        }
        let deadline = hw.now().saturating_add(RESET_NS);
        if protocol.usb == Usb::Three && in_error(value) {
            // Only a warm reset leaves it (4.19.5.1).
            if matches!(port.phase, Phase::Recovering(..)) {
                return false;
            }
            warm_reset(hw, at, value);
            port.phase = Phase::Recovering(deadline, 1);
            port.kept = port.announced;
            // A device that was announced is said to be gone at the next poll.
            port.dirty = true;
            return true;
        }
        if !matches!(port.phase, Phase::Waiting | Phase::Enabled | Phase::Failed)
            || !port.announced
            || value & PORT_CCS == 0
        {
            return false;
        }
        // Old "reset done" bits are cleared with the same write, so that the
        // ones seen later are this reset's.
        let old = if protocol.usb == Usb::Three {
            PORT_PRC | PORT_WRC
        } else {
            PORT_PRC
        };
        hw.write32(at, value & PORT_KEEP | PORT_PR | old);
        port.phase = Phase::Resetting(deadline);
        true
    }

    pub(crate) fn service(
        &mut self,
        hw: &mut impl Hw,
        caps: &Caps,
        sink: &mut impl FnMut(PortEvent),
    ) {
        for (number, port) in (1..=caps.max_ports).zip(self.ports.iter_mut()) {
            let Some(protocol) = caps.protocol(number) else {
                port.dirty = false;
                continue;
            };
            let due = port.deadline().is_some_and(|at| hw.now() >= at);
            if port.dirty || due {
                look(hw, caps, protocol, number, port, sink);
            }
        }
    }
}

/// Reads the port and acknowledges its changes. No further event comes while
/// one change bit stays set (4.19.2), so it reads again until none is.
fn acknowledge(hw: &mut impl Hw, at: usize) -> (u32, u32, bool) {
    let mut seen = 0;
    let mut value = hw.read32(at);
    for _ in 0..CLEAR_ROUNDS {
        if value == u32::MAX || value & PORT_CHANGES == 0 {
            return (value, seen, false);
        }
        seen |= value & PORT_CHANGES;
        hw.write32(at, value & (PORT_KEEP | PORT_CHANGES));
        value = hw.read32(at);
    }
    (value, seen | value & PORT_CHANGES, true)
}

/// The device that was announced is gone.
fn leave(number: u8, port: &mut Port, sink: &mut impl FnMut(PortEvent)) {
    if port.announced {
        sink(PortEvent::Disconnected { port: number });
    }
    port.announced = false;
    port.phase = Phase::Empty;
}

fn fail(number: u8, port: &mut Port, fault: PortFault, sink: &mut impl FnMut(PortEvent)) {
    port.phase = Phase::Failed;
    // A port given up keeps no connection for later: what comes back is new.
    port.kept = false;
    sink(PortEvent::Failed {
        port: number,
        fault,
    });
}

/// A USB 3 port that only a warm reset brings back: its link is in Error or
/// Compliance, or a device was attached while it was off (`xHCI` figure 4-27,
/// 4.19.8). It reads "not connected".
fn in_error(value: u32) -> bool {
    let link = value >> PORT_PLS_SHIFT & 15;
    value & (PORT_PP | PORT_PR | PORT_OCA | PORT_CCS) == PORT_PP
        && (matches!(link, PLS_INACTIVE | PLS_COMPLIANCE) || value & PORT_CAS != 0)
}

fn warm_reset(hw: &mut impl Hw, at: usize, value: u32) {
    hw.write32(at, value & PORT_KEEP | PORT_WPR | PORT_PRC | PORT_WRC);
}

fn enabled_event(protocol: &Protocol, number: u8, value: u32) -> PortEvent {
    let speed_id = (value >> PORT_SPEED_SHIFT & 15) as u8;
    let speed = Speed::of(protocol, speed_id);
    PortEvent::Enabled {
        port: number,
        speed,
        speed_id,
    }
}

/// Says that there is a device, and what follows from the port's state.
fn announce(
    protocol: &Protocol,
    number: u8,
    value: u32,
    now: u64,
    port: &mut Port,
    sink: &mut impl FnMut(PortEvent),
) {
    port.announced = true;
    sink(PortEvent::Connected {
        port: number,
        usb: protocol.usb,
        again: core::mem::take(&mut port.kept),
    });
    match protocol.usb {
        Usb::Two => port.phase = Phase::Waiting,
        Usb::Three if value & PORT_PED != 0 => {
            port.phase = Phase::Enabled;
            sink(enabled_event(protocol, number, value));
        }
        Usb::Three => port.phase = Phase::Training(now.saturating_add(RESET_NS)),
    }
}

fn look(
    hw: &mut impl Hw,
    caps: &Caps,
    protocol: &Protocol,
    number: u8,
    port: &mut Port,
    sink: &mut impl FnMut(PortEvent),
) {
    let at = caps.portsc(number);
    let (value, changes, again) = acknowledge(hw, at);
    port.dirty = false;
    let now = hw.now();
    // Nothing is made of a register that reads all ones (if the controller is
    // gone, the status register says so) or of one whose changes do not end.
    if value == u32::MAX || again {
        port.seen |= changes;
        if port.bad < BAD_LOOKS {
            port.bad += 1;
            port.retry_at = now.saturating_add(RETRY_NS);
            if port.bad == BAD_LOOKS {
                leave(number, port, sink);
                fail(number, port, PortFault::Stuck, sink);
                port.retry_at = now.saturating_add(STUCK_NS);
            }
        } else {
            port.retry_at = now.saturating_add(STUCK_NS);
        }
        return;
    }
    // A port that was given up and reads cleanly again starts anew.
    if port.bad == BAD_LOOKS {
        port.phase = Phase::Empty;
    }
    let changes = changes | core::mem::take(&mut port.seen);
    port.bad = 0;
    if value & PORT_OCA != 0 {
        if port.phase != Phase::Failed {
            fail(number, port, PortFault::OverCurrent, sink);
        }
        return;
    }
    let connected = value & PORT_CCS != 0;
    let enabled = value & PORT_PED != 0;
    let error = protocol.usb == Usb::Three && in_error(value);
    // The connect status moves during a warm reset: no other device.
    if let Phase::Recovering(until, tries) = port.phase {
        if port.announced {
            sink(PortEvent::Disconnected { port: number });
            port.announced = false;
        }
        let ended = value & PORT_PR == 0 && changes & (PORT_PRC | PORT_WRC) != 0;
        if !ended && now < until {
            return;
        }
        if connected && value & PORT_PR == 0 {
            announce(protocol, number, value, now, port, sink);
        } else if !error && value & PORT_PR == 0 {
            // Nothing is there, and nothing is wrong: what is connected
            // later is another device.
            port.phase = Phase::Empty;
            port.kept = false;
        } else if tries < WARM_TRIES {
            warm_reset(hw, at, value);
            port.phase = Phase::Recovering(now.saturating_add(RESET_NS), tries + 1);
        } else {
            fail(number, port, PortFault::NotEnabled, sink);
        }
        return;
    }
    if error {
        // A port that has been given up stays so while its link is in error,
        // until something else is attached.
        if port.phase != Phase::Failed || port.announced || changes & PORT_CSC != 0 {
            let announced = port.announced;
            leave(number, port, sink);
            port.kept = announced;
            warm_reset(hw, at, value);
            port.phase = Phase::Recovering(now.saturating_add(RESET_NS), 1);
        }
        return;
    }
    // Nothing there and nothing wrong: what is connected later is another
    // device, whatever a warm reset had kept.
    if !connected {
        port.kept = false;
    }
    // Left, or left and came back between two looks: another device.
    if (!connected || changes & PORT_CSC != 0)
        && !matches!(port.phase, Phase::Empty | Phase::Powering(_))
    {
        leave(number, port, sink);
    }
    match port.phase {
        Phase::Empty | Phase::Powering(_) => {
            if matches!(port.phase, Phase::Powering(until) if now < until) {
                return;
            }
            // Also without power switches: an over-current takes the bit
            // (4.19.4), and writing it then does no harm.
            if value & PORT_PP == 0 && port.phase == Phase::Empty {
                hw.write32(at, value & PORT_KEEP | PORT_PP);
                port.phase = Phase::Powering(now.saturating_add(POWER_NS));
            } else if connected {
                port.phase = Phase::Settling(now.saturating_add(SETTLE_NS));
            } else {
                port.phase = Phase::Empty;
            }
        }
        Phase::Settling(until) if now >= until => {
            announce(protocol, number, value, now, port, sink);
        }
        Phase::Resetting(until) => {
            // Only a "reset done" seen since the write counts: a port may
            // still read as before for a moment (5.4.8, `PED`).
            let ended = value & PORT_PR == 0 && changes & (PORT_PRC | PORT_WRC) != 0;
            if ended && enabled {
                port.phase = Phase::Enabled;
                sink(enabled_event(protocol, number, value));
            } else if ended {
                fail(number, port, PortFault::ResetFailed, sink);
            } else if now >= until {
                fail(number, port, PortFault::ResetTimeout, sink);
            }
        }
        Phase::Training(until) => {
            if enabled {
                port.phase = Phase::Enabled;
                sink(enabled_event(protocol, number, value));
            } else if now >= until {
                fail(number, port, PortFault::NotEnabled, sink);
            }
        }
        Phase::Enabled if !enabled => fail(number, port, PortFault::Disabled, sink),
        _ => {}
    }
}
