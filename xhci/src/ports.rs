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
    /// The speed number of `PORTSC` under `protocol`: by the capability's own
    /// table, or the default one if it has none (`xHCI` 7.2.1, 7.2.2.1.1).
    fn of(protocol: &Protocol, id: u8) -> Speed {
        if id == 0 {
            return Speed::Unknown;
        }
        let table = &protocol.psi[..usize::from(protocol.psi_count)];
        if table.is_empty() {
            return match (protocol.usb, id) {
                (Usb::Two, 1) => Speed::Full,
                (Usb::Two, 2) => Speed::Low,
                (Usb::Two, 3) => Speed::High,
                (Usb::Three, 4) => Speed::Super,
                (Usb::Three, 5..=7) => Speed::SuperPlus,
                _ => Speed::Unknown,
            };
        }
        let Some(entry) = table.iter().find(|&&entry| entry & 15 == u32::from(id)) else {
            return Speed::Unknown;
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
    /// A USB 3 port did not enable itself, also not after a warm reset.
    NotEnabled,
    /// The port was disabled by the controller.
    Disabled,
    /// Over-current.
    OverCurrent,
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
    /// A USB 3 port that is not enabled yet; `true` after a warm reset.
    Training(u64, bool),
    Enabled,
    Failed,
}

impl Phase {
    fn deadline(self) -> Option<u64> {
        match self {
            Phase::Powering(at)
            | Phase::Settling(at)
            | Phase::Resetting(at)
            | Phase::Training(at, _) => Some(at),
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
}

#[derive(Debug)]
pub(crate) struct Ports {
    /// Port n at n - 1.
    ports: [Port; 255],
    count: usize,
}

impl Ports {
    pub(crate) fn new(caps: &Caps) -> Self {
        let mut ports = [Port {
            phase: Phase::Empty,
            dirty: false,
            announced: false,
        }; 255];
        // Devices that were there before give no event on every controller.
        for (number, port) in (1..=caps.max_ports).zip(ports.iter_mut()) {
            port.dirty = caps.protocol(number).is_some();
        }
        Ports {
            ports,
            count: usize::from(caps.max_ports),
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
            .filter_map(|port| {
                if port.dirty {
                    Some(0)
                } else {
                    port.phase.deadline()
                }
            })
            .min()
    }

    pub(crate) fn reset(&mut self, hw: &mut impl Hw, caps: &Caps, number: u8) -> bool {
        if caps.protocol(number).is_none() {
            return false;
        }
        let port = &mut self.ports[usize::from(number) - 1];
        if !matches!(port.phase, Phase::Waiting | Phase::Enabled | Phase::Failed) || !port.announced
        {
            return false;
        }
        let at = caps.portsc(number);
        let value = hw.read32(at);
        if value == u32::MAX || value & PORT_CCS == 0 {
            return false;
        }
        hw.write32(at, value & PORT_KEEP | PORT_PR);
        port.phase = Phase::Resetting(hw.now().saturating_add(RESET_NS));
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
            let due = port.phase.deadline().is_some_and(|at| hw.now() >= at);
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
    sink(PortEvent::Failed {
        port: number,
        fault,
    });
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
    port.dirty = again;
    // The controller is gone: the status register will say so.
    if value == u32::MAX {
        port.dirty = false;
        return;
    }
    let now = hw.now();
    if value & PORT_OCA != 0 {
        if port.phase != Phase::Failed {
            fail(number, port, PortFault::OverCurrent, sink);
        }
        return;
    }
    let connected = value & PORT_CCS != 0;
    // Left, or left and came back between two looks: another device.
    if !connected || changes & PORT_CSC != 0 {
        if !matches!(port.phase, Phase::Empty | Phase::Powering(_)) {
            leave(number, port, sink);
        }
    }
    let enabled = value & PORT_PED != 0;
    let enabled_event = |sink: &mut dyn FnMut(PortEvent)| {
        let speed_id = (value >> PORT_SPEED_SHIFT & 15) as u8;
        let speed = Speed::of(protocol, speed_id);
        sink(PortEvent::Enabled {
            port: number,
            speed,
            speed_id,
        });
    };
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
            port.announced = true;
            sink(PortEvent::Connected {
                port: number,
                usb: protocol.usb,
            });
            match protocol.usb {
                Usb::Two => port.phase = Phase::Waiting,
                Usb::Three if enabled => {
                    port.phase = Phase::Enabled;
                    enabled_event(sink);
                }
                Usb::Three => port.phase = Phase::Training(now.saturating_add(RESET_NS), false),
            }
        }
        Phase::Resetting(until) => {
            if value & PORT_PR == 0 && enabled {
                port.phase = Phase::Enabled;
                enabled_event(sink);
            } else if value & PORT_PR == 0 && changes & PORT_PRC != 0 {
                fail(number, port, PortFault::ResetFailed, sink);
            } else if now >= until {
                fail(number, port, PortFault::ResetTimeout, sink);
            }
        }
        Phase::Training(until, warm) => {
            let link = value >> PORT_PLS_SHIFT & 15;
            if enabled {
                port.phase = Phase::Enabled;
                enabled_event(sink);
            } else if now >= until && !warm && matches!(link, PLS_INACTIVE | PLS_COMPLIANCE) {
                hw.write32(at, value & PORT_KEEP | PORT_WPR);
                port.phase = Phase::Training(now.saturating_add(RESET_NS), true);
            } else if now >= until {
                fail(number, port, PortFault::NotEnabled, sink);
            }
        }
        Phase::Enabled if !enabled => fail(number, port, PortFault::Disabled, sink),
        _ => {}
    }
}
