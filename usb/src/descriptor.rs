//! The standard descriptors (USB2 9.6, USB3 9.6), and the two of CDC that the
//! binding rule needs. Every parser takes a copy of what the device sent and
//! believes nothing it has not checked.

use crate::{
    CONFIGURATION_MAX, CONFIGURATIONS_MAX, ENDPOINTS_MAX, INTERFACES_MAX, SETTINGS_MAX, Speed,
};

/// Descriptor types (USB2 Table 9-5, USB3 Table 9-6, CDC Table 12).
pub mod kind {
    /// Device.
    pub const DEVICE: u8 = 1;
    /// Configuration.
    pub const CONFIGURATION: u8 = 2;
    /// String.
    pub const STRING: u8 = 3;
    /// Interface.
    pub const INTERFACE: u8 = 4;
    /// Endpoint.
    pub const ENDPOINT: u8 = 5;
    /// SuperSpeed endpoint companion.
    pub const COMPANION: u8 = 0x30;
    /// A class's own descriptor of an interface.
    pub const CLASS_INTERFACE: u8 = 0x24;
}

/// Class codes that are served or looked at.
pub mod class {
    /// Communications (CDC).
    pub const COMMUNICATIONS: u8 = 2;
    /// Human interface device.
    pub const HID: u8 = 3;
    /// Mass storage.
    pub const STORAGE: u8 = 8;
    /// Hub.
    pub const HUB: u8 = 9;
    /// CDC data.
    pub const DATA: u8 = 0x0a;
}

/// Why a descriptor was refused. [`Error::name`] is what goes into the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Fewer bytes than the structure needs, or than it says it has.
    Short,
    /// A length under what the type needs, under 2, or past the end.
    Length,
    /// Another type where this one belongs.
    Type,
    /// A configuration over [`CONFIGURATION_MAX`].
    TooLong,
    /// More interfaces than [`INTERFACES_MAX`], or more alternate settings
    /// than [`SETTINGS_MAX`].
    TooManyInterfaces,
    /// More endpoint descriptors than [`ENDPOINTS_MAX`].
    TooManyEndpoints,
    /// No configurations, or more than [`CONFIGURATIONS_MAX`].
    Configurations,
    /// A configuration value of 0, which means "not configured".
    ConfigurationValue,
    /// A packet size of endpoint 0 that the speed does not allow.
    PacketSize0,
    /// The second read of the device descriptor differs from the first.
    Changed,
    /// Interface numbers that do not run from 0 to the number given, a
    /// setting twice, or a first setting that is not 0.
    Interfaces,
    /// An interface's endpoint count is not the number that follows it.
    EndpointCount,
    /// An endpoint outside an interface, endpoint 0, a reserved address bit,
    /// or an address used twice.
    EndpointAddress,
    /// A packet size the type and speed do not allow.
    PacketSize,
    /// An interval the type and speed do not allow.
    Interval,
    /// A SuperSpeed endpoint without its companion, or a companion with
    /// values out of range.
    Companion,
}

impl Error {
    /// A few words for the log.
    pub fn name(self) -> &'static str {
        match self {
            Error::Short => "cut short",
            Error::Length => "a false length",
            Error::Type => "the wrong descriptor",
            Error::TooLong => "configuration over 4 KiB",
            Error::TooManyInterfaces => "too many interfaces",
            Error::TooManyEndpoints => "too many endpoints",
            Error::Configurations => "a bad number of configurations",
            Error::ConfigurationValue => "configuration value 0",
            Error::PacketSize0 => "a bad packet size of endpoint 0",
            Error::Changed => "the device descriptor changed",
            Error::Interfaces => "bad interface numbers",
            Error::EndpointCount => "a false endpoint count",
            Error::EndpointAddress => "a bad endpoint address",
            Error::PacketSize => "a bad packet size",
            Error::Interval => "a bad interval",
            Error::Companion => "a bad SuperSpeed companion",
        }
    }
}

/// Bytes of a device descriptor.
pub const DEVICE_BYTES: usize = 18;
/// Bytes of the first read of it.
pub const DEVICE_FIRST_BYTES: usize = 8;
/// Bytes of a configuration descriptor, the first read of a configuration.
pub const CONFIGURATION_HEADER_BYTES: usize = 9;

fn word(low: u8, high: u8) -> u16 {
    u16::from_le_bytes([low, high])
}

