//! The control requests a class driver may send (section 5.3). `xhci` keeps a
//! [`Session`] for each grant and asks [`Session::permit`] about every one. It is a list of what is allowed:
//! anything not named here is refused.
//!
//! | Request | To | Values |
//! |---|---|---|
//! | `GET_DESCRIPTOR` | the device | device (index 0, 18 bytes); a configuration that exists; a string (255 bytes) |
//! | `GET_STATUS` | the device, an own interface, an own endpoint of a setting that is selected | 2 bytes |
//! | `SET_INTERFACE` | an own interface | a setting of the grant; `xhci` carries it out |
//! | Bulk-only reset, Get Max LUN | storage | |
//! | `SET_PROTOCOL` (boot only), `SET_IDLE`, `SET_REPORT` (the lamps) | keyboard | |
//! | `SET_PROTOCOL` (boot only) | mouse | |
//! | `SetEthernetPacketFilter` | ECM, NCM | the five bits |
//! | `GET_NTB_PARAMETERS`, the NTB format and input size, the datagram size | NCM | |
//!
//! So never `SET_ADDRESS`, `SET_CONFIGURATION`, `CLEAR_FEATURE` or
//! `SET_FEATURE` (a halt is cleared by the session's `CLEAR`), another
//! interface or endpoint, a vendor's request, or a class request not named:
//! among these `SET_NET_ADDRESS`, which would change the adapter's address.
//! A hub has no class driver and may send nothing.

use crate::CONFIGURATION_MAX;
use crate::bind::{Grant, Kind};
use crate::descriptor::{DEVICE_BYTES, Endpoint, kind as descriptor};
use crate::request::{self, Setup, class, standard, to};

/// What `xhci` does with an allowed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permit {
    /// Send it as it is.
    Send,
    /// `SET_INTERFACE`: the controller's endpoints must change with it.
    Select {
        /// Interface.
        interface: u8,
        /// Alternate setting.
        alternate: u8,
    },
}

/// The request is not allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

/// Longest string descriptor.
const STRING_BYTES: u16 = 255;

/// A grant in use: the grant, and which setting an adapter's data interface
/// is in. `xhci` holds it, and ends it when the device is reset.
///
/// Not `Copy`: a stale copy would keep an old setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    grant: Grant,
    /// The data interface's setting: 0 after `SET_CONFIGURATION`.
    selected: u8,
}

impl Session {
    /// As a class driver finds it: the grant's own interface in the grant's
    /// setting, which `xhci` has selected, and a data interface in setting 0.
    pub fn new(grant: Grant) -> Session {
        Session { grant, selected: 0 }
    }

    /// The grant.
    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    /// `xhci` has carried out a `SET_INTERFACE`. False, and nothing changes,
    /// if the grant does not allow it.
    pub fn select(&mut self, interface: u8, alternate: u8) -> bool {
        let allowed = self.grant.may_select(interface, alternate);
        if allowed && self.grant.data().is_some_and(|(n, _)| n == interface) {
            self.selected = alternate;
        }
        allowed
    }

    /// The endpoint of this address, if it is the session's and its setting
    /// is selected: what `IN`, `OUT` and `CLEAR` may name.
    pub fn endpoint(&self, address: u8) -> Option<&Endpoint> {
        let main = self
            .grant
            .endpoints_in(self.grant.interface(), self.grant.alternate());
        let data = self
            .grant
            .data()
            .into_iter()
            .flat_map(|(n, _)| self.grant.endpoints_in(n, self.selected));
        main.chain(data).find(|e| e.address == address)
    }

