//! What the controller says of itself, read once and checked against the BAR
//! before any of it is used.

use crate::regs::*;
use crate::{Hw, MAX_PORTS};

/// Extended capabilities walked at most.
const MAX_CAPABILITIES: usize = 64;
/// Supported Protocol capabilities kept. Controllers have two to four.
const MAX_PROTOCOLS: usize = 8;

/// Which of the two buses a root port is. A USB 3 connector is one of each
/// (`xHCI` 4.19.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usb {
    /// Low, full and high speed: the driver resets the port to enable it.
    Two,
    /// SuperSpeed and up: the port enables itself.
    Three,
}

/// One Supported Protocol capability (`xHCI` 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Protocol {
    /// The bus.
    pub usb: Usb,
    /// Its first port, counted from 1.
    pub first: u8,
    /// How many ports.
    pub count: u8,
    /// What Enable Slot wants for a device on these ports.
    pub slot_type: u8,
    /// The speed descriptions, of which the first `psi_count` count (7.2.1).
    pub(crate) psi: [u32; 15],
    pub(crate) psi_count: u8,
}

impl Protocol {
    const NONE: Protocol = Protocol {
        usb: Usb::Two,
        first: 0,
        count: 0,
        slot_type: 0,
        psi: [0; 15],
        psi_count: 0,
    };

    fn has(&self, port: u8) -> bool {
        port >= self.first && u32::from(port) < u32::from(self.first) + u32::from(self.count)
    }
}

/// Where the registers are and what the controller can do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub(crate) operational: usize,
    pub(crate) runtime: usize,
    pub(crate) doorbells: usize,
    pub(crate) legacy: Option<usize>,
    protocols: [Protocol; MAX_PROTOCOLS],
    protocol_count: usize,
    /// The revision of the specification it says it follows, in BCD: `0x0120`
    /// is 1.2.
    pub hci_version: u16,
    /// Device slots the controller has, 1 at least.
    pub max_slots: u8,
    /// The highest port number, 1 at least.
    pub max_ports: u8,
    /// Scratchpad pages it wants, at most 1 023.
    pub scratchpads: u16,
    /// The size of a context: 32 or 64 bytes.
    pub context_bytes: u8,
    /// It takes 64-bit addresses.
    pub addresses_64: bool,
    /// Its ports have power switches.
    pub port_power: bool,
}

impl Caps {
    /// The protocol of port `port`. Where two claim it, the first one
    /// (`xHCI` 7.2 forbids that). `None`: the port is not to be touched, and
    /// so is every port past [`MAX_PORTS`].
    pub fn protocol(&self, port: u8) -> Option<&Protocol> {
        if port == 0 || port > self.max_ports || port > MAX_PORTS {
            return None;
        }
        self.protocols[..self.protocol_count]
            .iter()
            .find(|protocol| protocol.has(port))
    }

    /// Where in the registers the firmware hand-off capability is, to report.
    pub fn legacy_offset(&self) -> Option<usize> {
        self.legacy
    }

    /// Whether the firmware hand-off capability is there.
    pub fn has_legacy_support(&self) -> bool {
        self.legacy.is_some()
    }

    pub(crate) fn portsc(&self, port: u8) -> usize {
        self.operational + PORTSC + (usize::from(port) - 1) * PORT_BYTES
    }
}

/// Why the driver refuses a controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// A register reads all ones.
    Gone,
    /// `CAPLENGTH` is under 32 or not a multiple of 4.
    Length,
    /// Something the registers point to does not lie in the BAR.
    OutOfBar,
    /// No device slots or no ports.
    Empty,
    /// No Supported Protocol capability names a port.
    NoProtocol,
}

/// Whether `length` bytes at `offset` lie in a BAR of `bar` bytes.
fn inside(offset: usize, length: usize, bar: usize) -> bool {
    offset.checked_add(length).is_some_and(|end| end <= bar)
}

