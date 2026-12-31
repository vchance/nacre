//! The sans-I/O core of the `net` service (docs/design-network.md 5.3, 6):
//! ARP, IPv4, ICMP echo, UDP sockets, sessions and grants, with no clock, no
//! randomness and no memory of its own beyond what it is told. The caller
//! passes `now` (milliseconds), a 32-byte key from the entropy source, the
//! frames the device delivered and the requests clients wrote; it gets back
//! frames to send, datagrams to hand to clients and completions to post.
//!
//! Stage N4 adds the address and the names. [`Stack::new`] takes a static
//! address; [`Stack::new_dhcp`] starts with none and runs the DHCP client
//! ([`crate::dhcp`]) itself: lease, renew, rebind, expiry. Nothing but DHCP
//! is sent or accepted while there is no address, and a lost lease ends
//! what waited on the old one. Names are resolved by one stub resolver per
//! session ([`crate::dns`]), so a session's cache is its own and ends with
//! it (design 12, question 4); a `RESOLVE` is checked against the grant's
//! `resolve` role and its query is checked again when it leaves. DHCP and
//! DNS answers are taken from the wire's door only, never from the
//! loopback's.
//!
//! Stage N5 adds TCP (`stream`, design 11.3): the sockets of [`crate::tcp`]
//! behind the same sessions, grants and badges, on memory the caller lends
//! once ([`Stack::enable_tcp`]). ISNs come from [`IsnKey`] ([`Stack::isn_key`]).

use crate::arp::{self, Operation};
use crate::arp_cache::{self, ArpCache, Local as ArpLocal, Lookup, Output};
use crate::dhcp::{self, Lease};
use crate::dns::{self, Answer, Failure, Poll as DnsPoll, Received as DnsReceived, Resolver, Started};
use crate::frame::{self, Payload};
use crate::grant::{self, role, Flow, Local, Spec, Tree};
use crate::proto::{Status, HANDLES, MAX_NAME, MAX_PAYLOAD, MAX_PING};
use crate::tcp::siphash::siphash24;
use crate::tcp::IsnKey;
use crate::{ethernet, icmp, ipv4, udp, Error, Ipv4Addr, Mac};

mod stream;
pub use stream::{TcpDelivery, TcpMemory, DEFAULT_BACKLOG, LISTENERS, ORPHAN_MS, RST_PER_SEC, SYN_SLOTS, TCP_MEMORY, TCP_PER_SESSION, TCP_RX, TCP_SOCKETS, TCP_TX, TIME_WAIT_MAX};

pub const SESSIONS: usize = 10;
pub const GRANTS_PER_SESSION: usize = 8;
/// Receive buffers one socket may have posted.
pub const POSTED: usize = 4;
/// Frames held for ARP.
pub const HELD: usize = 8;
/// Frames ready to send.
pub const OUT: usize = 8;
pub const PINGS: usize = 4;
/// What one session may take of the shared tables, so that a client cannot
/// leave the others none: frames held for ARP, outstanding pings, frames
/// waiting to go out.
pub const HELD_PER_SESSION: usize = 2;
pub const PINGS_PER_SESSION: usize = 1;
pub const OUT_PER_SESSION: usize = 4;
/// Completions that can wait.
pub const EVENTS: usize = 512;
/// What one session may be owed: requests not answered yet and answers nobody
/// has taken yet, together. A request that would go past it is refused as
/// `Full`, so an accepted request always has a place for its answer, however
/// late the caller takes them, and no session uses another's places.
pub const OWED_PER_SESSION: usize = EVENTS / SESSIONS;
// What a session can have outstanding (four buffers or accepts a handle, a
// connect a connection, and its shares of the tables) fits, so a client is
// refused for this only with answers waiting to be taken.
const _: () = assert!(
    HANDLES * POSTED + stream::TCP_PER_SESSION + HELD_PER_SESSION + PINGS_PER_SESSION + RESOLVES_PER_SESSION <= OWED_PER_SESSION
);
/// The virtio-net header the service puts in front of every frame: all zero
/// (no checksum offload, no GSO), and the driver does not look at it.
pub const HEADER: usize = 12;
pub const TX_HEADER: [u8; HEADER] = [0; HEADER];
/// How long requests under way outlive the link, so that a short flap need not
/// end them (it does with DHCP, which starts over when the link returns, and
/// where ARP had asked its last time). After it they end as `Down`, as a request made without a link
/// does, since nothing that would end them can happen without one.
pub const LINK_GRACE_MS: u64 = 3_000;
/// How long a ping waits.
pub const PING_TIMEOUT_MS: u64 = 3_000;
/// Names one session may have in flight, and cached: each session has a
/// resolver of its own, so these stay small.
pub const RESOLVES_PER_SESSION: usize = 2;
pub const CACHE_PER_SESSION: usize = 8;

/// Whether `header` is the one header the stack writes: 12 bytes, all zero.
/// A nonzero `flags` or `gso_type` would ask the device for an offload that
/// was never negotiated (design 4.4).
pub fn tx_header_valid(header: &[u8]) -> bool {
    header.len() == HEADER && header.iter().all(|&b| b == 0)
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
    /// A name resolved, or why not.
    Resolve(Result<Answer, Status>),
    /// A `CONNECT` came up (`Ok`, with its socket) or failed.
    Connect { status: Status, handle: u16, local_port: u16 },
    /// An `ACCEPT` was answered: the new socket and its peer, or why not.
    Accept { status: Status, handle: u16, peer: (Ipv4Addr, u16), local_port: u16 },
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
    pub rx_other: u64,
    pub rx_no_socket: u64,
    pub rx_no_buffer: u64,
    pub rx_denied: u64,
    pub tx_frames: u64,
    pub tx_dropped: u64,
    pub arp_replies: u64,
    pub rx_spoofed: u64,
    pub tx_revoked: u64,
    pub echo_replies: u64,
    pub echo_limited: u64,
    pub unreachable_sent: u64,
    pub unreachable_limited: u64,
    pub events_lost: u64,
    /// DHCP messages refused by the client (wrong xid, server, state).
    pub dhcp_dropped: u64,
    /// Leases taken (first and renewed) and lost.
    pub leases: u64,
    pub leases_lost: u64,
    /// DNS datagrams from the wire that no query of ours matched.
    pub dns_ignored: u64,
    /// Another host claimed our address in ARP.
    pub arp_conflicts: u64,
    pub tcp_connects: u64,
    pub tcp_accepted: u64,
    pub tcp_segments_in: u64,
    pub tcp_segments_out: u64,
    pub tcp_bytes_delivered: u64,
    /// RSTs sent for segments to no connection, and refused by the limit.
    pub tcp_rst_sent: u64,
    pub tcp_rst_limited: u64,
    /// Challenge ACKs not queued because the stack-wide backstop was spent.
    pub tcp_challenge_gated: u64,
    /// TIME-WAIT sockets dropped for a new one, and orphans reset for age.
    pub tcp_time_wait_evicted: u64,
    pub tcp_orphans_reset: u64,
}

/// The largest frame, without the virtio header.
const FRAME: usize = 1514;
/// The shortest the device will be given: Ethernet pads to 60 and the device
/// does not.
const MIN_FRAME: usize = 60;
const RATE_PER_SEC: u32 = 16;
const EPHEMERAL_LO: u16 = 49_152;
const EPHEMERAL_SPAN: u64 = 16_384;

/// (node, generation) of a grant, so a node reused later is not mistaken for
/// the one a socket was made under.
type Owner = (u8, u64);

#[derive(Clone, Copy)]
struct Frame {
    len: usize,
    bytes: [u8; FRAME],
    owner: Option<Owner>,
    /// The session that asked for it, for the per-session share of `out`.
    session: Option<u8>,
}

impl Frame {
    const EMPTY: Frame = Frame { len: 0, bytes: [0; FRAME], owner: None, session: None };
}

#[derive(Clone, Copy)]
struct Posted {
    tag: u64,
    offset: u64,
    capacity: u32,
}

#[derive(Clone, Copy)]
struct Udp {
    owner: Owner,
    port: u16,
    /// The stack picked the port: the grant's `local_ports` do not apply
    /// (5.4), on the way out or the way in.
    ephemeral: bool,
    peer: Option<(Ipv4Addr, u16)>,
    posted: [Posted; POSTED],
    count: usize,
}

impl Udp {
    /// What the grant is asked about this socket's own port.
    fn local(&self) -> Local {
        if self.ephemeral { Local::Ephemeral } else { Local::Port(self.port) }
    }
}

/// A name being resolved for a session; its token in the session's
/// resolver is its place in `resolves`.
#[derive(Clone, Copy)]
struct ResolveRec {
    tag: u64,
    owner: Owner,
    /// The source port of the query: not to be given to a socket.
    port: u16,
}

type SessionResolver = Resolver<CACHE_PER_SESSION, RESOLVES_PER_SESSION>;

#[derive(Clone, Copy)]
struct Session {
    open: bool,
    token: u64,
    /// The grant the session was opened under: it is charged to it, and ends
    /// when it is revoked.
    opener: Owner,
    grants: [Option<Owner>; GRANTS_PER_SESSION],
    sockets: [Option<Udp>; HANDLES],
    /// TCP sockets of the session, by handle (a handle is in one of the two).
    tcp: [Option<stream::Ref>; HANDLES],
    /// The session's own resolver and cache; a new session starts empty.
    resolver: SessionResolver,
    resolves: [Option<ResolveRec>; RESOLVES_PER_SESSION],
}

