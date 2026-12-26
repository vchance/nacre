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
    /// No interface, a setting twice, or a first setting that is not 0.
    Interfaces,
    /// Fewer endpoints follow an interface than it says.
    EndpointCount,
    /// An endpoint outside an interface, endpoint 0, a reserved address bit,
    /// or an address used twice.
    EndpointAddress,
    /// A packet size the type and speed do not allow.
    PacketSize,
    /// An interval the type and speed do not allow.
    Interval,
    /// A companion that is short or has values out of range.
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
            Error::ConfigurationValue => "a configuration value of 0 or used twice",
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

/// A fault that was put right, or passed over, for the log. None of them
/// refuses anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    /// `bNumInterfaces` is not the number of interfaces there are.
    InterfaceCount,
    /// Fewer bytes came than `wTotalLength` says.
    ShortRead,
    /// Bytes or zeros after the last descriptor.
    TrailingBytes,
    /// A high-speed interrupt interval of 0 or over 16; 8 ms are used.
    Interval,
    /// A high-speed bulk endpoint that says 64 bytes; 512 is used.
    BulkPacketSize,
    /// A SuperSpeed endpoint without its companion; it does not burst.
    NoCompanion,
    /// More endpoints than the interface says; the rest are not used.
    ExtraEndpoint,
}

impl Note {
    /// All of them.
    pub const ALL: [Note; 7] = [
        Note::InterfaceCount,
        Note::ShortRead,
        Note::TrailingBytes,
        Note::Interval,
        Note::BulkPacketSize,
        Note::NoCompanion,
        Note::ExtraEndpoint,
    ];

    /// A few words for the log.
    pub fn name(self) -> &'static str {
        match self {
            Note::InterfaceCount => "a false interface count",
            Note::ShortRead => "shorter than it says",
            Note::TrailingBytes => "bytes after the end",
            Note::Interval => "an interval out of range",
            Note::BulkPacketSize => "bulk packets of 64 bytes at high speed",
            Note::NoCompanion => "no SuperSpeed companion",
            Note::ExtraEndpoint => "more endpoints than said",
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
    /// `bInterval`, as sent; 7 (8 ms) in place of one out of range for a
    /// high-speed interrupt endpoint.
    pub interval: u8,
    /// Packets of a burst less one; SuperSpeed.
    pub max_burst: u8,
    /// Bytes of a service interval; SuperSpeed, periodic. At most what the
    /// packet size, burst and (isochronous) mult allow.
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

    /// From a descriptor of at least 7 bytes. The error refuses the
    /// configuration; the fault returned beside the endpoint costs only its
    /// setting.
    fn parse(
        d: &[u8],
        speed: Speed,
        notes: &mut Notes,
    ) -> Result<(Endpoint, Option<Error>), Error> {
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
        let mut packet_size = field & 0x7ff;
        let additional = (field >> 11 & 3) as u8;
        let mut interval = d[6];
        if transfer == Transfer::Bulk && speed == Speed::High && field == 64 {
            packet_size = 512;
            notes.add(Note::BulkPacketSize);
        }
        let periodic = matches!(transfer, Transfer::Isochronous | Transfer::Interrupt);
        let mut fault = None;
        // USB2 Table 9-14.
        let least = if additional == 1 { 513 } else { 683 };
        let bad_additional =
            additional != 0 && (speed != Speed::High || !periodic || packet_size < least);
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
        if field >> 13 != 0 || additional == 3 || bad_additional || !fits {
            fault = Some(Error::PacketSize);
        }
        if transfer == Transfer::Interrupt {
            match speed {
                Speed::High if !(1..=16).contains(&interval) => {
                    // The units are 2^(n-1) x 125 us, and 16 is 4 s. A device
                    // that sends more most likely means milliseconds.
                    interval = 7;
                    notes.add(Note::Interval);
                }
                Speed::Super if !(1..=16).contains(&interval) => fault = Some(Error::Interval),
                Speed::Low | Speed::Full if interval == 0 => fault = Some(Error::Interval),
                _ => {}
            }
        }
        let endpoint = Endpoint {
            address,
            transfer,
            packet_size,
            additional,
            interval,
            max_burst: 0,
            bytes_per_interval: 0,
        };
        Ok((endpoint, fault))
    }

    /// Takes in the companion that follows at SuperSpeed (USB3 9.6.7).
    fn companion(&mut self, d: &[u8]) -> Result<(), Error> {
        if d.len() < 6 {
            return Err(Error::Companion);
        }
        let burst = d[2];
        // An interrupt endpoint that bursts has packets of 1024 bytes.
        let short = self.transfer == Transfer::Interrupt && self.packet_size != 1024;
        if burst > 15 || (burst != 0 && (short || self.transfer == Transfer::Control)) {
            return Err(Error::Companion);
        }
        self.max_burst = burst;
        let mult = match self.transfer {
            Transfer::Isochronous => d[3] & 3,
            Transfer::Interrupt => 0,
            // Reserved for the others.
            Transfer::Bulk | Transfer::Control => return Ok(()),
        };
        if mult > 2 {
            return Err(Error::Companion);
        }
        let most = u32::from(self.packet_size) * (u32::from(burst) + 1) * (u32::from(mult) + 1);
        // At most 2047 * 16 * 3, but never over what the field holds.
        self.bytes_per_interval = u32::from(word(d[4], d[5])).min(most).min(0xffff) as u16;
        Ok(())
    }
}

/// The notes of one configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Notes(u8);

impl Notes {
    fn add(&mut self, note: Note) {
        self.0 |= 1 << note as u8;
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
    /// `bmNetworkCapabilities` of the NCM Functional descriptor (NCM
    /// Table 5-2); 0 without one. It decides no binding.
    pub network: u8,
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
            // NCM Functional.
            Some(0x1a) => {
                if d.len() >= 6 {
                    self.network = d[5];
                }
            }
            _ => {}
        }
    }
}