    /// Whether this session may send `setup`, with `room` bytes of pool for
    /// its data stage. `setup` must be `xhci`'s own copy, and that copy what
    /// is sent.
    pub fn permit(&self, setup: Setup, room: usize) -> Result<Permit, Refused> {
        let Setup {
            request_type,
            request,
            value,
            index,
            length,
        } = setup;
        let grant = &self.grant;
        if grant.kind() == Kind::Hub || usize::from(length) > room {
            return Err(Refused);
        }
        // An interface in `wIndex` has a high byte of 0 (USB2 9.3.4).
        let interface = u8::try_from(index).ok();
        let permit = match (request_type, request) {
            (to::IN, standard::GET_DESCRIPTOR) => {
                let [low, high] = value.to_le_bytes();
                let fits = match high {
                    descriptor::DEVICE => {
                        low == 0 && index == 0 && usize::from(length) <= DEVICE_BYTES
                    }
                    descriptor::CONFIGURATION => {
                        low < grant.configurations()
                            && index == 0
                            && usize::from(length) <= CONFIGURATION_MAX
                    }
                    descriptor::STRING => length <= STRING_BYTES,
                    _ => false,
                };
                fits.then_some(Permit::Send)
            }
            (to::IN, standard::GET_STATUS) => {
                (value == 0 && index == 0 && length == 2).then_some(Permit::Send)
            }
            (t, standard::GET_STATUS) if t == to::IN | to::INTERFACE => {
                let own = interface.is_some_and(|i| grant.owns(i));
                (own && value == 0 && length == 2).then_some(Permit::Send)
            }
            (t, standard::GET_STATUS) if t == to::IN | to::ENDPOINT => {
                let own = interface.is_some_and(|e| self.endpoint(e).is_some());
                (own && value == 0 && length == 2).then_some(Permit::Send)
            }
            (to::INTERFACE, standard::SET_INTERFACE) => match (interface, u8::try_from(value)) {
                (Some(interface), Ok(alternate))
                    if length == 0 && grant.may_select(interface, alternate) =>
                {
                    Some(Permit::Select {
                        interface,
                        alternate,
                    })
                }
                _ => None,
            },
            (t, _) if t & !to::IN == to::CLASS_INTERFACE => (index == u16::from(grant.interface())
                && self.class_request(setup))
            .then_some(Permit::Send),
            _ => None,
        };
        permit.ok_or(Refused)
    }

    /// A class request to the grant's own interface.
    fn class_request(&self, setup: Setup) -> bool {
        let Setup {
            request,
            value,
            length,
            ..
        } = setup;
        let is_in = setup.is_in();
        let kind = self.grant.kind();
        let network = matches!(kind, Kind::Ecm | Kind::Ncm);
        let ncm = kind == Kind::Ncm;
        match (request, is_in) {
            (class::BULK_ONLY_RESET, false) => kind == Kind::Storage && value == 0 && length == 0,
            (class::GET_MAX_LUN, true) => kind == Kind::Storage && value == 0 && length == 1,
            (class::SET_PROTOCOL, false) => matches!(kind, Kind::Keyboard | Kind::Mouse) && value == 0 && length == 0,
            // The low byte is a report id; a boot keyboard has none.
            (class::SET_IDLE, false) => kind == Kind::Keyboard && value & 0xff == 0 && length == 0,
            (class::SET_REPORT, false) => {
                kind == Kind::Keyboard && value == request::OUTPUT_REPORT && length == 1
            }
            (class::SET_ETHERNET_PACKET_FILTER, false) => {
                network && value & !request::PACKET_FILTER_BITS == 0 && length == 0
            }
            (class::GET_NTB_PARAMETERS, true) => {
                ncm && value == 0 && length == request::NTB_PARAMETERS_BYTES
            }
            (class::SET_NTB_FORMAT, false) => ncm && value <= 1 && length == 0,
            (class::GET_NTB_INPUT_SIZE, true) | (class::SET_NTB_INPUT_SIZE, false) => {
                ncm && value == 0 && matches!(length, 4 | 8)
            }
            (class::GET_MAX_DATAGRAM_SIZE, true) | (class::SET_MAX_DATAGRAM_SIZE, false) => {
                ncm && value == 0 && length == 2
            }
            _ => false,
        }
    }
}
