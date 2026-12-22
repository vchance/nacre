//! A DHCPv4 client (RFC 2131, 2132; docs/design-network.md 5.3), sans-I/O.
//!
//! The caller owns the UDP socket (68 -> 67), the clock (milliseconds,
//! monotonic) and the randomness: every call that may need some takes a
//! `rand: u64` that must be fresh and unpredictable (the low half becomes the
//! transaction id of a new exchange, the high half jitters retransmits).
//!
//! Flow: DISCOVER, take the first acceptable OFFER, REQUEST, ACK -> bound.
//! Renew at T1 (unicast to the server), rebind at T2 (broadcast), restart
//! from DISCOVER when the lease runs out or a NAK arrives. Retransmits wait
//! 4, 8, 16, 32 s (then 32 s), each +-1 s.
//!
//! Everything received is hostile: the wrong xid, chaddr, source port,
//! message type or server is dropped without a state change; options are
//! walked once with a hard bound; an offered address, mask, router or DNS
//! server that makes no sense rejects the whole offer; lease times are
//! clamped to 60 s .. 7 days.

use crate::bytes::{array_at, put, put_u16, put_u8, slice, u16_at, u8_at};
use crate::{Error, Ipv4Addr, Mac};

pub const SERVER_PORT: u16 = 67;
pub const CLIENT_PORT: u16 = 68;
pub const MIN_LEASE_SECS: u32 = 60;
pub const MAX_LEASE_SECS: u32 = 7 * 24 * 3600;
pub const MAX_DNS: usize = 3;
/// A message is padded to this (old servers drop shorter BOOTP).
pub const MIN_MESSAGE: usize = 300;
/// Longest message accepted; longer is truncated by the caller's buffer anyway.
pub const MAX_MESSAGE: usize = 1500;
/// Retransmits of a REQUEST before starting over from DISCOVER.
const REQUEST_TRIES: u8 = 5;
const FIXED: usize = 236;
const COOKIE: [u8; 4] = [99, 130, 83, 99];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    Discover,
    Offer,
    Request,
    Decline,
    Ack,
    Nak,
    Release,
    Inform,
}

impl MessageType {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Discover,
            2 => Self::Offer,
            3 => Self::Request,
            4 => Self::Decline,
            5 => Self::Ack,
            6 => Self::Nak,
            7 => Self::Release,
            8 => Self::Inform,
            _ => return None,
        })
    }
    fn code(self) -> u8 {
        match self {
            Self::Discover => 1,
            Self::Offer => 2,
            Self::Request => 3,
            Self::Decline => 4,
            Self::Ack => 5,
            Self::Nak => 6,
            Self::Release => 7,
            Self::Inform => 8,
        }
    }
}

/// A parsed message: the fields this client uses. Unknown options are skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    pub reply: bool,
    pub xid: u32,
    pub broadcast: bool,
    pub ciaddr: Ipv4Addr,
    pub yiaddr: Ipv4Addr,
    pub chaddr: Mac,
    pub kind: MessageType,
    pub server_id: Option<Ipv4Addr>,
    pub lease_secs: Option<u32>,
    pub t1_secs: Option<u32>,
    pub t2_secs: Option<u32>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub router: Option<Ipv4Addr>,
    pub dns: [Ipv4Addr; MAX_DNS],
    pub dns_count: u8,
    pub requested_ip: Option<Ipv4Addr>,
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, Error> {
    Ok(u32::from_be_bytes(array_at(data, at)?))
}

struct Opts {
    kind: Option<u8>,
    server_id: Option<Ipv4Addr>,
    lease: Option<u32>,
    t1: Option<u32>,
    t2: Option<u32>,
    mask: Option<Ipv4Addr>,
    router: Option<Ipv4Addr>,
    dns: [Ipv4Addr; MAX_DNS],
    dns_count: u8,
    requested: Option<Ipv4Addr>,
    overload: Option<u8>,
}

impl Opts {
    fn new() -> Self {
        Opts {
            kind: None,
            server_id: None,
            lease: None,
            t1: None,
            t2: None,
            mask: None,
            router: None,
            dns: [Ipv4Addr::UNSPECIFIED; MAX_DNS],
            dns_count: 0,
            requested: None,
            overload: None,
        }
    }
}

