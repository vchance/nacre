//! TCP in the service (docs/design-network.md 5.4, 6.3, 11.3, stage N5): the
//! sockets of [`crate::tcp`] behind the session, grant and badge scheme of
//! the rest of the stack.
//!
//! * **Memory.** The stack owns every buffer: a pool of [`TCP_SOCKETS`]
//!   sockets of [`TCP_RX`] and [`TCP_TX`] bytes and [`LISTENERS`] backlog
//!   slices, lent once by the caller ([`Stack::enable_tcp`]; the `net`
//!   program leaks one allocation at start). A client's pool is never lent as
//!   a ring: the client may unmap it at any moment, and `crate::tcp` takes
//!   plain slices. `SEND` and `RECV` copy between the client's pool (guarded
//!   copies, in `net`) and these rings. Nothing grows.
//! * **Charges.** A socket, a listener or a TIME-WAIT is one unit of the quota
//!   of the grant the request named (as a UDP socket is), at most
//!   [`TCP_PER_SESSION`] connections and [`LISTENERS_PER_SESSION`] listeners
//!   per session (orphans, closed by the client and draining, count), and
//!   the global pool. A session that opens and closes connections in a loop
//!   is stopped by those limits, not by the pool; when a request finds the
//!   quota or the pool full, the oldest TIME-WAIT of the same grant (or of
//!   anyone, for the pool) is dropped and counted, never a live connection.
//!   TIME-WAIT sockets are also capped at [`TIME_WAIT_MAX`] in all.
//! * **Ports.** An ephemeral port is never one that any TCP socket (in any
//!   state, TIME-WAIT included) or listener has: a port is not reused while
//!   its old connection is draining. A listener's port must be free of other
//!   listeners and of active connections that did not come from a listener.
//! * **Two doors.** Segments come in by `receive` (the wire) or
//!   `receive_local` (our own frames); the check that a wire frame is never
//!   taken as loopback is in `receive_from`, before anything here runs.
//! * **Teardown.** `CLOSE` closes the handle at once; the connection drains
//!   (FIN) in the background as an orphan, at most [`ORPHAN_MS`]. Revoking a
//!   grant, ending a session and `gone()` end the sockets: a synchronised
//!   connection gets a RST (except on `gone` and on a changed address), the
//!   rest are dropped silently.
//! * **Rates.** RSTs answering segments for no connection are limited to
//!   [`RST_PER_SEC`] a second. Challenge ACKs stay limited per socket (100/s,
//!   in `crate::tcp`) and a stack-wide backstop of 1 000 to 1 999 a second
//!   (a limit drawn at random each second from the keyed generator) shuts a
//!   socket's gate when it is exceeded: never a low or fixed counter, which
//!   would be the CVE-2016-5696 side channel.

use super::{group_mac, Frame, Kind, Owner, Posted, Stack, Status, HANDLES, POSTED};
use crate::grant::{self, role, Flow, Local};
use crate::tcp::{self as t, ConnectionError, Endpoint, Listener, Socket, State, SynSlot, Verdict};
use crate::arp_cache::Lookup;
use crate::{ipv4, Ipv4Addr, Mac};

/// Connections in the pool (live, draining, TIME-WAIT).
pub const TCP_SOCKETS: usize = 16;
/// Each socket's receive and send rings.
pub const TCP_RX: usize = 16 * 1024;
pub const TCP_TX: usize = 16 * 1024;
/// Bytes the caller lends for the socket pool.
pub const TCP_MEMORY: usize = TCP_SOCKETS * (TCP_RX + TCP_TX);
/// Listening sockets in all, and the backlog slices they take: the smallest
/// free slice that holds the backlog asked for.
pub const LISTENERS: usize = 4;
pub const SYN_CHUNKS: [usize; LISTENERS] = [32, 16, 8, 8];
/// `SynSlot`s the caller lends.
pub const SYN_SLOTS: usize = 32 + 16 + 8 + 8;
/// Connections one session may have, orphans included; listeners one session may have.
pub const TCP_PER_SESSION: usize = 4;
pub const LISTENERS_PER_SESSION: usize = 2;
/// TIME-WAIT sockets in all.
pub const TIME_WAIT_MAX: usize = TCP_SOCKETS / 2;
/// How long a closed socket may keep draining (FIN-WAIT, CLOSING, LAST-ACK).
pub const ORPHAN_MS: u64 = 60_000;
/// RSTs for segments to no connection: at least this many a second, and
/// less than twice it, the limit drawn at random for each second so that a
/// peer cannot learn from the replies whether a connection exists (the
/// SADDNS side channel).
pub const RST_PER_SEC: u32 = 100;
/// The default backlog of a `LISTEN` that names none.
pub const DEFAULT_BACKLOG: u16 = 16;
/// The stack-wide challenge-ACK backstop: at least this many a second, and
/// less than twice it (random).
pub const BACKSTOP_BASE: u32 = 1_000;
/// A segment's room: 1 500 less the IPv4 header.
const SEGMENT: usize = 1480;
const NO_SESSION: u8 = u8::MAX;

/// What a handle of a session names, if it is TCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ref {
    Conn(u8),
    Listen(u8),
}

#[derive(Clone, Copy)]
struct Meta {
    used: bool,
    /// The session, or [`NO_SESSION`] for a socket being reaped.
    session: u8,
    /// The handle, or none for an orphan (the client closed it).
    handle: Option<u8>,
    owner: Owner,
    /// `role::CONNECT`, or `role::LISTEN` for an accepted connection.
    role: u8,
    /// Charged to the grant's quota.
    charged: bool,
    /// Ending with a reset to the peer: the egress check is not made again.
    reap: bool,
    connect_tag: Option<u64>,
    /// Why a connection that never came up ended (ARP).
    fail: Option<Status>,
    posted: [Posted; POSTED],
    count: usize,
    orphan_at: Option<u64>,
    tw_at: Option<u64>,
    /// Its next hop's address is being resolved: nothing to send, no timer to run.
    arp_wait: bool,
}

impl Meta {
    const NONE: Meta = Meta {
        used: false,
        session: NO_SESSION,
        handle: None,
        owner: (0, 0),
        role: 0,
        charged: false,
        reap: false,
        connect_tag: None,
        fail: None,
        posted: [Posted { tag: 0, offset: 0, capacity: 0 }; POSTED],
        count: 0,
        orphan_at: None,
        tw_at: None,
        arp_wait: false,
    };
}

struct Lrec {
    listener: Listener<'static>,
    chunk: usize,
    session: u8,
    handle: u8,
    owner: Owner,
    port: u16,
    accepts: [u64; POSTED],
    count: usize,
}

/// At most `limit` events a second, over fixed one-second windows.
#[derive(Clone, Copy)]
struct Budget {
    start: u64,
    count: u32,
}

impl Budget {
    fn roll(&mut self, now: u64) -> bool {
        if now < self.start || now - self.start >= 1_000 {
            self.start = now;
            self.count = 0;
            return true;
        }
        false
    }
}

