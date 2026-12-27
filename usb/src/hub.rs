//! What a hub says, and what is said to it (`USB2` chapter 11, `USB3` chapter
//! 10): its class descriptor, the four bytes of a port's or the hub's status,
//! the bitmap of its interrupt endpoint and the class requests. Pure.
//!
//! A hub is as hostile as any device. A number of ports is used up to
//! [`PORTS_MAX`], what a route string can name; the descriptor's two masks
//! (removable devices, the old port power mask) are never read, so a
//! descriptor that is too short for them, as QEMU's is, serves as well.

use crate::request::{Setup, standard, to};

/// Ports of a hub that are used, at most: a route string has four bits a hub
/// (`USB3` 8.9).
pub const PORTS_MAX: u8 = 15;

/// Bytes to ask of the hub descriptor. Enough for every field that is read,
/// whatever the number of ports.
pub const DESCRIPTOR_BYTES: u16 = 12;

/// The hub class descriptor's types.
mod descriptor_type {
    pub const HUB: u8 = 0x29;
    pub const SUPER_SPEED_HUB: u8 = 0x2a;
}

/// Feature selectors (`USB2` table 11-17, `USB3` table 10-9).
pub mod feature {
    /// Of the hub: local power changed.
    pub const C_HUB_LOCAL_POWER: u16 = 0;
    /// Of the hub: over-current changed.
    pub const C_HUB_OVER_CURRENT: u16 = 1;
    /// Of a port.
    pub const PORT_ENABLE: u16 = 1;
    /// Of a port.
    pub const PORT_RESET: u16 = 4;
    /// Of a port.
    pub const PORT_POWER: u16 = 8;
    /// Changes of a port.
    pub const C_PORT_CONNECTION: u16 = 16;
    /// USB 2 only: the port was disabled by an error.
    pub const C_PORT_ENABLE: u16 = 17;
    /// USB 2 only.
    pub const C_PORT_SUSPEND: u16 = 18;
    /// Over-current.
    pub const C_PORT_OVER_CURRENT: u16 = 19;
    /// A reset has ended.
    pub const C_PORT_RESET: u16 = 20;
    /// USB 3 only.
    pub const C_PORT_LINK_STATE: u16 = 25;
    /// USB 3 only: a warm reset.
    pub const BH_PORT_RESET: u16 = 28;
    /// USB 3 only.
    pub const C_PORT_CONFIG_ERROR: u16 = 26;
    /// USB 3 only: a warm reset has ended.
    pub const C_BH_PORT_RESET: u16 = 29;
}

/// What is read of the hub descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hub {
    /// Ports used: 1 to [`PORTS_MAX`].
    pub ports: u8,
    /// Ports the hub says it has.
    pub said: u8,
    /// Milliseconds from power on a port until it is good (`bPwrOn2PwrGood`,
    /// at most 510).
    pub power_good_ms: u16,
    /// The TT think time code of a high-speed hub, 0 to 3, for the slot
    /// context.
    pub think_time: u8,
}

impl Hub {
    /// From `GET_DESCRIPTOR` of the hub class. `None`: not a hub descriptor,
    /// cut short, or a hub with no port.
    pub fn parse(bytes: &[u8], super_speed: bool) -> Option<Hub> {
        let wanted = if super_speed {
            descriptor_type::SUPER_SPEED_HUB
        } else {
            descriptor_type::HUB
        };
        let &[length, kind, ports, low, _, good, ..] = bytes else {
            return None;
        };
        // Seven bytes are the fixed part of either kind.
        if length < 7 || bytes.len() < 7 || kind != wanted || ports == 0 {
            return None;
        }
        Some(Hub {
            ports: ports.min(PORTS_MAX),
            said: ports,
            power_good_ms: u16::from(good) * 2,
            think_time: if super_speed { 0 } else { low >> 5 & 3 },
        })
    }
}

/// The speed a USB 2 port says its device has, after a reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortSpeed {
    /// 1.5 Mbit/s.
    Low,
    /// 12 Mbit/s.
    Full,
    /// 480 Mbit/s.
    High,
    /// A USB 3 hub's port.
    Super,
}

/// `wPortStatus` and `wPortChange`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    status: u16,
    change: u16,
    super_speed: bool,
}

impl PortStatus {
    /// From the four bytes of `GET_STATUS`; `None` if fewer.
    pub fn parse(bytes: &[u8], super_speed: bool) -> Option<PortStatus> {
        let &[a, b, c, d, ..] = bytes else {
            return None;
        };
        Some(PortStatus {
            status: u16::from_le_bytes([a, b]),
            change: u16::from_le_bytes([c, d]),
            super_speed,
        })
    }

    /// A device is there.
    pub fn connected(self) -> bool {
        self.status & 1 != 0
    }

    /// The port passes traffic.
    pub fn enabled(self) -> bool {
        self.status & 1 << 1 != 0
    }

    /// Too much current now.
    pub fn over_current(self) -> bool {
        self.status & 1 << 3 != 0
    }

    /// The link of a USB 3 port is SS.Inactive (bits 5 to 8, `USB3` 10.16.2.6).
    pub fn inactive(self) -> bool {
        self.super_speed && self.status >> 5 & 0xf == 6
    }

    /// Being reset now.
    pub fn resetting(self) -> bool {
        self.status & 1 << 4 != 0
    }

    /// The speed of an enabled port.
    pub fn speed(self) -> PortSpeed {
        if self.super_speed {
            PortSpeed::Super
        } else if self.status & 1 << 9 != 0 {
            PortSpeed::Low
        } else if self.status & 1 << 10 != 0 {
            PortSpeed::High
        } else {
            PortSpeed::Full
        }
    }

