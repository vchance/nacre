//! Control requests: the eight bytes of the setup stage (USB2 9.3), and the
//! ones Nacre's programs send. A class driver's request passes
//! [`crate::filter`] whether it was built here or not.

/// `bmRequestType`: the direction, type and recipient together.
pub mod to {
    /// Standard, host to the device.
    pub const DEVICE: u8 = 0x00;
    /// Standard, host to an interface.
    pub const INTERFACE: u8 = 0x01;
    /// Standard, host to an endpoint.
    pub const ENDPOINT: u8 = 0x02;
    /// Class, host to an interface.
    pub const CLASS_INTERFACE: u8 = 0x21;
    /// Class, host to the device (a hub).
    pub const CLASS: u8 = 0x20;
    /// Class, host to something of the device (a hub's port).
    pub const CLASS_OTHER: u8 = 0x23;
    /// Set for device to host.
    pub const IN: u8 = 0x80;
}

/// `bRequest` of the standard requests (USB2 Table 9-4).
pub mod standard {
    /// `GET_STATUS`.
    pub const GET_STATUS: u8 = 0;
    /// `CLEAR_FEATURE`.
    pub const CLEAR_FEATURE: u8 = 1;
    /// `SET_FEATURE`.
    pub const SET_FEATURE: u8 = 3;
    /// `GET_DESCRIPTOR`.
    pub const GET_DESCRIPTOR: u8 = 6;
    /// `SET_CONFIGURATION`.
    pub const SET_CONFIGURATION: u8 = 9;
    /// `SET_INTERFACE`.
    pub const SET_INTERFACE: u8 = 11;
}

/// `bRequest` of the class requests that are sent.
pub mod class {
    /// BOT 3.1.
    pub const BULK_ONLY_RESET: u8 = 0xff;
    /// BOT 3.2.
    pub const GET_MAX_LUN: u8 = 0xfe;
    /// HID 7.2.2.
    pub const SET_REPORT: u8 = 0x09;
    /// HID 7.2.4.
    pub const SET_IDLE: u8 = 0x0a;
    /// HID 7.2.6.
    pub const SET_PROTOCOL: u8 = 0x0b;
    /// ECM 6.2.4.
    pub const SET_ETHERNET_PACKET_FILTER: u8 = 0x43;
    /// NCM 6.2.1.
    pub const GET_NTB_PARAMETERS: u8 = 0x80;
    /// NCM 6.2.
    pub const SET_NTB_FORMAT: u8 = 0x84;
    /// NCM 6.2.
    pub const GET_NTB_INPUT_SIZE: u8 = 0x85;
    /// NCM 6.2.
    pub const SET_NTB_INPUT_SIZE: u8 = 0x86;
    /// NCM 6.2.
    pub const GET_MAX_DATAGRAM_SIZE: u8 = 0x87;
    /// NCM 6.2.
    pub const SET_MAX_DATAGRAM_SIZE: u8 = 0x88;
}

/// The report type and id of a boot keyboard's lamps: output, id 0 (HID 7.2.1).
pub const OUTPUT_REPORT: u16 = 0x0200;
/// The packet filter's bits that have a meaning (ECM Table 8).
pub const PACKET_FILTER_BITS: u16 = 0x001f;
/// Bytes of the NCM parameter structure (NCM Table 6-3).
pub const NTB_PARAMETERS_BYTES: u16 = 28;

/// A setup packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    /// `bmRequestType`.
    pub request_type: u8,
    /// `bRequest`.
    pub request: u8,
    /// `wValue`.
    pub value: u16,
    /// `wIndex`.
    pub index: u16,
    /// `wLength`: bytes of the data stage.
    pub length: u16,
}