/// The packet size of endpoint 0, from the first eight bytes of the device
/// descriptor (USB2 9.6.1; USB3 gives it as a power of two).
pub fn packet_size0(first: &[u8], speed: Speed) -> Result<u16, Error> {
    let first = first.get(..DEVICE_FIRST_BYTES).ok_or(Error::Short)?;
    if usize::from(first[0]) != DEVICE_BYTES {
        return Err(Error::Length);
    }
    if first[1] != kind::DEVICE {
        return Err(Error::Type);
    }
    match (speed, first[7]) {
        (Speed::Low, 8) | (Speed::Full, 8 | 16 | 32 | 64) | (Speed::High, 64) => {
            Ok(u16::from(first[7]))
        }
        (Speed::Super, 9) => Ok(512),
        _ => Err(Error::PacketSize0),
    }
}

/// A device descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    /// `bcdUSB`.
    pub usb: u16,
    /// Class; 0 says each interface has its own.
    pub class: u8,
    /// Subclass.
    pub subclass: u8,
    /// Protocol.
    pub protocol: u8,
    /// Packet size of endpoint 0, in bytes.
    pub packet_size0: u16,
    /// Vendor id.
    pub vendor: u16,
    /// Product id.
    pub product: u16,
    /// Release of the device.
    pub release: u16,
    /// String index of the maker, 0 for none.
    pub manufacturer_string: u8,
    /// String index of the product, 0 for none.
    pub product_string: u8,
    /// String index of the serial number, 0 for none.
    pub serial_string: u8,
    /// Number of configurations, 1 to [`CONFIGURATIONS_MAX`].
    pub configurations: u8,
}

impl Device {
    /// From all 18 bytes, which must begin with the 8 read before.
    pub fn parse(
        bytes: &[u8],
        first: &[u8; DEVICE_FIRST_BYTES],
        speed: Speed,
    ) -> Result<Device, Error> {
        let b = bytes.get(..DEVICE_BYTES).ok_or(Error::Short)?;
        if b[..DEVICE_FIRST_BYTES] != first[..] {
            return Err(Error::Changed);
        }
        let packet_size0 = packet_size0(first, speed)?;
        if b[17] == 0 || b[17] > CONFIGURATIONS_MAX {
            return Err(Error::Configurations);
        }
        Ok(Device {
            usb: word(b[2], b[3]),
            class: b[4],
            subclass: b[5],
            protocol: b[6],
            packet_size0,
            vendor: word(b[8], b[9]),
            product: word(b[10], b[11]),
            release: word(b[12], b[13]),
            manufacturer_string: b[14],
            product_string: b[15],
            serial_string: b[16],
            configurations: b[17],
        })
    }
}

/// How an endpoint moves data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    /// A second control endpoint. No class driver is given one.
    Control,
    /// Isochronous. No class driver is given one.
    Isochronous,
    /// Bulk.
    Bulk,
    /// Interrupt.
    Interrupt,
}

/// An endpoint descriptor, with its SuperSpeed companion if there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Number in bits 0 to 3, bit 7 set for IN. Never endpoint 0.
    pub address: u8,
    /// Transfer type.
    pub transfer: Transfer,
    /// Bytes of a packet.
    pub packet_size: u16,
    /// Extra transactions in a microframe: high speed, periodic.
    pub additional: u8,
    /// `bInterval`, as sent.
    pub interval: u8,
    /// Packets of a burst less one; SuperSpeed.
    pub max_burst: u8,
    /// Bytes of a service interval; SuperSpeed, periodic.
    pub bytes_per_interval: u16,
}

impl Endpoint {
    const NONE: Endpoint = Endpoint {
        address: 0,
        transfer: Transfer::Control,
        packet_size: 0,
        additional: 0,
        interval: 0,
        max_burst: 0,
        bytes_per_interval: 0,
    };