/// Walks one options area. A length that runs past the area is `Truncated`;
/// the first copy of an option wins; unknown and over-long ones are skipped.
fn walk(area: &[u8], o: &mut Opts) -> Result<(), Error> {
    let mut at = 0usize;
    loop {
        let code = match area.get(at) {
            Some(&c) => c,
            None => return Ok(()), // no END: tolerated
        };
        at += 1;
        match code {
            0 => continue,
            255 => return Ok(()),
            _ => {}
        }
        let len = usize::from(u8_at(area, at)?);
        at += 1;
        let body = slice(area, at, at.checked_add(len).ok_or(Error::Truncated)?)?;
        at += len;
        let ip = |b: &[u8]| array_at::<4>(b, 0).ok().map(Ipv4Addr);
        match code {
            53 if len == 1 => o.kind = o.kind.or(body.first().copied()),
            54 if len == 4 => o.server_id = o.server_id.or(ip(body)),
            51 if len == 4 => o.lease = o.lease.or(u32_at(body, 0).ok()),
            58 if len == 4 => o.t1 = o.t1.or(u32_at(body, 0).ok()),
            59 if len == 4 => o.t2 = o.t2.or(u32_at(body, 0).ok()),
            1 if len == 4 => o.mask = o.mask.or(ip(body)),
            3 if len >= 4 && len % 4 == 0 => o.router = o.router.or(ip(body)),
            6 if len >= 4 && len % 4 == 0 && o.dns_count == 0 => {
                for chunk in body.chunks_exact(4).take(MAX_DNS) {
                    if let (Some(slot), Some(a)) = (o.dns.get_mut(usize::from(o.dns_count)), ip(chunk)) {
                        *slot = a;
                        o.dns_count += 1;
                    }
                }
            }
            50 if len == 4 => o.requested = o.requested.or(ip(body)),
            52 if len == 1 => o.overload = o.overload.or(body.first().copied()),
            _ => {}
        }
    }
}

/// Parses a DHCP payload (the UDP payload). Bytes after [`MAX_MESSAGE`] are
/// not looked at.
pub fn parse(data: &[u8]) -> Result<Message, Error> {
    let data = data.get(..MAX_MESSAGE).unwrap_or(data);
    if data.len() < FIXED + 4 {
        return Err(Error::Truncated);
    }
    let op = u8_at(data, 0)?;
    if !(op == 1 || op == 2) || u8_at(data, 1)? != 1 || u8_at(data, 2)? != 6 {
        return Err(Error::BadField);
    }
    if array_at::<4>(data, FIXED)? != COOKIE {
        return Err(Error::BadField);
    }
    let mut o = Opts::new();
    walk(slice(data, FIXED + 4, data.len())?, &mut o)?;
    // Option overload: the file and sname fields carry more options.
    if let Some(v) = o.overload {
        if v & 1 != 0 {
            walk(slice(data, 108, 236)?, &mut o)?;
        }
        if v & 2 != 0 {
            walk(slice(data, 44, 108)?, &mut o)?;
        }
    }
    let kind = o.kind.and_then(MessageType::from_u8).ok_or(Error::BadField)?;
    Ok(Message {
        reply: op == 2,
        xid: u32_at(data, 4)?,
        broadcast: u16_at(data, 10)? & 0x8000 != 0,
        ciaddr: Ipv4Addr(array_at(data, 12)?),
        yiaddr: Ipv4Addr(array_at(data, 16)?),
        chaddr: Mac(array_at(data, 28)?),
        kind,
        server_id: o.server_id,
        lease_secs: o.lease,
        t1_secs: o.t1,
        t2_secs: o.t2,
        subnet_mask: o.mask,
        router: o.router,
        dns: o.dns,
        dns_count: o.dns_count,
        requested_ip: o.requested,
    })
}