pub(super) struct Tcp {
    enabled: bool,
    socks: [Option<Socket<'static>>; TCP_SOCKETS],
    meta: [Meta; TCP_SOCKETS],
    chunks: [Option<&'static mut [SynSlot]>; LISTENERS],
    listeners: [Option<Lrec>; LISTENERS],
    rr: usize,
    rst: Budget,
    rst_limit: u32,
    backstop: Budget,
    backstop_limit: u32,
    /// Whose turn first: false sockets, true listeners.
    listeners_first: bool,
    /// Where `tcp_delivery` starts looking.
    delivery_rr: usize,
    /// The Ethernet source of the latest SYNs: a SYN-ACK goes back to it, so
    /// a spoofed SYN cannot start ARP or push entries out of its cache.
    syn_macs: [(Ipv4Addr, Mac); SYN_MACS],
    syn_mac_next: usize,
}

const SYN_MACS: usize = 8;

impl Tcp {
    pub(super) fn new() -> Tcp {
        Tcp {
            enabled: false,
            socks: [const { None }; TCP_SOCKETS],
            meta: [Meta::NONE; TCP_SOCKETS],
            chunks: [const { None }; LISTENERS],
            listeners: [const { None }; LISTENERS],
            rr: 0,
            rst: Budget { start: 0, count: 0 },
            rst_limit: RST_PER_SEC,
            backstop: Budget { start: 0, count: 0 },
            backstop_limit: BACKSTOP_BASE,
            listeners_first: false,
            delivery_rr: 0,
            syn_macs: [(Ipv4Addr::UNSPECIFIED, Mac([0; 6])); SYN_MACS],
            syn_mac_next: 0,
        }
    }
}

/// Stream data for a client's posted buffer: copy `out[..length]` (the buffer
/// given to [`Stack::tcp_delivery`]) to `offset` in the session's pool and
/// complete the receive `tag` with `status`. `length` 0 with `Ok` is the end
/// of the peer's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpDelivery {
    pub session: usize,
    pub handle: u16,
    pub tag: u64,
    pub offset: u64,
    pub length: usize,
    pub status: Status,
}

/// How a next hop looks.
#[derive(PartialEq, Eq)]
enum Way {
    Mac(Mac),
    Wait,
    Unreachable,
}

fn error_status(error: Option<ConnectionError>) -> Option<Status> {
    error.map(|e| match e {
        ConnectionError::Reset => Status::Reset,
        ConnectionError::Refused => Status::Refused,
        ConnectionError::TimedOut => Status::Timeout,
    })
}

/// The memory of the TCP sockets, cut into the pieces the stack uses: a
/// receive and a send ring for each socket and a backlog slice for each
/// listener. Made from two slices by [`TcpMemory::new`]; a stack that is done
/// gives it back ([`Stack::take_tcp_memory`]) so a test harness can reuse it.
pub struct TcpMemory {
    socks: [Option<(&'static mut [u8], &'static mut [u8])>; TCP_SOCKETS],
    syns: [Option<&'static mut [SynSlot]>; LISTENERS],
}

impl TcpMemory {
    /// Cuts `memory` (at least [`TCP_MEMORY`] bytes; the rest is unused) and
    /// `syns` (at least [`SYN_SLOTS`] slots) into place. `None` if too small.
    pub fn new(memory: &'static mut [u8], syns: &'static mut [SynSlot]) -> Option<TcpMemory> {
        if memory.len() < TCP_MEMORY || syns.len() < SYN_SLOTS {
            return None;
        }
        let mut out = TcpMemory { socks: [const { None }; TCP_SOCKETS], syns: [const { None }; LISTENERS] };
        let mut rest = memory;
        for slot in out.socks.iter_mut() {
            let (rx, r) = core::mem::take(&mut rest).split_at_mut(TCP_RX);
            let (tx, r) = r.split_at_mut(TCP_TX);
            rest = r;
            *slot = Some((rx, tx));
        }
        let mut rest = syns;
        for (slot, len) in out.syns.iter_mut().zip(SYN_CHUNKS) {
            let (chunk, r) = core::mem::take(&mut rest).split_at_mut(len);
            rest = r;
            *slot = Some(chunk);
        }
        Some(out)
    }
}

impl Stack {
    /// Lends the stack the memory of its TCP sockets: `memory` of at least
    /// [`TCP_MEMORY`] bytes (the rest is unused) and `syns` of at least
    /// [`SYN_SLOTS`] slots. Without this call every TCP request is refused as
    /// `Invalid` and TCP segments are ignored. Once only.
    pub fn enable_tcp(&mut self, memory: &'static mut [u8], syns: &'static mut [SynSlot]) -> Result<(), Status> {
        let parts = TcpMemory::new(memory, syns).ok_or(Status::Invalid)?;
        self.enable_tcp_with(parts)
    }

    /// As [`Stack::enable_tcp`], with the memory already cut.
    pub fn enable_tcp_with(&mut self, parts: TcpMemory) -> Result<(), Status> {
        if self.tcp.enabled {
            return Err(Status::Invalid);
        }
        let TcpMemory { socks, syns } = parts;
        for (slot, pair) in self.tcp.socks.iter_mut().zip(socks) {
            *slot = pair.map(|(rx, tx)| Socket::new(rx, tx, t::Config::default()));
        }
        for (slot, chunk) in self.tcp.chunks.iter_mut().zip(syns) {
            *slot = chunk;
        }
        self.tcp.enabled = true;
        Ok(())
    }

    /// Ends every TCP socket silently and gives the memory back, with TCP
    /// disabled. For a harness that runs many stacks over one allocation.
    pub fn take_tcp_memory(&mut self) -> Option<TcpMemory> {
        if !self.tcp.enabled {
            return None;
        }
        self.tcp_end_all(Status::Gone);
        self.tcp.enabled = false;
        let mut out = TcpMemory { socks: [const { None }; TCP_SOCKETS], syns: [const { None }; LISTENERS] };
        for (slot, sock) in out.socks.iter_mut().zip(self.tcp.socks.iter_mut()) {
            *slot = sock.take().map(Socket::into_buffers);
        }
        for (slot, chunk) in out.syns.iter_mut().zip(self.tcp.chunks.iter_mut()) {
            *slot = chunk.take();
        }
        Some(out)
    }

    pub fn tcp_enabled(&self) -> bool {
        self.tcp.enabled
    }

    /// TCP sockets in use (connections of any state, listeners).
    pub fn tcp_in_use(&self) -> (usize, usize) {
        (self.tcp.meta.iter().filter(|m| m.used).count(), self.tcp.listeners.iter().flatten().count())
    }

    // ---- small helpers ----

    pub(super) fn tcp_ref(&self, session: usize, handle: u16) -> Result<Ref, Status> {
        self.sessions
            .get(session)
            .filter(|s| s.open)
            .and_then(|s| s.tcp.get(usize::from(handle)))
            .copied()
            .flatten()
            .ok_or(Status::NoHandle)
    }

    fn tcp_conn(&self, session: usize, handle: u16) -> Result<usize, Status> {
        match self.tcp_ref(session, handle)? {
            Ref::Conn(i) => Ok(usize::from(i)),
            Ref::Listen(_) => Err(Status::Invalid),
        }
    }

    pub(super) fn free_handle(&self, session: usize) -> Result<usize, Status> {
        let s = self.sessions.get(session).filter(|s| s.open).ok_or(Status::Denied)?;
        (0..HANDLES)
            .find(|&h| s.sockets.get(h).is_some_and(Option::is_none) && s.tcp.get(h).is_some_and(Option::is_none))
            .ok_or(Status::Quota)
    }

    fn tcp_count(&self, session: usize) -> usize {
        self.tcp.meta.iter().filter(|m| m.used && usize::from(m.session) == session).count()
    }

    /// The answers `session`'s sockets are waiting for: posted receives,
    /// connects under way, posted accepts.
    pub(super) fn tcp_owed(&self, session: usize) -> usize {
        let conns = self.tcp.meta.iter().filter(|m| m.used && m.handle.is_some() && usize::from(m.session) == session);
        let listeners = self.tcp.listeners.iter().flatten().filter(|l| usize::from(l.session) == session);
        conns.map(|m| m.count + usize::from(m.connect_tag.is_some())).sum::<usize>() + listeners.map(|l| l.count).sum::<usize>()
    }