    /// Device to host.
    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }

    /// From a descriptor of at least 7 bytes.
    fn parse(d: &[u8], speed: Speed) -> Result<Endpoint, Error> {
        if d.len() < 7 {
            return Err(Error::Length);
        }
        let address = d[2];
        if address & 0x70 != 0 || address & 0x0f == 0 {
            return Err(Error::EndpointAddress);
        }
        let transfer = match d[3] & 3 {
            0 => Transfer::Control,
            1 => Transfer::Isochronous,
            2 => Transfer::Bulk,
            _ => Transfer::Interrupt,
        };
        let field = word(d[4], d[5]);
        let packet_size = field & 0x7ff;
        let additional = (field >> 11 & 3) as u8;
        let interval = d[6];
        let periodic = matches!(transfer, Transfer::Isochronous | Transfer::Interrupt);
        if field >> 13 != 0 || additional == 3 {
            return Err(Error::PacketSize);
        }
        if additional != 0 {
            // USB2 Table 9-14.
            let least = if additional == 1 { 513 } else { 683 };
            if speed != Speed::High || !periodic || packet_size < least {
                return Err(Error::PacketSize);
            }
        }
        // USB2 5.5.3, 5.6.3, 5.7.3, 5.8.3; USB3 Table 9-26.
        let fits = match (transfer, speed) {
            (Transfer::Control, Speed::Low) => packet_size == 8,
            (Transfer::Control, Speed::Full) => matches!(packet_size, 8 | 16 | 32 | 64),
            (Transfer::Control, Speed::High) => packet_size == 64,
            (Transfer::Control, Speed::Super) => packet_size == 512,
            (Transfer::Bulk, Speed::Low) => false,
            (Transfer::Bulk, Speed::Full) => matches!(packet_size, 8 | 16 | 32 | 64),
            (Transfer::Bulk, Speed::High) => packet_size == 512,
            (Transfer::Bulk, Speed::Super) => packet_size == 1024,
            (Transfer::Interrupt, Speed::Low) => (1..=8).contains(&packet_size),
            (Transfer::Interrupt, Speed::Full) => (1..=64).contains(&packet_size),
            (Transfer::Interrupt, _) => (1..=1024).contains(&packet_size),
            // A setting that takes no bandwidth has a size of 0.
            (Transfer::Isochronous, Speed::Low) => false,
            (Transfer::Isochronous, Speed::Full) => packet_size <= 1023,
            (Transfer::Isochronous, _) => packet_size <= 1024,
        };
        if !fits {
            return Err(Error::PacketSize);
        }
        if transfer == Transfer::Interrupt {
            let slow = matches!(speed, Speed::Low | Speed::Full);
            if interval == 0 || (!slow && interval > 16) {
                return Err(Error::Interval);
            }
        }
        Ok(Endpoint {
            address,
            transfer,
            packet_size,
            additional,
            interval,
            max_burst: 0,
            bytes_per_interval: 0,
        })
    }

    /// Takes in the companion that follows at SuperSpeed (USB3 9.6.7).
    fn companion(&mut self, d: &[u8]) -> Result<(), Error> {
        if d.len() < 6 {
            return Err(Error::Length);
        }
        let burst = d[2];
        // An interrupt endpoint that bursts has packets of 1024 bytes.
        let short = self.transfer == Transfer::Interrupt && self.packet_size != 1024;
        if burst > 15 || (burst != 0 && (short || self.transfer == Transfer::Control)) {
            return Err(Error::Companion);
        }
        self.max_burst = burst;
        self.bytes_per_interval = word(d[4], d[5]);
        Ok(())
    }
}

/// What the class descriptors of a CDC communications interface said.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cdc {
    /// Union descriptor (CDC 5.2.3.2): the controlling interface and the one
    /// subordinate.
    pub union: Option<(u8, u8)>,
    /// Ethernet Networking descriptor (ECM 5.4): the string that holds the
    /// MAC address, and the largest segment.
    pub ethernet: Option<(u8, u16)>,
    /// One of the two was short, twice, or named several subordinates.
    pub broken: bool,
}

impl Cdc {
    fn take(&mut self, d: &[u8]) {
        match d.get(2) {
            // Union.
            Some(0x06) => {
                if d.len() != 5 || self.union.is_some() {
                    self.broken = true;
                } else {
                    self.union = Some((d[3], d[4]));
                }
            }
            // Ethernet Networking.
            Some(0x0f) => {
                if d.len() < 13 || self.ethernet.is_some() {
                    self.broken = true;
                } else {
                    self.ethernet = Some((d[3], word(d[8], d[9])));
                }
            }
            _ => {}
        }
    }
}

