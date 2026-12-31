//! PCI Express enumeration (docs/iommu.md, build order step 1), portable and
//! without `unsafe`: the caller supplies access to configuration space, so the
//! same code runs on the host against made-up devices.
//!
//! It finds the configuration space ([`mcfg`], [`device_tree_hosts`]), walks
//! the hierarchy ([`enumerate`]), and reads BARs ([`read_bars`],
//! [`size_bars`]) and capability lists ([`capabilities`]). It decides nothing
//! about who gets a device.
//!
//! Every value read is treated as untrusted: all walks are bounded, and a
//! broken or hostile device can at worst be misdescribed. What comes out
//! (BAR addresses and sizes, capability offsets) is still the device's word
//! and must be checked against the host bridge's windows before use.
#![no_std]
#![forbid(unsafe_code)]

mod bar;
mod cap;
mod dt;
mod ecam;
mod placement;
mod scan;

pub use bar::{Bar, BarKind, Bars, read_bars, size_bars};
pub use cap::{
    Capability, Express, ExtendedCapability, Msi, MsiX, PortType, VirtioCapability, VirtioKind,
    arm_message, capabilities, disarm_messages, enable_msix, express, extended_capabilities,
    find_capability, msi, msix, virtio, virtio_of, MessageKind, MessagePlace,
};
pub use dt::{Host, Space, WINDOWS, Window, device_tree_hosts};
pub use ecam::{Ecam, mcfg};
pub use placement::{Refusal, Span, at_most, command_after, judge, judge_met, ram_like, unmeasured_beside};
pub use scan::{Below, Function, Header, enumerate, enumerate_every_bus};

/// A function's address: segment (domain), bus, device and function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address {
    segment: u16,
    bus: u8,
    devfn: u8,
}

impl Address {
    /// `None` if `device` is above 31 or `function` above 7.
    pub const fn new(segment: u16, bus: u8, device: u8, function: u8) -> Option<Address> {
        if device < 32 && function < 8 {
            Some(Address {
                segment,
                bus,
                devfn: device << 3 | function,
            })
        } else {
            None
        }
    }

    pub const fn segment(self) -> u16 {
        self.segment
    }

    pub const fn bus(self) -> u8 {
        self.bus
    }

    pub const fn device(self) -> u8 {
        self.devfn >> 3
    }

    pub const fn function(self) -> u8 {
        self.devfn & 7
    }

    /// Bus, device and function as an IOMMU sees them.
    pub const fn requester_id(self) -> u16 {
        (self.bus as u16) << 8 | self.devfn as u16
    }
}

/// Reading configuration space, a dword at a time.
///
/// `offset` is a multiple of 4 below 4096. A function that is not there, or a
/// register that cannot be reached, reads as all ones, as the hardware does.
pub trait ConfigRead {
    fn read(&self, at: Address, offset: u16) -> u32;
}

/// Writing configuration space. Only BAR sizing needs it.
pub trait ConfigWrite: ConfigRead {
    fn write(&mut self, at: Address, offset: u16, value: u32);
}

/// Register offsets of the configuration header.
mod reg {
    pub const ID: u16 = 0x00;
    /// Command in the low half, status in the high half.
    pub const COMMAND: u16 = 0x04;
    pub const CLASS: u16 = 0x08;
    /// Header type in the third byte.
    pub const HEADER: u16 = 0x0c;
    pub const BAR0: u16 = 0x10;
    pub const BUSES: u16 = 0x18;
    pub const SUBSYSTEM: u16 = 0x2c;
    pub const CAPABILITIES: u16 = 0x34;
}