/// Builds a client message (DISCOVER or REQUEST) into `buf`, padded to
/// [`MIN_MESSAGE`]. Returns its length.
pub fn emit_request(buf: &mut [u8], m: &Message) -> Result<usize, Error> {
    let want = MIN_MESSAGE;
    buf.get_mut(..want).ok_or(Error::BufferTooSmall)?.fill(0);
    put_u8(buf, 0, if m.reply { 2 } else { 1 })?;
    put_u8(buf, 1, 1)?;
    put_u8(buf, 2, 6)?;
    put(buf, 4, &m.xid.to_be_bytes())?;
    put_u16(buf, 10, if m.broadcast { 0x8000 } else { 0 })?;
    put(buf, 12, &m.ciaddr.0)?;
    put(buf, 16, &m.yiaddr.0)?;
    put(buf, 28, &m.chaddr.0)?;
    put(buf, FIXED, &COOKIE)?;
    let mut at = FIXED + 4;
    put(buf, at, &[53, 1, m.kind.code()])?;
    at += 3;
    if let Some(a) = m.requested_ip {
        put(buf, at, &[50, 4])?;
        put(buf, at + 2, &a.0)?;
        at += 6;
    }
    if let Some(a) = m.server_id {
        put(buf, at, &[54, 4])?;
        put(buf, at + 2, &a.0)?;
        at += 6;
    }
    // Client identifier: hardware type 1 and the MAC.
    put(buf, at, &[61, 7, 1])?;
    put(buf, at + 3, &m.chaddr.0)?;
    at += 9;
    // Parameter request list: mask, router, DNS, lease, T1, T2.
    put(buf, at, &[55, 6, 1, 3, 6, 51, 58, 59])?;
    at += 8;
    // Largest message we accept.
    put(buf, at, &[57, 2])?;
    put_u16(buf, at + 2, 576)?;
    at += 4;
    put_u8(buf, at, 255)?;
    Ok(want)
}

/// What the client holds once bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub router: Option<Ipv4Addr>,
    pub dns: [Ipv4Addr; MAX_DNS],
    pub dns_count: u8,
    pub server: Ipv4Addr,
    pub lease_secs: u32,
    pub t1_secs: u32,
    pub t2_secs: u32,
}

impl Lease {
    pub fn dns_servers(&self) -> &[Ipv4Addr] {
        self.dns.get(..usize::from(self.dns_count)).unwrap_or(&[])
    }
}

fn routable_unicast(a: Ipv4Addr) -> bool {
    let [x, ..] = a.0;
    a != Ipv4Addr::UNSPECIFIED && a != Ipv4Addr::BROADCAST && x != 127 && x < 224 && x != 0
}

/// 1s then 0s; returns the prefix length, 8..=30.
fn prefix_of(mask: Ipv4Addr) -> Option<u8> {
    let m = u32::from_be_bytes(mask.0);
    let p = m.leading_ones();
    if m.count_ones() != p || !(8..=30).contains(&p) {
        return None;
    }
    u8::try_from(p).ok()
}

/// Turns an OFFER or ACK into a lease, or says why it is not believable.
fn make_lease(m: &Message, server: Ipv4Addr) -> Option<Lease> {
    if !routable_unicast(m.yiaddr) {
        return None;
    }
    let prefix = prefix_of(m.subnet_mask?)?;
    let mask = u32::MAX << (32 - u32::from(prefix));
    let addr = u32::from_be_bytes(m.yiaddr.0);
    if addr & !mask == 0 || addr & !mask == !mask {
        return None; // network or broadcast address of its own subnet
    }
    // A host of the subnet: not its network or broadcast address.
    let host_in_subnet = |a: Ipv4Addr| {
        let x = u32::from_be_bytes(a.0);
        x & mask != addr & mask || (x & !mask != 0 && x & !mask != !mask)
    };
    let router = match m.router {
        Some(r) if routable_unicast(r) && u32::from_be_bytes(r.0) & mask == addr & mask && r != m.yiaddr && host_in_subnet(r) => Some(r),
        _ => None,
    };
    let mut dns = [Ipv4Addr::UNSPECIFIED; MAX_DNS];
    let mut n = 0u8;
    for a in m.dns.iter().take(usize::from(m.dns_count)) {
        if routable_unicast(*a)
            && host_in_subnet(*a)
            && !dns.get(..usize::from(n)).is_some_and(|d| d.contains(a))
            && let Some(slot) = dns.get_mut(usize::from(n))
        {
            *slot = *a;
            n += 1;
        }
    }
    let lease = m.lease_secs?.clamp(MIN_LEASE_SECS, MAX_LEASE_SECS);
    let t2 = match m.t2_secs {
        Some(t) if t > 0 && t < lease => t,
        _ => lease * 7 / 8,
    };
    let t1 = match m.t1_secs {
        Some(t) if t > 0 && t < t2 => t,
        _ => lease / 2,
    };
    Some(Lease {
        address: m.yiaddr,
        prefix_len: prefix,
        router,
        dns,
        dns_count: n,
        server,
        lease_secs: lease,
        t1_secs: t1.min(t2.saturating_sub(1)).max(1),
        t2_secs: t2,
    })
}

