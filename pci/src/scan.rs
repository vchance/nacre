//! Walking the hierarchy. It reads only: bus numbers are taken as firmware
//! left them, and none are assigned.
//!
//! A bridge is followed only to a bus numbered above its own and inside the
//! range of the bridge above, and each bus is scanned once. So buses can be
//! taken in ascending order, with no recursion and no loop whatever the
//! registers say: at most 256 buses of 256 functions.

use crate::{Address, ConfigRead, Ecam, PortType, capabilities, express, reg};

/// What a function's header says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    /// Type 0.
    Endpoint {
        subsystem_vendor: u16,
        subsystem: u16,
    },
    /// Type 1, a PCI-to-PCI bridge, which a PCIe port is.
    Bridge { secondary: u8, subordinate: u8 },
    /// Any other layout; type 2 is CardBus. Nothing past the common header
    /// is read.
    Other(u8),
}

/// Whether what is behind a function was looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Below {
    /// Not a bridge.
    Nothing,
    /// The secondary bus is scanned.
    Scanned,
    /// Firmware gave the bridge no bus number. Whatever is behind it is
    /// unreachable until someone does.
    Unnumbered,
    /// Its bus numbers go backwards, leave the range above, or name a bus
    /// another bridge has. Whatever is behind it is not listed, so the bridge
    /// itself must not be let to forward DMA.
    Refused,
}

/// A function found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    pub address: Address,
    pub vendor: u16,
    pub device: u16,
    /// Base class, subclass and programming interface, high byte first.
    pub class: u32,
    pub revision: u8,
    pub header: Header,
    /// The bridge it was found behind. `None` on a root bus.
    pub parent: Option<Address>,
    pub below: Below,
}

impl Function {
    /// Reads the function at `at`, if there is one. `parent` and `below` are
    /// left for the walk to fill in.
    fn read(config: &impl ConfigRead, at: Address) -> Option<(Function, bool)> {
        let id = config.read(at, reg::ID);
        let vendor = id as u16;
        // 0xffff: nothing there. 0: invalid. 1: a function not ready yet
        // answering "retry"; a caller that has just reset one should wait
        // and scan again.
        if matches!(vendor, 0 | 1 | 0xffff) {
            return None;
        }
        let class = config.read(at, reg::CLASS);
        let kind = (config.read(at, reg::HEADER) >> 16) as u8;
        let header = match kind & 0x7f {
            0 => {
                let ids = config.read(at, reg::SUBSYSTEM);
                Header::Endpoint {
                    subsystem_vendor: ids as u16,
                    subsystem: (ids >> 16) as u16,
                }
            }
            1 => {
                let buses = config.read(at, reg::BUSES);
                Header::Bridge {
                    secondary: (buses >> 8) as u8,
                    subordinate: (buses >> 16) as u8,
                }
            }
            other => Header::Other(other),
        };
        let function = Function {
            address: at,
            vendor,
            device: (id >> 16) as u16,
            class: class >> 8,
            revision: class as u8,
            header,
            parent: None,
            below: Below::Nothing,
        };
        Some((function, kind & 0x80 != 0))
    }
}

#[derive(Clone, Copy)]
struct Bus {
    /// The highest bus number that may be behind a bridge on this one.
    limit: u8,
    parent: Option<Address>,
    /// Below a PCIe root or downstream port there is only device 0; others
    /// may alias it.
    one_device: bool,
}

/// Calls `visit` with every function reachable from the window's first bus, a
/// bridge always before what is behind it.
///
/// With ARI forwarding turned on in a port, functions above 7 of the device
/// behind it would be missed; this does not look for them. Nor does it look
/// for functions 1 to 7 of a device whose function 0 is absent or does not
/// say that it has others: that a function is listed alone does not show that
/// it is (`iommu::rule::siblings` asks).
pub fn enumerate(config: &impl ConfigRead, ecam: &Ecam, visit: impl FnMut(Function)) {
    walk(config, ecam, false, visit);
}

/// As [`enumerate`], but also scans every bus of the window that no bridge
/// leads to, as further root buses. A machine can have several (ACPI says
/// which only in AML, which is not read here), and a kernel that means to
/// stop all DMA must not miss one.
pub fn enumerate_every_bus(config: &impl ConfigRead, ecam: &Ecam, visit: impl FnMut(Function)) {
    walk(config, ecam, true, visit);
}

fn walk(config: &impl ConfigRead, ecam: &Ecam, every: bool, mut visit: impl FnMut(Function)) {
    let mut buses: [Option<Bus>; 256] = [None; 256];
    let root = Bus {
        limit: ecam.last_bus(),
        parent: None,
        one_device: false,
    };
    buses[usize::from(ecam.first_bus())] = Some(root);
    for number in ecam.first_bus()..=ecam.last_bus() {
        let Some(bus) = buses[usize::from(number)].or(every.then_some(root)) else {
            continue;
        };
        let devices = if bus.one_device { 1 } else { 32 };
        for device in 0..devices {
            let mut functions = 1;
            let mut function = 0;
            while function < functions {
                let at = Address::new(ecam.segment(), number, device, function);
                function += 1;
                let Some((mut found, multi)) = at.and_then(|at| Function::read(config, at)) else {
                    continue;
                };
                // Only function 0 says whether there are others, and it may
                // not say so (`enumerate`).
                if function == 1 && multi {
                    functions = 8;
                }
                found.parent = bus.parent;
                if let Header::Bridge {
                    secondary,
                    subordinate,
                } = found.header
                {
                    found.below = if secondary == 0 {
                        Below::Unnumbered
                    } else if secondary <= number
                        || secondary > bus.limit
                        || subordinate < secondary
                        || buses[usize::from(secondary)].is_some()
                    {
                        Below::Refused
                    } else {
                        let port = capabilities(config, &found)
                            .find_map(|cap| express(config, &found, cap))
                            .map(|express| express.port);
                        buses[usize::from(secondary)] = Some(Bus {
                            limit: subordinate.min(bus.limit),
                            parent: Some(found.address),
                            one_device: matches!(
                                port,
                                Some(PortType::RootPort | PortType::Downstream)
                            ),
                        });
                        Below::Scanned
                    };
                }
                visit(found);
            }
        }
    }
}