/// One interface descriptor: an interface in one alternate setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    /// `bInterfaceNumber`.
    pub number: u8,
    /// `bAlternateSetting`.
    pub alternate: u8,
    /// Class.
    pub class: u8,
    /// Subclass.
    pub subclass: u8,
    /// Protocol.
    pub protocol: u8,
    /// Its CDC descriptors, if its class is communications.
    pub cdc: Cdc,
    first: u8,
    endpoints: u8,
}

impl Setting {
    const NONE: Setting = Setting {
        number: 0,
        alternate: 0,
        class: 0,
        subclass: 0,
        protocol: 0,
        cdc: Cdc {
            union: None,
            ethernet: None,
            broken: false,
        },
        first: 0,
        endpoints: 0,
    };

    /// Class, subclass and protocol.
    pub fn triple(&self) -> (u8, u8, u8) {
        (self.class, self.subclass, self.protocol)
    }
}

/// `wTotalLength` of a configuration, from its first nine bytes: how much to
/// ask for in the second read. Only the second read is believed.
pub fn total_length(header: &[u8]) -> Result<u16, Error> {
    let h = header
        .get(..CONFIGURATION_HEADER_BYTES)
        .ok_or(Error::Short)?;
    if usize::from(h[0]) < CONFIGURATION_HEADER_BYTES {
        return Err(Error::Length);
    }
    if h[1] != kind::CONFIGURATION {
        return Err(Error::Type);
    }
    let total = word(h[2], h[3]);
    if usize::from(total) > CONFIGURATION_MAX {
        return Err(Error::TooLong);
    }
    if total < u16::from(h[0]) {
        return Err(Error::Length);
    }
    Ok(total)
}

/// A configuration that passed every check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    /// The value for `SET_CONFIGURATION`; never 0.
    pub value: u8,
    /// Number of interfaces, 1 to [`INTERFACES_MAX`]; they are numbered from 0.
    pub interfaces: u8,
    /// The speed it was read at.
    pub speed: Speed,
    settings: [Setting; SETTINGS_MAX],
    settings_used: usize,
    endpoints: [Endpoint; ENDPOINTS_MAX],
    endpoints_used: usize,
}

impl Configuration {
    /// Every alternate setting of every interface, as sent.
    pub fn settings(&self) -> &[Setting] {
        &self.settings[..self.settings_used]
    }

    /// The settings of one interface.
    pub fn settings_of(&self, number: u8) -> impl Iterator<Item = &Setting> {
        self.settings().iter().filter(move |s| s.number == number)
    }

    /// The endpoints of a setting of this configuration.
    pub fn endpoints(&self, setting: &Setting) -> &[Endpoint] {
        let first = usize::from(setting.first);
        self.endpoints[..self.endpoints_used]
            .get(first..first + usize::from(setting.endpoints))
            .unwrap_or(&[])
    }

    /// Walks the whole of a configuration once. `bytes` is what the second
    /// read returned; what follows the total length is ignored.
    pub fn parse(bytes: &[u8], speed: Speed) -> Result<Configuration, Error> {
        let total = usize::from(total_length(bytes)?);
        let bytes = bytes.get(..total).ok_or(Error::Short)?;
        let interfaces = bytes[4];
        if usize::from(interfaces) > INTERFACES_MAX {
            return Err(Error::TooManyInterfaces);
        }
        if interfaces == 0 {
            return Err(Error::Interfaces);
        }
        if bytes[5] == 0 {
            return Err(Error::ConfigurationValue);
        }
        let mut config = Configuration {
            value: bytes[5],
            interfaces,
            speed,
            settings: [Setting::NONE; SETTINGS_MAX],
            settings_used: 0,
            endpoints: [Endpoint::NONE; ENDPOINTS_MAX],
            endpoints_used: 0,
        };
        // The interface numbers seen, one bit each.
        let mut seen = 0u8;
        // Endpoints the current setting still has to show.
        let mut owed = 0u8;
        let mut companion_due = false;
        let mut at = usize::from(bytes[0]);
        while at < total {
            let length = usize::from(*bytes.get(at).ok_or(Error::Short)?);
            if length < 2 {
                return Err(Error::Length);
            }
            let d = bytes.get(at..at + length).ok_or(Error::Length)?;
            at += length;
            if companion_due {
                if d[1] != kind::COMPANION {
                    return Err(Error::Companion);
                }
                companion_due = false;
                config.endpoints[config.endpoints_used - 1].companion(d)?;
                continue;
            }
            match d[1] {
                kind::CONFIGURATION => return Err(Error::Type),
                kind::INTERFACE => {
                    if owed != 0 {
                        return Err(Error::EndpointCount);
                    }
                    config.add_setting(d, &mut seen)?;
                    owed = d[4];
                }
                kind::ENDPOINT => {
                    if config.settings_used == 0 {
                        return Err(Error::EndpointAddress);
                    }
                    owed = owed.checked_sub(1).ok_or(Error::EndpointCount)?;
                    config.add_endpoint(d)?;
                    companion_due = speed == Speed::Super;
                }
                kind::CLASS_INTERFACE => {
                    if let Some(setting) = config.settings[..config.settings_used].last_mut()
                        && setting.class == class::COMMUNICATIONS
                    {
                        setting.cdc.take(d);
                    }
                }
                _ => {}
            }
        }
        if owed != 0 {
            return Err(Error::EndpointCount);
        }
        if companion_due {
            return Err(Error::Companion);
        }
        if seen.count_ones() != u32::from(interfaces) {
            return Err(Error::Interfaces);
        }
        Ok(config)
    }

