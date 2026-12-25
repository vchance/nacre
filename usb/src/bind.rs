//! What is bound to which class driver (`docs/design-usb.md` section 5.2).
//!
//! | Function | Bound |
//! |---|---|
//! | Hub | always; `xhci` walks it, no program gets it |
//! | Mass storage, SCSI, bulk-only | always |
//! | Boot keyboard | only on the port the owner named |
//! | CDC network adapter (ECM, NCM) | only on the port the owner named |
//! | Anything else | never |
//!
//! Whether a stick may be *written* is not decided here: `usbfat` looks for
//! the file on its volume.
//!
//! At most one function of each kind is bound on a device, the one with the
//! lowest interface number. A device whose class is hub is a hub and nothing
//! else.

use crate::INTERFACES_MAX;
use crate::descriptor::{Configuration, Device, Endpoint, Error, Setting, Transfer, class};

/// Ports of hubs between the root port and a device, at most: what a route
/// string holds (USB3 8.9).
pub const HUB_DEPTH_MAX: usize = 5;

/// Where a device is plugged in: the controller's port and then the port of
/// each hub, written `3` or `3.1.4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortPath {
    root: u8,
    hubs: [u8; HUB_DEPTH_MAX],
    depth: usize,
}

impl PortPath {
    /// A port of the controller, from 1.
    pub fn root(port: u8) -> Option<PortPath> {
        (port != 0).then_some(PortPath {
            root: port,
            hubs: [0; HUB_DEPTH_MAX],
            depth: 0,
        })
    }

    /// The port `port`, 1 to 15, of the hub at `self`.
    pub fn child(mut self, port: u8) -> Option<PortPath> {
        if !(1..=15).contains(&port) {
            return None;
        }
        *self.hubs.get_mut(self.depth)? = port;
        self.depth += 1;
        Some(self)
    }

    /// The controller's port.
    pub fn root_port(&self) -> u8 {
        self.root
    }

    /// The hubs' ports, nearest the controller first.
    pub fn hub_ports(&self) -> &[u8] {
        &self.hubs[..self.depth]
    }

    /// The route string of the slot context (USB3 8.9): four bits a hub.
    pub fn route(&self) -> u32 {
        self.hub_ports()
            .iter()
            .enumerate()
            .fold(0, |route, (tier, &port)| {
                route | u32::from(port) << (tier * 4)
            })
    }

    /// From `3.1.4`: decimal numbers with no sign, space or leading zero.
    pub fn parse(text: &str) -> Option<PortPath> {
        fn number(text: &str) -> Option<u8> {
            if text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            text.parse().ok()
        }
        let mut parts = text.split('.');
        let mut path = PortPath::root(number(parts.next()?)?)?;
        for part in parts {
            path = path.child(number(part)?)?;
        }
        Some(path)
    }
}

/// The ports the owner named in the boot options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Named {
    /// `usb-keyboard=`.
    pub keyboard: Option<PortPath>,
    /// `usb-net=`.
    pub net: Option<PortPath>,
}

/// What a function is served as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A hub.
    Hub,
    /// Mass storage: SCSI commands over the bulk-only transport.
    Storage,
    /// A boot keyboard.
    Keyboard,
    /// CDC Ethernet Control Model.
    Ecm,
    /// CDC Network Control Model.
    Ncm,
}

/// Which interfaces and endpoints one session reaches, and nothing else
/// does. [`function`] makes it from descriptors that were checked;
/// [`crate::filter`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    /// What it is served as.
    pub kind: Kind,
    /// The interface that class requests go to.
    pub interface: u8,
    /// Its alternate setting.
    pub alternate: u8,
    /// A network adapter's second interface: its number, and the alternate
    /// setting that has the bulk endpoints. Setting 0 is allowed with it.
    pub data: Option<(u8, u8)>,
    /// Bulk, device to host.
    pub bulk_in: Option<Endpoint>,
    /// Bulk, host to device.
    pub bulk_out: Option<Endpoint>,
    /// Interrupt, device to host.
    pub interrupt_in: Option<Endpoint>,
    /// String that holds a network adapter's MAC address; 0 for others.
    pub mac_string: u8,
    /// Configurations of the device, for reading their descriptors.
    pub configurations: u8,
}

impl Grant {
    /// The endpoint of this address, if it is the session's.
    pub fn endpoint(&self, address: u8) -> Option<&Endpoint> {
        [&self.bulk_in, &self.bulk_out, &self.interrupt_in]
            .into_iter()
            .flatten()
            .find(|e| e.address == address)
    }

    /// `alternate` is a setting of `interface` that the session may select.
    pub fn may_select(&self, interface: u8, alternate: u8) -> bool {
        (interface == self.interface && alternate == self.alternate)
            || self
                .data
                .is_some_and(|(n, a)| interface == n && (alternate == 0 || alternate == a))
    }

    /// The interface is one of the session's.
    pub fn owns(&self, interface: u8) -> bool {
        interface == self.interface || self.data.is_some_and(|(n, _)| n == interface)
    }
}

/// The only endpoint of a type and direction in a setting; `None` if there
/// are none or several.
fn only(
    config: &Configuration,
    setting: &Setting,
    transfer: Transfer,
    is_in: bool,
) -> Option<Endpoint> {
    let mut found = config
        .endpoints(setting)
        .iter()
        .filter(|e| e.transfer == transfer && e.is_in() == is_in);
    let first = found.next()?;
    found.next().is_none().then_some(*first)
}

fn first_setting(config: &Configuration, number: u8) -> Option<&Setting> {
    config.settings_of(number).find(|s| s.alternate == 0)
}