impl Session {
    const CLOSED: Session = Session {
        open: false,
        token: 0,
        opener: (0, 0),
        grants: [None; GRANTS_PER_SESSION],
        sockets: [None; HANDLES],
        tcp: [None; HANDLES],
        resolver: SessionResolver::sized(Ipv4Addr::UNSPECIFIED),
        resolves: [None; RESOLVES_PER_SESSION],
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeldKind {
    Send,
    Ping(usize),
}

/// A frame waiting for the MAC of its next hop.
#[derive(Clone, Copy)]
struct Held {
    used: bool,
    hop: Ipv4Addr,
    session: usize,
    tag: u64,
    kind: HeldKind,
    mac: Option<Mac>,
    frame: Frame,
}

impl Held {
    const NONE: Held = Held {
        used: false,
        hop: Ipv4Addr([0; 4]),
        session: 0,
        tag: 0,
        kind: HeldKind::Send,
        mac: None,
        frame: Frame::EMPTY,
    };
}

#[derive(Clone, Copy)]
struct PingRec {
    used: bool,
    session: usize,
    tag: u64,
    dst: Ipv4Addr,
    ident: u16,
    seq: u16,
    sent: u64,
    owner: Owner,
}

impl PingRec {
    const NONE: PingRec = PingRec { used: false, session: 0, tag: 0, dst: Ipv4Addr([0; 4]), ident: 0, seq: 0, sent: 0, owner: (0, 0) };
}

/// At most 16 a second, over fixed one-second windows.
#[derive(Clone, Copy)]
struct Window {
    start: u64,
    count: u32,
}

impl Window {
    fn allow(&mut self, now: u64) -> bool {
        if now < self.start || now - self.start >= 1_000 {
            self.start = now;
            self.count = 0;
        }
        if self.count >= RATE_PER_SEC {
            return false;
        }
        self.count += 1;
        true
    }
}

enum Route {
    Mac(Mac),
    Pending,
}

/// What the stack knows of its address, for a `LEASE` query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseInfo {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    pub dns: [Ipv4Addr; dhcp::MAX_DNS],
    pub dns_count: u8,
    /// Seconds of lease left; `u32::MAX` for a static address.
    pub remaining_secs: u32,
    /// The address came from DHCP.
    pub dhcp: bool,
}

/// The answer to [`Stack::resolve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolved {
    /// From the session's cache, now.
    Done(Answer),
    /// An [`Event`] of kind [`Kind::Resolve`] will say how it ended.
    Pending,
}

fn dns_status(failure: Failure) -> Status {
    match failure {
        Failure::NxDomain | Failure::NoData => Status::NoName,
        Failure::ServerFailure | Failure::Truncated => Status::DnsFailed,
        Failure::Timeout => Status::Timeout,
    }
}

pub struct Stack {
    cfg: Config,
    link_up: bool,
    /// When `poll` first found the link down.
    down_at: Option<u64>,
    /// The link has been up at least once: a later up is a new link.
    seen_up: bool,
    /// The link came back: DHCP starts over at the next `transmit`.
    relink: bool,
    gone: bool,
    /// The DHCP client, if the address is not static, and the lease it holds
    /// with the time it was taken.
    dhcp: Option<dhcp::Client>,
    lease: Option<(Lease, u64)>,
    /// The MAC the last accepted DHCP message came from: where a renewal
    /// goes if ARP has not learned the server.
    server_mac: Option<Mac>,
    /// The resolver's server (a lease's first DNS server), or none.
    dns_server: Ipv4Addr,
    /// The last time the stack was given, for `next_deadline`.
    last_now: u64,
    /// The ISN key (5.4: fresh from the entropy source every boot) and the
    /// key for everything else that must not be guessed: session tokens,
    /// ephemeral ports, ping identifiers.
    isn: [u8; 16],
    secret: [u8; 16],
    counter: u64,
    arp: ArpCache,
    grants: Tree,
    sessions: [Session; SESSIONS],
    held: [Held; HELD],
    pings: [PingRec; PINGS],
    out: [Frame; OUT],
    out_head: usize,
    out_len: usize,
    events: [Event; EVENTS],
    ev_head: usize,
    ev_len: usize,
    /// Of the events waiting, how many are each session's.
    ev_of: [u16; SESSIONS],
    echo_window: Window,
    unreachable_window: Window,
    tcp: stream::Tcp,
    stats: Stats,
}

/// What a `REVOKE` took away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revoked {
    /// A bit per grant node removed.
    pub nodes: u32,
    /// A bit per session ended.
    pub sessions: u16,
}

fn map_grant(error: grant::Error) -> Status {
    match error {
        grant::Error::Revoked => Status::Revoked,
        grant::Error::Quota => Status::Quota,
        grant::Error::Full => Status::Full,
        grant::Error::Invalid => Status::Invalid,
        grant::Error::Unknown | grant::Error::Widens | grant::Error::NotChild => Status::Denied,
    }
}

/// A host address that is not broadcast, loopback, multicast, "this
/// network" (0/8) or reserved.
fn host_address(ip: Ipv4Addr) -> bool {
    let [a, ..] = ip.0;
    a != 0 && ip != Ipv4Addr::BROADCAST && a != 127 && a < 224
}

fn group_mac(mac: Mac) -> bool {
    mac.0[0] & 1 != 0
}

/// Compares in time that does not depend on where the words differ.
fn ct_eq(a: u64, b: u64) -> bool {
    let x = a ^ b;
    core::hint::black_box(x | x.wrapping_neg()) >> 63 == 0
}

/// Overwrites `bytes` with zeros in a way the compiler may not drop.
pub fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        *b = 0;
    }
    core::hint::black_box(&*bytes);
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

impl Stack {
    /// A stack with no address that asks for one by DHCP from `now` on. The
    /// rest as [`Stack::new`]. Until a lease arrives nothing but DHCP is sent
    /// and every request that needs an address is refused as `NoLease`.
    pub fn new_dhcp(mac: Mac, now: u64, key: [u8; 32]) -> Stack {
        let config = Config { mac, ip: Ipv4Addr::UNSPECIFIED, prefix: 32, gateway: Ipv4Addr::UNSPECIFIED };
        let mut stack = Stack::new(config, key);
        let rand = stack.hash(b"dhcp");
        stack.dhcp = Some(dhcp::Client::new(mac, now, rand));
        stack.last_now = now;
        stack
    }

    /// As [`Stack::new_dhcp`], and the caller's copy of the key is wiped.
    pub fn new_dhcp_wiping(mac: Mac, now: u64, key: &mut [u8; 32]) -> Stack {
        let stack = Stack::new_dhcp(mac, now, *key);
        wipe(key);
        stack
    }

    /// A stack with a static address. `key` is 32 bytes from the kernel's
    /// seeded generator (`user::entropy::fill`, never `fill_weak`); the
    /// caller must refuse to start without them. The first half is the ISN
    /// key and the second half keys everything else; neither is ever sent,
    /// stored or logged.
    pub fn new(config: Config, key: [u8; 32]) -> Stack {
        let mut isn = [0u8; 16];
        let mut secret = [0u8; 16];
        let (a, b) = key.split_at(16);
        isn.copy_from_slice(a);
        secret.copy_from_slice(b);
        let sockets = (SESSIONS * HANDLES + grant::NODES) as u32;
        Stack {
            cfg: config,
            link_up: false,
            down_at: None,
            seen_up: false,
            relink: false,
            gone: false,
            dhcp: None,
            lease: None,
            server_mac: None,
            dns_server: Ipv4Addr::UNSPECIFIED,
            last_now: 0,
            isn,
            secret,
            counter: 0,
            arp: ArpCache::new(),
            grants: Tree::new(Spec::everything(sockets)),
            sessions: [Session::CLOSED; SESSIONS],
            held: [Held::NONE; HELD],
            pings: [PingRec::NONE; PINGS],
            out: [Frame::EMPTY; OUT],
            out_head: 0,
            out_len: 0,
            events: [Event { session: 0, tag: 0, kind: Kind::Recv(Status::Ok) }; EVENTS],
            ev_head: 0,
            ev_len: 0,
            ev_of: [0; SESSIONS],
            echo_window: Window { start: 0, count: 0 },
            unreachable_window: Window { start: 0, count: 0 },
            tcp: stream::Tcp::new(),
            stats: Stats::default(),
        }
    }

    /// Makes this stack instance `instance` of the service
    /// (`docs/design-restart.md` 6.2): its grants' generations are its own.
    /// Only before any grant is derived (it replaces the tree), and in
    /// place: the stack is too big to move again on the service's stack.
    /// `false`, and nothing changes, past [`grant::MAX_INSTANCE`].
    #[must_use]
    pub fn set_instance(&mut self, instance: u32) -> bool {
        let sockets = (SESSIONS * HANDLES + grant::NODES) as u32;
        match Tree::with_instance(Spec::everything(sockets), instance) {
            Some(tree) => {
                self.grants = tree;
                true
            }
            None => false,
        }
    }

    /// As [`Stack::new`], and the caller's copy of the key is wiped.
    pub fn new_wiping(config: Config, key: &mut [u8; 32]) -> Stack {
        let stack = Stack::new(config, *key);
        wipe(key);
        stack
    }

