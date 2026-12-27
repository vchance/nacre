//! The client protocol of the `net` service (docs/design-network.md 6.3):
//! what a program writes into its session's ring, decoded and checked, and
//! the completions the service writes back.
//!
//! Everything here is untrusted bytes. [`decode`] looks at one request
//! ([`Raw`], the fields of a ring descriptor) and either yields an [`Op`]
//! whose fields are in range, or says why not. It checks shapes and sizes
//! only; whether a handle is open, a grant allows the flow, or the buffer is
//! inside the session's pool is the stack's and the pool's business, later
//! and again.
//!
//! This stage (N5) has UDP sockets, ICMP echo, name resolution, the address
//! query and TCP (`CONNECT`, `LISTEN`, `ACCEPT`, `SEND`, `SHUTDOWN`; `RECV`
//! and `CLOSE` serve both kinds of socket). An unknown opcode is
//! [`Status::Invalid`].

use crate::Ipv4Addr;

/// Requests, client to service.
pub mod op {
    /// Make a UDP socket.
    pub const UDP: u32 = 1;
    /// Send a datagram from the pool.
    pub const SENDTO: u32 = 2;
    /// Offer a buffer in the pool for one received datagram.
    pub const RECV: u32 = 3;
    /// Close a socket.
    pub const CLOSE: u32 = 4;
    /// ICMP echo request to an address.
    pub const PING: u32 = 5;
    /// Resolve a name (in the pool) to IPv4 addresses.
    pub const RESOLVE: u32 = 6;
    /// The address, router and resolver the stack has, and what is left of
    /// the lease.
    pub const LEASE: u32 = 7;
    /// Open a TCP connection (completes when it is established or has failed).
    pub const CONNECT: u32 = 8;
    /// Listen on a TCP port.
    pub const LISTEN: u32 = 9;
    /// Wait for a connection on a listening socket.
    pub const ACCEPT: u32 = 10;
    /// Send stream data from the pool (as much as fits; the completion says how much).
    pub const SEND: u32 = 11;
    /// Close our side of a connection (FIN) and keep reading.
    pub const SHUTDOWN: u32 = 12;
}

/// Completions, service to client: the request's opcode with this bit set.
pub const DONE: u32 = 0x100;

/// Sockets a session may have open.
pub const HANDLES: usize = 8;
/// Largest UDP payload: 1 500 less the IPv4 and UDP headers.
pub const MAX_PAYLOAD: usize = 1472;
/// Largest buffer a `RECV` may offer.
pub const MAX_RECV: u32 = 2048;
/// Most data in a ping: 1 500 less the IPv4 and ICMP headers.
pub const MAX_PING: usize = 1472;
/// Most stream data one `SEND` may carry or one `RECV` on a TCP socket gives.
pub const MAX_STREAM: u32 = MAX_RECV;
/// Largest listener backlog a request may name (the service's slots may be fewer).
pub const MAX_LISTEN_BACKLOG: u16 = 128;
/// Longest host name a `RESOLVE` may carry (RFC 1035: 253 in text form).
pub const MAX_NAME: usize = 253;

/// Why a request was refused. The value travels in the completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Status {
    Ok = 0,
    /// Malformed: a field out of range, an unknown opcode, bits set that
    /// mean nothing.
    Invalid = 1,
    /// The grant does not allow it, or the badge is not one this session
    /// holds.
    Denied = 2,
    /// The grant was revoked.
    Revoked = 3,
    /// No such socket.
    NoHandle = 4,
    /// The grant's socket quota, or the session's table, is full.
    Quota = 5,
    /// The local port is taken.
    InUse = 6,
    /// ARP did not find the next hop.
    Unreachable = 7,
    /// The device is gone, or the stack was told to stop.
    Gone = 8,
    /// No answer in time.
    Timeout = 9,
    /// The socket was closed under a request that waited.
    Closed = 10,
    /// No room right now (a queue is full); try again.
    Full = 11,
    /// The link is down.
    Down = 12,
    /// The stack has no address (DHCP has not finished, or the lease ended).
    NoLease = 13,
    /// The name does not exist, or has no IPv4 address.
    NoName = 14,
    /// The resolver failed: a server error, or an answer that did not fit.
    DnsFailed = 15,
    /// The connection was reset (by the peer, or aborted), or its time ran out
    /// after it was up.
    Reset = 16,
    /// The peer refused the connection (a reset answered the SYN).
    Refused = 17,
    /// The network is to be a USB adapter and there is none. Said by the
    /// supervisor while no service runs; word 0 is the path of the port it
    /// waits for (`nacre_usb::bind::PortPath::word`).
    NoAdapter = 18,
}

impl Status {
    pub fn code(self) -> u32 {
        self as u32
    }

