//! The sans-I/O core of the `net` service (docs/design-network.md 5.3, 6):
//! ARP, IPv4, ICMP echo, UDP sockets, sessions and grants, with no clock, no
//! randomness and no memory of its own beyond what it is told. The caller
//! passes `now` (milliseconds), a 32-byte key from the entropy source, the
//! frames the device delivered and the requests clients wrote; it gets back
//! frames to send, datagrams to hand to clients and completions to post.
//!
//! Stage N3 has UDP and ICMP echo only. A static address is given at the
//! start; the DHCP client (N4) will set it. TCP (N5) will use [`IsnKey`]
//! from [`Stack::isn_key`].

use crate::arp_cache::ArpCache;
use crate::grant::{Spec, Tree};
use crate::proto::{Status, HANDLES};
use crate::tcp::IsnKey;
use crate::{Ipv4Addr, Mac};

pub const SESSIONS: usize = 10;
pub const GRANTS_PER_SESSION: usize = 8;
/// Receive buffers one socket may have posted.
pub const POSTED: usize = 4;
/// Frames held for ARP.
pub const HELD: usize = 8;
/// Frames ready to send.
pub const OUT: usize = 8;
pub const PINGS: usize = 4;
/// Completions that can wait. Every one answers a request that is
/// outstanding, and outstanding requests are bounded by `SESSIONS * HANDLES *
/// POSTED + HELD + PINGS`, which is under this.
pub const EVENTS: usize = 512;
/// The virtio-net header the service puts in front of every frame: all zero
/// (no checksum offload, no GSO), and the driver does not look at it.
pub const HEADER: usize = 12;
pub const TX_HEADER: [u8; HEADER] = [0; HEADER];
/// How long a ping waits.
pub const PING_TIMEOUT_MS: u64 = 3_000;

/// Whether `header` is the one header the stack writes: 12 bytes, all zero.
/// A nonzero `flags` or `gso_type` would ask the device for an offload that
/// was never negotiated (design 4.4).
pub fn tx_header_valid(header: &[u8]) -> bool {
    let _ = header;
    todo!()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub mac: Mac,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A send that was held for ARP, finished.
    Send(Status),
    /// A ping answered (`Ok`) or not.
    Ping { status: Status, rtt_ms: u32 },
    /// A posted receive buffer given back unused.
    Recv(Status),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub session: usize,
    pub tag: u64,
    pub kind: Kind,
}

/// A datagram for a client: copy `payload` to `offset` in the session's pool
/// and complete the receive `tag`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery<'f> {
    pub session: usize,
    pub handle: u16,
    pub tag: u64,
    pub offset: u64,
    pub from: (Ipv4Addr, u16),
    /// At most the posted buffer's size.
    pub payload: &'f [u8],
    /// The datagram was longer than the buffer.
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// Queued to go out now.
    Done,
    /// Held for ARP; an [`Event`] will say how it ended.
    Pending,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub rx_frames: u64,
    pub rx_malformed: u64,
    pub rx_fragments: u64,
    pub rx_bad_checksum: u64,
    pub rx_not_for_us: u64,
    pub rx_no_socket: u64,
    pub rx_no_buffer: u64,
    pub rx_denied: u64,
    pub tx_frames: u64,
    pub arp_replies: u64,
    pub echo_replies: u64,
    pub echo_limited: u64,
    pub unreachable_sent: u64,
    pub unreachable_limited: u64,
    pub events_lost: u64,
}

pub struct Stack {
    _private: (),
    _arp: ArpCache,
    _grants: Tree,
}

impl Stack {
    pub fn new(config: Config, key: [u8; 32]) -> Stack {
        let _ = (config, key);
        todo!()
    }
    pub fn isn_key(&self) -> IsnKey {
        todo!()
    }
    pub fn config(&self) -> Config {
        todo!()
    }
    pub fn link(&mut self, up: bool) {
        let _ = up;
        todo!()
    }
    pub fn gone(&mut self) {
        todo!()
    }
    pub fn grants(&self) -> &Tree {
        todo!()
    }
    pub fn root_badge(&self) -> u64 {
        todo!()
    }
    pub fn open_session(&mut self, badge: u64) -> Result<(usize, u64), Status> {
        let _ = badge;
        todo!()
    }
    pub fn add_grant(&mut self, session: usize, token: u64, badge: u64) -> Result<(), Status> {
        let _ = (session, token, badge);
        todo!()
    }
    pub fn close_session(&mut self, session: usize, token: u64) -> Result<(), Status> {
        let _ = (session, token);
        todo!()
    }
    pub fn drop_session(&mut self, session: usize) {
        let _ = session;
        todo!()
    }
    pub fn derive(&mut self, badge: u64, words: [u64; 4]) -> Result<u64, Status> {
        let _ = (badge, words);
        todo!()
    }
    pub fn revoke(&mut self, badge: u64, child: u32) -> Result<(), Status> {
        let _ = (badge, child);
        todo!()
    }
    pub fn info(&self, badge: u64) -> Result<(Spec, u32, u32), Status> {
        let _ = badge;
        todo!()
    }
    pub fn udp_open(&mut self, session: usize, grant: u64, local_port: u16, peer: Option<(Ipv4Addr, u16)>) -> Result<u16, Status> {
        let _ = (session, grant, local_port, peer);
        todo!()
    }
    pub fn send_to(&mut self, now: u64, session: usize, handle: u16, to: Option<(Ipv4Addr, u16)>, payload: &[u8], tag: u64) -> Result<Sent, Status> {
        let _ = (now, session, handle, to, payload, tag);
        todo!()
    }
    pub fn recv(&mut self, session: usize, handle: u16, tag: u64, offset: u64, capacity: u32) -> Result<(), Status> {
        let _ = (session, handle, tag, offset, capacity);
        todo!()
    }
    pub fn close(&mut self, session: usize, handle: u16) -> Result<(), Status> {
        let _ = (session, handle);
        todo!()
    }
    pub fn ping(&mut self, now: u64, session: usize, grant: u64, dst: Ipv4Addr, seq: u16, payload: &[u8], tag: u64) -> Result<Sent, Status> {
        let _ = (now, session, grant, dst, seq, payload, tag);
        todo!()
    }
    pub fn receive<'f>(&mut self, now: u64, frame: &'f [u8]) -> Option<Delivery<'f>> {
        let _ = (now, frame);
        todo!()
    }
    pub fn transmit(&mut self, now: u64, buf: &mut [u8]) -> Option<usize> {
        let _ = (now, buf);
        todo!()
    }
    pub fn poll(&mut self, now: u64) {
        let _ = now;
        todo!()
    }
    pub fn next_deadline(&self) -> Option<u64> {
        todo!()
    }
    pub fn event(&mut self) -> Option<Event> {
        todo!()
    }
    pub fn stats(&self) -> &Stats {
        todo!()
    }
    pub fn session_open(&self, session: usize) -> bool {
        let _ = session;
        todo!()
    }
    pub fn sockets_open(&self) -> usize {
        todo!()
    }
    pub fn _handles() -> usize {
        HANDLES
    }
}