    /// A destination or source that is a single host: not broadcast (the
    /// limited one, or this subnet's), not the subnet's network address, not
    /// 0/8, loopback, multicast or reserved.
    fn unicast(&self, ip: Ipv4Addr) -> bool {
        if !host_address(ip) {
            return false;
        }
        let len = self.cfg.prefix;
        if len < 31 && self.in_subnet(ip) {
            // A prefix of 0 leaves all 32 bits to the host: a shift by 32 is not defined.
            let all = u32::MAX.checked_shr(u32::from(len.min(32))).unwrap_or(0);
            let host = all & u32::from_be_bytes(ip.0);
            if host == 0 || host == all {
                return false;
            }
        }
        true
    }

    /// The key TCP (stage N5) seeds its initial sequence numbers with.
    pub fn isn_key(&self) -> IsnKey {
        IsnKey(self.isn)
    }

    pub fn config(&self) -> Config {
        self.cfg
    }

    pub fn link(&mut self, up: bool) {
        if up && !self.link_up && self.seen_up {
            // A link that went away may come back to another network.
            self.relink = true;
        }
        self.seen_up |= up;
        self.link_up = up;
        if up {
            self.down_at = None;
        }
    }

    /// Whether the stack has an address (a static one, or a lease).
    pub fn bound(&self) -> bool {
        self.cfg.ip != Ipv4Addr::UNSPECIFIED
    }

    /// The address, router and resolvers in use, if there is an address.
    pub fn lease_info(&self, now: u64) -> Option<LeaseInfo> {
        if !self.bound() {
            return None;
        }
        // A lease past its end is no address, even if the link has been down
        // and nothing has run the client's timers.
        if self.lease.is_some_and(|(l, since)| now.saturating_sub(since) / 1000 >= u64::from(l.lease_secs)) {
            return None;
        }
        let router = (self.cfg.gateway != Ipv4Addr::UNSPECIFIED).then_some(self.cfg.gateway);
        Some(match self.lease {
            Some((l, since)) => LeaseInfo {
                address: self.cfg.ip,
                prefix: self.cfg.prefix,
                router,
                dns: l.dns,
                dns_count: l.dns_count,
                remaining_secs: l.lease_secs.saturating_sub(u32::try_from(now.saturating_sub(since) / 1000).unwrap_or(u32::MAX)),
                dhcp: true,
            },
            None => LeaseInfo {
                address: self.cfg.ip,
                prefix: self.cfg.prefix,
                router,
                dns: [Ipv4Addr::UNSPECIFIED; dhcp::MAX_DNS],
                dns_count: 0,
                remaining_secs: u32::MAX,
                dhcp: false,
            },
        })
    }

    pub fn grants(&self) -> &Tree {
        &self.grants
    }

    pub fn root_badge(&self) -> u64 {
        self.grants.root_badge()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn session_open(&self, session: usize) -> bool {
        self.sessions.get(session).is_some_and(|s| s.open)
    }

    pub fn sockets_open(&self) -> usize {
        self.sessions.iter().map(|s| s.sockets.iter().flatten().count() + s.tcp.iter().flatten().count()).sum()
    }

    fn hash(&mut self, what: &[u8]) -> u64 {
        self.counter = self.counter.wrapping_add(1);
        let mut input = [0u8; 40];
        let n = what.len().min(32);
        if let (Some(dst), Some(src)) = (input.get_mut(..n), what.get(..n)) {
            dst.copy_from_slice(src);
        }
        if let Some(tail) = input.get_mut(32..) {
            tail.copy_from_slice(&self.counter.to_le_bytes());
        }
        siphash24(&self.secret, &input)
    }

    // ---- completions ----

    /// Whether `session` may be owed one more answer ([`OWED_PER_SESSION`]).
    /// Asked before a request that an [`Event`] may answer is taken.
    fn may_owe(&self, session: usize) -> Result<(), Status> {
        let s = self.sessions.get(session).ok_or(Status::Denied)?;
        let owed = usize::from(self.ev_of.get(session).copied().unwrap_or(0))
            + s.sockets.iter().flatten().map(|u| u.count).sum::<usize>()
            + s.resolves.iter().flatten().count()
            + self.held.iter().filter(|h| h.used && h.session == session && h.kind == HeldKind::Send).count()
            + self.pings.iter().filter(|p| p.used && p.session == session).count()
            + self.tcp_owed(session);
        if owed < OWED_PER_SESSION { Ok(()) } else { Err(Status::Full) }
    }

    /// Queues an answer. There is room: `may_owe` kept a place for it when
    /// the request was taken.
    fn push_event(&mut self, session: usize, tag: u64, kind: Kind) {
        if self.ev_len == EVENTS {
            self.stats.events_lost += 1;
            return;
        }
        let at = (self.ev_head + self.ev_len) % EVENTS;
        if let Some(slot) = self.events.get_mut(at) {
            *slot = Event { session, tag, kind };
            self.ev_len += 1;
            if let Some(n) = self.ev_of.get_mut(session) {
                *n += 1;
            }
        }
    }

    pub fn event(&mut self) -> Option<Event> {
        if self.ev_len == 0 {
            return None;
        }
        let e = self.events.get(self.ev_head).copied();
        self.ev_head = (self.ev_head + 1) % EVENTS;
        self.ev_len -= 1;
        if let Some(n) = e.and_then(|e| self.ev_of.get_mut(e.session)) {
            *n = n.saturating_sub(1);
        }
        e
    }

    /// Takes every event of `session` out of the queue: the client is gone,
    /// and a later session of the same number must not be sent its answers.
    fn purge_events(&mut self, session: usize) {
        let mut kept = 0;
        for k in 0..self.ev_len {
            let at = (self.ev_head + k) % EVENTS;
            let Some(e) = self.events.get(at).copied() else { continue };
            if e.session != session {
                let to = (self.ev_head + kept) % EVENTS;
                if let Some(slot) = self.events.get_mut(to) {
                    *slot = e;
                }
                kept += 1;
            }
        }
        self.ev_len = kept;
        if let Some(n) = self.ev_of.get_mut(session) {
            *n = 0;
        }
    }

    // ---- sessions and grants ----

    fn grant_of(&self, owner: Owner) -> bool {
        self.grants.is_live(usize::from(owner.0), owner.1)
    }

    /// The grant a session names by badge: current, and one it holds.
    fn held_grant(&self, session: usize, badge: u64) -> Result<Owner, Status> {
        let index = self.grants.find(badge).map_err(map_grant)?;
        let owner: Owner = (index as u8, self.grants.generation(index));
        let s = self.sessions.get(session).filter(|s| s.open).ok_or(Status::Denied)?;
        if s.grants.contains(&Some(owner)) { Ok(owner) } else { Err(Status::Denied) }
    }

    /// Opens a session on the grant `badge` named (the endpoint it called
    /// through). The token is what `close_session` and `add_grant` need:
    /// session numbers are small, the token is not.
    pub fn open_session(&mut self, badge: u64) -> Result<(usize, u64), Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        let index = self.grants.find(badge).map_err(map_grant)?;
        let slot = self.sessions.iter().position(|s| !s.open).ok_or(Status::Quota)?;
        let mut token = self.hash(&[b't', slot as u8]);
        if token == 0 {
            token = 1;
        }
        let owner: Owner = (index as u8, self.grants.generation(index));
        // A session is charged to the grant it is opened under.
        self.grants.take_session(index).map_err(map_grant)?;
        if let Some(s) = self.sessions.get_mut(slot) {
            *s = Session { open: true, token, opener: owner, resolver: SessionResolver::sized(self.dns_server), ..Session::CLOSED };
            if let Some(first) = s.grants.first_mut() {
                *first = Some(owner);
            }
        }
        Ok((slot, token))
    }

    fn check_token(&self, session: usize, token: u64) -> Result<(), Status> {
        match self.sessions.get(session) {
            Some(s) if s.open && ct_eq(s.token, token) => Ok(()),
            _ => Err(Status::Denied),
        }
    }

    /// Lets `session` use the grant `badge` (the endpoint this call came
    /// through). Needs the session's token.
    pub fn add_grant(&mut self, session: usize, token: u64, badge: u64) -> Result<(), Status> {
        self.check_token(session, token)?;
        let index = self.grants.find(badge).map_err(map_grant)?;
        let owner: Owner = (index as u8, self.grants.generation(index));
        let s = self.sessions.get_mut(session).ok_or(Status::Denied)?;
        if s.grants.contains(&Some(owner)) {
            return Ok(());
        }
        let slot = s.grants.iter_mut().find(|g| g.is_none()).ok_or(Status::Quota)?;
        *slot = Some(owner);
        Ok(())
    }

    pub fn close_session(&mut self, session: usize, token: u64) -> Result<(), Status> {
        self.check_token(session, token)?;
        self.drop_session(session);
        Ok(())
    }

    /// Ends a session whoever asked (the client's memory is gone, or it
    /// closed): every socket is closed, the quota returns, nothing held for
    /// it is sent, and no answer is left queued for it.
    pub fn drop_session(&mut self, session: usize) {
        let Some(s) = self.sessions.get_mut(session) else { return };
        if !s.open {
            return;
        }
        let ended = core::mem::replace(s, Session::CLOSED);
        if self.grant_of(ended.opener) {
            self.grants.give_session(usize::from(ended.opener.0));
        }
        let sockets = ended.sockets;
        for sock in sockets.iter().flatten() {
            if self.grant_of(sock.owner) {
                self.grants.give_socket(usize::from(sock.owner.0));
            }
        }
        self.tcp_drop_session(session);
        for h in self.held.iter_mut().filter(|h| h.used && h.session == session) {
            h.used = false;
        }
        for p in self.pings.iter_mut().filter(|p| p.used && p.session == session) {
            p.used = false;
        }
        self.purge_events(session);
    }