    pub fn from_code(code: u32) -> Option<Status> {
        Some(match code {
            0 => Status::Ok,
            1 => Status::Invalid,
            2 => Status::Denied,
            3 => Status::Revoked,
            4 => Status::NoHandle,
            5 => Status::Quota,
            6 => Status::InUse,
            7 => Status::Unreachable,
            8 => Status::Gone,
            9 => Status::Timeout,
            10 => Status::Closed,
            11 => Status::Full,
            12 => Status::Down,
            13 => Status::NoLease,
            14 => Status::NoName,
            15 => Status::DnsFailed,
            16 => Status::Reset,
            17 => Status::Refused,
            18 => Status::NoAdapter,
            _ => return None,
        })
    }
}

/// The fields of a ring descriptor, as read from the session's ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Raw {
    pub opcode: u32,
    pub flags: u32,
    pub tag: u64,
    pub pool: u32,
    pub length: u32,
    pub offset: u64,
    pub inline: [u64; 4],
}

/// A request that is well formed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Udp { grant: u64, local_port: u16, peer: Option<(Ipv4Addr, u16)> },
    SendTo { handle: u16, to: Option<(Ipv4Addr, u16)>, offset: u64, length: u32 },
    Recv { handle: u16, offset: u64, length: u32 },
    Close { handle: u16 },
    Ping { grant: u64, dst: Ipv4Addr, seq: u16, offset: u64, length: u32 },
    Resolve { grant: u64, offset: u64, length: u32 },
    Lease { grant: u64 },
    Connect { grant: u64, peer: (Ipv4Addr, u16) },
    Listen { grant: u64, port: u16, backlog: u16 },
    Accept { handle: u16 },
    Send { handle: u16, offset: u64, length: u32 },
    Shutdown { handle: u16 },
}

/// An address and port as one word: bit 48 says there is one, then the
/// port in bits 32 to 47 and the address in the low 32 bits.
pub fn peer_word(ip: Ipv4Addr, port: u16) -> u64 {
    1 << 48 | u64::from(port) << 32 | u64::from(u32::from_be_bytes(ip.0))
}

/// Reads [`peer_word`]. 0 is no peer. An unspecified or broadcast address or
/// a port of 0 is [`Status::Invalid`].
pub fn peer_from(word: u64) -> Result<Option<(Ipv4Addr, u16)>, Status> {
    if word == 0 {
        return Ok(None);
    }
    if word >> 48 != 1 {
        return Err(Status::Invalid);
    }
    let port = (word >> 32) as u16;
    let ip = Ipv4Addr((word as u32).to_be_bytes());
    if port == 0 || ip == Ipv4Addr::UNSPECIFIED || ip == Ipv4Addr::BROADCAST {
        return Err(Status::Invalid);
    }
    Ok(Some((ip, port)))
}

fn word16(word: u64) -> Result<u16, Status> {
    u16::try_from(word).map_err(|_| Status::Invalid)
}

fn handle(word: u64) -> Result<u16, Status> {
    word16(word).ok().filter(|&h| usize::from(h) < HANDLES).ok_or(Status::Invalid)
}

/// The buffer `offset..offset + length` must not wrap; whether it is inside
/// the pool is the pool's check.
fn span(offset: u64, length: u32) -> Result<(), Status> {
    offset.checked_add(u64::from(length)).map(drop).ok_or(Status::Invalid)
}