/// Reads the capability registers and lists of a BAR of `bar` bytes. Writes
/// nothing.
pub fn probe(hw: &mut impl Hw, bar: usize) -> Result<Caps, Refuse> {
    if bar < CAPABILITY_BYTES {
        return Err(Refuse::OutOfBar);
    }
    let first = hw.read32(CAPLENGTH);
    if first == u32::MAX {
        return Err(Refuse::Gone);
    }
    let operational = (first & 0xff) as usize;
    if operational < CAPABILITY_BYTES || !operational.is_multiple_of(4) {
        return Err(Refuse::Length);
    }
    let structural = hw.read32(HCSPARAMS1);
    let second = hw.read32(HCSPARAMS2);
    let capability = hw.read32(HCCPARAMS1);
    let doorbells = hw.read32(DBOFF) & !3;
    let runtime = hw.read32(RTSOFF) & !31;
    if structural == u32::MAX || capability == u32::MAX {
        return Err(Refuse::Gone);
    }
    let max_slots = structural as u8;
    let max_ports = (structural >> 24) as u8;
    if max_slots == 0 || max_ports == 0 {
        return Err(Refuse::Empty);
    }
    let doorbells = doorbells as usize;
    let runtime = runtime as usize;
    let ports = PORTSC + usize::from(max_ports) * PORT_BYTES;
    if !inside(operational, ports, bar)
        || !inside(doorbells, (usize::from(max_slots) + 1) * 4, bar)
        || !inside(runtime, RUNTIME_BYTES, bar)
        // None of them may lie over the capability registers.
        || doorbells < CAPABILITY_BYTES
        || runtime < CAPABILITY_BYTES
    {
        return Err(Refuse::OutOfBar);
    }
    let mut caps = Caps {
        operational,
        runtime,
        doorbells,
        legacy: None,
        protocols: [Protocol::NONE; MAX_PROTOCOLS],
        protocol_count: 0,
        hci_version: (first >> 16) as u16,
        max_slots,
        max_ports,
        scratchpads: ((second >> 21 & 31) << 5 | second >> 27) as u16,
        context_bytes: if capability & HCC_CSZ != 0 { 64 } else { 32 },
        addresses_64: capability & HCC_AC64 != 0,
        port_power: capability & HCC_PPC != 0,
    };
    extended(hw, bar, (capability >> 16) as usize * 4, &mut caps)?;
    if !(1..=max_ports).any(|port| caps.protocol(port).is_some()) {
        return Err(Refuse::NoProtocol);
    }
    Ok(caps)
}

/// Walks the extended capabilities from `at` (`xHCI` 7). The next one is
/// always further on, so the walk ends.
fn extended(hw: &mut impl Hw, bar: usize, mut at: usize, caps: &mut Caps) -> Result<(), Refuse> {
    if at == 0 {
        return Ok(());
    }
    for _ in 0..MAX_CAPABILITIES {
        if at < CAPABILITY_BYTES || !inside(at, 4, bar) {
            return Err(Refuse::OutOfBar);
        }
        let header = hw.read32(at);
        if header == u32::MAX {
            return Err(Refuse::Gone);
        }
        match header & 0xff {
            CAP_LEGACY => {
                if !inside(at, 8, bar) {
                    return Err(Refuse::OutOfBar);
                }
                caps.legacy.get_or_insert(at);
            }
            CAP_PROTOCOL => protocol(hw, bar, at, header, caps)?,
            _ => {}
        }
        let next = (header >> 8 & 0xff) as usize * 4;
        if next == 0 {
            break;
        }
        at += next;
    }
    Ok(())
}

fn protocol(
    hw: &mut impl Hw,
    bar: usize,
    at: usize,
    header: u32,
    caps: &mut Caps,
) -> Result<(), Refuse> {
    if !inside(at, 16, bar) {
        return Err(Refuse::OutOfBar);
    }
    let name = hw.read32(at + 4);
    let ports = hw.read32(at + 8);
    let slot_type = hw.read32(at + 12) as u8 & 31;
    let usb = match header >> 24 {
        2 => Usb::Two,
        3 => Usb::Three,
        _ => return Ok(()),
    };
    let (first, count) = (ports as u8, (ports >> 8) as u8);
    // Ports beyond `MaxPorts` would be registers that are not there.
    let whole = first != 0
        && count != 0
        && u32::from(first) + u32::from(count) - 1 <= u32::from(caps.max_ports);
    if name != PROTOCOL_USB || !whole || caps.protocol_count == MAX_PROTOCOLS {
        return Ok(());
    }
    let psi_count = (ports >> 28) as u8;
    if !inside(at + 16, usize::from(psi_count) * 4, bar) {
        return Err(Refuse::OutOfBar);
    }
    let mut psi = [0; 15];
    for (k, word) in psi.iter_mut().take(usize::from(psi_count)).enumerate() {
        *word = hw.read32(at + 16 + 4 * k);
    }
    caps.protocols[caps.protocol_count] = Protocol {
        usb,
        first,
        count,
        slot_type,
        psi,
        psi_count,
    };
    caps.protocol_count += 1;
    Ok(())
}