    /// `DERIVE`: a narrower grant below `badge`'s.
    pub fn derive(&mut self, badge: u64, words: [u64; 4]) -> Result<u64, Status> {
        let parent = self.grants.find(badge).map_err(map_grant)?;
        let spec = Spec::unpack(words).map_err(map_grant)?;
        self.grants.derive(parent, spec).map(|(_, b)| b).map_err(map_grant)
    }

    /// `INFO`: the grant's fields, sockets open under it, quota lent on.
    pub fn info(&self, badge: u64) -> Result<(Spec, u32, u32), Status> {
        let index = self.grants.find(badge).map_err(map_grant)?;
        let spec = *self.grants.spec(index).ok_or(Status::Denied)?;
        let (open, lent) = self.grants.usage(index).ok_or(Status::Denied)?;
        Ok((spec, open, lent))
    }

    /// `REVOKE`: removes grant `child`, a direct child of `badge`'s, and
    /// everything under it: their sockets close (posted buffers come back
    /// as `Revoked`), what they held for ARP is dropped, their pings end.
    ///
    /// Sessions opened under a revoked grant end too. The answer says which
    /// grant nodes went (a bit each) and which sessions ended (a bit each),
    /// for the caller to release what it holds for them.
    pub fn revoke(&mut self, badge: u64, child: u32) -> Result<Revoked, Status> {
        let caller = self.grants.find(badge).map_err(map_grant)?;
        let mask = self.grants.revoke(caller, usize::try_from(child).map_err(|_| Status::Denied)?).map_err(map_grant)?;
        let revoked = |o: Owner| mask & 1u32.checked_shl(u32::from(o.0)).unwrap_or(0) != 0;
        let mut ended = 0u16;
        for n in 0..SESSIONS {
            if self.sessions.get(n).is_some_and(|s| s.open && revoked(s.opener)) {
                self.drop_session(n);
                ended |= 1 << n;
            }
        }
        for n in 0..SESSIONS {
            if let Some(s) = self.sessions.get_mut(n) {
                for g in s.grants.iter_mut() {
                    if g.is_some_and(revoked) {
                        *g = None;
                    }
                }
            }
            for h in 0..HANDLES {
                let Some(sock) = self.sessions.get(n).and_then(|s| s.sockets.get(h)).copied().flatten() else { continue };
                if revoked(sock.owner) {
                    if let Some(slot) = self.sessions.get_mut(n).and_then(|s| s.sockets.get_mut(h)) {
                        *slot = None;
                    }
                    for p in sock.posted.iter().take(sock.count) {
                        self.push_event(n, p.tag, Kind::Recv(Status::Revoked));
                    }
                }
            }
        }
        self.tcp_revoke(mask);
        for k in 0..HELD {
            let Some(h) = self.held.get(k).copied() else { continue };
            if h.used && h.frame.owner.is_some_and(revoked) {
                self.finish_held(k, Status::Revoked);
            }
        }
        for k in 0..PINGS {
            let Some(p) = self.pings.get(k).copied() else { continue };
            if p.used && revoked(p.owner) {
                self.end_ping(k, Status::Revoked, 0);
            }
        }
        for n in 0..SESSIONS {
            for k in 0..RESOLVES_PER_SESSION {
                let Some(rec) = self.sessions.get(n).and_then(|s| s.resolves.get(k)).copied().flatten() else { continue };
                if revoked(rec.owner) {
                    self.end_resolve(n, k, Err(Status::Revoked));
                }
            }
        }
        Ok(Revoked { nodes: mask, sessions: ended })
    }

    // ---- sockets ----

    fn port_in_use(&self, port: u16) -> bool {
        // 68 is DHCP's while it runs; a query's source port is its alone.
        (self.dhcp.is_some() && port == dhcp::CLIENT_PORT)
            || self.sessions.iter().flat_map(|s| s.sockets.iter().flatten()).any(|u| u.port == port)
            || self.sessions.iter().flat_map(|s| s.resolves.iter().flatten()).any(|r| r.port == port)
    }

    fn ephemeral(&mut self) -> Option<u16> {
        for _ in 0..32 {
            let pick = self.hash(b"port") % EPHEMERAL_SPAN;
            let port = EPHEMERAL_LO.checked_add(pick as u16)?;
            if !self.port_in_use(port) {
                return Some(port);
            }
        }
        None
    }