    /// Something was connected or disconnected since the change was cleared.
    pub fn connection_changed(self) -> bool {
        self.change & 1 != 0
    }

    /// An error disabled the port (USB 2).
    pub fn enable_changed(self) -> bool {
        !self.super_speed && self.change & 1 << 1 != 0
    }

    /// Over-current came or went.
    pub fn over_current_changed(self) -> bool {
        self.change & 1 << 3 != 0
    }

    /// A reset has ended.
    pub fn reset_done(self) -> bool {
        self.change & (1 << 4 | if self.super_speed { 1 << 5 } else { 0 }) != 0
    }

    /// The features to clear for the changes that are set, one each.
    pub fn changes(self) -> impl Iterator<Item = u16> {
        let table: &[(u16, u16)] = if self.super_speed {
            &[
                (0, feature::C_PORT_CONNECTION),
                (3, feature::C_PORT_OVER_CURRENT),
                (4, feature::C_PORT_RESET),
                (5, feature::C_BH_PORT_RESET),
                (6, feature::C_PORT_LINK_STATE),
                (7, feature::C_PORT_CONFIG_ERROR),
            ]
        } else {
            &[
                (0, feature::C_PORT_CONNECTION),
                (1, feature::C_PORT_ENABLE),
                (2, feature::C_PORT_SUSPEND),
                (3, feature::C_PORT_OVER_CURRENT),
                (4, feature::C_PORT_RESET),
            ]
        };
        table
            .iter()
            .filter(move |&&(bit, _)| self.change & 1 << bit != 0)
            .map(|&(_, feature)| feature)
    }
}

/// The hub's own status: `(local power changed, over-current now, over-current
/// changed)`. `None` if fewer than four bytes.
pub fn hub_status(bytes: &[u8]) -> Option<(bool, bool, bool)> {
    let &[status, _, change, ..] = bytes else {
        return None;
    };
    (bytes.len() >= 4).then_some((change & 1 != 0, status & 2 != 0, change & 2 != 0))
}

/// The bits of the interrupt endpoint's report that name the hub (bit 0) and
/// its ports 1 to `ports`; bytes the hub did not send are 0 and others are not
/// looked at.
pub fn changed(report: &[u8], ports: u8) -> u16 {
    let low = report.first().copied().unwrap_or(0);
    let high = report.get(1).copied().unwrap_or(0);
    let mask = ((1u32 << (ports.min(PORTS_MAX) + 1)) - 1) as u16;
    u16::from_le_bytes([low, high]) & mask
}

/// `GET_DESCRIPTOR` of the hub.
pub const fn get_descriptor(super_speed: bool) -> Setup {
    let kind = if super_speed {
        descriptor_type::SUPER_SPEED_HUB
    } else {
        descriptor_type::HUB
    };
    Setup {
        request_type: to::CLASS | to::IN,
        request: standard::GET_DESCRIPTOR,
        value: (kind as u16) << 8,
        index: 0,
        length: DESCRIPTOR_BYTES,
    }
}

/// `GET_STATUS` of port `port`, or of the hub for 0.
pub const fn get_status(port: u8) -> Setup {
    let to = if port == 0 {
        to::CLASS
    } else {
        to::CLASS_OTHER
    };
    Setup {
        request_type: to | to::IN,
        request: standard::GET_STATUS,
        value: 0,
        index: port as u16,
        length: 4,
    }
}

const fn feature_request(request: u8, port: u8, feature: u16) -> Setup {
    Setup {
        request_type: if port == 0 {
            to::CLASS
        } else {
            to::CLASS_OTHER
        },
        request,
        value: feature,
        index: port as u16,
        length: 0,
    }
}

/// `SET_FEATURE` of a port.
pub const fn set_port_feature(port: u8, feature: u16) -> Setup {
    feature_request(standard::SET_FEATURE, port, feature)
}

/// `CLEAR_FEATURE` of a port, or of the hub for port 0.
pub const fn clear_feature(port: u8, feature: u16) -> Setup {
    feature_request(standard::CLEAR_FEATURE, port, feature)
}

/// What names a transaction translator's buffer in `CLEAR_TT_BUFFER`'s
/// `wValue` (`USB2` 11.24.2.3): the endpoint of the device at `address` whose
/// transaction did not finish. A control endpoint has both directions, each to
/// be cleared; `is_in` is the direction named.
pub const fn tt_buffer(address: u8, endpoint: u8, control: bool, is_in: bool) -> u16 {
    let kind = if control { 0 } else { 2 };
    (endpoint & 15) as u16 | ((address & 0x7f) as u16) << 4 | kind << 11 | (is_in as u16) << 15
}

/// The bit of [`tt_buffer`] that says IN.
pub const TT_IN: u16 = 1 << 15;

/// `CLEAR_TT_BUFFER` of a hub's translator `port`: 1 for a hub with one
/// translator for all its ports.
pub const fn clear_tt_buffer(value: u16, port: u8) -> Setup {
    Setup {
        request_type: to::CLASS_OTHER,
        request: 8,
        value,
        index: port as u16,
        length: 0,
    }
}

/// `SET_HUB_DEPTH` of a USB 3 hub: the number of hubs above it (`USB3`
/// 10.16.2.11).
pub const fn set_depth(depth: u8) -> Setup {
    Setup {
        request_type: to::CLASS,
        request: 12,
        value: depth as u16,
        index: 0,
        length: 0,
    }
}