/// One interface descriptor: an interface in one alternate setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    /// `bInterfaceNumber`, as sent.
    pub number: u8,
    /// `bAlternateSetting`.
    pub alternate: u8,
    /// Class.
    pub class: u8,
    /// Subclass.
    pub subclass: u8,
    /// Protocol.
    pub protocol: u8,
    first: u8,
    endpoints: u8,
    fault: Option<Error>,
}

impl Setting {
    const NONE: Setting = Setting {
        number: 0,
        alternate: 0,
        class: 0,
        subclass: 0,
        protocol: 0,
        first: 0,
        endpoints: 0,
        fault: None,
    };

    /// Class, subclass and protocol.
    pub fn triple(&self) -> (u8, u8, u8) {
        (self.class, self.subclass, self.protocol)
    }

    /// Why this setting cannot be used, if it cannot. It then has no
    /// endpoints and nothing is bound to it.
    pub fn fault(&self) -> Option<Error> {
        self.fault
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

/// A configuration whose structure passed every check. Under 1 KiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    /// The value for `SET_CONFIGURATION`; never 0.
    pub value: u8,
    /// Number of different interfaces there are, 1 to [`INTERFACES_MAX`].
    /// Their numbers need not run from 0: see [`Configuration::numbers`].
    pub interfaces: u8,
    /// The speed it was read at.
    pub speed: Speed,
    /// The interface numbers, in ascending order.
    numbers: [u8; INTERFACES_MAX],
    /// The CDC descriptors of setting 0 of each, in the same order.
    cdc: [Cdc; INTERFACES_MAX],
    settings: [Setting; SETTINGS_MAX],
    settings_used: usize,
    endpoints: [Endpoint; ENDPOINTS_MAX],
    endpoints_used: usize,
    notes: Notes,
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

    /// The interface numbers there are, in ascending order.
    pub fn numbers(&self) -> &[u8] {
        &self.numbers[..usize::from(self.interfaces)]
    }

    /// The CDC descriptors of setting 0 of an interface.
    pub fn cdc(&self, number: u8) -> Cdc {
        self.numbers()
            .iter()
            .position(|&n| n == number)
            .map_or(Cdc::default(), |at| self.cdc[at])
    }

    /// The faults that were put right.
    pub fn notes(&self) -> impl Iterator<Item = Note> {
        let notes = self.notes.0;
        Note::ALL
            .into_iter()
            .filter(move |&n| notes & 1 << n as u8 != 0)
    }

    /// The endpoints of a setting of this configuration: none if the setting
    /// cannot be used, or is not a reference into this configuration.
    pub fn endpoints(&self, setting: &Setting) -> &[Endpoint] {
        let own = self.settings().iter().any(|s| core::ptr::eq(s, setting));
        if !own || setting.fault.is_some() {
            return &[];
        }
        self.all_endpoints(setting)
    }

    fn all_endpoints(&self, setting: &Setting) -> &[Endpoint] {
        let first = usize::from(setting.first);
        self.endpoints[..self.endpoints_used]
            .get(first..first + usize::from(setting.endpoints))
            .unwrap_or(&[])
    }

    /// Walks a configuration once. `bytes` is what the second read returned:
    /// what follows the total length is ignored, and if it is shorter than
    /// that, what came is parsed and a descriptor cut in half ends the walk.
    pub fn parse(bytes: &[u8], speed: Speed) -> Result<Configuration, Error> {
        let declared = usize::from(total_length(bytes)?);
        let short = bytes.len() < declared;
        let bytes = &bytes[..declared.min(bytes.len())];
        let total = bytes.len();
        if usize::from(bytes[0]) > total {
            return Err(Error::Short);
        }
        if bytes[5] == 0 {
            return Err(Error::ConfigurationValue);
        }
        let mut config = Configuration {
            value: bytes[5],
            interfaces: 0,
            speed,
            numbers: [0; INTERFACES_MAX],
            cdc: [Cdc::default(); INTERFACES_MAX],
            settings: [Setting::NONE; SETTINGS_MAX],
            settings_used: 0,
            endpoints: [Endpoint::NONE; ENDPOINTS_MAX],
            endpoints_used: 0,
            notes: Notes::default(),
        };
        if short {
            config.notes.add(Note::ShortRead);
        }
        // Endpoints the current setting still has to show.
        let mut owed = 0u8;
        // The last descriptor was a SuperSpeed endpoint that was taken.
        let mut companion_due = false;
        let mut at = usize::from(bytes[0]);
        while at < total {
            let rest = bytes.get(at..).ok_or(Error::Short)?;
            let length = usize::from(*rest.first().ok_or(Error::Short)?);
            if short && (rest.len() < 2 || length > rest.len()) {
                break;
            }
            let padding = rest.len() < 2 || rest.iter().all(|&b| b == 0);
            if padding && owed == 0 && !companion_due {
                config.notes.add(Note::TrailingBytes);
                break;
            }
            if length < 2 {
                return Err(Error::Length);
            }
            let d = rest.get(..length).ok_or(Error::Length)?;
            at += length;
            if core::mem::take(&mut companion_due) {
                if d[1] == kind::COMPANION {
                    if let Err(fault) = config.endpoints[config.endpoints_used - 1].companion(d) {
                        config.settings[config.settings_used - 1].fault = Some(fault);
                    }
                    continue;
                }
                config.notes.add(Note::NoCompanion);
            }
            match d[1] {
                kind::CONFIGURATION => return Err(Error::Type),
                kind::INTERFACE => {
                    if owed != 0 {
                        return Err(Error::EndpointCount);
                    }
                    config.add_setting(d)?;
                    owed = d[4];
                }
                kind::ENDPOINT => {
                    if config.settings_used == 0 {
                        return Err(Error::EndpointAddress);
                    }
                    if owed == 0 {
                        config.notes.add(Note::ExtraEndpoint);
                        continue;
                    }
                    owed -= 1;
                    config.add_endpoint(d)?;
                    companion_due = speed == Speed::Super;
                }
                kind::CLASS_INTERFACE => config.add_class_descriptor(d),
                _ => {}
            }
        }
        if owed != 0 {
            if !short {
                return Err(Error::EndpointCount);
            }
            // The read ended inside this setting.
            config.settings[config.settings_used - 1].fault = Some(Error::EndpointCount);
        }
        if companion_due {
            config.notes.add(Note::NoCompanion);
        }
        if config.interfaces == 0 {
            return Err(Error::Interfaces);
        }
        if config.interfaces != bytes[4] {
            config.notes.add(Note::InterfaceCount);
        }
        Ok(config)
    }

    fn add_setting(&mut self, d: &[u8]) -> Result<(), Error> {
        if d.len() < 9 {
            return Err(Error::Length);
        }
        let (number, alternate) = (d[2], d[3]);
        let used = usize::from(self.interfaces);
        match self.numbers().binary_search(&number) {
            Ok(_) => {
                if self.settings_of(number).any(|s| s.alternate == alternate) {
                    return Err(Error::Interfaces);
                }
            }
            Err(at) => {
                if alternate != 0 {
                    return Err(Error::Interfaces);
                }
                if used == INTERFACES_MAX {
                    return Err(Error::TooManyInterfaces);
                }
                self.numbers.copy_within(at..used, at + 1);
                self.cdc.copy_within(at..used, at + 1);
                self.numbers[at] = number;
                self.cdc[at] = Cdc::default();
                self.interfaces += 1;
            }
        }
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
            // At most ENDPOINTS_MAX, so it fits.
            first: self.endpoints_used as u8,
            endpoints: 0,
            fault: None,
        };
        self.settings_used += 1;
        Ok(())
    }

