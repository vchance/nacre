//! What is bound to which class driver (`docs/design-usb.md` section 5.2).
//!
//! | Function | Bound |
//! |---|---|
//! | Hub | always; `xhci` walks it, no program gets it |
//! | Mass storage, SCSI, bulk-only | on every port but the one named for an adapter |
//! | Boot keyboard | only on the port named for it: the owner's, or the one [`crate::ask`] gives |
//! | Boot mouse | the same |
//! | CDC network adapter (ECM, NCM) | only on the port the owner named |
//! | Anything else | never |
//!
//! Whether a stick may be *written* is not decided here: `usbfat` looks for
//! the file on its volume.
//!
//! At most one function of each kind is bound on a device, the one with the
//! lowest interface number. A device whose class is hub is a hub and nothing
//! else. A setting with a fault serves nothing.
//!
//! A path names a port, not a device: whatever is plugged in there, hubs
//! included, is trusted for what the port was named for.

use crate::descriptor::{Configuration, Device, Endpoint, Error, Setting, Transfer, class};
use crate::{CONFIGURATIONS_MAX, INTERFACES_MAX, Speed};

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

    /// The path as one number: the controller's port in the low byte and the
    /// route string above it. A root port's word is its number.
    pub fn word(&self) -> u32 {
        u32::from(self.root) | self.route() << 8
    }

    /// The path of a [`PortPath::word`]; `None` if it is none: port 0, a
    /// route with a hole in it or bits beyond five hubs.
    pub fn from_word(word: u32) -> Option<PortPath> {
        let mut path = PortPath::root(word as u8)?;
        let mut route = word >> 8;
        while route != 0 {
            path = path.child((route & 15) as u8)?;
            route >>= 4;
        }
        Some(path)
    }

    /// The hub this port is on; `None` for a port of the controller.
    pub fn parent(mut self) -> Option<PortPath> {
        self.depth = self.depth.checked_sub(1)?;
        self.hubs[self.depth] = 0;
        Some(self)
    }

    /// Plugged in somewhere below the hub at `hub`.
    pub fn is_under(&self, hub: &PortPath) -> bool {
        self.root == hub.root && self.depth > hub.depth && self.hubs[..hub.depth] == hub.hubs[..hub.depth]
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
    /// `usb-mouse=`.
    pub mouse: Option<PortPath>,
}

/// As it is written: `3`, `3.1.4`.
impl core::fmt::Display for PortPath {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.root)?;
        self.hub_ports().iter().try_for_each(|port| write!(f, ".{port}"))
    }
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
    /// A boot mouse.
    Mouse,
    /// CDC Ethernet Control Model.
    Ecm,
    /// CDC Network Control Model.
    Ncm,
}

/// Which interfaces and endpoints one session reaches, and nothing else
/// does. Only [`function`] makes one, from descriptors that were checked. It
/// holds for one reading of one device: after a reset the device is read
/// again, and the grants made before end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    kind: Kind,
    interface: u8,
    alternate: u8,
    data: Option<(u8, u8)>,
    bulk_in: Option<Endpoint>,
    bulk_out: Option<Endpoint>,
    interrupt_in: Option<Endpoint>,
    mac_string: u8,
    configurations: u8,
    configuration: u8,
    speed: Speed,
}

impl Grant {
    /// What it is served as.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The interface that class requests go to.
    pub fn interface(&self) -> u8 {
        self.interface
    }

    /// Its alternate setting. `xhci` selects it, if it is not 0, before the
    /// class driver starts.
    pub fn alternate(&self) -> u8 {
        self.alternate
    }

    /// A network adapter's second interface: its number, and the alternate
    /// setting that has the bulk endpoints, which may be 0. Setting 0 is
    /// allowed with it.
    pub fn data(&self) -> Option<(u8, u8)> {
        self.data
    }

    /// Bulk, device to host.
    pub fn bulk_in(&self) -> Option<&Endpoint> {
        self.bulk_in.as_ref()
    }

