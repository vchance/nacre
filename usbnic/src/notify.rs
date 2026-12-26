//! The notifications of an adapter's interrupt endpoint (`CDC` 6.3, `ECM`
//! 6.3, `NCM` 6.3): whether the link is up, and how fast it is.
//!
//! The driver posts transfers of one packet each, so that a transfer never
//! waits for more than the device sends, and [`Reader::feed`] puts a
//! notification together from them. A packet shorter than the endpoint's ends
//! whatever was being read (`USB2` 5.7.3).

/// Bytes of a notification's head.
const HEAD: usize = 8;
/// Bytes of the longest notification read: a speed change.
const WHOLE: usize = HEAD + 8;
/// `bmRequestType` of every notification of an interface.
const REQUEST_TYPE: u8 = 0xa1;
/// `NETWORK_CONNECTION` (`CDC` Table 20).
const CONNECTION: u8 = 0x00;
/// `CONNECTION_SPEED_CHANGE`.
const SPEED: u8 = 0x2a;

/// What a notification said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The link is up or down.
    Link(bool),
    /// The speed of the link, in bits a second (`CDC` 6.3.3, errata 1: the
    /// direction towards the host first).
    Speed {
        /// Towards the host.
        down: u32,
        /// From the host.
        up: u32,
    },
}

/// Puts notifications together. A function of the adapter's one interrupt
/// endpoint and of its communications interface.
#[derive(Clone, Copy, Debug)]
pub struct Reader {
    interface: u8,
    packet: usize,
    bytes: [u8; WHOLE],
    have: usize,
    /// What came is not a notification this reads: nothing until a short
    /// packet.
    skip: bool,
}

impl Reader {
    /// For notifications of `interface` on an endpoint of `packet` bytes a
    /// packet.
    pub fn new(interface: u8, packet: u16) -> Reader {
        Reader {
            interface,
            packet: usize::from(packet).max(1),
            bytes: [0; WHOLE],
            have: 0,
            skip: false,
        }
    }

    /// Takes one packet, the data of one transfer.
    pub fn feed(&mut self, packet: &[u8]) -> Option<Event> {
        let short = packet.len() < self.packet;
        let event = if self.skip { None } else { self.take(packet) };
        if short {
            self.have = 0;
            self.skip = false;
        }
        event
    }

    fn take(&mut self, packet: &[u8]) -> Option<Event> {
        let room = WHOLE - self.have;
        let taken = packet.len().min(room);
        self.bytes[self.have..self.have + taken].copy_from_slice(&packet[..taken]);
        self.have += taken;
        if self.have < HEAD {
            return None;
        }
        let [kind, code, v0, v1, i0, i1, l0, l1, data @ ..] = self.bytes;
        let length = usize::from(u16::from_le_bytes([l0, l1]));
        if kind != REQUEST_TYPE {
            // Not one: its end is a short packet.
            self.have = 0;
            self.skip = true;
            return None;
        }
        // One longer than is kept never becomes whole: the short packet that
        // ends it starts the next.
        if self.have < HEAD + length {
            return None;
        }
        self.have = 0;
        if u16::from_le_bytes([i0, i1]) != u16::from(self.interface) {
            return None;
        }
        let value = u16::from_le_bytes([v0, v1]);
        match (code, length) {
            (CONNECTION, 0) if value <= 1 => Some(Event::Link(value == 1)),
            (SPEED, 8) => {
                let [d0, d1, d2, d3, u0, u1, u2, u3] = data;
                Some(Event::Speed {
                    down: u32::from_le_bytes([d0, d1, d2, d3]),
                    up: u32::from_le_bytes([u0, u1, u2, u3]),
                })
            }
            _ => None,
        }
    }
}