    fn add_class_descriptor(&mut self, d: &[u8]) {
        let Some(setting) = self.settings().last() else {
            return;
        };
        if setting.class != class::COMMUNICATIONS || setting.alternate != 0 {
            return;
        }
        if let Ok(at) = self.numbers().binary_search(&setting.number) {
            self.cdc[at].take(d);
        }
    }

    /// Adds an endpoint to the last setting.
    fn add_endpoint(&mut self, d: &[u8]) -> Result<(), Error> {
        if self.endpoints_used == ENDPOINTS_MAX {
            return Err(Error::TooManyEndpoints);
        }
        let (endpoint, fault) = Endpoint::parse(d, self.speed, &mut self.notes)?;
        let current = self.settings_used - 1;
        let number = self.settings[current].number;
        // Twice in one setting, or in two interfaces (USB2 9.6.3). Two
        // settings of one interface may share an address.
        for (index, other) in self.settings().iter().enumerate() {
            if (index == current || other.number != number)
                && self
                    .all_endpoints(other)
                    .iter()
                    .any(|e| e.address == endpoint.address)
            {
                return Err(Error::EndpointAddress);
            }
        }
        self.endpoints[self.endpoints_used] = endpoint;
        self.endpoints_used += 1;
        let setting = &mut self.settings[current];
        setting.endpoints += 1;
        setting.fault = setting.fault.or(fault);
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