/// Checks one request.
pub fn decode(raw: &Raw) -> Result<Op, Status> {
    let [w0, w1, w2, w3] = raw.inline;
    if raw.flags != 0 || raw.pool != 0 {
        return Err(Status::Invalid);
    }
    let no_buffer = raw.length == 0 && raw.offset == 0;
    match raw.opcode {
        op::UDP => {
            if !no_buffer || w3 != 0 {
                return Err(Status::Invalid);
            }
            Ok(Op::Udp { grant: w0, local_port: word16(w1)?, peer: peer_from(w2)? })
        }
        op::SENDTO => {
            if w2 != 0 || w3 != 0 || raw.length as usize > MAX_PAYLOAD {
                return Err(Status::Invalid);
            }
            span(raw.offset, raw.length)?;
            Ok(Op::SendTo { handle: handle(w0)?, to: peer_from(w1)?, offset: raw.offset, length: raw.length })
        }
        op::RECV => {
            if w1 != 0 || w2 != 0 || w3 != 0 || !(1..=MAX_RECV).contains(&raw.length) {
                return Err(Status::Invalid);
            }
            span(raw.offset, raw.length)?;
            Ok(Op::Recv { handle: handle(w0)?, offset: raw.offset, length: raw.length })
        }
        op::CLOSE => {
            if !no_buffer || w1 != 0 || w2 != 0 || w3 != 0 {
                return Err(Status::Invalid);
            }
            Ok(Op::Close { handle: handle(w0)? })
        }
        op::PING => {
            if w3 != 0 || raw.length as usize > MAX_PING {
                return Err(Status::Invalid);
            }
            span(raw.offset, raw.length)?;
            let dst = u32::try_from(w1).map_err(|_| Status::Invalid)?;
            let dst = Ipv4Addr(dst.to_be_bytes());
            if dst == Ipv4Addr::UNSPECIFIED || dst == Ipv4Addr::BROADCAST {
                return Err(Status::Invalid);
            }
            Ok(Op::Ping { grant: w0, dst, seq: word16(w2)?, offset: raw.offset, length: raw.length })
        }
        op::RESOLVE => {
            if w1 != 0 || w2 != 0 || w3 != 0 || !(1..=MAX_NAME).contains(&(raw.length as usize)) {
                return Err(Status::Invalid);
            }
            span(raw.offset, raw.length)?;
            Ok(Op::Resolve { grant: w0, offset: raw.offset, length: raw.length })
        }
        op::LEASE => {
            if !no_buffer || w1 != 0 || w2 != 0 || w3 != 0 {
                return Err(Status::Invalid);
            }
            Ok(Op::Lease { grant: w0 })
        }
        op::CONNECT => {
            if !no_buffer || w2 != 0 || w3 != 0 {
                return Err(Status::Invalid);
            }
            let peer = peer_from(w1)?.ok_or(Status::Invalid)?;
            Ok(Op::Connect { grant: w0, peer })
        }
        op::LISTEN => {
            if !no_buffer || w3 != 0 {
                return Err(Status::Invalid);
            }
            let port = word16(w1)?;
            let backlog = word16(w2)?;
            if port == 0 || backlog > MAX_LISTEN_BACKLOG {
                return Err(Status::Invalid);
            }
            Ok(Op::Listen { grant: w0, port, backlog })
        }
        op::ACCEPT => {
            if !no_buffer || w1 != 0 || w2 != 0 || w3 != 0 {
                return Err(Status::Invalid);
            }
            Ok(Op::Accept { handle: handle(w0)? })
        }
        op::SEND => {
            if w1 != 0 || w2 != 0 || w3 != 0 || !(1..=MAX_STREAM).contains(&raw.length) {
                return Err(Status::Invalid);
            }
            span(raw.offset, raw.length)?;
            Ok(Op::Send { handle: handle(w0)?, offset: raw.offset, length: raw.length })
        }
        op::SHUTDOWN => {
            // Only the write side can be shut (`1`).
            if !no_buffer || w1 != 1 || w2 != 0 || w3 != 0 {
                return Err(Status::Invalid);
            }
            Ok(Op::Shutdown { handle: handle(w0)? })
        }
        _ => Err(Status::Invalid),
    }
}

/// The addresses of a `RESOLVE` answer, two to a word (the low half first),
/// for the completion's `a` and `b`.
pub fn pack_addrs(addrs: &[Ipv4Addr]) -> (u64, u64) {
    let word = |k: usize| addrs.get(k).map_or(0, |a| u64::from(u32::from_be_bytes(a.0)));
    (word(0) | word(1) << 32, word(2) | word(3) << 32)
}

/// Reads [`pack_addrs`]: the first `count` (at most 4) addresses.
pub fn unpack_addrs(count: usize, a: u64, b: u64) -> ([Ipv4Addr; 4], usize) {
    let words = [a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32];
    let count = count.min(4);
    (words.map(|w| Ipv4Addr(w.to_be_bytes())), count)
}

/// The completions of the TCP calls: `CONNECT` answers with `handle`
/// the socket and `a` the local port; `LISTEN` with `handle`; `ACCEPT` with
/// `handle` the new socket, `a` the peer (address in the low half, port in
/// bits 32 to 47) and `b` the local port; `SEND` with `length` the bytes
/// taken (`Full` and 0 when the buffer has no room); a `RECV` with `length`
/// 0 and `Ok` is the peer's end of stream.
///
/// A completion: the request's opcode with [`DONE`], its `tag`, and
/// `inline[0]` the status, `[1]` the handle, `[2]` and `[3]` two words that
/// depend on the operation (a received datagram's sender address and port;
/// a ping's round trip in milliseconds). `length` is the bytes received.
///
/// A `RESOLVE` answers with `handle` the number of addresses, `a` and `b`
/// the addresses ([`pack_addrs`]) and `length` the seconds the answer may be
/// kept. A `LEASE` answers with `handle` the prefix length, `length` the
/// seconds of lease left (`u32::MAX`: a static address), `a` the address
/// (low half) and the router (high half, 0: none), `b` the first two
/// resolvers (0: none).
pub fn complete(opcode: u32, tag: u64, status: Status, handle: u16, length: u32, a: u64, b: u64) -> Raw {
    Raw {
        opcode: opcode | DONE,
        tag,
        length,
        inline: [u64::from(status.code()), u64::from(handle), a, b],
        ..Raw::default()
    }
}