    /// `UDP`: a socket under the grant `grant`, bound to `local_port` (0: the
    /// stack picks), optionally connected to `peer`. Returns the handle.
    pub fn udp_open(&mut self, session: usize, grant: u64, local_port: u16, peer: Option<(Ipv4Addr, u16)>) -> Result<u16, Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        let owner = self.held_grant(session, grant)?;
        let spec = *self.grants.spec(usize::from(owner.0)).ok_or(Status::Denied)?;
        let flow = Flow {
            role: role::UDP,
            remote: peer.map(|p| p.0),
            remote_port: peer.map(|p| p.1),
            local: Some(if local_port == 0 { Local::Ephemeral } else { Local::Port(local_port) }),
        };
        if !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        if peer.is_some_and(|(ip, _)| !self.unicast(ip)) {
            return Err(Status::Invalid);
        }
        let handle = self.free_handle(session)?;
        let port = if local_port == 0 {
            self.ephemeral().ok_or(Status::InUse)?
        } else if self.port_in_use(local_port) {
            return Err(Status::InUse);
        } else {
            local_port
        };
        self.grants.take_socket(usize::from(owner.0)).map_err(map_grant)?;
        let sock = Udp { owner, port, ephemeral: local_port == 0, peer, posted: [Posted { tag: 0, offset: 0, capacity: 0 }; POSTED], count: 0 };
        if let Some(slot) = self.sessions.get_mut(session).and_then(|s| s.sockets.get_mut(handle)) {
            *slot = Some(sock);
        }
        Ok(handle as u16)
    }

    fn socket(&mut self, session: usize, handle: u16) -> Result<&mut Udp, Status> {
        self.sessions
            .get_mut(session)
            .filter(|s| s.open)
            .and_then(|s| s.sockets.get_mut(usize::from(handle)))
            .and_then(Option::as_mut)
            .ok_or(Status::NoHandle)
    }

    /// `RECV`: offers a buffer (`offset`, `capacity` in the session's pool)
    /// for one datagram. The answer is a [`Delivery`] from `receive`, or an
    /// [`Event`] if the socket closes first.
    pub fn recv(&mut self, session: usize, handle: u16, tag: u64, offset: u64, capacity: u32) -> Result<(), Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        if self.tcp_ref(session, handle).is_ok() {
            return self.tcp_post_recv(session, handle, tag, offset, capacity);
        }
        self.socket(session, handle)?;
        self.may_owe(session)?;
        let sock = self.socket(session, handle)?;
        let slot = sock.posted.get_mut(sock.count).ok_or(Status::Full)?;
        *slot = Posted { tag, offset, capacity };
        sock.count += 1;
        Ok(())
    }

    /// `CLOSE`: posted buffers come back as `Closed`, the quota returns.
    pub fn close(&mut self, session: usize, handle: u16) -> Result<(), Status> {
        if let Some(done) = self.tcp_close(session, handle) {
            return done;
        }
        self.socket(session, handle)?;
        let sock = self
            .sessions
            .get_mut(session)
            .and_then(|s| s.sockets.get_mut(usize::from(handle)))
            .and_then(Option::take)
            .ok_or(Status::NoHandle)?;
        if self.grant_of(sock.owner) {
            self.grants.give_socket(usize::from(sock.owner.0));
        }
        for p in sock.posted.iter().take(sock.count) {
            self.push_event(session, p.tag, Kind::Recv(Status::Closed));
        }
        Ok(())
    }

    /// Everything waiting ends with `Gone`, and nothing more goes in or out.
    pub fn gone(&mut self) {
        if self.gone {
            return;
        }
        self.gone = true;
        for n in 0..SESSIONS {
            for h in 0..HANDLES {
                let Some(sock) = self.sessions.get(n).and_then(|s| s.sockets.get(h)).copied().flatten() else { continue };
                for p in sock.posted.iter().take(sock.count) {
                    self.push_event(n, p.tag, Kind::Recv(Status::Gone));
                }
                if let Some(slot) = self.sessions.get_mut(n).and_then(|s| s.sockets.get_mut(h)) {
                    if let Some(u) = slot.as_mut() {
                        u.count = 0;
                    }
                }
            }
        }
        for k in 0..HELD {
            if self.held.get(k).is_some_and(|h| h.used) {
                self.finish_held(k, Status::Gone);
            }
        }
        for k in 0..PINGS {
            if self.pings.get(k).is_some_and(|p| p.used) {
                self.end_ping(k, Status::Gone, 0);
            }
        }
        for n in 0..SESSIONS {
            for k in 0..RESOLVES_PER_SESSION {
                if self.sessions.get(n).and_then(|s| s.resolves.get(k)).is_some_and(Option::is_some) {
                    self.end_resolve(n, k, Err(Status::Gone));
                }
            }
        }
        self.tcp_end_all(Status::Gone);
        self.out_len = 0;
    }

    // ---- building frames ----

    /// The IP identification: keyed and different every time, so it tells a
    /// listener nothing of how much this host sends.
    fn next_id(&mut self) -> u16 {
        self.hash(b"id") as u16
    }

    fn ip_frame(&mut self, dst_mac: Mac, dst: Ipv4Addr, protocol: u8, payload: &[u8], owner: Option<Owner>, session: Option<usize>) -> Option<Frame> {
        self.ip_frame_from(self.cfg.ip, dst_mac, dst, protocol, payload, owner, session)
    }

    #[allow(clippy::too_many_arguments)]
    fn ip_frame_from(&mut self, src: Ipv4Addr, dst_mac: Mac, dst: Ipv4Addr, protocol: u8, payload: &[u8], owner: Option<Owner>, session: Option<usize>) -> Option<Frame> {
        let mut frame = Frame { owner, session: session.map(|s| s as u8), ..Frame::EMPTY };
        let repr = ipv4::Repr { tos: 0, id: self.next_id(), dont_fragment: true, ttl: 64, protocol, src, dst };
        ethernet::emit_header(&mut frame.bytes, dst_mac, self.cfg.mac, ethernet::ETHERTYPE_IPV4).ok()?;
        let body = frame.bytes.get_mut(ethernet::HEADER_LEN..)?;
        let n = ipv4::emit(body, &repr, payload).ok()?;
        frame.len = (ethernet::HEADER_LEN + n).max(MIN_FRAME);
        Some(frame)
    }

    fn arp_frame(&self, dst_mac: Mac, packet: &arp::Packet) -> Option<Frame> {
        let mut frame = Frame::EMPTY;
        ethernet::emit_header(&mut frame.bytes, dst_mac, self.cfg.mac, ethernet::ETHERTYPE_ARP).ok()?;
        let n = arp::emit(frame.bytes.get_mut(ethernet::HEADER_LEN..)?, packet).ok()?;
        frame.len = (ethernet::HEADER_LEN + n).max(MIN_FRAME);
        Some(frame)
    }

    fn push_out(&mut self, frame: Frame) -> bool {
        if self.out_len == OUT {
            self.stats.tx_dropped += 1;
            return false;
        }
        let at = (self.out_head + self.out_len) % OUT;
        if let Some(slot) = self.out.get_mut(at) {
            *slot = frame;
            self.out_len += 1;
            return true;
        }
        false
    }

    fn in_subnet(&self, ip: Ipv4Addr) -> bool {
        grant::Prefix { addr: self.cfg.ip, len: self.cfg.prefix }.contains(ip)
    }

    /// The next hop for `dst`: itself on the subnet, else the gateway (the
    /// unspecified address if there is none).
    fn hop(&self, dst: Ipv4Addr) -> Ipv4Addr {
        if self.in_subnet(dst) { dst } else { self.cfg.gateway }
    }

    /// Where a frame for `dst` goes: our own MAC for our own address (the
    /// service loops it back), the cache's answer, or a held slot waits.
    fn route(&mut self, now: u64, session: usize, dst: Ipv4Addr, kind: HeldKind) -> Result<Route, Status> {
        if dst == self.cfg.ip {
            return Ok(Route::Mac(self.cfg.mac));
        }
        let hop = self.hop(dst);
        if hop == Ipv4Addr::UNSPECIFIED {
            return Err(Status::Unreachable);
        }
        if let Some(mac) = self.arp.peek(now, hop) {
            return Ok(Route::Mac(mac));
        }
        let slot = self.held.iter().position(|h| !h.used).ok_or(Status::Full)?;
        if self.held.iter().filter(|h| h.used && h.session == session).count() >= HELD_PER_SESSION {
            return Err(Status::Full);
        }
        // A ping asked already, and is counted.
        if kind == HeldKind::Send {
            self.may_owe(session)?;
        }
        match self.arp.lookup(now, hop, Some(slot as u32)) {
            Lookup::Hit(mac) => Ok(Route::Mac(mac)),
            Lookup::Pending { .. } => Ok(Route::Pending),
            Lookup::Unreachable => Err(Status::Unreachable),
            Lookup::Full => Err(Status::Full),
        }
    }

    /// Queues `frame` (an IP frame whose destination MAC is not known yet, if
    /// `route` says pending) after `route`.
    fn dispatch(&mut self, now: u64, dst: Ipv4Addr, protocol: u8, payload: &[u8], owner: Owner, session: usize, tag: u64, kind: HeldKind) -> Result<Sent, Status> {
        let route = self.route(now, session, dst, kind)?;
        let mac = match route {
            Route::Mac(mac) => mac,
            Route::Pending => Mac::ZERO,
        };
        let frame = self.ip_frame(mac, dst, protocol, payload, Some(owner), Some(session)).ok_or(Status::Invalid)?;
        match route {
            Route::Mac(_) => {
                let mine = (0..self.out_len)
                    .filter(|k| self.out.get((self.out_head + k) % OUT).is_some_and(|f| f.session == Some(session as u8)))
                    .count();
                if self.out_len == OUT || mine >= OUT_PER_SESSION {
                    return Err(Status::Full);
                }
                self.push_out(frame);
                Ok(Sent::Done)
            }
            Route::Pending => {
                let hop = self.hop(dst);
                let slot = self.held.iter().position(|h| !h.used).ok_or(Status::Full)?;
                if let Some(h) = self.held.get_mut(slot) {
                    *h = Held { used: true, hop, session, tag, kind, mac: None, frame };
                }
                Ok(Sent::Pending)
            }
        }
    }

    fn finish_held(&mut self, k: usize, status: Status) {
        let Some(h) = self.held.get_mut(k) else { return };
        if !h.used {
            return;
        }
        h.used = false;
        let (session, tag, kind) = (h.session, h.tag, h.kind);
        match kind {
            HeldKind::Send => self.push_event(session, tag, Kind::Send(status)),
            HeldKind::Ping(p) => self.end_ping(p, status, 0),
        }
    }

    fn end_ping(&mut self, k: usize, status: Status, rtt_ms: u32) {
        let Some(p) = self.pings.get_mut(k) else { return };
        if !p.used {
            return;
        }
        p.used = false;
        let (session, tag) = (p.session, p.tag);
        for h in self.held.iter_mut() {
            if h.used && h.kind == HeldKind::Ping(k) {
                h.used = false;
            }
        }
        self.push_event(session, tag, Kind::Ping { status, rtt_ms });
    }

    // ---- sending ----

    fn can_send(&self) -> Result<(), Status> {
        if self.gone {
            Err(Status::Gone)
        } else if !self.link_up {
            Err(Status::Down)
        } else if !self.bound() {
            Err(Status::NoLease)
        } else {
            Ok(())
        }
    }

    /// `SENDTO`: one datagram from the socket. `to` is for an unconnected
    /// socket, `None` for a connected one. The grant is checked here and
    /// again when the frame leaves.
    pub fn send_to(&mut self, now: u64, session: usize, handle: u16, to: Option<(Ipv4Addr, u16)>, payload: &[u8], tag: u64) -> Result<Sent, Status> {
        self.can_send()?;
        if payload.len() > MAX_PAYLOAD {
            return Err(Status::Invalid);
        }
        let sock = *self.socket(session, handle)?;
        let (dst, port) = match (sock.peer, to) {
            (Some(p), None) => p,
            (None, Some(t)) => t,
            _ => return Err(Status::Invalid),
        };
        if !self.unicast(dst) && dst != self.cfg.ip || port == 0 {
            return Err(Status::Invalid);
        }
        if !self.grant_of(sock.owner) {
            return Err(Status::Revoked);
        }
        let spec = *self.grants.spec(usize::from(sock.owner.0)).ok_or(Status::Revoked)?;
        let flow = Flow { role: role::UDP, remote: Some(dst), remote_port: Some(port), local: Some(sock.local()) };
        if !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        let mut datagram = [0u8; udp::HEADER_LEN + MAX_PAYLOAD];
        let d = udp::Datagram { src_port: sock.port, dst_port: port, payload };
        let n = udp::emit(&mut datagram, self.cfg.ip, dst, &d).map_err(|_| Status::Invalid)?;
        let body = datagram.get(..n).ok_or(Status::Invalid)?;
        self.dispatch(now, dst, ipv4::PROTO_UDP, body, sock.owner, session, tag, HeldKind::Send)
    }

    /// `PING`: an echo request to `dst`. The answer, or its absence after
    /// [`PING_TIMEOUT_MS`], is an [`Event`].
    pub fn ping(&mut self, now: u64, session: usize, grant: u64, dst: Ipv4Addr, seq: u16, payload: &[u8], tag: u64) -> Result<Sent, Status> {
        self.can_send()?;
        if payload.len() > MAX_PING {
            return Err(Status::Invalid);
        }
        let owner = self.held_grant(session, grant)?;
        let spec = *self.grants.spec(usize::from(owner.0)).ok_or(Status::Revoked)?;
        let flow = Flow { role: role::PING, remote: Some(dst), remote_port: None, local: None };
        if !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        if !self.unicast(dst) && dst != self.cfg.ip {
            return Err(Status::Invalid);
        }
        let slot = self.pings.iter().position(|p| !p.used).ok_or(Status::Full)?;
        if self.pings.iter().filter(|p| p.used && p.session == session).count() >= PINGS_PER_SESSION {
            return Err(Status::Full);
        }
        self.may_owe(session)?;
        let ident = self.hash(b"ping") as u16;
        let mut message = [0u8; icmp::HEADER_LEN + MAX_PING];
        let n = icmp::emit(&mut message, &icmp::Echo { kind: icmp::Kind::Request, ident, seq, data: payload }).map_err(|_| Status::Invalid)?;
        let body = message.get(..n).ok_or(Status::Invalid)?;
        // The record first, so a held frame can point at it.
        if let Some(p) = self.pings.get_mut(slot) {
            *p = PingRec { used: true, session, tag, dst, ident, seq, sent: now, owner };
        }
        match self.dispatch(now, dst, ipv4::PROTO_ICMP, body, owner, session, tag, HeldKind::Ping(slot)) {
            Ok(sent) => Ok(sent),
            Err(status) => {
                if let Some(p) = self.pings.get_mut(slot) {
                    p.used = false;
                }
                Err(status)
            }
        }
    }

    /// `LEASE`: [`Stack::lease_info`] for a session that holds a grant that
    /// allows something (a grant of no roles has no business with the
    /// address).
    pub fn lease_for(&self, now: u64, session: usize, grant: u64) -> Result<LeaseInfo, Status> {
        let owner = self.held_grant(session, grant)?;
        let spec = self.grants.spec(usize::from(owner.0)).ok_or(Status::Revoked)?;
        if spec.roles == 0 {
            return Err(Status::Denied);
        }
        // Without a link none is on its way, which is what there is to say.
        self.lease_info(now).ok_or(if self.link_up { Status::NoLease } else { Status::Down })
    }

    /// `RESOLVE`: the A records of `name` through the session's resolver.
    /// The grant must allow `resolve`; the query leaves from an ephemeral
    /// port the stack picks and is checked against the grant again when it
    /// leaves. A session may have [`RESOLVES_PER_SESSION`] in flight.
    pub fn resolve(&mut self, now: u64, session: usize, grant: u64, name: &[u8], tag: u64) -> Result<Resolved, Status> {
        self.can_send()?;
        self.last_now = now;
        if name.is_empty() || name.len() > MAX_NAME {
            return Err(Status::Invalid);
        }
        let owner = self.held_grant(session, grant)?;
        let spec = *self.grants.spec(usize::from(owner.0)).ok_or(Status::Revoked)?;
        let flow = Flow { role: role::RESOLVE, remote: None, remote_port: None, local: None };
        if !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        if self.dns_server == Ipv4Addr::UNSPECIFIED || self.hop(self.dns_server) == Ipv4Addr::UNSPECIFIED {
            return Err(Status::Unreachable);
        }
        let slot = self
            .sessions
            .get(session)
            .and_then(|s| s.resolves.iter().position(Option::is_none))
            .ok_or(Status::Full)?;
        self.may_owe(session)?;
        for _ in 0..4 {
            let id = self.hash(b"dns id") as u16;
            let port = self.ephemeral().ok_or(Status::Full)?;
            let case_bits = self.hash(b"dns 0x20");
            let s = self.sessions.get_mut(session).ok_or(Status::Denied)?;
            match s.resolver.resolve(now, slot as u32, name, id, port, case_bits) {
                Ok(Started::Done(Ok(answer))) => return Ok(Resolved::Done(answer)),
                Ok(Started::Done(Err(failure))) => return Err(dns_status(failure)),
                Ok(Started::Pending) => {
                    if let Some(r) = s.resolves.get_mut(slot) {
                        *r = Some(ResolveRec { tag, owner, port });
                    }
                    return Ok(Resolved::Pending);
                }
                Err(dns::StartError::Collision) => {}
                Err(dns::StartError::Busy) => return Err(Status::Full),
                Err(dns::StartError::BadName | dns::StartError::BadPort) => return Err(Status::Invalid),
            }
        }
        Err(Status::Full)
    }

    /// Ends the resolve in `slot` of `session` with `result`: its query is
    /// cancelled and the client is told.
    fn end_resolve(&mut self, session: usize, slot: usize, result: Result<Answer, Status>) {
        let Some(s) = self.sessions.get_mut(session) else { return };
        let Some(rec) = s.resolves.get_mut(slot).and_then(Option::take) else { return };
        s.resolver.cancel(slot as u32);
        self.push_event(session, rec.tag, Kind::Resolve(result));
    }

    /// A new lease, or the same one longer: the interface takes its address,
    /// prefix and router, and the resolver its server. A different address
    /// ends everything that was made for the old one.
    fn apply_lease(&mut self, now: u64, lease: Lease) {
        let gateway = lease.router.unwrap_or(Ipv4Addr::UNSPECIFIED);
        let config = Config { mac: self.cfg.mac, ip: lease.address, prefix: lease.prefix_len, gateway };
        if config != self.cfg {
            self.reconfigure(config);
        }
        let since = self.dhcp.as_ref().map_or(now, dhcp::Client::leased_at);
        self.lease = Some((lease, since));
        let server = lease.dns_servers().iter().copied().find(|&d| d != lease.address).unwrap_or(Ipv4Addr::UNSPECIFIED);
        self.set_dns(server, Status::Timeout);
        self.stats.leases += 1;
    }

    /// The lease is gone: no address, and what waited on it ends.
    fn lost(&mut self) {
        self.reconfigure(Config { mac: self.cfg.mac, ip: Ipv4Addr::UNSPECIFIED, prefix: 32, gateway: Ipv4Addr::UNSPECIFIED });
        self.lease = None;
        self.set_dns(Ipv4Addr::UNSPECIFIED, Status::NoLease);
        self.stats.leases_lost += 1;
    }

    /// Frames and pings made for the old address end (`NoLease`), the ARP
    /// cache (what it learned is of the old network) starts empty.
    fn reconfigure(&mut self, config: Config) {
        for k in 0..HELD {
            self.finish_held(k, Status::NoLease);
        }
        for k in 0..PINGS {
            self.end_ping(k, Status::NoLease, 0);
        }
        self.out_len = 0;
        self.arp = ArpCache::new();
        // A connection is bound to the address it was made for (a new
        // gateway or prefix leaves it be).
        if config.ip != self.cfg.ip {
            self.tcp_end_all(Status::NoLease);
        }
        self.cfg = config;
    }

    /// A different resolver ends the queries to the old one (as timeouts,
    /// now) and empties every cache.
    fn set_dns(&mut self, server: Ipv4Addr, ended: Status) {
        if server == self.dns_server {
            return;
        }
        self.dns_server = server;
        for n in 0..SESSIONS {
            for k in 0..RESOLVES_PER_SESSION {
                if self.sessions.get(n).and_then(|s| s.resolves.get(k)).is_some_and(Option::is_some) {
                    self.end_resolve(n, k, Err(ended));
                }
            }
            if let Some(s) = self.sessions.get_mut(n).filter(|s| s.open) {
                s.resolver.set_server(server);
            }
        }
    }

    /// Ends every query in flight of session `n` with `status`.
    fn fail_resolves(&mut self, n: usize, status: Status) {
        for k in 0..RESOLVES_PER_SESSION {
            if self.sessions.get(n).and_then(|s| s.resolves.get(k)).is_some_and(Option::is_some) {
                self.end_resolve(n, k, Err(status));
            }
        }
    }

    fn restart_dhcp(&mut self, now: u64) {
        if self.dhcp.is_none() {
            return;
        }
        if self.bound() {
            self.lost();
        }
        let rand = self.hash(b"dhcp");
        self.dhcp = Some(dhcp::Client::new(self.cfg.mac, now, rand));
        self.server_mac = None;
    }

    /// The DHCP client's next message as a frame; a lease it reports is
    /// applied on the way. `None` when it has nothing to send.
    fn poll_dhcp(&mut self, now: u64) -> Option<Frame> {
        loop {
            let rand = self.hash(b"dhcp");
            let mut buf = [0u8; 576];
            let output = self.dhcp.as_mut()?.poll(now, rand, &mut buf)?;
            match output {
                dhcp::Output::Transmit(tx) => {
                    let payload = buf.get(..tx.len)?;
                    let mut datagram = [0u8; udp::HEADER_LEN + 576];
                    let d = udp::Datagram { src_port: dhcp::CLIENT_PORT, dst_port: dhcp::SERVER_PORT, payload };
                    let n = udp::emit(&mut datagram, tx.src_ip, tx.dst_ip, &d).ok()?;
                    let mac = if tx.dst_ip == Ipv4Addr::BROADCAST {
                        Mac::BROADCAST
                    } else {
                        self.arp.peek(now, tx.dst_ip).or(self.server_mac).unwrap_or(Mac::BROADCAST)
                    };
                    return self.ip_frame_from(tx.src_ip, mac, tx.dst_ip, ipv4::PROTO_UDP, datagram.get(..n)?, None, None);
                }
                dhcp::Output::Bound(lease) | dhcp::Output::Renewed(lease) => self.apply_lease(now, lease),
                dhcp::Output::Lost => self.lost(),
            }
        }
    }

    /// The next DNS query of any session as a frame, or the end of a query
    /// as an event. A query waits until the ARP cache knows the way to the
    /// server (so none of its three tries is spent on ARP).
    fn poll_dns(&mut self, now: u64) -> Option<Frame> {
        let server = self.dns_server;
        let hop = self.hop(server);
        for n in 0..SESSIONS {
            loop {
                let busy = self.sessions.get(n).is_some_and(|s| s.open && s.resolver.in_flight() > 0);
                if !busy {
                    break;
                }
                let mut mac = None;
                if server != Ipv4Addr::UNSPECIFIED && self.bound() {
                    if hop == Ipv4Addr::UNSPECIFIED {
                        // No router for an off-subnet resolver: no way, and
                        // nothing to ask ARP about.
                        self.fail_resolves(n, Status::Unreachable);
                        break;
                    }
                    mac = self.arp.peek(now, hop);
                    if mac.is_none() {
                        match self.arp.lookup(now, hop, None) {
                            Lookup::Hit(m) => mac = Some(m),
                            Lookup::Pending { .. } | Lookup::Full => break,
                            // No way to the server: these queries fail now
                            // (the session's cache is still good).
                            Lookup::Unreachable => {
                                self.fail_resolves(n, Status::Unreachable);
                                break;
                            }
                        }
                    }
                }
                let mut buf = [0u8; 512];
                let Some(poll) = self.sessions.get_mut(n).and_then(|s| s.resolver.poll(now, &mut buf)) else { break };
                match poll {
                    DnsPoll::Done { token, result } => {
                        self.end_resolve(n, token as usize, result.map_err(dns_status));
                    }
                    DnsPoll::Send { token, src_port, len } => {
                        let rec = self.sessions.get(n).and_then(|s| s.resolves.get(token as usize)).copied().flatten();
                        let (Some(rec), Some(mac)) = (rec, mac) else {
                            self.end_resolve(n, token as usize, Err(Status::Unreachable));
                            continue;
                        };
                        // The egress check, for a query that waited.
                        if !self.grant_of(rec.owner) {
                            self.stats.tx_revoked += 1;
                            self.end_resolve(n, token as usize, Err(Status::Revoked));
                            continue;
                        }
                        let mut datagram = [0u8; udp::HEADER_LEN + 512];
                        let d = udp::Datagram { src_port, dst_port: dns::PORT, payload: buf.get(..len)? };
                        let m = udp::emit(&mut datagram, self.cfg.ip, server, &d).ok()?;
                        return self.ip_frame(mac, server, ipv4::PROTO_UDP, datagram.get(..m)?, Some(rec.owner), Some(n));
                    }
                }
            }
        }
        None
    }

    /// Writes the next frame to send into `buf`, the virtio-net header first
    /// (always [`TX_HEADER`]: the stack writes it, so it is never a header a
    /// client could shape), and returns the bytes written. `buf` must hold
    /// `HEADER + 1514`.
    pub fn transmit(&mut self, now: u64, buf: &mut [u8]) -> Option<usize> {
        if self.gone || !self.link_up || buf.len() < HEADER + FRAME {
            return None;
        }
        self.last_now = now;
        if self.relink {
            self.relink = false;
            self.restart_dhcp(now);
        }
        loop {
            let local = ArpLocal { mac: self.cfg.mac, ip: self.cfg.ip };
            let frame = if self.out_len > 0 {
                let f = self.out.get(self.out_head).copied()?;
                self.out_head = (self.out_head + 1) % OUT;
                self.out_len -= 1;
                f
            } else if let Some(k) = self.held.iter().position(|h| h.used && h.mac.is_some()) {
                let h = self.held.get(k).copied()?;
                let mut f = h.frame;
                f.bytes.get_mut(..6)?.copy_from_slice(&h.mac?.0);
                self.finish_held_sent(k);
                f
            } else if let Some(f) = self.poll_dhcp(now) {
                f
            } else if let Some(f) = self.poll_dns(now) {
                f
            } else if !self.bound() {
                return None;
            } else {
                match self.arp.poll(now, local) {
                    Some(Output::Request(p)) => self.arp_frame(Mac::BROADCAST, &p)?,
                    Some(Output::Failed { ip, .. }) => {
                        for k in 0..HELD {
                            if self.held.get(k).is_some_and(|h| h.used && h.hop == ip) {
                                self.finish_held(k, Status::Unreachable);
                            }
                        }
                        self.tcp_arp_failed(ip, now);
                        continue;
                    }
                    None => match self.poll_tcp(now) {
                        Some(f) => f,
                        None => return None,
                    },
                }
            };
            // The egress check, again, for a frame that waited.
            if frame.owner.is_some_and(|o| !self.grant_of(o)) {
                self.stats.tx_revoked += 1;
                continue;
            }
            let (head, body) = buf.split_at_mut(HEADER);
            head.copy_from_slice(&TX_HEADER);
            body.get_mut(..frame.len)?.copy_from_slice(frame.bytes.get(..frame.len)?);
            self.stats.tx_frames += 1;
            return Some(HEADER + frame.len);
        }
    }

    /// A held frame that is leaving: a send is finished (`Ok`), a ping waits
    /// for its answer.
    fn finish_held_sent(&mut self, k: usize) {
        let Some(h) = self.held.get_mut(k) else { return };
        h.used = false;
        let (session, tag, kind) = (h.session, h.tag, h.kind);
        if kind == HeldKind::Send {
            self.push_event(session, tag, Kind::Send(Status::Ok));
        }
    }

    // ---- time ----

    pub fn poll(&mut self, now: u64) {
        self.last_now = now;
        if !self.link_up && !self.gone {
            let since = *self.down_at.get_or_insert(now);
            if now.saturating_sub(since) >= LINK_GRACE_MS {
                self.end_waiting_for_link();
            }
        }
        self.tcp_poll(now);
        for k in 0..PINGS {
            let Some(p) = self.pings.get(k).copied() else { continue };
            if p.used && now.saturating_sub(p.sent) >= PING_TIMEOUT_MS {
                self.end_ping(k, Status::Timeout, 0);
            }
        }
    }

    /// The link has been down too long: what waits to be sent ends.
    fn end_waiting_for_link(&mut self) {
        for k in 0..HELD {
            self.finish_held(k, Status::Down);
        }
        for n in 0..SESSIONS {
            self.fail_resolves(n, Status::Down);
        }
        self.tcp_end_connecting(Status::Down);
    }

    /// Whether something waits that [`Stack::end_waiting_for_link`] would end.
    fn waiting_for_link(&self) -> bool {
        self.held.iter().any(|h| h.used)
            || self.sessions.iter().any(|s| s.resolves.iter().any(Option::is_some))
            || self.tcp_connecting()
    }

    /// When `poll` or `transmit` next has something to do.
    pub fn next_deadline(&self) -> Option<u64> {
        let pings = self.pings.iter().filter(|p| p.used).map(|p| p.sent.saturating_add(PING_TIMEOUT_MS)).min();
        let mut next = pings;
        let mut take = |t: Option<u64>| next = match (next, t) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Nothing is sent without a link, so a timer that needs a send is not
        // a reason to wake.
        if !self.link_up && !self.gone && self.waiting_for_link() {
            take(Some(self.down_at.unwrap_or(self.last_now).saturating_add(LINK_GRACE_MS)));
        }
        if self.link_up && !self.gone {
            take(self.arp.next_deadline());
            take(self.dhcp.as_ref().and_then(dhcp::Client::next_deadline));
            take(self.tcp_next_deadline());
            // A query waits for the way to its server; ARP's own timer
            // covers that.
            let hop = self.hop(self.dns_server);
            let way = self.dns_server == Ipv4Addr::UNSPECIFIED || !self.bound() || self.arp.peek(self.last_now, hop).is_some();
            if way {
                take(self.sessions.iter().filter(|s| s.open).filter_map(|s| s.resolver.next_deadline()).min());
            }
        }
        next
    }

    // ---- receiving ----

    /// One frame from the device (the 12-byte header already removed). The
    /// answer, if the frame was a datagram for a socket with a buffer
    /// posted, says where to copy it. Everything else the frame causes is
    /// queued for `transmit` and `event`.
    ///
    /// The network is not trusted to be anyone: a frame whose Ethernet
    /// source is ours or a group address, or whose IP source is our own
    /// address, is dropped (and counted in `rx_spoofed`). Only
    /// [`Stack::receive_local`] takes a frame the stack itself made.
    pub fn receive<'f>(&mut self, now: u64, frame: &'f [u8]) -> Option<Delivery<'f>> {
        self.receive_from(now, frame, true)
    }

    /// A frame this stack sent to its own address (a client talking to
    /// another on the same host), which never reached the device. It must
    /// be from us to us; anything else is dropped. This is the only way a
    /// frame can carry our own address as its source.
    pub fn receive_local<'f>(&mut self, now: u64, frame: &'f [u8]) -> Option<Delivery<'f>> {
        self.receive_from(now, frame, false)
    }

    fn receive_from<'f>(&mut self, now: u64, frame: &'f [u8], wire: bool) -> Option<Delivery<'f>> {
        self.stats.rx_frames += 1;
        if self.gone {
            return None;
        }
        let parsed = match frame::parse(frame) {
            Ok(p) => p,
            Err(Error::Fragment) => {
                self.stats.rx_fragments += 1;
                return None;
            }
            Err(Error::BadChecksum) => {
                self.stats.rx_bad_checksum += 1;
                return None;
            }
            Err(_) => {
                self.stats.rx_malformed += 1;
                return None;
            }
        };
        self.last_now = now;
        if parsed.eth.dst != self.cfg.mac && parsed.eth.dst != Mac::BROADCAST {
            self.stats.rx_not_for_us += 1;
            return None;
        }
        let sender_mac = parsed.eth.src;
        let ours = |ip: Ipv4Addr| ip == self.cfg.ip;
        let source = match &parsed.payload {
            Payload::Icmp(ip, _) | Payload::Udp(ip, _) | Payload::Other(ip, _) => Some(ip.src),
            Payload::Arp(_) => None,
        };
        if wire {
            if sender_mac == self.cfg.mac || group_mac(sender_mac) || source.is_some_and(ours) {
                self.stats.rx_spoofed += 1;
                return None;
            }
        } else if sender_mac != self.cfg.mac || parsed.eth.dst != self.cfg.mac || source.is_none_or(|s| !ours(s)) {
            self.stats.rx_spoofed += 1;
            return None;
        }
        let broadcast = parsed.eth.dst == Mac::BROADCAST;
        match parsed.payload {
            Payload::Arp(p) => {
                self.on_arp(now, &p);
                None
            }
            Payload::Icmp(ip, echo) => {
                if !self.bound() || ip.dst != self.cfg.ip {
                    self.stats.rx_not_for_us += 1;
                    return None;
                }
                match echo.kind {
                    icmp::Kind::Request => self.on_echo_request(now, sender_mac, ip.src, &echo),
                    icmp::Kind::Reply => self.on_echo_reply(now, ip.src, &echo),
                }
                None
            }
            Payload::Udp(ip, d) => {
                // DHCP's replies come before there is an address: to the
                // limited broadcast or, once bound, to us. From the wire
                // only, and from a host address.
                if wire
                    && self.dhcp.is_some()
                    && d.dst_port == dhcp::CLIENT_PORT
                    && (ip.dst == Ipv4Addr::BROADCAST || self.bound() && ip.dst == self.cfg.ip)
                {
                    if host_address(ip.src) {
                        self.on_dhcp(now, sender_mac, d.src_port, d.payload);
                    } else {
                        self.stats.rx_malformed += 1;
                    }
                    return None;
                }
                if !self.bound() || ip.dst != self.cfg.ip {
                    self.stats.rx_not_for_us += 1;
                    return None;
                }
                if !self.unicast(ip.src) && ip.src != self.cfg.ip {
                    self.stats.rx_malformed += 1;
                    return None;
                }
                if wire && d.src_port == dns::PORT && self.on_dns(now, ip.src, &d) {
                    return None;
                }
                self.on_udp(now, sender_mac, broadcast, parsed.eth.payload, ip.src, &d)
            }
            Payload::Other(ip, segment) if ip.protocol == ipv4::PROTO_TCP => {
                if !self.bound() || ip.dst != self.cfg.ip || broadcast {
                    self.stats.rx_not_for_us += 1;
                } else {
                    self.on_tcp(now, sender_mac, &ip, segment);
                }
                None
            }
            Payload::Other(..) => {
                self.stats.rx_other += 1;
                None
            }
        }
    }

    fn on_dhcp(&mut self, now: u64, from_mac: Mac, src_port: u16, payload: &[u8]) {
        let rand = self.hash(b"dhcp");
        let Some(client) = self.dhcp.as_mut() else { return };
        match client.receive(now, rand, src_port, payload) {
            Ok(()) => self.server_mac = Some(from_mac),
            Err(_) => self.stats.dhcp_dropped += 1,
        }
    }

    /// A datagram from port 53: the answer to a query of some session, or
    /// not (then false, and it is handled as any datagram).
    fn on_dns(&mut self, now: u64, src: Ipv4Addr, d: &udp::Datagram<'_>) -> bool {
        for n in 0..SESSIONS {
            let Some(s) = self.sessions.get_mut(n).filter(|s| s.open && s.resolver.in_flight() > 0) else { continue };
            if let DnsReceived::Done { token, result } = s.resolver.receive(now, src, d.src_port, d.dst_port, d.payload) {
                self.end_resolve(n, token as usize, result.map_err(dns_status));
                return true;
            }
        }
        // Counted only if no socket could own the datagram: not a client's
        // own traffic from port 53.
        let socket = self.sessions.iter().flat_map(|s| s.sockets.iter().flatten()).any(|u| u.port == d.dst_port);
        if !socket {
            self.stats.dns_ignored += 1;
        }
        false
    }

    fn on_arp(&mut self, now: u64, p: &arp::Packet) {
        // With no address there is nothing to answer for or ask about.
        if !self.bound() {
            return;
        }
        let local = ArpLocal { mac: self.cfg.mac, ip: self.cfg.ip };
        let reaction = self.arp.receive(now, local, p);
        if reaction.conflict {
            self.stats.arp_conflicts += 1;
        }
        if let Some(reply) = reaction.reply {
            if let Some(f) = self.arp_frame(reply.target_mac, &reply) {
                if self.push_out(f) {
                    self.stats.arp_replies += 1;
                }
            }
        }
        if let Some((ip, mac, _)) = reaction.resolved {
            for h in self.held.iter_mut().filter(|h| h.used && h.hop == ip) {
                h.mac = Some(mac);
            }
        }
    }

    fn on_echo_request(&mut self, now: u64, to_mac: Mac, from: Ipv4Addr, echo: &icmp::Echo<'_>) {
        if group_mac(to_mac) || !self.unicast(from) && from != self.cfg.ip {
            return;
        }
        if !self.echo_window.allow(now) {
            self.stats.echo_limited += 1;
            return;
        }
        let mut message = [0u8; icmp::HEADER_LEN + MAX_PING];
        let reply = icmp::Echo { kind: icmp::Kind::Reply, ..*echo };
        let Ok(n) = icmp::emit(&mut message, &reply) else { return };
        let Some(body) = message.get(..n) else { return };
        if let Some(f) = self.ip_frame(to_mac, from, ipv4::PROTO_ICMP, body, None, None) {
            if self.push_out(f) {
                self.stats.echo_replies += 1;
            }
        }
    }

    fn on_echo_reply(&mut self, now: u64, from: Ipv4Addr, echo: &icmp::Echo<'_>) {
        let found = self
            .pings
            .iter()
            .position(|p| p.used && p.dst == from && p.ident == echo.ident && p.seq == echo.seq);
        if let Some(k) = found {
            let sent = self.pings.get(k).map_or(now, |p| p.sent);
            let rtt = u32::try_from(now.saturating_sub(sent)).unwrap_or(u32::MAX);
            self.end_ping(k, Status::Ok, rtt);
        }
    }

    fn on_udp<'f>(&mut self, now: u64, sender_mac: Mac, broadcast: bool, ip_packet: &[u8], src: Ipv4Addr, d: &udp::Datagram<'f>) -> Option<Delivery<'f>> {
        let found = (0..SESSIONS).find_map(|n| {
            let s = self.sessions.get(n)?;
            let h = s.sockets.iter().position(|u| u.is_some_and(|u| u.port == d.dst_port))?;
            Some((n, h))
        });
        let Some((n, h)) = found else {
            self.stats.rx_no_socket += 1;
            if !broadcast {
                self.port_unreachable(now, sender_mac, ip_packet, src);
            }
            return None;
        };
        let sock = self.sessions.get(n)?.sockets.get(h).copied().flatten()?;
        // What a socket hears is bounded by its grant, as what it says is.
        let spec = self.grants.is_live(usize::from(sock.owner.0), sock.owner.1).then(|| self.grants.spec(usize::from(sock.owner.0)).copied()).flatten();
        let flow = Flow { role: role::UDP, remote: Some(src), remote_port: Some(d.src_port), local: Some(sock.local()) };
        if spec.is_none_or(|spec| !grant::permits(&spec, &flow)) || sock.peer.is_some_and(|p| p != (src, d.src_port)) {
            self.stats.rx_denied += 1;
            return None;
        }
        if sock.count == 0 {
            self.stats.rx_no_buffer += 1;
            return None;
        }
        let posted = *sock.posted.first()?;
        // Take the oldest buffer off the front.
        if let Some(u) = self.sessions.get_mut(n).and_then(|s| s.sockets.get_mut(h)).and_then(Option::as_mut) {
            u.posted.rotate_left(1);
            u.count -= 1;
        }
        let capacity = usize::try_from(posted.capacity).unwrap_or(usize::MAX);
        let keep = d.payload.len().min(capacity);
        Some(Delivery {
            session: n,
            handle: h as u16,
            tag: posted.tag,
            offset: posted.offset,
            from: (src, d.src_port),
            payload: d.payload.get(..keep)?,
            truncated: keep < d.payload.len(),
        })
    }

    fn port_unreachable(&mut self, now: u64, to_mac: Mac, ip_packet: &[u8], to: Ipv4Addr) {
        if group_mac(to_mac) || !self.unicast(to) && to != self.cfg.ip {
            return;
        }
        if !self.unreachable_window.allow(now) {
            self.stats.unreachable_limited += 1;
            return;
        }
        let header = ip_packet.first().map_or(0, |b| usize::from(b & 0x0f) * 4);
        let quote = ip_packet.get(..ip_packet.len().min(header + 8)).unwrap_or(ip_packet);
        let mut message = [0u8; 8 + 68];
        let Ok(n) = icmp::emit_dest_unreachable(&mut message, icmp::PORT_UNREACHABLE, quote) else { return };
        let Some(body) = message.get(..n) else { return };
        if let Some(f) = self.ip_frame(to_mac, to, ipv4::PROTO_ICMP, body, None, None) {
            if self.push_out(f) {
                self.stats.unreachable_sent += 1;
            }
        }
    }
}

// `Operation` and the cache's constants are used by the tests of this crate's
// users through the re-exports above.
const _: (Operation, usize) = (Operation::Request, arp_cache::CAPACITY);
