//! What of USB is pure code (`docs/design-usb.md`, stage U1): the descriptors
//! a device sends ([`descriptor`]), the control requests a host sends
//! ([`request`]), what is bound to which class driver ([`bind`]) and what a
//! class driver may then send ([`filter`]). Nothing here touches a controller
//! or makes a system call.
//!
//! Written from the documents of the USB Implementers Forum: "Universal Serial
//! Bus Specification", revision 2.0, chapter 9 (cited as `USB2`); "Universal
//! Serial Bus 3.2 Specification", revision 1.1, chapter 9 (`USB3`); "Mass
//! Storage Class Bulk-Only Transport", 1.0 (`BOT`); "Device Class Definition
//! for Human Interface Devices", 1.11 (`HID`); "Class Definitions for
//! Communications Devices", 1.2 (`CDC`), with its subclass documents for the
//! Ethernet Control Model, 1.2 (`ECM`), and the Network Control Model, 1.0
//! (`NCM`). No GPL source was read.
//!
//! # What of the device is believed
//!
//! A hostile device writes every byte of every descriptor. So:
//!
//! | The device says | What is done |
//! |---|---|
//! | A length | used only after it was checked against the bytes there are; 0 and 1 are refused |
//! | A total length | at most [`CONFIGURATION_MAX`], and no more than the bytes read |
//! | A number of interfaces, endpoints, alternate settings | counted, compared, and limited ([`INTERFACES_MAX`], [`SETTINGS_MAX`], [`ENDPOINTS_MAX`]) |
//! | An interface number, endpoint address or packet size | refused if it is not one the specification allows, or appears twice |
//! | A descriptor of a type not known here | skipped by its length |
//! | A class | decides what is *asked of* the rule in [`bind`], never what the rule answers |
//! | A string | cut to 32 printable ASCII characters ([`descriptor::Name`]); decides nothing |
//! | Its vendor and product ids | decide nothing |
//!
//! A configuration that breaks a rule is refused whole, and the device with
//! it ([`bind::choose`]). A class's own descriptor that is wrong costs that
//! function only.
//!
//! Nothing allocates: every table has a fixed size, and every walk goes
//! forward by at least two bytes a step.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod bind;
pub mod descriptor;
pub mod filter;
pub mod request;

/// Bytes of a configuration with all that follows it, at most.
pub const CONFIGURATION_MAX: usize = 4096;
/// Interfaces of a configuration, at most.
pub const INTERFACES_MAX: usize = 8;
/// Interface descriptors of a configuration, alternate settings included, at
/// most.
pub const SETTINGS_MAX: usize = 16;
/// Endpoint descriptors of a configuration, all alternate settings together,
/// at most.
pub const ENDPOINTS_MAX: usize = 16;
/// Configurations of a device, at most.
pub const CONFIGURATIONS_MAX: u8 = 8;

/// The speed a port gave its device. It decides which packet sizes and
/// intervals are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    /// 1.5 Mbit/s.
    Low,
    /// 12 Mbit/s.
    Full,
    /// 480 Mbit/s.
    High,
    /// 5 Gbit/s and faster.
    Super,
}