impl Setup {
    const fn new(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Setup {
        Setup {
            request_type,
            request,
            value,
            index,
            length,
        }
    }

    /// The eight bytes on the wire.
    pub fn to_bytes(self) -> [u8; 8] {
        let [v0, v1] = self.value.to_le_bytes();
        let [i0, i1] = self.index.to_le_bytes();
        let [l0, l1] = self.length.to_le_bytes();
        [self.request_type, self.request, v0, v1, i0, i1, l0, l1]
    }

    /// From the eight bytes. Every value is some setup packet.
    pub fn from_bytes(b: [u8; 8]) -> Setup {
        Setup::new(
            b[0],
            b[1],
            u16::from_le_bytes([b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
        )
    }

    /// The data stage goes from the device to the host.
    pub fn is_in(self) -> bool {
        self.request_type & to::IN != 0
    }

    /// `GET_DESCRIPTOR` of the device (`kind` 1), a configuration (2) or a
    /// string (3); `language` is 0 except for a string.
    pub const fn get_descriptor(kind: u8, number: u8, language: u16, length: u16) -> Setup {
        Setup::new(
            to::IN,
            standard::GET_DESCRIPTOR,
            (kind as u16) << 8 | number as u16,
            language,
            length,
        )
    }

    /// `SET_CONFIGURATION`. Only `xhci` sends it.
    pub const fn set_configuration(value: u8) -> Setup {
        Setup::new(to::DEVICE, standard::SET_CONFIGURATION, value as u16, 0, 0)
    }

    /// `SET_INTERFACE`.
    pub const fn set_interface(interface: u8, alternate: u8) -> Setup {
        Setup::new(
            to::INTERFACE,
            standard::SET_INTERFACE,
            alternate as u16,
            interface as u16,
            0,
        )
    }

    /// `CLEAR_FEATURE(ENDPOINT_HALT)`. Only `xhci` sends it, for the pipe
    /// session's `CLEAR`.
    pub const fn clear_halt(endpoint: u8) -> Setup {
        Setup::new(to::ENDPOINT, standard::CLEAR_FEATURE, 0, endpoint as u16, 0)
    }

    /// `GET_STATUS` of the device.
    pub const fn get_status() -> Setup {
        Setup::new(to::IN, standard::GET_STATUS, 0, 0, 2)
    }

    const fn class_out(request: u8, value: u16, interface: u8, length: u16) -> Setup {
        Setup::new(
            to::CLASS_INTERFACE,
            request,
            value,
            interface as u16,
            length,
        )
    }

    const fn class_in(request: u8, value: u16, interface: u8, length: u16) -> Setup {
        Setup::new(
            to::CLASS_INTERFACE | to::IN,
            request,
            value,
            interface as u16,
            length,
        )
    }

    /// Bulk-Only Mass Storage Reset.
    pub const fn bulk_only_reset(interface: u8) -> Setup {
        Setup::class_out(class::BULK_ONLY_RESET, 0, interface, 0)
    }

    /// Get Max LUN.
    pub const fn get_max_lun(interface: u8) -> Setup {
        Setup::class_in(class::GET_MAX_LUN, 0, interface, 1)
    }

    /// `SET_PROTOCOL` to the boot protocol.
    pub const fn set_boot_protocol(interface: u8) -> Setup {
        Setup::class_out(class::SET_PROTOCOL, 0, interface, 0)
    }

    /// `SET_IDLE` for all reports; `duration` in 4 ms, 0 for on change only.
    pub const fn set_idle(interface: u8, duration: u8) -> Setup {
        Setup::class_out(class::SET_IDLE, (duration as u16) << 8, interface, 0)
    }

    /// `SET_REPORT` of the one byte of lamps.
    pub const fn set_lamps(interface: u8) -> Setup {
        Setup::class_out(class::SET_REPORT, OUTPUT_REPORT, interface, 1)
    }

    /// `SetEthernetPacketFilter`.
    pub const fn set_packet_filter(interface: u8, filter: u16) -> Setup {
        Setup::class_out(class::SET_ETHERNET_PACKET_FILTER, filter, interface, 0)
    }

    /// `GET_NTB_PARAMETERS`.
    pub const fn get_ntb_parameters(interface: u8) -> Setup {
        Setup::class_in(
            class::GET_NTB_PARAMETERS,
            0,
            interface,
            NTB_PARAMETERS_BYTES,
        )
    }

    /// `SET_NTB_FORMAT`: 0 for NTB-16, 1 for NTB-32.
    pub const fn set_ntb_format(interface: u8, format: u16) -> Setup {
        Setup::class_out(class::SET_NTB_FORMAT, format, interface, 0)
    }

    /// `GET_NTB_INPUT_SIZE`, of 4 or 8 bytes.
    pub const fn get_ntb_input_size(interface: u8, length: u16) -> Setup {
        Setup::class_in(class::GET_NTB_INPUT_SIZE, 0, interface, length)
    }

    /// `SET_NTB_INPUT_SIZE`, of 4 or 8 bytes.
    pub const fn set_ntb_input_size(interface: u8, length: u16) -> Setup {
        Setup::class_out(class::SET_NTB_INPUT_SIZE, 0, interface, length)
    }

    /// `GET_MAX_DATAGRAM_SIZE`.
    pub const fn get_max_datagram_size(interface: u8) -> Setup {
        Setup::class_in(class::GET_MAX_DATAGRAM_SIZE, 0, interface, 2)
    }

    /// `SET_MAX_DATAGRAM_SIZE`.
    pub const fn set_max_datagram_size(interface: u8) -> Setup {
        Setup::class_out(class::SET_MAX_DATAGRAM_SIZE, 0, interface, 2)
    }
}