/// A datagram to send: UDP `src_ip`:68 -> `dst_ip`:67. When `dst_ip` is the
/// broadcast address the frame goes to the broadcast MAC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tx {
    pub len: usize,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// The message is in the buffer given to `poll`.
    Transmit(Tx),
    /// First lease: configure the interface.
    Bound(Lease),
    /// The lease was extended (the address is unchanged).
    Renewed(Lease),
    /// The lease is gone (expired or NAK): deconfigure the interface.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Waiting for `at` to send the first DISCOVER.
    Init,
    Selecting,
    Requesting { offer: Lease },
    Bound { lease: Lease },
    Renewing { lease: Lease },
    Rebinding { lease: Lease },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    NotForUs,
    BadMessage,
    WrongState,
    WrongServer,
    BadOffer,
}

#[derive(Clone, Debug)]
pub struct Client {
    mac: Mac,
    state: State,
    xid: u32,
    /// Next time something is due (send, or a state timer).
    at: u64,
    /// Sends of the current message so far.
    tries: u8,
    /// When the exchange that the lease runs from began.
    leased_at: u64,
    /// When the first message of the exchange now running (REQUEST, or the
    /// renewal) was sent: the lease that exchange yields runs from here.
    exchange_start: u64,
    pending_event: Option<Output>,
}

fn jitter(rand: u64, tries: u8) -> u64 {
    let base = 4_000u64 << u32::from(tries.min(3));
    let j = (rand >> 32) % 2_001;
    base - 1_000 + j
}

impl Client {
    /// Starts in INIT, sending the first DISCOVER within a second.
    pub fn new(mac: Mac, now: u64, rand: u64) -> Self {
        Client {
            mac,
            state: State::Init,
            xid: rand as u32,
            at: now.saturating_add((rand >> 32) % 1_001),
            tries: 0,
            leased_at: now,
            exchange_start: now,
            pending_event: None,
        }
    }

    /// When the exchange the current lease runs from began (the client's
    /// clock): its lease seconds count from here.
    pub fn leased_at(&self) -> u64 {
        self.leased_at
    }

    pub fn lease(&self) -> Option<&Lease> {
        match &self.state {
            State::Bound { lease } | State::Renewing { lease } | State::Rebinding { lease } => Some(lease),
            _ => None,
        }
    }