    fn tcp_listener_count(&self, session: usize) -> usize {
        self.tcp.listeners.iter().flatten().filter(|l| usize::from(l.session) == session).count()
    }

    fn set_ref(&mut self, session: usize, handle: usize, value: Option<Ref>) {
        if let Some(slot) = self.sessions.get_mut(session).and_then(|s| s.tcp.get_mut(handle)) {
            *slot = value;
        }
    }

    fn tcp_port_taken(&self, port: u16) -> bool {
        self.tcp.listeners.iter().flatten().any(|l| l.port == port)
            || (0..TCP_SOCKETS).any(|i| {
                self.tcp.meta.get(i).is_some_and(|m| m.used)
                    && self.tcp.socks.get(i).and_then(Option::as_ref).is_some_and(|s| s.state() != State::Closed && s.local().port == port)
            })
    }

    fn tcp_ephemeral(&mut self, remote: Endpoint) -> Option<u16> {
        for _ in 0..32 {
            let pick = self.hash(b"tcp port") % super::EPHEMERAL_SPAN;
            let port = super::EPHEMERAL_LO.checked_add(pick as u16)?;
            // Never our own port as the peer's on a loopback connection: that
            // would be a connection to itself.
            if self.tcp_port_taken(port) || (remote.addr == self.cfg.ip && remote.port == port) {
                continue;
            }
            return Some(port);
        }
        None
    }

    /// Frees a connection's place: its socket is silent and closed, the quota
    /// returns.
    fn tcp_release(&mut self, i: usize) {
        let Some(m) = self.tcp.meta.get(i).copied() else { return };
        if !m.used {
            return;
        }
        if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
            sock.kill();
        }
        if m.charged && self.grant_of(m.owner) {
            self.grants.give_socket(usize::from(m.owner.0));
        }
        if let Some(slot) = self.tcp.meta.get_mut(i) {
            *slot = Meta::NONE;
        }
    }

    /// Takes a socket out of its session: handle and posted buffers go
    /// (their completions are `why`), the quota returns, and the connection
    /// ends: with a RST if `rst` and it is up, else silently.
    fn tcp_end(&mut self, i: usize, rst: bool, why: Status) {
        let Some(m) = self.tcp.meta.get(i).copied() else { return };
        if !m.used {
            return;
        }
        if m.reap && rst {
            // Its reset is still to be sent: it leaves the session and the
            // reset goes out (the socket is freed when it has).
            if let Some(slot) = self.tcp.meta.get_mut(i) {
                slot.session = NO_SESSION;
            }
            return;
        }
        if let Some(h) = m.handle {
            let session = usize::from(m.session);
            for p in m.posted.iter().take(m.count) {
                self.push_event(session, p.tag, Kind::Recv(why));
            }
            if let Some(tag) = m.connect_tag {
                self.push_event(session, tag, Kind::Connect { status: why, handle: 0, local_port: 0 });
            }
            self.set_ref(session, usize::from(h), None);
        }
        let up = self
            .tcp
            .socks
            .get(i)
            .and_then(Option::as_ref)
            .is_some_and(|s| !matches!(s.state(), State::Closed | State::SynSent | State::TimeWait));
        if rst && up {
            if m.charged && self.grant_of(m.owner) {
                self.grants.give_socket(usize::from(m.owner.0));
            }
            if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                sock.abort();
            }
            if let Some(slot) = self.tcp.meta.get_mut(i) {
                *slot = Meta { used: true, reap: true, owner: m.owner, role: m.role, ..Meta::NONE };
            }
        } else {
            self.tcp_release(i);
        }
    }

    fn tcp_end_listener(&mut self, l: usize, why: Status) {
        // Handshakes done and not yet accepted: their peers think they are
        // connected, so they are reset (unless the end is silent).
        if !matches!(why, Status::Gone | Status::NoLease) {
            while let Some(acc) = self.tcp.listeners.get_mut(l).and_then(Option::as_mut).and_then(|r| r.listener.accept()) {
                self.tcp_reset_unaccepted(l, &acc);
            }
        }
        let Some(rec) = self.tcp.listeners.get_mut(l).and_then(Option::take) else { return };
        let (session, handle, owner, chunk) = (usize::from(rec.session), usize::from(rec.handle), rec.owner, rec.chunk);
        for tag in rec.accepts.iter().take(rec.count) {
            self.push_event(session, *tag, Kind::Accept { status: why, handle: 0, peer: (Ipv4Addr::UNSPECIFIED, 0), local_port: 0 });
        }
        self.set_ref(session, handle, None);
        if self.grant_of(owner) {
            self.grants.give_socket(usize::from(owner.0));
        }
        let slots = rec.listener.into_slots();
        if let Some(slot) = self.tcp.chunks.get_mut(chunk) {
            *slot = Some(slots);
        }
    }

    /// The oldest TIME-WAIT socket (of `owner`'s grant if given) is dropped.
    fn tcp_evict_time_wait(&mut self, owner: Option<Owner>) -> bool {
        self.tcp_evict(owner, None)
    }

    /// As [`Stack::tcp_evict_time_wait`], optionally only a session's.
    fn tcp_evict(&mut self, owner: Option<Owner>, session: Option<usize>) -> bool {
        let oldest = (0..TCP_SOCKETS)
            .filter(|&i| {
                let m = self.tcp.meta.get(i).copied().unwrap_or(Meta::NONE);
                m.used
                    && !m.reap
                    && m.handle.is_none()
                    && m.tw_at.is_some()
                    && owner.is_none_or(|o| m.owner == o)
                    && session.is_none_or(|n| usize::from(m.session) == n)
            })
            .min_by_key(|&i| self.tcp.meta.get(i).and_then(|m| m.tw_at).unwrap_or(u64::MAX));
        match oldest {
            Some(i) => {
                self.tcp_release(i);
                self.stats.tcp_time_wait_evicted += 1;
                true
            }
            None => false,
        }
    }

    /// A pool socket and a unit of `owner`'s quota, evicting TIME-WAITs if
    /// that is all that stands in the way.
    fn tcp_alloc(&mut self, session: usize, owner: Owner) -> Result<usize, Status> {
        // A session that closes connections in a loop pays with its own
        // TIME-WAITs, oldest first, and never with a live connection.
        if self.tcp_count(session) >= TCP_PER_SESSION && !self.tcp_evict(None, Some(session)) {
            return Err(Status::Quota);
        }
        let free = |s: &Stack| s.tcp.meta.iter().position(|m| !m.used);
        let i = match free(self) {
            Some(i) => i,
            None => {
                if !self.tcp_evict_time_wait(None) {
                    return Err(Status::Full);
                }
                free(self).ok_or(Status::Full)?
            }
        };
        if self.grants.take_socket(usize::from(owner.0)).is_err() {
            if !(self.tcp_evict_time_wait(Some(owner)) && self.grants.take_socket(usize::from(owner.0)).is_ok()) {
                return Err(Status::Quota);
            }
        }
        if let Some(m) = self.tcp.meta.get_mut(i) {
            *m = Meta { used: true, session: session as u8, owner, charged: true, ..Meta::NONE };
        }
        Ok(i)
    }