    fn add_setting(&mut self, d: &[u8], seen: &mut u8) -> Result<(), Error> {
        if d.len() < 9 {
            return Err(Error::Length);
        }
        let (number, alternate) = (d[2], d[3]);
        if number >= self.interfaces {
            return Err(Error::Interfaces);
        }
        let known = *seen & 1 << number != 0;
        if (!known && alternate != 0) || self.settings_of(number).any(|s| s.alternate == alternate)
        {
            return Err(Error::Interfaces);
        }
        *seen |= 1 << number;
        let used = self.settings_used;
        *self
            .settings
            .get_mut(used)
            .ok_or(Error::TooManyInterfaces)? = Setting {
            number,
            alternate,
            class: d[5],
            subclass: d[6],
            protocol: d[7],
            cdc: Cdc::default(),
            // At most ENDPOINTS_MAX, so it fits.
            first: self.endpoints_used as u8,
            endpoints: 0,
        };
        self.settings_used += 1;
        Ok(())
    }

    /// Adds an endpoint to the last setting.
    fn add_endpoint(&mut self, d: &[u8]) -> Result<(), Error> {
        if self.endpoints_used == ENDPOINTS_MAX {
            return Err(Error::TooManyEndpoints);
        }
        let endpoint = Endpoint::parse(d, self.speed)?;
        let number = self.settings[self.settings_used - 1].number;
        // Twice in one setting, or in two interfaces (USB2 9.6.3). Two
        // settings of one interface may share an address.
        let current = self.settings_used - 1;
        for (index, other) in self.settings().iter().enumerate() {
            if (index == current || other.number != number)
                && self
                    .endpoints(other)
                    .iter()
                    .any(|e| e.address == endpoint.address)
            {
                return Err(Error::EndpointAddress);
            }
        }
        self.endpoints[self.endpoints_used] = endpoint;
        self.endpoints_used += 1;
        self.settings[current].endpoints += 1;
        Ok(())
    }
}

/// A string from a device, fit to print: printable ASCII, 32 characters at
/// most. It decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    bytes: [u8; Name::MAX],
    used: usize,
}

impl Name {
    /// Characters kept.
    pub const MAX: usize = 32;

    /// From a string descriptor (USB2 9.6.7): UTF-16, of which every unit that
    /// is not printable ASCII becomes `?`.
    pub fn parse(bytes: &[u8]) -> Result<Name, Error> {
        let length = usize::from(*bytes.first().ok_or(Error::Short)?);
        if length < 2 || length % 2 != 0 {
            return Err(Error::Length);
        }
        let d = bytes.get(..length).ok_or(Error::Short)?;
        if d[1] != kind::STRING {
            return Err(Error::Type);
        }
        let mut name = Name {
            bytes: [0; Name::MAX],
            used: 0,
        };
        for (unit, to) in d[2..].chunks_exact(2).zip(name.bytes.iter_mut()) {
            *to = if unit[1] == 0 && (0x20..0x7f).contains(&unit[0]) {
                unit[0]
            } else {
                b'?'
            };
            name.used += 1;
        }
        Ok(name)
    }

    /// The characters.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.used]).unwrap_or("")
    }
}
