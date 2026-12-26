//! A fake adapter for the host tests: it answers the control requests of one
//! device from tables, and can be told to fail or to leave.

use nacre_usb::Speed;
use nacre_usb::request::{Setup, class, standard, to};
use std::vec;
use std::vec::Vec;

use crate::{Pipe, PipeError};

pub const MAC_TEXT: &str = "02AABBCCDDEE";
pub const MAC: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
/// The string the Ethernet descriptor names.
const MAC_STRING: u8 = 3;

/// What an interface descriptor and its followers are made of.
pub fn interface(number: u8, alternate: u8, endpoints: u8, class: u8, subclass: u8, protocol: u8) -> Vec<u8> {
    vec![9, 4, number, alternate, endpoints, class, subclass, protocol, 0]
}

pub fn endpoint(address: u8, attributes: u8, packet: u16) -> Vec<u8> {
    let [low, high] = packet.to_le_bytes();
    vec![7, 5, address, attributes, low, high, 8]
}

fn configuration(value: u8, interfaces: u8, body: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = body.concat();
    let [low, high] = (9u16 + body.len() as u16).to_le_bytes();
    let mut out = vec![9, 2, low, high, interfaces, value, 0, 0x80, 50];
    out.extend(body);
    out
}

/// The shape of the adapter.
#[derive(Clone, Copy)]
pub struct Shape {
    pub ncm: bool,
    /// The data interface has its endpoints in setting 0 and no other.
    pub only_setting: bool,
    pub notify: bool,
    /// Bulk packet size: 512 is high speed.
    pub packet: u16,
}

pub const ECM: Shape = Shape { ncm: false, only_setting: false, notify: true, packet: 512 };
pub const NCM: Shape = Shape { ncm: true, only_setting: false, notify: true, packet: 512 };

/// A configuration of value `value` with the adapter on interfaces 0 and 1.
pub fn adapter_configuration(value: u8, shape: Shape) -> Vec<u8> {
    let subclass = if shape.ncm { 0x0d } else { 0x06 };
    let mut body = vec![
        interface(0, 0, u8::from(shape.notify), 2, subclass, 0),
        vec![5, 0x24, 0x00, 0x10, 0x01],
        vec![5, 0x24, 0x06, 0, 1],
        // Largest segment 1514.
        vec![13, 0x24, 0x0f, MAC_STRING, 0, 0, 0, 0, 0xea, 0x05, 0, 0, 0],
    ];
    if shape.ncm {
        body.push(vec![6, 0x24, 0x1a, 0x00, 0x01, 0x00]);
    }
    if shape.notify {
        body.push(endpoint(0x81, 3, 16));
    }
    let protocol = u8::from(shape.ncm);
    let pair = [endpoint(0x82, 2, shape.packet), endpoint(0x03, 2, shape.packet)];
    if shape.only_setting {
        body.push(interface(1, 0, 2, 0x0a, 0, protocol));
        body.extend(pair);
    } else {
        body.push(interface(1, 0, 0, 0x0a, 0, protocol));
        body.push(interface(1, 1, 2, 0x0a, 0, protocol));
        body.extend(pair);
    }
    configuration(value, 2, &body)
}

/// Another configuration, with nothing that is served.
pub fn vendor_configuration(value: u8) -> Vec<u8> {
    configuration(value, 1, &[interface(0, 0, 0, 0xff, 0, 0)])
}

/// `GET_NTB_PARAMETERS` of a plain device.
pub fn parameters(in_max: u32, out_max: u32, divisor: u16, remainder: u16, alignment: u16, datagrams: u16) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(28u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(in_max.to_le_bytes());
    out.extend([4, 0, 0, 0, 4, 0, 0, 0]);
    out.extend(out_max.to_le_bytes());
    for word in [divisor, remainder, alignment, datagrams] {
        out.extend(word.to_le_bytes());
    }
    out
}

fn string(units: &[u16]) -> Vec<u8> {
    let mut out = vec![2 + 2 * units.len() as u8, 3];
    out.extend(units.iter().flat_map(|u| u.to_le_bytes()));
    out
}