/// Whether interface `number` of `config` is something that is served, and
/// with what. The rule of ports is not asked here.
pub fn function(device: &Device, config: &Configuration, number: u8) -> Option<Grant> {
    let first = first_setting(config, number)?;
    let grant = |kind, setting: &Setting| Grant {
        kind,
        interface: number,
        alternate: setting.alternate,
        data: None,
        bulk_in: None,
        bulk_out: None,
        interrupt_in: None,
        mac_string: 0,
        configurations: device.configurations,
    };
    if device.class == class::HUB {
        if first.class != class::HUB {
            return None;
        }
        return Some(Grant {
            interrupt_in: Some(only(config, first, Transfer::Interrupt, true)?),
            ..grant(Kind::Hub, first)
        });
    }
    // Mass storage, SCSI transparent command set, bulk-only (BOT 4.3). A disk
    // that also speaks UAS has this in a later setting.
    let storage = config.settings_of(number).find_map(|s| {
        if s.triple() != (class::STORAGE, 0x06, 0x50) {
            return None;
        }
        Some(Grant {
            bulk_in: Some(only(config, s, Transfer::Bulk, true)?),
            bulk_out: Some(only(config, s, Transfer::Bulk, false)?),
            ..grant(Kind::Storage, s)
        })
    });
    if storage.is_some() {
        return storage;
    }
    match first.triple() {
        // Boot interface subclass, keyboard protocol (HID 4.2, 4.3). Its
        // report has 8 bytes.
        (class::HID, 1, 1) => {
            let report = only(config, first, Transfer::Interrupt, true)?;
            (report.packet_size >= 8).then(|| Grant {
                interrupt_in: Some(report),
                ..grant(Kind::Keyboard, first)
            })
        }
        (class::COMMUNICATIONS, subclass @ (0x06 | 0x0d), _) => {
            let kind = if subclass == 0x06 {
                Kind::Ecm
            } else {
                Kind::Ncm
            };
            let cdc = first.cdc;
            let ((control, data), (mac, _)) = (cdc.union?, cdc.ethernet?);
            if cdc.broken || control != number || data == number || mac == 0 {
                return None;
            }
            // The union may name no interface but a data interface: a network
            // driver is never given, say, a keyboard.
            if config.settings_of(data).any(|s| s.class != class::DATA) {
                return None;
            }
            let working = config.settings_of(data).find_map(|s| {
                Some((
                    s.alternate,
                    only(config, s, Transfer::Bulk, true)?,
                    only(config, s, Transfer::Bulk, false)?,
                ))
            });
            let (alternate, bulk_in, bulk_out) = working?;
            Some(Grant {
                data: Some((data, alternate)),
                bulk_in: Some(bulk_in),
                bulk_out: Some(bulk_out),
                // The notifications; an adapter may have none.
                interrupt_in: only(config, first, Transfer::Interrupt, true),
                mac_string: mac,
                ..grant(kind, first)
            })
        }
        _ => None,
    }
}

/// Why an interface gets no driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Nothing serves it, or its descriptors lack what serving needs.
    NotServed,
    /// A keyboard or network adapter on a port the owner did not name.
    PortNotNamed,
    /// The device already has a bound function of this kind.
    Second,
}

/// The answer for one interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Bound.
    Bound(Grant),
    /// The data interface of the network adapter bound at this interface.
    PartOf(u8),
    /// Listed, no driver.
    Listed(Why),
}

/// The rule of section 5.2 for every interface of a configuration, by
/// interface number. Entries past `config.interfaces` are `None`.
pub fn bind(
    device: &Device,
    config: &Configuration,
    port: PortPath,
    named: &Named,
) -> [Option<Outcome>; INTERFACES_MAX] {
    let mut out = [None; INTERFACES_MAX];
    let mut taken = [false; 4];
    let numbers = 0..config.interfaces;
    for (number, to) in numbers.clone().zip(out.iter_mut()) {
        *to = Some(match function(device, config, number) {
            None => Outcome::Listed(Why::NotServed),
            Some(grant) => {
                let (slot, allowed) = match grant.kind {
                    Kind::Hub => (0, true),
                    Kind::Storage => (1, true),
                    Kind::Keyboard => (2, named.keyboard == Some(port)),
                    Kind::Ecm | Kind::Ncm => (3, named.net == Some(port)),
                };
                if !allowed {
                    Outcome::Listed(Why::PortNotNamed)
                } else if core::mem::replace(&mut taken[slot], true) {
                    Outcome::Listed(Why::Second)
                } else {
                    Outcome::Bound(grant)
                }
            }
        });
    }
    for number in numbers {
        let Some(Outcome::Bound(grant)) = out[usize::from(number)] else {
            continue;
        };
        if let Some((data, _)) = grant.data
            && let Some(to @ Some(Outcome::Listed(Why::NotServed))) = out.get_mut(usize::from(data))
        {
            *to = Some(Outcome::PartOf(number));
        }
    }
    out
}

/// Which configuration to set (section 7.4): the first with a function that is
/// served, or else the first, to list its interfaces. `configurations` are
/// the parse results in index order. One that is refused refuses the device;
/// `Ok(None)` if there were none.
pub fn choose(
    device: &Device,
    configurations: impl IntoIterator<Item = Result<Configuration, Error>>,
) -> Result<Option<(u8, Configuration)>, Error> {
    let mut first = None;
    let mut served = None;
    for (index, config) in (0..device.configurations).zip(configurations) {
        let config = config?;
        first.get_or_insert((index, config));
        if served.is_none()
            && (0..config.interfaces).any(|n| function(device, &config, n).is_some())
        {
            served = Some((index, config));
        }
    }
    Ok(served.or(first))
}