    fn tcp_way(&mut self, now: u64, dst: Ipv4Addr) -> Way {
        if dst == self.cfg.ip {
            return Way::Mac(self.cfg.mac);
        }
        let hop = self.hop(dst);
        if hop == Ipv4Addr::UNSPECIFIED {
            return Way::Unreachable;
        }
        if let Some(mac) = self.arp.peek(now, hop) {
            return Way::Mac(mac);
        }
        match self.arp.lookup(now, hop, None) {
            Lookup::Hit(mac) => Way::Mac(mac),
            Lookup::Pending { .. } | Lookup::Full => Way::Wait,
            Lookup::Unreachable => Way::Unreachable,
        }
    }

    // ---- requests ----

    /// `CONNECT`: a connection under the grant `grant` to `peer`. `Ok` means
    /// it is under way: an [`Event`] of kind [`Kind::Connect`] with `tag` says
    /// how it ended. The handle is the answer, and until the event it is a
    /// socket that can only be closed.
    pub fn tcp_connect(&mut self, now: u64, session: usize, grant: u64, peer: (Ipv4Addr, u16), tag: u64) -> Result<u16, Status> {
        self.can_send()?;
        if !self.tcp.enabled {
            return Err(Status::Invalid);
        }
        self.last_now = now;
        let owner = self.held_grant(session, grant)?;
        let spec = *self.grants.spec(usize::from(owner.0)).ok_or(Status::Revoked)?;
        let flow = Flow { role: role::CONNECT, remote: Some(peer.0), remote_port: Some(peer.1), local: Some(Local::Ephemeral) };
        if !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        if peer.1 == 0 || (!self.unicast(peer.0) && peer.0 != self.cfg.ip) {
            return Err(Status::Invalid);
        }
        let handle = self.free_handle(session)?;
        self.may_owe(session)?;
        let remote = Endpoint { addr: peer.0, port: peer.1 };
        // The way must exist: a host that ARP cannot find fails now, not
        // after the SYN's retries.
        if matches!(self.tcp_way(now, peer.0), Way::Unreachable) {
            return Err(Status::Unreachable);
        }
        let port = self.tcp_ephemeral(remote).ok_or(Status::InUse)?;
        let i = self.tcp_alloc(session, owner)?;
        let local = Endpoint { addr: self.cfg.ip, port };
        let key = self.isn_key();
        let started = self.tcp.socks.get_mut(i).and_then(Option::as_mut).map(|s| s.connect(now, local, remote, &key));
        if !matches!(started, Some(Ok(()))) {
            self.tcp_release(i);
            return Err(Status::Invalid);
        }
        if let Some(m) = self.tcp.meta.get_mut(i) {
            m.handle = Some(handle as u8);
            m.role = role::CONNECT;
            m.connect_tag = Some(tag);
        }
        self.set_ref(session, handle, Some(Ref::Conn(i as u8)));
        self.stats.tcp_connects += 1;
        Ok(handle as u16)
    }