pub struct Fake {
    pub speed: Speed,
    pub device: Vec<u8>,
    pub configurations: Vec<Vec<u8>>,
    pub mac: Vec<u8>,
    pub parameters: Vec<u8>,
    /// Every control request but the reading of descriptors, and every
    /// clearing (as a request of code `CLEAR`).
    pub log: Vec<(u8, u16, u16, Vec<u8>)>,
    /// Requests of this code fail like this.
    pub fails: Vec<(u8, PipeError)>,
    /// Requests still answered before the device leaves.
    pub leaves_after: Option<usize>,
    pub now: u64,
    /// Time each request and clearing takes.
    pub slow: u64,
}

pub const CLEAR: u8 = 0xfe;

impl Fake {
    pub fn new(shape: Shape) -> Fake {
        let speed = if shape.packet == 64 { Speed::Full } else { Speed::High };
        // USB 2.0, class per interface, endpoint 0 of 64 bytes, two
        // configurations.
        let device = vec![18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 1, 2, 4, 2];
        Fake {
            speed,
            device,
            configurations: vec![vendor_configuration(2), adapter_configuration(1, shape)],
            mac: string(&MAC_TEXT.encode_utf16().collect::<Vec<_>>()),
            parameters: parameters(32768, 32768, 4, 2, 4, 0),
            log: Vec::new(),
            fails: Vec::new(),
            leaves_after: None,
            now: 0,
            slow: 1_000_000,
        }
    }

    fn step(&mut self, timeout_ns: u64) -> Result<(), PipeError> {
        assert!(timeout_ns > 0 && timeout_ns <= crate::CONTROL_PATIENCE_NS);
        self.now += self.slow.min(timeout_ns);
        if self.slow > timeout_ns {
            return Err(PipeError::Timeout);
        }
        match &mut self.leaves_after {
            Some(0) => Err(PipeError::Gone),
            Some(n) => {
                *n -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn failure(&self, code: u8) -> Result<(), PipeError> {
        self.fails.iter().find(|(c, _)| *c == code).map_or(Ok(()), |&(_, e)| Err(e))
    }

    /// The codes of the requests since the last call.
    pub fn take_log(&mut self) -> Vec<(u8, u16, u16, Vec<u8>)> {
        std::mem::take(&mut self.log)
    }
}

impl Pipe for Fake {
    fn control(&mut self, setup: Setup, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        assert_eq!(usize::from(setup.length), data.len(), "{setup:?}");
        self.step(timeout_ns)?;
        let answer = |data: &mut [u8], from: &[u8]| {
            let n = data.len().min(from.len());
            data[..n].copy_from_slice(&from[..n]);
            n
        };
        if setup.request_type == to::IN && setup.request == standard::GET_DESCRIPTOR {
            let [number, kind] = setup.value.to_le_bytes();
            self.failure(standard::GET_DESCRIPTOR)?;
            return Ok(match (kind, number) {
                (1, 0) => answer(data, &self.device),
                (2, n) => answer(data, self.configurations.get(usize::from(n)).ok_or(PipeError::Stall)?),
                (3, 0) => answer(data, &string(&[0x0409])),
                (3, MAC_STRING) => {
                    assert_eq!(setup.index, 0x0409);
                    answer(data, &self.mac)
                }
                _ => return Err(PipeError::Stall),
            });
        }
        let sent = if setup.is_in() { Vec::new() } else { data.to_vec() };
        self.log.push((setup.request, setup.value, setup.index, sent));
        self.failure(setup.request)?;
        Ok(match setup.request {
            class::GET_NTB_PARAMETERS => answer(data, &self.parameters),
            _ => data.len(),
        })
    }

    fn clear_halt(&mut self, endpoint: u8, timeout_ns: u64) -> Result<(), PipeError> {
        self.step(timeout_ns)?;
        self.log.push((CLEAR, 0, u16::from(endpoint), Vec::new()));
        self.failure(CLEAR)
    }

    fn now_ns(&mut self) -> u64 {
        self.now
    }
}