    /// When `poll` next has something to do.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.pending_event.is_some() { Some(0) } else { Some(self.at) }
    }

    fn restart(&mut self, now: u64, rand: u64) {
        self.state = State::Init;
        self.xid = rand as u32;
        self.tries = 0;
        self.at = now.saturating_add((rand >> 32) % 1_001);
    }

    fn secs(s: u32) -> u64 {
        u64::from(s) * 1_000
    }

    /// Call when `next_deadline` has passed, or after `receive`, until `None`.
    /// A message to send is written to `buf` (needs [`MIN_MESSAGE`] bytes).
    pub fn poll(&mut self, now: u64, rand: u64, buf: &mut [u8]) -> Option<Output> {
        if let Some(e) = self.pending_event.take() {
            return Some(e);
        }
        if now < self.at {
            return None;
        }
        // Timers that change state.
        match self.state {
            State::Bound { lease } => {
                self.state = State::Renewing { lease };
                self.xid = rand as u32;
                self.tries = 0;
                self.exchange_start = now;
            }
            State::Renewing { lease } | State::Rebinding { lease } => {
                let t2_at = self.leased_at.saturating_add(Self::secs(lease.t2_secs));
                let end = self.leased_at.saturating_add(Self::secs(lease.lease_secs));
                if now >= end {
                    self.restart(now, rand);
                    return Some(Output::Lost);
                }
                if matches!(self.state, State::Renewing { .. }) && now >= t2_at {
                    self.state = State::Rebinding { lease };
                    self.xid = rand as u32;
                    self.tries = 0;
                }
            }
            State::Requesting { .. } if self.tries >= REQUEST_TRIES => {
                self.restart(now, rand);
                return None;
            }
            _ => {}
        }
        let (kind, src, dst, ciaddr, requested, server, broadcast) = match self.state {
            State::Init | State::Selecting => {
                self.state = State::Selecting;
                (MessageType::Discover, Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, Ipv4Addr::UNSPECIFIED, None, None, true)
            }
            State::Requesting { offer } => {
                (MessageType::Request, Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, Ipv4Addr::UNSPECIFIED, Some(offer.address), Some(offer.server), true)
            }
            State::Renewing { lease } => (MessageType::Request, lease.address, lease.server, lease.address, None, None, false),
            State::Rebinding { lease } => (MessageType::Request, lease.address, Ipv4Addr::BROADCAST, lease.address, None, None, false),
            State::Bound { .. } => return None,
        };
        let msg = Message {
            reply: false,
            xid: self.xid,
            broadcast,
            ciaddr,
            yiaddr: Ipv4Addr::UNSPECIFIED,
            chaddr: self.mac,
            kind,
            server_id: server,
            lease_secs: None,
            t1_secs: None,
            t2_secs: None,
            subnet_mask: None,
            router: None,
            dns: [Ipv4Addr::UNSPECIFIED; MAX_DNS],
            dns_count: 0,
            requested_ip: requested,
        };
        let len = emit_request(buf, &msg).ok()?;
        if matches!(self.state, State::Requesting { .. }) && self.tries == 0 {
            self.exchange_start = now;
        }
        self.tries = self.tries.saturating_add(1);
        let wait = match self.state {
            State::Renewing { lease } | State::Rebinding { lease } => {
                // Half the time left until T2 (renewing) or expiry, at least 60 s.
                let until = if matches!(self.state, State::Renewing { .. }) { lease.t2_secs } else { lease.lease_secs };
                let target = self.leased_at.saturating_add(Self::secs(until));
                (target.saturating_sub(now) / 2).max(60_000)
            }
            _ => jitter(rand, self.tries.saturating_sub(1)),
        };
        self.at = now.saturating_add(wait);
        if let State::Renewing { lease } | State::Rebinding { lease } = self.state {
            // Never sleep past the next state change.
            let limit = if matches!(self.state, State::Renewing { .. }) { lease.t2_secs } else { lease.lease_secs };
            self.at = self.at.min(self.leased_at.saturating_add(Self::secs(limit)));
        }
        Some(Output::Transmit(Tx { len, src_ip: src, dst_ip: dst }))
    }

    /// A UDP datagram arrived for port 68, from `src_port`.
    pub fn receive(&mut self, now: u64, rand: u64, src_port: u16, payload: &[u8]) -> Result<(), Dropped> {
        if src_port != SERVER_PORT {
            return Err(Dropped::NotForUs);
        }
        let m = parse(payload).map_err(|_| Dropped::BadMessage)?;
        if !m.reply || m.xid != self.xid || m.chaddr != self.mac {
            return Err(Dropped::NotForUs);
        }
        let server = m.server_id.ok_or(Dropped::BadMessage)?;
        match (self.state, m.kind) {
            (State::Selecting, MessageType::Offer) => {
                let offer = make_lease(&m, server).ok_or(Dropped::BadOffer)?;
                self.state = State::Requesting { offer };
                self.tries = 0;
                self.at = now;
                Ok(())
            }
            (State::Requesting { offer }, MessageType::Ack) => {
                if server != offer.server || m.yiaddr != offer.address {
                    return Err(Dropped::WrongServer);
                }
                let lease = make_lease(&m, server).ok_or(Dropped::BadOffer)?;
                self.bind(lease, Output::Bound(lease));
                Ok(())
            }
            (State::Renewing { lease: old } | State::Rebinding { lease: old }, MessageType::Ack) => {
                let renewing = matches!(self.state, State::Renewing { .. });
                if (renewing && server != old.server) || m.yiaddr != old.address {
                    return Err(Dropped::WrongServer);
                }
                let lease = make_lease(&m, server).ok_or(Dropped::BadOffer)?;
                self.bind(lease, Output::Renewed(lease));
                Ok(())
            }
            (State::Requesting { offer }, MessageType::Nak) => {
                if server != offer.server {
                    return Err(Dropped::WrongServer);
                }
                self.restart(now, rand);
                Ok(())
            }
            (State::Renewing { lease } | State::Rebinding { lease }, MessageType::Nak) => {
                if matches!(self.state, State::Renewing { .. }) && server != lease.server {
                    return Err(Dropped::WrongServer);
                }
                self.restart(now, rand);
                self.pending_event = Some(Output::Lost);
                Ok(())
            }
            _ => Err(Dropped::WrongState),
        }
    }

    fn bind(&mut self, lease: Lease, event: Output) {
        self.leased_at = self.exchange_start;
        self.state = State::Bound { lease };
        self.at = self.leased_at.saturating_add(Self::secs(lease.t1_secs));
        self.pending_event = Some(event);
        self.tries = 0;
    }
}