    /// `LISTEN`: a listening socket on `port` under the grant `grant`.
    /// `backlog` 0 is [`DEFAULT_BACKLOG`]; it may not exceed the grant's. The
    /// backlog actually given is the smallest slice of [`SYN_CHUNKS`] that
    /// holds it.
    pub fn tcp_listen(&mut self, session: usize, grant: u64, port: u16, backlog: u16) -> Result<u16, Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        if !self.tcp.enabled {
            return Err(Status::Invalid);
        }
        let owner = self.held_grant(session, grant)?;
        let spec = *self.grants.spec(usize::from(owner.0)).ok_or(Status::Revoked)?;
        let flow = Flow { role: role::LISTEN, remote: None, remote_port: None, local: Some(Local::Port(port)) };
        if port == 0 || !grant::permits(&spec, &flow) {
            return Err(Status::Denied);
        }
        if !self.bound() {
            return Err(Status::NoLease);
        }
        let want = if backlog == 0 { DEFAULT_BACKLOG.min(spec.backlog) } else { backlog };
        if want == 0 || want > spec.backlog || usize::from(want) > SYN_CHUNKS.iter().copied().max().unwrap_or(0) {
            return Err(Status::Denied);
        }
        let handle = self.free_handle(session)?;
        if self.tcp_listener_count(session) >= LISTENERS_PER_SESSION {
            return Err(Status::Quota);
        }
        // The port: not another listener's, and no active connection of ours
        // that did not come from a listener.
        let busy = self.tcp.listeners.iter().flatten().any(|l| l.port == port)
            || (0..TCP_SOCKETS).any(|i| {
                self.tcp.meta.get(i).is_some_and(|m| m.used && m.role != role::LISTEN)
                    && self.tcp.socks.get(i).and_then(Option::as_ref).is_some_and(|s| s.state() != State::Closed && s.local().port == port)
            });
        if busy {
            return Err(Status::InUse);
        }
        let chunk = (0..LISTENERS)
            .filter(|&c| self.tcp.chunks.get(c).is_some_and(Option::is_some) && SYN_CHUNKS.get(c).is_some_and(|&n| n >= usize::from(want)))
            .min_by_key(|&c| SYN_CHUNKS.get(c).copied().unwrap_or(usize::MAX))
            .ok_or(Status::Full)?;
        let slot = self.tcp.listeners.iter().position(Option::is_none).ok_or(Status::Full)?;
        if self.grants.take_socket(usize::from(owner.0)).is_err() {
            if !(self.tcp_evict_time_wait(Some(owner)) && self.grants.take_socket(usize::from(owner.0)).is_ok()) {
                return Err(Status::Quota);
            }
        }
        let Some(slots) = self.tcp.chunks.get_mut(chunk).and_then(Option::take) else {
            self.grants.give_socket(usize::from(owner.0));
            return Err(Status::Full);
        };
        let listener = Listener::new(Endpoint { addr: self.cfg.ip, port }, self.isn_key(), slots, TCP_RX);
        if let Some(l) = self.tcp.listeners.get_mut(slot) {
            *l = Some(Lrec { listener, chunk, session: session as u8, handle: handle as u8, owner, port, accepts: [0; POSTED], count: 0 });
        }
        self.set_ref(session, handle, Some(Ref::Listen(slot as u8)));
        Ok(handle as u16)
    }

    /// `ACCEPT`: asks for the next connection on a listening socket. The
    /// answer is an [`Event`] of kind [`Kind::Accept`]. At most [`POSTED`]
    /// at once.
    pub fn tcp_accept(&mut self, now: u64, session: usize, handle: u16, tag: u64) -> Result<(), Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        let Ref::Listen(l) = self.tcp_ref(session, handle)? else { return Err(Status::Invalid) };
        self.may_owe(session)?;
        let rec = self.tcp.listeners.get_mut(usize::from(l)).and_then(Option::as_mut).ok_or(Status::NoHandle)?;
        let slot = rec.accepts.get_mut(rec.count).ok_or(Status::Full)?;
        *slot = tag;
        rec.count += 1;
        self.last_now = self.last_now.max(now);
        self.tcp_accepts(now);
        Ok(())
    }

    /// `SEND`: stream data into the socket's send buffer. Returns the bytes
    /// taken; `Full` when there is no room at all (try again later).
    pub fn tcp_send(&mut self, session: usize, handle: u16, data: &[u8]) -> Result<usize, Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        let i = self.tcp_conn(session, handle)?;
        let sock = self.tcp.socks.get_mut(i).and_then(Option::as_mut).ok_or(Status::NoHandle)?;
        if !sock.may_send() {
            return Err(error_status(sock.error()).unwrap_or(Status::Closed));
        }
        match sock.send_slice(data) {
            0 => Err(Status::Full),
            n => Ok(n),
        }
    }

    /// `SHUTDOWN`: our FIN follows the data already sent; reading goes on.
    pub fn tcp_shutdown(&mut self, session: usize, handle: u16) -> Result<(), Status> {
        if self.gone {
            return Err(Status::Gone);
        }
        let i = self.tcp_conn(session, handle)?;
        let sock = self.tcp.socks.get_mut(i).and_then(Option::as_mut).ok_or(Status::NoHandle)?;
        match sock.state() {
            State::Established | State::CloseWait => {
                sock.close();
                Ok(())
            }
            _ => Err(Status::Invalid),
        }
    }

    /// `RECV` on a TCP handle: offers a buffer; [`Stack::tcp_delivery`] fills it.
    pub(super) fn tcp_post_recv(&mut self, session: usize, handle: u16, tag: u64, offset: u64, capacity: u32) -> Result<(), Status> {
        let i = self.tcp_conn(session, handle)?;
        self.may_owe(session)?;
        let m = self.tcp.meta.get_mut(i).ok_or(Status::NoHandle)?;
        let slot = m.posted.get_mut(m.count).ok_or(Status::Full)?;
        *slot = Posted { tag, offset, capacity: capacity.min(crate::proto::MAX_STREAM) };
        m.count += 1;
        Ok(())
    }

    /// `CLOSE` on a TCP handle (`Some`), or `None` if it is not one.
    pub(super) fn tcp_close(&mut self, session: usize, handle: u16) -> Option<Result<(), Status>> {
        let r = self.tcp_ref(session, handle).ok()?;
        let now = self.last_now;
        match r {
            Ref::Listen(l) => self.tcp_end_listener(usize::from(l), Status::Closed),
            Ref::Conn(i) => {
                let i = usize::from(i);
                let m = self.tcp.meta.get(i).copied()?;
                for p in m.posted.iter().take(m.count) {
                    self.push_event(session, p.tag, Kind::Recv(Status::Closed));
                }
                if let Some(tag) = m.connect_tag {
                    self.push_event(session, tag, Kind::Connect { status: Status::Closed, handle: 0, local_port: 0 });
                }
                self.set_ref(session, usize::from(handle), None);
                if let Some(m) = self.tcp.meta.get_mut(i) {
                    m.handle = None;
                    m.count = 0;
                    m.connect_tag = None;
                    m.orphan_at = Some(now);
                }
                let (state, unread) = self.tcp.socks.get(i).and_then(Option::as_ref).map_or((State::Closed, 0), |s| (s.state(), s.recv_queued()));
                match state {
                    State::Closed | State::SynSent => self.tcp_release(i),
                    State::TimeWait => {}
                    _ if unread > 0 => {
                        // Data nobody read: the peer is told (RFC 1122 4.2.2.13).
                        if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                            sock.abort();
                        }
                        if let Some(m) = self.tcp.meta.get_mut(i) {
                            m.reap = true;
                        }
                    }
                    _ => {
                        if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                            sock.close();
                        }
                    }
                }
            }
        }
        Some(Ok(()))
    }

    /// The next stream data for a posted buffer, copied into `out` (at most
    /// `out.len()` and the buffer's size), or the end or failure of a
    /// connection. Call until `None`. Bounded by the sockets there are.
    pub fn tcp_delivery(&mut self, out: &mut [u8]) -> Option<TcpDelivery> {
        let mut got = None;
        self.tcp_deliver_with(out, |d, _| {
            got = Some(*d);
            true
        });
        got
    }

    /// As [`Stack::tcp_delivery`], but the data leaves the socket only if `take`
    /// says it is safe elsewhere (`take` gets the delivery and its bytes, and
    /// returns whether they were stored). The posted buffer is used up either
    /// way, so the client hears of a failure; data not taken stays queued for
    /// the next `RECV`. Returns whether there was a delivery.
    pub fn tcp_deliver_with(&mut self, out: &mut [u8], take: impl FnOnce(&TcpDelivery, &[u8]) -> bool) -> bool {
        if !self.tcp.enabled {
            return false;
        }
        for k in 0..TCP_SOCKETS {
            let i = (self.tcp.delivery_rr + k) % TCP_SOCKETS;
            let Some(m) = self.tcp.meta.get(i).copied() else { continue };
            let (Some(handle), true) = (m.handle, m.used && m.count > 0 && m.connect_tag.is_none()) else { continue };
            let Some(posted) = m.posted.first().copied() else { continue };
            let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) else { continue };
            let queued = sock.recv_queued() > 0;
            if !queued && sock.may_recv() {
                continue;
            }
            let cap = usize::try_from(posted.capacity).unwrap_or(usize::MAX).min(out.len());
            let n = match out.get_mut(..cap) {
                Some(buf) if queued => sock.peek_slice(buf),
                _ => 0,
            };
            let status = if n > 0 { Status::Ok } else { error_status(sock.error()).unwrap_or(Status::Ok) };
            let d = TcpDelivery {
                session: usize::from(m.session),
                handle: u16::from(handle),
                tag: posted.tag,
                offset: posted.offset,
                length: n,
                status,
            };
            let stored = take(&d, out.get(..n).unwrap_or(&[]));
            if stored && n > 0 {
                if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                    sock.consume(n);
                }
                self.stats.tcp_bytes_delivered += n as u64;
            }
            if let Some(m) = self.tcp.meta.get_mut(i) {
                m.posted.rotate_left(1);
                m.count -= 1;
            }
            self.tcp.delivery_rr = (i + 1) % TCP_SOCKETS;
            return true;
        }
        false
    }

    // ---- accepting ----

    /// Hands completed handshakes to posted `ACCEPT`s.
    pub(super) fn tcp_accepts(&mut self, now: u64) {
        for l in 0..LISTENERS {
            loop {
                let Some(rec) = self.tcp.listeners.get(l).and_then(Option::as_ref) else { break };
                if rec.count == 0 || rec.listener.ready() == 0 {
                    break;
                }
                let session = usize::from(rec.session);
                let Some(tag) = rec.accepts.first().copied() else { break };
                if !self.sessions.get(session).is_some_and(|s| s.open) {
                    break;
                }
                let accepted = self.tcp.listeners.get_mut(l).and_then(Option::as_mut).and_then(|r| r.listener.accept());
                let Some(acc) = accepted else { break };
                match self.tcp_take(now, l, &acc) {
                    Ok(_) => {}
                    Err(status) => {
                        // No room for it: the peer is reset, the client told.
                        self.tcp_reset_unaccepted(l, &acc);
                        self.tcp_pop_accept(l);
                        self.push_event(session, tag, Kind::Accept { status, handle: 0, peer: (Ipv4Addr::UNSPECIFIED, 0), local_port: 0 });
                    }
                }
            }
        }
    }

    fn tcp_pop_accept(&mut self, l: usize) {
        if let Some(rec) = self.tcp.listeners.get_mut(l).and_then(Option::as_mut) {
            rec.accepts.rotate_left(1);
            rec.count = rec.count.saturating_sub(1);
        }
    }

    /// A completed connection the stack cannot take (the session's limits, the
    /// pool): a RST to the peer, sent from a one-off segment.
    fn tcp_reset_unaccepted(&mut self, l: usize, acc: &t::Accepted) {
        let Some(rec) = self.tcp.listeners.get(l).and_then(Option::as_ref) else { return };
        let local = rec.listener.local();
        let h = t::header::Header {
            src_port: local.port,
            dst_port: acc.remote.port,
            seq: acc.reset_seq(),
            ack: 0,
            flags: t::header::RST,
            ..t::header::Header::default()
        };
        let mut out = [0u8; 64];
        let Ok(n) = t::header::emit(&mut out, local.addr, acc.remote.addr, &h, &[]) else { return };
        let Some(body) = out.get(..n) else { return };
        let Some(mac) = self.reply_mac(self.last_now, acc.remote.addr) else { return };
        if let Some(f) = self.ip_frame(mac, acc.remote.addr, ipv4::PROTO_TCP, body, None, None) {
            self.push_out(f);
        }
    }

    /// Makes a socket of a completed handshake of listener `l` and tells the
    /// client whose `ACCEPT` was first. Returns the pool index.
    fn tcp_take(&mut self, now: u64, l: usize, acc: &t::Accepted) -> Result<usize, Status> {
        let rec = self.tcp.listeners.get(l).and_then(Option::as_ref).ok_or(Status::NoHandle)?;
        let (session, owner, port, tag) = (usize::from(rec.session), rec.owner, rec.port, rec.accepts.first().copied().ok_or(Status::NoHandle)?);
        let handle = self.free_handle(session)?;
        let i = self.tcp_alloc(session, owner)?;
        let local = Endpoint { addr: self.cfg.ip, port };
        let ok = self.tcp.socks.get_mut(i).and_then(Option::as_mut).map(|s| s.accept(now, local, acc));
        if !matches!(ok, Some(Ok(()))) {
            self.tcp_release(i);
            return Err(Status::Invalid);
        }
        if let Some(m) = self.tcp.meta.get_mut(i) {
            m.handle = Some(handle as u8);
            m.role = role::LISTEN;
        }
        self.set_ref(session, handle, Some(Ref::Conn(i as u8)));
        self.tcp_pop_accept(l);
        self.stats.tcp_accepted += 1;
        self.push_event(session, tag, Kind::Accept { status: Status::Ok, handle: handle as u16, peer: (acc.remote.addr, acc.remote.port), local_port: port });
        Ok(i)
    }

    // ---- ends: sessions, grants, the device, the address ----

    /// The session ended: its connections get a RST (if up) or are dropped,
    /// its listeners close. No completions are queued for it.
    pub(super) fn tcp_drop_session(&mut self, session: usize) {
        for l in 0..LISTENERS {
            if self.tcp.listeners.get(l).and_then(Option::as_ref).is_some_and(|r| usize::from(r.session) == session) {
                self.tcp_end_listener(l, Status::Closed);
            }
        }
        for i in 0..TCP_SOCKETS {
            if self.tcp.meta.get(i).is_some_and(|m| m.used && usize::from(m.session) == session) {
                self.tcp_end(i, true, Status::Closed);
            }
        }
    }

    /// Grants revoked (a bit per node): their sockets end with a RST, their
    /// listeners close; posted buffers and accepts come back `Revoked`.
    pub(super) fn tcp_revoke(&mut self, mask: u32) {
        let revoked = |o: Owner| mask & 1u32.checked_shl(u32::from(o.0)).unwrap_or(0) != 0;
        for l in 0..LISTENERS {
            if self.tcp.listeners.get(l).and_then(Option::as_ref).is_some_and(|r| revoked(r.owner)) {
                self.tcp_end_listener(l, Status::Revoked);
            }
        }
        for i in 0..TCP_SOCKETS {
            if self.tcp.meta.get(i).is_some_and(|m| m.used && !m.reap && revoked(m.owner)) {
                self.tcp_end(i, true, Status::Revoked);
            }
        }
    }

    fn is_connecting(&self, i: usize) -> bool {
        self.tcp.meta.get(i).is_some_and(|m| m.used && m.connect_tag.is_some())
            && self.tcp.socks.get(i).and_then(Option::as_ref).is_some_and(|s| matches!(s.state(), State::SynSent | State::SynReceived))
    }

    /// Whether a `CONNECT` is under way.
    pub(super) fn tcp_connecting(&self) -> bool {
        (0..TCP_SOCKETS).any(|i| self.is_connecting(i))
    }

    /// Ends the connects under way: their client is told `why`, the peer nothing.
    pub(super) fn tcp_end_connecting(&mut self, why: Status) {
        for i in 0..TCP_SOCKETS {
            if self.is_connecting(i) {
                self.tcp_end(i, false, why);
            }
        }
    }

    /// The device is gone, or the address changed: everything ends, silently.
    pub(super) fn tcp_end_all(&mut self, why: Status) {
        for l in 0..LISTENERS {
            self.tcp_end_listener(l, why);
        }
        for i in 0..TCP_SOCKETS {
            self.tcp_end(i, false, why);
        }
    }

    // ---- time and output ----

    /// Housekeeping on every pass: connect results, closed sockets, TIME-WAIT
    /// and orphan limits, accepts.
    pub(super) fn tcp_poll(&mut self, now: u64) {
        if !self.tcp.enabled {
            return;
        }
        for i in 0..TCP_SOCKETS {
            self.tcp_settle(i, now);
            let Some(m) = self.tcp.meta.get(i).copied() else { continue };
            if m.used && !m.reap && m.handle.is_none() && m.orphan_at.is_some_and(|t| now.saturating_sub(t) >= ORPHAN_MS) {
                let draining = self
                    .tcp
                    .socks
                    .get(i)
                    .and_then(Option::as_ref)
                    .is_some_and(|s| !matches!(s.state(), State::Closed | State::TimeWait));
                if draining {
                    self.stats.tcp_orphans_reset += 1;
                    if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                        sock.abort();
                    }
                    if let Some(m) = self.tcp.meta.get_mut(i) {
                        m.reap = true;
                    }
                }
            }
        }
        self.tcp_accepts(now);
    }

    /// What a socket's state says to the client and the tables.
    fn tcp_settle(&mut self, i: usize, now: u64) {
        let Some(m) = self.tcp.meta.get(i).copied() else { return };
        if !m.used {
            return;
        }
        let Some((state, error)) = self.tcp.socks.get(i).and_then(Option::as_ref).map(|s| (s.state(), s.error())) else { return };
        if let (Some(tag), Some(h)) = (m.connect_tag, m.handle) {
            let session = usize::from(m.session);
            match state {
                State::SynSent | State::SynReceived => {}
                State::Closed => {
                    let status = m.fail.or(error_status(error)).unwrap_or(Status::Closed);
                    // Receives posted while it was coming up end with it.
                    for p in m.posted.iter().take(m.count) {
                        self.push_event(session, p.tag, Kind::Recv(status));
                    }
                    self.push_event(session, tag, Kind::Connect { status, handle: 0, local_port: 0 });
                    self.set_ref(session, usize::from(h), None);
                    self.tcp_release(i);
                    return;
                }
                _ => {
                    let local_port = self.tcp.socks.get(i).and_then(Option::as_ref).map_or(0, |s| s.local().port);
                    self.push_event(session, tag, Kind::Connect { status: Status::Ok, handle: u16::from(h), local_port });
                    if let Some(m) = self.tcp.meta.get_mut(i) {
                        m.connect_tag = None;
                    }
                }
            }
        }
        if state == State::Closed && m.handle.is_none() {
            self.tcp_release(i);
            return;
        }
        if state == State::TimeWait && m.tw_at.is_none() {
            if let Some(m) = self.tcp.meta.get_mut(i) {
                m.tw_at = Some(now);
            }
            while self.tcp.meta.iter().filter(|m| m.used && m.tw_at.is_some() && m.handle.is_none()).count() > TIME_WAIT_MAX {
                if !self.tcp_evict_time_wait(None) {
                    break;
                }
            }
        }
    }

    /// The next frame a TCP socket or listener has to send, or `None`. Sockets
    /// and listeners take turns at going first, so neither starves the other.
    pub(super) fn poll_tcp(&mut self, now: u64) -> Option<Frame> {
        if !self.tcp.enabled || !self.bound() {
            return None;
        }
        let listeners_first = self.tcp.listeners_first;
        self.tcp.listeners_first = !listeners_first;
        if listeners_first {
            self.poll_tcp_listeners(now).or_else(|| self.poll_tcp_sockets(now))
        } else {
            self.poll_tcp_sockets(now).or_else(|| self.poll_tcp_listeners(now))
        }
    }

    fn poll_tcp_sockets(&mut self, now: u64) -> Option<Frame> {
        for k in 0..TCP_SOCKETS {
            let i = (self.tcp.rr + k) % TCP_SOCKETS;
            let Some(m) = self.tcp.meta.get(i).copied() else { continue };
            if !m.used {
                continue;
            }
            let Some((state, remote, local)) = self.tcp.socks.get(i).and_then(Option::as_ref).map(|s| (s.state(), s.remote(), s.local())) else { continue };
            if state == State::Closed && !m.reap {
                continue;
            }
            // The egress check, for every segment: one function, as for UDP.
            if !m.reap {
                let flow = Flow {
                    role: m.role,
                    remote: Some(remote.addr),
                    remote_port: Some(remote.port),
                    local: Some(if m.role == role::LISTEN { Local::Port(local.port) } else { Local::Ephemeral }),
                };
                let allowed = self.grant_of(m.owner)
                    && self.grants.spec(usize::from(m.owner.0)).is_some_and(|spec| grant::permits(spec, &flow));
                if !allowed {
                    self.stats.tx_revoked += 1;
                    self.tcp_end(i, false, Status::Revoked);
                    continue;
                }
            }
            let way = self.tcp_way(now, remote.addr);
            if let Some(slot) = self.tcp.meta.get_mut(i) {
                slot.arp_wait = way == Way::Wait;
            }
            let mac = match way {
                Way::Mac(mac) => mac,
                // ARP is at work: no segment, and no timer runs meanwhile
                // (its answer, or its giving up, brings the next pass).
                Way::Wait => continue,
                Way::Unreachable => {
                    if m.reap {
                        self.tcp_release(i);
                    } else if state == State::SynSent {
                        if let Some(m) = self.tcp.meta.get_mut(i) {
                            m.fail = Some(Status::Unreachable);
                        }
                        if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                            sock.kill();
                        }
                        self.tcp_settle(i, now);
                    } else {
                        // No way to the peer: the timers still run, and what
                        // the socket would send is lost, so retransmission
                        // and its retry budget end the connection.
                        let mut buf = [0u8; SEGMENT];
                        if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                            let _ = sock.poll_transmit(now, &mut buf);
                        }
                        self.tcp_settle(i, now);
                    }
                    continue;
                }
            };
            let mut buf = [0u8; SEGMENT];
            let Some(n) = self.tcp.socks.get_mut(i).and_then(Option::as_mut).and_then(|s| s.poll_transmit(now, &mut buf)) else {
                self.tcp_settle(i, now);
                continue;
            };
            let owner = (!m.reap).then_some(m.owner);
            let session = (m.session != NO_SESSION).then_some(usize::from(m.session));
            let frame = buf.get(..n).and_then(|body| self.ip_frame(mac, remote.addr, ipv4::PROTO_TCP, body, owner, session));
            self.tcp_settle(i, now);
            self.tcp.rr = (i + 1) % TCP_SOCKETS;
            if frame.is_some() {
                self.stats.tcp_segments_out += 1;
                return frame;
            }
        }
        None
    }

    fn poll_tcp_listeners(&mut self, now: u64) -> Option<Frame> {
        for l in 0..LISTENERS {
            let Some(rec) = self.tcp.listeners.get(l).and_then(Option::as_ref) else { continue };
            let (owner, port) = (rec.owner, rec.port);
            let mut buf = [0u8; SEGMENT];
            let Some((remote, n)) = self.tcp.listeners.get_mut(l).and_then(Option::as_mut).and_then(|r| r.listener.poll_transmit(now, &mut buf)) else { continue };
            let allowed = self.grant_of(owner)
                && self.grants.spec(usize::from(owner.0)).is_some_and(|spec| {
                    grant::permits(spec, &Flow { role: role::LISTEN, remote: Some(remote.addr), remote_port: Some(remote.port), local: Some(Local::Port(port)) })
                });
            if !allowed {
                self.stats.tx_revoked += 1;
                continue;
            }
            // A SYN-ACK goes back to the SYN's Ethernet source. Nothing is
            // asked of ARP for it (spoofed SYNs from many addresses must not
            // start requests or push good entries out of the cache); if the
            // source is no longer remembered the listener's repeat covers it.
            let Some(mac) = self.reply_mac(now, remote.addr) else { continue };
            let session = self.tcp.listeners.get(l).and_then(Option::as_ref).map(|r| usize::from(r.session));
            if let Some(f) = buf.get(..n).and_then(|body| self.ip_frame(mac, remote.addr, ipv4::PROTO_TCP, body, Some(owner), session)) {
                self.stats.tcp_segments_out += 1;
                return Some(f);
            }
        }
        None
    }

    /// Where a reply to `dst`, which spoke to us first, goes: our own MAC for
    /// ourselves, the Ethernet source of its latest SYN, or what ARP knows.
    /// Never starts ARP and never changes its cache.
    fn reply_mac(&mut self, now: u64, dst: Ipv4Addr) -> Option<Mac> {
        if dst == self.cfg.ip {
            return Some(self.cfg.mac);
        }
        if let Some((_, mac)) = self.tcp.syn_macs.iter().find(|(a, _)| *a == dst) {
            return Some(*mac);
        }
        let hop = self.hop(dst);
        if hop == Ipv4Addr::UNSPECIFIED {
            return None;
        }
        self.arp.peek(now, hop)
    }

    /// Remembers the Ethernet source of a SYN, for its answer.
    fn note_syn_mac(&mut self, ip: Ipv4Addr, mac: Mac) {
        if group_mac(mac) {
            return;
        }
        if let Some(e) = self.tcp.syn_macs.iter_mut().find(|(a, _)| *a == ip) {
            e.1 = mac;
            return;
        }
        let at = self.tcp.syn_mac_next % SYN_MACS;
        if let Some(e) = self.tcp.syn_macs.get_mut(at) {
            *e = (ip, mac);
        }
        self.tcp.syn_mac_next = (at + 1) % SYN_MACS;
    }

    /// ARP gave up on `hop`: connections waiting to open through it fail.
    pub(super) fn tcp_arp_failed(&mut self, hop: Ipv4Addr, now: u64) {
        for i in 0..TCP_SOCKETS {
            let waiting = self
                .tcp
                .socks
                .get(i)
                .and_then(Option::as_ref)
                .is_some_and(|s| s.state() == State::SynSent && self.hop(s.remote().addr) == hop);
            if waiting && self.tcp.meta.get(i).is_some_and(|m| m.used) {
                if let Some(m) = self.tcp.meta.get_mut(i) {
                    m.fail = Some(Status::Unreachable);
                }
                if let Some(sock) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                    sock.kill();
                }
                self.tcp_settle(i, now);
            }
        }
    }

    /// When a TCP timer next needs `transmit` or `poll`.
    pub(super) fn tcp_next_deadline(&self) -> Option<u64> {
        if !self.tcp.enabled {
            return None;
        }
        let socks = (0..TCP_SOCKETS).filter_map(|i| {
            let m = self.tcp.meta.get(i)?;
            if !m.used {
                return None;
            }
            let t = if m.arp_wait { None } else { self.tcp.socks.get(i).and_then(Option::as_ref).and_then(Socket::poll_at) };
            let orphan = if m.handle.is_none() && !m.reap { m.orphan_at.map(|t| t.saturating_add(ORPHAN_MS)) } else { None };
            [t, orphan].into_iter().flatten().min()
        });
        let listeners = self.tcp.listeners.iter().flatten().filter_map(|r| r.listener.poll_at());
        socks.chain(listeners).min()
    }

    // ---- input ----

    /// A TCP segment for our address (from the wire's door or the
    /// loopback's: the caller has already told them apart).
    pub(super) fn on_tcp(&mut self, now: u64, sender_mac: Mac, ip: &ipv4::Repr, segment: &[u8]) {
        if !self.tcp.enabled {
            self.stats.rx_other += 1;
            return;
        }
        let header = match t::header::parse(segment, ip.src, ip.dst) {
            Ok(seg) => seg.header,
            Err(crate::Error::BadChecksum) => {
                self.stats.rx_bad_checksum += 1;
                return;
            }
            Err(_) => {
                self.stats.rx_malformed += 1;
                return;
            }
        };
        self.stats.tcp_segments_in += 1;
        let remote = Endpoint { addr: ip.src, port: header.src_port };
        let local_port = header.dst_port;
        // An established connection first.
        let found = (0..TCP_SOCKETS).find(|&i| {
            self.tcp.meta.get(i).is_some_and(|m| m.used)
                && self.tcp.socks.get(i).and_then(Option::as_ref).is_some_and(|s| {
                    s.state() != State::Closed && s.local().port == local_port && s.remote() == remote
                })
        });
        if let Some(i) = found {
            let rand = self.hash(b"chal");
            let open = self.tcp_backstop_open(now, rand);
            let verdict = self.tcp.socks.get_mut(i).and_then(Option::as_mut).map(|s| {
                s.set_challenge_gate(open);
                let (sent, gated) = (s.challenges_sent(), s.challenges_gated());
                let v = s.process(now, ip.src, ip.dst, segment);
                (v, s.challenges_sent().wrapping_sub(sent), s.challenges_gated().wrapping_sub(gated))
            });
            let Some((verdict, sent, gated)) = verdict else { return };
            self.tcp.backstop.count = self.tcp.backstop.count.saturating_add(sent);
            self.stats.tcp_challenge_gated += u64::from(gated);
            self.tcp_settle(i, now);
            match verdict {
                Verdict::Handled | Verdict::Dropped | Verdict::AcceptFirst => return,
                Verdict::NoSuchConnection => return self.tcp_reset_reply(now, sender_mac, ip, segment),
                // The socket closed itself (an orphan is freed by `tcp_settle`; one
                // a client still holds waits for its `CLOSE`); the SYN goes on.
                Verdict::TimeWaitReuse => {}
            }
        }
        // A listener.
        let Some(l) = self.tcp.listeners.iter().position(|r| r.as_ref().is_some_and(|r| r.port == local_port)) else {
            self.stats.rx_no_socket += 1;
            return self.tcp_reset_reply(now, sender_mac, ip, segment);
        };
        let Some(rec) = self.tcp.listeners.get(l).and_then(Option::as_ref) else { return };
        let owner = rec.owner;
        // An accepted connection's peer must be inside the listener's grant:
        // anyone else is reset and never seen by the client.
        let flow = Flow { role: role::LISTEN, remote: Some(ip.src), remote_port: Some(header.src_port), local: Some(Local::Port(local_port)) };
        let allowed = self.grant_of(owner) && self.grants.spec(usize::from(owner.0)).is_some_and(|spec| grant::permits(spec, &flow));
        if !allowed || (!self.unicast(ip.src) && ip.src != self.cfg.ip) {
            self.stats.rx_denied += 1;
            return self.tcp_reset_reply(now, sender_mac, ip, segment);
        }
        if header.has(t::header::SYN) && !header.has(t::header::ACK) {
            self.note_syn_mac(ip.src, sender_mac);
        }
        let verdict = self.tcp.listeners.get_mut(l).and_then(Option::as_mut).map(|r| r.listener.process(now, ip.src, ip.dst, segment));
        match verdict {
            Some(Verdict::Handled | Verdict::Dropped) | None => {}
            Some(Verdict::NoSuchConnection) => self.tcp_reset_reply(now, sender_mac, ip, segment),
            Some(Verdict::TimeWaitReuse) => {}
            Some(Verdict::AcceptFirst) => {
                // Data ahead of `accept`: taken only if a client waits for a
                // connection and there is room; else it is dropped and the peer
                // sends it again.
                if self.tcp.listeners.get(l).and_then(Option::as_ref).is_some_and(|r| r.count > 0) {
                    let acc = self.tcp.listeners.get_mut(l).and_then(Option::as_mut).and_then(|r| r.listener.accept_from(remote));
                    if let Some(acc) = acc {
                        let tag = self.tcp.listeners.get(l).and_then(Option::as_ref).and_then(|r| r.accepts.first().copied());
                        let session = self.tcp.listeners.get(l).and_then(Option::as_ref).map(|r| usize::from(r.session));
                        match self.tcp_take(now, l, &acc) {
                            Ok(i) => {
                                if let Some(s) = self.tcp.socks.get_mut(i).and_then(Option::as_mut) {
                                    s.process(now, ip.src, ip.dst, segment);
                                }
                            }
                            Err(status) => {
                                self.tcp_reset_unaccepted(l, &acc);
                                self.tcp_pop_accept(l);
                                if let (Some(tag), Some(session)) = (tag, session) {
                                    self.push_event(session, tag, Kind::Accept { status, handle: 0, peer: (Ipv4Addr::UNSPECIFIED, 0), local_port: 0 });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Whether another challenge ACK may be queued: the stack-wide backstop.
    fn tcp_backstop_open(&mut self, now: u64, rand: u64) -> bool {
        if self.tcp.backstop.roll(now) {
            self.tcp.backstop_limit = BACKSTOP_BASE + (rand % u64::from(BACKSTOP_BASE)) as u32;
        }
        self.tcp.backstop.count < self.tcp.backstop_limit
    }

    /// The RST for a segment that belongs to nothing (RFC 9293 3.10.7.1),
    /// limited, and never to a group address or a source that is not a host.
    fn tcp_reset_reply(&mut self, now: u64, to_mac: Mac, ip: &ipv4::Repr, segment: &[u8]) {
        if group_mac(to_mac) || (!self.unicast(ip.src) && ip.src != self.cfg.ip) {
            return;
        }
        if self.tcp.rst.roll(now) {
            self.tcp.rst_limit = RST_PER_SEC + (self.hash(b"rst") % u64::from(RST_PER_SEC)) as u32;
        }
        if self.tcp.rst.count >= self.tcp.rst_limit {
            self.stats.tcp_rst_limited += 1;
            return;
        }
        let mut out = [0u8; 64];
        let Some(n) = t::reply_reset(ip.src, ip.dst, segment, &mut out) else { return };
        self.tcp.rst.count += 1;
        let Some(body) = out.get(..n) else { return };
        if let Some(f) = self.ip_frame(to_mac, ip.src, ipv4::PROTO_TCP, body, None, None) {
            if self.push_out(f) {
                self.stats.tcp_rst_sent += 1;
            }
        }
    }
}