    /// Bulk, host to device.
    pub fn bulk_out(&self) -> Option<&Endpoint> {
        self.bulk_out.as_ref()
    }

    /// Interrupt, device to host.
    pub fn interrupt_in(&self) -> Option<&Endpoint> {
        self.interrupt_in.as_ref()
    }

    /// String that holds a network adapter's MAC address; 0 for others.
    pub fn mac_string(&self) -> u8 {
        self.mac_string
    }

    /// Configurations of the device, for reading their descriptors.
    pub fn configurations(&self) -> u8 {
        self.configurations
    }

    /// The configuration it was made from: the value for
    /// `SET_CONFIGURATION`.
    pub fn configuration(&self) -> u8 {
        self.configuration
    }

    /// The speed the descriptors were read at.
    pub fn speed(&self) -> Speed {
        self.speed
    }

    /// The session's endpoints that exist when `interface` is in setting
    /// `alternate`: what `xhci` configures in the controller, and nothing
    /// else.
    pub fn endpoints_in(&self, interface: u8, alternate: u8) -> impl Iterator<Item = &Endpoint> {
        let main = interface == self.interface && alternate == self.alternate;
        let data = self.data == Some((interface, alternate));
        // An adapter's bulk endpoints are its data interface's, the others
        // their own interface's.
        let bulk = if self.data.is_some() { data } else { main };
        [
            self.bulk_in.as_ref().filter(|_| bulk),
            self.bulk_out.as_ref().filter(|_| bulk),
            self.interrupt_in.as_ref().filter(|_| main),
        ]
        .into_iter()
        .flatten()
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
    // Endpoints of a setting with a fault are none, so it has no `only` one;
    // the network adapter asks for itself, as it needs none in setting 0.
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
        configuration: config.value,
        speed: config.speed,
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
        // The mouse protocol of the same subclass. Its report has 3 bytes.
        (class::HID, 1, 2) => {
            let report = only(config, first, Transfer::Interrupt, true)?;
            (report.packet_size >= 3).then(|| Grant {
                interrupt_in: Some(report),
                ..grant(Kind::Mouse, first)
            })
        }
        (class::COMMUNICATIONS, subclass @ (0x06 | 0x0d), _) => {
            let kind = if subclass == 0x06 {
                Kind::Ecm
            } else {
                Kind::Ncm
            };
            let cdc = config.cdc(number);
            let ((control, data), (mac, _)) = (cdc.union?, cdc.ethernet?);
            if first.fault().is_some()
                || cdc.broken
                || control != number
                || data == number
                || mac == 0
            {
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
    /// Storage on the port named for a network adapter.
    AdaptersPort,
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

/// The answers for a configuration's interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bindings {
    entries: [Option<(u8, Outcome)>; INTERFACES_MAX],
    /// Beside each entry: what it would be, if its port were named.
    unnamed: [Option<Kind>; INTERFACES_MAX],
}

impl Bindings {
    /// Interface number and answer, in ascending order of the numbers.
    pub fn iter(&self) -> impl Iterator<Item = (u8, Outcome)> + use<> {
        self.entries.into_iter().flatten()
    }

    /// The answer for an interface number; `None` if there is no such
    /// interface.
    pub fn get(&self, number: u8) -> Option<Outcome> {
        self.iter().find(|&(n, _)| n == number).map(|(_, o)| o)
    }

    /// What the interface of this number would be bound as on a named port,
    /// where [`Why::PortNotNamed`] is all that keeps it from that.
    pub fn unnamed(&self, number: u8) -> Option<Kind> {
        let at = self.iter().position(|(n, _)| n == number)?;
        self.unnamed.get(at).copied().flatten()
    }

    /// Something is bound.
    pub fn any_bound(&self) -> bool {
        self.iter().any(|(_, o)| matches!(o, Outcome::Bound(_)))
    }
}

/// The rule of section 5.2 for every interface of a configuration.
pub fn bind(device: &Device, config: &Configuration, port: PortPath, named: &Named) -> Bindings {
    let mut entries = [None; INTERFACES_MAX];
    let mut taken = [false; 5];
    let mut unnamed = [None; INTERFACES_MAX];
    for ((&number, to), kind) in config.numbers().iter().zip(entries.iter_mut()).zip(unnamed.iter_mut()) {
        let outcome = match function(device, config, number) {
            None => Outcome::Listed(Why::NotServed),
            Some(grant) => {
                let (slot, allowed) = match grant.kind {
                    Kind::Hub => (0, true),
                    // A port named for a network adapter is named for
                    // nothing else.
                    Kind::Storage => (1, named.net != Some(port)),
                    Kind::Keyboard => (2, named.keyboard == Some(port)),
                    Kind::Ecm | Kind::Ncm => (3, named.net == Some(port)),
                    Kind::Mouse => (4, named.mouse == Some(port)),
                };
                if !allowed && grant.kind == Kind::Storage {
                    Outcome::Listed(Why::AdaptersPort)
                } else if !allowed {
                    *kind = Some(grant.kind);
                    Outcome::Listed(Why::PortNotNamed)
                } else if core::mem::replace(&mut taken[slot], true) {
                    Outcome::Listed(Why::Second)
                } else {
                    Outcome::Bound(grant)
                }
            }
        };
        *to = Some((number, outcome));
    }
    let mut out = Bindings { entries, unnamed };
    for (number, outcome) in out.iter() {
        let Outcome::Bound(grant) = outcome else {
            continue;
        };
        let Some((data, _)) = grant.data else {
            continue;
        };
        for entry in out.entries.iter_mut().flatten() {
            if *entry == (data, Outcome::Listed(Why::NotServed)) {
                entry.1 = Outcome::PartOf(number);
            }
        }
    }
    out
}

/// The configuration to set, and those that were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chosen {
    /// Its index.
    pub index: u8,
    /// Its descriptors.
    pub configuration: Configuration,
    /// Why each index was refused, for the log.
    pub refused: [Option<Error>; CONFIGURATIONS_MAX as usize],
}

/// Which configuration to set (section 7.4): the first in which something is
/// bound on this port; or else the first with a function that is served; or
/// else the first. `configurations` are the parse results in index order.
///
/// A refused one is passed over and reported, as is one whose value an
/// earlier one has, which `SET_CONFIGURATION` could not tell apart. The device
/// is refused, with the first reason, if none is left; `Ok(None)` if there
/// were none.
pub fn choose(
    device: &Device,
    port: PortPath,
    named: &Named,
    configurations: impl IntoIterator<Item = Result<Configuration, Error>>,
) -> Result<Option<Chosen>, Error> {
    let mut refused = [None; CONFIGURATIONS_MAX as usize];
    let mut values = [0u8; CONFIGURATIONS_MAX as usize];
    let mut best: Option<(u8, u8, Configuration)> = None;
    for (index, config) in (0..device.configurations.min(CONFIGURATIONS_MAX)).zip(configurations) {
        let at = usize::from(index);
        let config = match config {
            Ok(config) if !values.contains(&config.value) => config,
            Ok(_) => {
                refused[at] = Some(Error::ConfigurationValue);
                continue;
            }
            Err(error) => {
                refused[at] = Some(error);
                continue;
            }
        };
        values[at] = config.value;
        let rank = if bind(device, &config, port, named).any_bound() {
            2
        } else {
            let mut numbers = config.numbers().iter();
            u8::from(numbers.any(|&n| function(device, &config, n).is_some()))
        };
        if best.as_ref().is_none_or(|&(have, ..)| rank > have) {
            best = Some((rank, index, config));
        }
    }
    match best {
        Some((_, index, configuration)) => Ok(Some(Chosen {
            index,
            configuration,
            refused,
        })),
        None => refused.into_iter().flatten().next().map_or(Ok(None), Err),
    }
}
