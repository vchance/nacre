//! The client side of the `net` service (`docs/design-network.md` 6.3, stages
//! N3 to N5): a [`Grant`] is a badged endpoint; [`Grant::open`] makes a [`Session`]
//! whose ring and pool are this program's memory, mapped by the service.
//!
//! The calls here wait: a datagram is sent, a reply is waited for with a
//! deadline. The session's memory belongs to this program, so a service that
//! ends takes nothing with it, but the ring's peer is hostile either way:
//! the ring crate copies each value out once and checks it.

use crate::mapping::Spot;
use core::sync::atomic::{AtomicU32, Ordering::{Relaxed, SeqCst}, fence};

use nacre_net::grant::Spec;
use nacre_net::client::{made, Answers, Wait};
use nacre_net::proto::{self, op, Raw, Status, MAX_PAYLOAD};
use nacre_net::Ipv4Addr;
use ring::{Client, Descriptor, Pool, Pools, Region, Word};

use crate::link::net::{
    self as wire, COMPLETE, DERIVE, INFO, MAX_POOL_PAGES, MIN_POOL_PAGES, OPEN, REVOKE, RING_PAGES, SUBMIT, USAGE,
};
use crate::rights::{READ, SIGNAL, WRITE};
use crate::{
    BUDGET, Message, NEVER, allocate, call, clock, create_notification, delete, derive, guarded, map, revoke, signal,
    wait_until,
};

const PAGE: usize = 4096;
/// Where sessions' memory is mapped in a client: four at 4 MiB each.
const AT: Spot = crate::spot!(0xe000_0000, 64 << 20);
const SPAN: usize = 4 << 20;
const PLACES: usize = 4;
static TAKEN: AtomicU32 = AtomicU32::new(0);
/// The longest a full submission ring is waited for, by a session that can be
/// interrupted ([`Session::stop_on`]).
const FULL_NS: u64 = 10_000_000_000;

/// Why a call did not do what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The service refused: its answer's status.
    Refused(Status),
    /// The system call failed (`Gone` if the service has ended).
    Call(crate::Error),
    /// No answer by the deadline.
    TimedOut,
    /// The ring is broken or its memory is gone.
    Ring,
    /// An argument that cannot be sent (a payload too long).
    TooLarge,
    /// The notification of [`Session::stop_on`] was signalled.
    Interrupted,
    /// The grant's capability answered `GONE`: the instance of the service
    /// that made it has ended (a restart, `docs/restart-n6.md`), and with it
    /// every session and socket that came from it; the outcome of any request
    /// in flight is unknown and is never retried here. Open again through the
    /// root grant, which survives a restart; if the service was given up,
    /// that answers `Call(Gone)`.
    Restarted,
}

fn status(code: u32) -> Result<(), Error> {
    match Status::from_code(code) {
        Some(Status::Ok) => Ok(()),
        Some(other) => Err(Error::Refused(other)),
        None => Err(Error::Refused(Status::Invalid)),
    }
}

/// What a grant says about itself, from `INFO` and `USAGE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub spec: Spec,
    /// The badge ring requests name this grant by.
    pub badge: u64,
    pub open: u32,
    pub lent: u32,
}

/// A grant: a badged endpoint of the service.
#[derive(Clone, Copy, Debug)]
pub struct Grant {
    pub endpoint: u64,
}

/// A grant derived below another, and what `REVOKE` needs to remove it.
pub struct Child {
    pub grant: Grant,
    pub index: u32,
    pub badge: u64,
}

impl Grant {
    pub fn new(endpoint: u64) -> Grant {
        Grant { endpoint }
    }

    /// The capability's slot, for a test that sends a call the library has no
    /// method for.
    pub fn endpoint(&self) -> u64 {
        self.endpoint
    }

    pub fn info(&self) -> Result<Info, Error> {
        let a = call(self.endpoint, &Message::new(INFO, [0; 4]), 0, NEVER).map_err(Error::Call)?;
        status(a.label)?;
        let [w0, w1, w2, badge] = a.words;
        let spec = Spec::unpack([w0, w1, w2, 0]).map_err(|_| Error::Refused(Status::Invalid))?;
        let u = call(self.endpoint, &Message::new(USAGE, [0; 4]), 0, NEVER).map_err(Error::Call)?;
        status(u.label)?;
        Ok(Info { spec, badge, open: u.words[0] as u32, lent: u.words[1] as u32 })
    }

    /// A narrower grant below this one.
    pub fn derive(&self, spec: &Spec) -> Result<Child, Error> {
        let answer = call(self.endpoint, &Message::new(DERIVE, spec.pack()), 1, NEVER).map_err(Error::Call)?;
        status(answer.label)?;
        let endpoint = u64::from(answer.slots[0]);
        Ok(Child { grant: Grant { endpoint }, index: answer.words[1] as u32, badge: answer.words[0] })
    }

    /// Removes a grant derived below this one, and everything under it.
    pub fn revoke(&self, child: &Child) -> Result<(), Error> {
        let a = call(self.endpoint, &Message::new(REVOKE, [u64::from(child.index), 0, 0, 0]), 0, NEVER)
            .map_err(Error::Call)?;
        status(a.label)
    }

    /// Whether the instance that made this grant is still the service: one
    /// `INFO`, waiting up to `wait_ms`. `Err(Restarted)` if the kernel says the
    /// capability is gone (`Gone` or `NoCapability`, see below), `Err(TimedOut)` if nobody answered (the service is
    /// busy, or has died and is not yet reaped).
    pub fn probe(&self, wait_ms: u64) -> Result<(), Error> {
        let deadline = clock().saturating_add(wait_ms.saturating_mul(1_000_000));
        match call(self.endpoint, &Message::new(INFO, [0; 4]), 0, deadline) {
            Ok(a) => status(a.label),
            Err(crate::Error::TimedOut) => Err(Error::TimedOut),
            // The kernel answers a revoked capability with `Gone` or, once its slot
            // is emptied, `NoCapability` (`docs/restart-r3.md`): both are the end of
            // the instance. A wrong slot looks the same, so a caller that needs to
            // tell them apart probes once while the grant is known to be live.
            Err(crate::Error::Gone | crate::Error::NoCapability) => Err(Error::Restarted),
            Err(e) => Err(Error::Call(e)),
        }
    }

    /// The path of the port a USB network adapter is waited for on
    /// (`PortPath::word`), after a [`Status::NoAdapter`]; `None` if the
    /// service says something else by now.
    pub fn adapter_port(&self, wait_ms: u64) -> Option<u32> {
        let deadline = clock().saturating_add(wait_ms.saturating_mul(1_000_000));
        let answer = call(self.endpoint, &Message::new(INFO, [0; 4]), 0, deadline).ok()?;
        (answer.label == Status::NoAdapter.code()).then_some(answer.words[0] as u32)
    }

    /// A session of `pool_pages` pages of pool (`MIN_POOL_PAGES` to
    /// `MAX_POOL_PAGES`), under this grant.
    pub fn open(&self, pool_pages: usize) -> Result<Session, Error> {
        Session::open(self, pool_pages, NEVER)
    }

    /// [`Grant::open`], given up on after `wait_ms`.
    pub fn open_within(&self, pool_pages: usize, wait_ms: u64) -> Result<Session, Error> {
        Session::open(self, pool_pages, clock().saturating_add(wait_ms.saturating_mul(1_000_000)))
    }
}

/// A session's doorbells: sleeping is on this program's notification,
/// waking the service is a signal to its doorbell.
pub struct Bell {
    wait: u64,
    signal: u64,
}

impl ring::Bell for Bell {
    type Error = crate::Error;

    fn wait(&mut self) -> Result<(), crate::Error> {
        wait_until(self.wait, 0, NEVER).map(drop)
    }

    fn signal(&mut self) -> Result<(), crate::Error> {
        signal(self.signal)
    }
}

/// The answer to [`Session::resolve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolution {
    addrs: [Ipv4Addr; 4],
    count: usize,
    /// Seconds the answer may be kept.
    pub ttl_secs: u32,
}

impl Resolution {
    pub fn addresses(&self) -> &[Ipv4Addr] {
        self.addrs.get(..self.count).unwrap_or(&[])
    }
}

/// The address the service has, from [`Session::lease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    /// The first two resolvers (the unspecified address: none).
    pub dns: [Ipv4Addr; 2],
    /// Seconds of lease left (`u32::MAX`: a static address).
    pub remaining_secs: u32,
}

/// A connection a listening socket accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    /// The new socket's handle.
    pub handle: u16,
    pub peer: (Ipv4Addr, u16),
    pub local_port: u16,
}

/// A received datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub from: (Ipv4Addr, u16),
    pub length: usize,
    /// It was longer than the buffer offered.
    pub truncated: bool,
}

/// The piece of the pool one `RECV` gets.
const RECV_PIECE: usize = proto::MAX_RECV as usize;

pub struct Session {
    ring: Client<Bell>,
    /// The capability `ring`'s bell signals the service through.
    doorbell: u64,
    region: Region,
    pools: Pools,
    note: u64,
    memory: u64,
    place: usize,
    number: u64,
    token: u64,
    next_tag: u64,
    /// The `RECV` and `ACCEPT` outstanding on each handle, and the completions
    /// of those that arrived while another was waited for.
    answers: Answers<Descriptor>,
    pool_bytes: usize,
    stop: Option<u64>,
}

impl Session {
    fn open(grant: &Grant, pool_pages: usize, deadline: u64) -> Result<Session, Error> {
        if !(MIN_POOL_PAGES..=MAX_POOL_PAGES).contains(&pool_pages) {
            return Err(Error::TooLarge);
        }
        guarded::arm().map_err(Error::Call)?;
        let place = (0..PLACES)
            .find(|p| TAKEN.fetch_or(1 << p, Relaxed) & (1 << p) == 0)
            .ok_or(Error::Refused(Status::Quota))?;
        let result = Self::open_at(grant, pool_pages, place, deadline);
        if result.is_err() {
            TAKEN.fetch_and(!(1 << place), Relaxed);
        }
        result
    }

    fn open_at(grant: &Grant, pool_pages: usize, place: usize, deadline: u64) -> Result<Session, Error> {
        let pages = RING_PAGES + pool_pages;
        let memory = allocate(pages).map_err(Error::Call)?;
        let window = AT.part(place * SPAN, pages * PAGE);
        let base = window.get();
        if let Err(e) = map(memory, window) {
            let _ = delete(memory);
            return Err(Error::Call(e));
        }
        let undo = |error: Error| {
            let _ = delete(memory);
            error
        };
        // SAFETY: `memory` is `pages` pages, mapped writable at `base` just
        // above and kept mapped until this session ends; the service maps it
        // too and the ring crate treats everything in it as hostile.
        let region = unsafe { Region::new(base as *mut u8, RING_PAGES * PAGE) }.map_err(|_| undo(Error::Ring))?;
        // SAFETY: the pool is the rest of the same mapping.
        let pool_region = unsafe { Region::new((base + RING_PAGES * PAGE) as *mut u8, pool_pages * PAGE) }
            .map_err(|_| undo(Error::Ring))?;
        ring::init(region, SUBMIT, COMPLETE).map_err(|_| undo(Error::Ring))?;
        let note = create_notification(BUDGET).map_err(|e| undo(Error::Call(e)))?;
        let undo = |error: Error| {
            let _ = delete(note);
            undo(error)
        };
        let to_us = derive(note, SIGNAL, 1).map_err(|e| undo(Error::Call(e)))?;
        let lent = derive(memory, READ | WRITE, 0).map_err(|e| {
            let _ = delete(to_us);
            undo(Error::Call(e))
        })?;
        let mut request = Message::new(OPEN, [pool_pages as u64, 0, 0, 0]);
        request.slots[0] = lent as u16;
        request.slots[1] = to_us as u16;
        let answer = call(grant.endpoint, &request, 1, deadline);
        let _ = delete(lent);
        let _ = delete(to_us);
        let answer = answer.map_err(|e| undo(Error::Call(e)))?;
        status(answer.label).map_err(undo)?;
        let doorbell = u64::from(answer.slots[0]);
        let ring = Client::attach(region, Bell { wait: note, signal: doorbell }, crate::link::poll())
            .map_err(|_| {
                let _ = delete(doorbell);
                undo(Error::Ring)
            })?;
        Ok(Session {
            ring,
            doorbell,
            region,
            pools: Pools::new(Some(pool_region), None),
            note,
            memory,
            place,
            number: answer.words[0],
            token: answer.words[1],
            next_tag: 1,
            answers: Answers::new(),
            pool_bytes: pool_pages * PAGE,
            stop: None,
        })
    }

    /// Lets this session use another grant (for ring requests naming it).
    pub fn add_grant(&mut self, grant: &Grant) -> Result<(), Error> {
        let a = call(grant.endpoint, &Message::new(wire::ADD_GRANT, [self.number, self.token, 0, 0]), 0, NEVER)
            .map_err(Error::Call)?;
        status(a.label)
    }

    /// From now on a request that is waited for ends with `Interrupted` within
    /// a tenth of a second of a signal on `notification`, as if its time were up.
    pub fn stop_on(&mut self, notification: u64) {
        self.stop = Some(notification);
    }

    /// Whether the instance of the service that has this session is gone: its
    /// doorbell is a capability to a notification of that instance's own
    /// budget, which answers `GONE` once the budget is destroyed
    /// (`docs/teardown.md`). While it lives, the signal is a wake with nothing
    /// to do, which the ring's protocol allows. A session with
    /// [`Session::stop_on`] looks by itself and ends a wait with
    /// [`Error::Restarted`].
    pub fn is_lost(&self) -> bool {
        match signal(self.doorbell) {
            Err(error @ (crate::Error::Gone | crate::Error::NoCapability)) => {
                #[cfg(feature = "net-crash-test")]
                crate::println!("net client: TEST BUILD: the doorbell answers {error:?}");
                #[cfg(not(feature = "net-crash-test"))]
                let _ = error;
                true
            }
            _ => false,
        }
    }

    /// What a ring that does not work means.
    fn broken(&self) -> Error {
        if self.stop.is_some() && self.is_lost() { Error::Restarted } else { Error::Ring }
    }

    /// Ends the session: the service closes its sockets.
    pub fn close(self, grant: &Grant) -> Result<(), Error> {
        self.close_by(grant, NEVER)
    }

    /// [`Session::close`], given up on after `wait_ms`. The session's memory
    /// goes in any case.
    pub fn close_within(self, grant: &Grant, wait_ms: u64) -> Result<(), Error> {
        self.close_by(grant, clock().saturating_add(wait_ms.saturating_mul(1_000_000)))
    }

    fn close_by(self, grant: &Grant, deadline: u64) -> Result<(), Error> {
        let a = call(grant.endpoint, &Message::new(wire::CLOSE, [self.number, self.token, 0, 0]), 0, deadline)
            .map_err(Error::Call)?;
        status(a.label)
    }

    fn tag(&mut self) -> u64 {
        self.next_tag += 1;
        self.next_tag
    }

    fn submit(&mut self, raw: Raw) -> Result<(), Error> {
        let d = Descriptor {
            opcode: raw.opcode,
            flags: raw.flags,
            tag: raw.tag,
            pool: raw.pool,
            length: raw.length,
            offset: raw.offset,
            inline: raw.inline,
        };
        let full_until = clock().saturating_add(FULL_NS);
        loop {
            match self.ring.try_submit(&d) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if let Some(stop) = self.stop {
                        if self.is_lost() {
                            return Err(Error::Restarted);
                        }
                        if wait_until(stop, 0, 0).is_ok() {
                            return Err(Error::Interrupted);
                        }
                        if clock() >= full_until {
                            return Err(Error::TimedOut);
                        }
                    }
                    wait_until(self.note, 0, clock().saturating_add(1_000_000)).ok();
                }
                Err(_) => return Err(self.broken()),
            }
        }
    }

    /// The completion for `tag`, waiting until `deadline`.
    fn complete(&mut self, tag: u64, deadline: u64) -> Result<Descriptor, Error> {
        let mut gone = false;
        loop {
            if let Some(d) = self.answers.take(tag) {
                return Ok(d);
            }
            match self.ring.try_complete() {
                Ok(Some(d)) if d.tag == tag => return Ok(d),
                Ok(Some(d)) => {
                    if let Some(d) = self.answers.keep(d.tag, d) {
                        self.unclaimed(&d)?;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(_) => return Err(self.broken()),
            }
            // Nothing has come, and nothing will: the instance was seen to be
            // gone, and the ring has been looked at since.
            if gone {
                return Err(Error::Restarted);
            }
            // Say we are going to sleep, look once more, then sleep.
            let _ = self.region.store_at(Word::ClientWake.offset(), 1, Relaxed);
            fence(SeqCst);
            match self.ring.try_complete() {
                Ok(Some(d)) => {
                    let _ = self.region.store_at(Word::ClientWake.offset(), 0, Relaxed);
                    if d.tag == tag {
                        return Ok(d);
                    }
                    if let Some(d) = self.answers.keep(d.tag, d) {
                        self.unclaimed(&d)?;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(_) => return Err(self.broken()),
            }
            // An instance that is gone may have answered just before it went:
            // the ring is looked at once more.
            if self.stop.is_some() && self.is_lost() {
                let _ = self.region.store_at(Word::ClientWake.offset(), 0, Relaxed);
                gone = true;
                continue;
            }
            let until = match self.stop {
                Some(_) => deadline.min(clock().saturating_add(100_000_000)),
                None => deadline,
            };
            match wait_until(self.note, 0, until) {
                Ok(_) => {}
                Err(crate::Error::TimedOut) if until < deadline => {}
                Err(crate::Error::TimedOut) => return Err(Error::TimedOut),
                Err(e) => return Err(Error::Call(e)),
            }
            if self.stop.is_some_and(|stop| wait_until(stop, 0, 0).is_ok()) {
                return Err(Error::Interrupted);
            }
        }
    }

    /// An answer nobody can ask for any more: a socket it made is closed, since
    /// nothing else names it. The answer to that `CLOSE` comes here too. A
    /// handle is only a number: if the service ended that socket meanwhile (its
    /// grant was revoked, the lease lost) and gave the number to a new one
    /// before this is read, the new one is closed (`docs/design-network.md` 11.3).
    fn unclaimed(&mut self, d: &Descriptor) -> Result<(), Error> {
        let raw = Raw { opcode: d.opcode, inline: d.inline, ..Raw::default() };
        let Some(handle) = made(&raw) else { return Ok(()) };
        let tag = self.tag();
        self.submit(Raw { opcode: op::CLOSE, tag, inline: [u64::from(handle), 0, 0, 0], ..Raw::default() })
    }

    /// The handle of a socket just made. What was outstanding on an older socket
    /// of the same number (the service ended it, or its `CLOSE` was answered
    /// too late to be seen) is over: the service gives a number out again only
    /// when it is done with the old socket and its buffers.
    fn fresh(&mut self, handle: u16) -> Result<u16, Error> {
        if let Some(d) = self.answers.closed(handle) {
            self.unclaimed(&d)?;
        }
        Ok(handle)
    }

    /// Where in the pool a `RECV`'s piece starts: the second half is for
    /// receiving, a piece for each `RECV` outstanding.
    fn piece_at(&self, piece: usize) -> u64 {
        (self.pool_bytes / 2 + piece * RECV_PIECE) as u64
    }

    fn done(&mut self, raw: Raw, patience_ms: u64) -> Result<Descriptor, Error> {
        let tag = raw.tag;
        self.submit(raw)?;
        let d = self.complete(tag, clock().saturating_add(patience_ms * 1_000_000))?;
        status(d.inline[0] as u32)?;
        Ok(d)
    }

    /// A UDP socket under `grant` (a badge from `Grant::info` that this
    /// session holds), bound to `local_port` (0: ephemeral), connected to
    /// `peer` if given. Returns its handle.
    pub fn udp(&mut self, grant: u64, local_port: u16, peer: Option<(Ipv4Addr, u16)>) -> Result<u16, Error> {
        let tag = self.tag();
        let peer_word = peer.map_or(0, |(ip, port)| proto::peer_word(ip, port));
        let raw = Raw { opcode: op::UDP, tag, inline: [grant, u64::from(local_port), peer_word, 0], ..Raw::default() };
        let d = self.done(raw, 5_000)?;
        self.fresh(d.inline[1] as u16)
    }

    /// Sends one datagram. `to` is for an unconnected socket.
    pub fn send_to(&mut self, handle: u16, to: Option<(Ipv4Addr, u16)>, data: &[u8]) -> Result<(), Error> {
        if data.len() > MAX_PAYLOAD || data.len() > self.pool_bytes / 2 {
            return Err(Error::TooLarge);
        }
        // The first half of the pool is for sending: one send at a time.
        self.pools.write(0, 0, data).map_err(|_| Error::Ring)?;
        let tag = self.tag();
        let to_word = to.map_or(0, |(ip, port)| proto::peer_word(ip, port));
        let raw = Raw {
            opcode: op::SENDTO,
            tag,
            length: data.len() as u32,
            offset: 0,
            inline: [u64::from(handle), to_word, 0, 0],
            ..Raw::default()
        };
        self.done(raw, 10_000).map(drop)
    }

    /// Offers the service a buffer for the next datagram on `handle`, if none
    /// is offered yet. A datagram that arrives with no buffer posted is
    /// dropped (design 6.5), so a caller that expects one posts first. The pool
    /// has room for one buffer for every 4 KiB of it: with that many offered
    /// on other sockets, `Refused(Full)`.
    pub fn post_recv(&mut self, handle: u16) -> Result<u64, Error> {
        if let Some(tag) = self.answers.outstanding(Wait::Recv, handle) {
            return Ok(tag);
        }
        let piece = self.answers.free_piece(self.pool_bytes / 2 / RECV_PIECE).ok_or(Error::Refused(Status::Full))?;
        let tag = self.tag();
        let raw = Raw {
            opcode: op::RECV,
            tag,
            length: RECV_PIECE as u32,
            offset: self.piece_at(piece),
            inline: [u64::from(handle), 0, 0, 0],
            ..Raw::default()
        };
        self.submit(raw)?;
        self.answers.posted(handle, tag, piece);
        Ok(tag)
    }

    /// Waits up to `timeout_ms` for a datagram on `handle`, copying it into
    /// `out`. `None` if none came; the buffer stays posted for the next call.
    pub fn recv(&mut self, handle: u16, out: &mut [u8], timeout_ms: u64) -> Result<Option<Datagram>, Error> {
        let tag = self.post_recv(handle)?;
        let d = match self.complete(tag, clock().saturating_add(timeout_ms * 1_000_000)) {
            Ok(d) => d,
            Err(Error::TimedOut) => return Ok(None),
            Err(e) => return Err(e),
        };
        let piece = self.answers.piece(handle);
        self.answers.done(Wait::Recv, handle);
        status(d.inline[0] as u32)?;
        let piece = piece.ok_or(Error::Ring)?;
        let length = (d.length as usize).min(out.len());
        let source = Descriptor { pool: 0, offset: self.piece_at(piece), length: length as u32, ..d };
        self.pools.copy_out(&source, out).map_err(|_| Error::Ring)?;
        let ip = Ipv4Addr((d.inline[2] as u32).to_be_bytes());
        Ok(Some(Datagram { from: (ip, (d.inline[2] >> 32) as u16), length, truncated: d.inline[3] != 0 }))
    }

    pub fn close_socket(&mut self, handle: u16) -> Result<(), Error> {
        let tag = self.tag();
        let raw = Raw { opcode: op::CLOSE, tag, inline: [u64::from(handle), 0, 0, 0], ..Raw::default() };
        let done = self.done(raw, 5_000).map(drop);
        // Without an answer the service may still have the socket, and write
        // to the buffer posted on it: both stay as they are.
        if matches!(done, Ok(()) | Err(Error::Refused(_))) {
            if let Some(d) = self.answers.closed(handle) {
                self.unclaimed(&d)?;
            }
        }
        done
    }

    /// A TCP connection under `grant` to `peer`. Waits for the handshake (the
    /// service retries the SYN for about a minute); `Refused(Refused)` when the
    /// peer says no, `Refused(Timeout)` when nobody answers. Returns the
    /// socket's handle and the local port.
    pub fn connect(&mut self, grant: u64, peer: (Ipv4Addr, u16)) -> Result<(u16, u16), Error> {
        self.connect_within(grant, peer, 90_000)
    }

    /// [`Session::connect`], given up on after `timeout_ms`: if the service
    /// connects after that, the socket is closed when its answer is met, or with
    /// the session.
    pub fn connect_within(&mut self, grant: u64, peer: (Ipv4Addr, u16), timeout_ms: u64) -> Result<(u16, u16), Error> {
        let tag = self.tag();
        let raw = Raw {
            opcode: op::CONNECT,
            tag,
            inline: [grant, proto::peer_word(peer.0, peer.1), 0, 0],
            ..Raw::default()
        };
        let d = self.done(raw, timeout_ms)?;
        Ok((self.fresh(d.inline[1] as u16)?, d.inline[2] as u16))
    }

    /// A listening socket on `port` under `grant` (`backlog` 0: the default).
    pub fn listen(&mut self, grant: u64, port: u16, backlog: u16) -> Result<u16, Error> {
        let tag = self.tag();
        let raw = Raw { opcode: op::LISTEN, tag, inline: [grant, u64::from(port), u64::from(backlog), 0], ..Raw::default() };
        let d = self.done(raw, 5_000)?;
        self.fresh(d.inline[1] as u16)
    }

    /// Waits up to `timeout_ms` for a connection on the listener `handle`.
    /// `None` if none came (the request stays outstanding for the next call).
    pub fn accept(&mut self, handle: u16, timeout_ms: u64) -> Result<Option<Accepted>, Error> {
        let tag = match self.answers.outstanding(Wait::Accept, handle) {
            Some(tag) => tag,
            None => {
                let tag = self.tag();
                let raw = Raw { opcode: op::ACCEPT, tag, inline: [u64::from(handle), 0, 0, 0], ..Raw::default() };
                self.submit(raw)?;
                self.answers.accepting(handle, tag);
                tag
            }
        };
        let d = match self.complete(tag, clock().saturating_add(timeout_ms * 1_000_000)) {
            Ok(d) => d,
            Err(Error::TimedOut) => return Ok(None),
            Err(e) => return Err(e),
        };
        self.answers.done(Wait::Accept, handle);
        status(d.inline[0] as u32)?;
        let ip = Ipv4Addr((d.inline[2] as u32).to_be_bytes());
        Ok(Some(Accepted { handle: self.fresh(d.inline[1] as u16)?, peer: (ip, (d.inline[2] >> 32) as u16), local_port: d.inline[3] as u16 }))
    }

    /// Sends all of `data` on the TCP socket `handle`, waiting while the
    /// send buffer is full, for at most `timeout_ms` in all. The service takes
    /// stream data in pieces of at most 2 048 bytes.
    pub fn send(&mut self, handle: u16, data: &[u8], timeout_ms: u64) -> Result<(), Error> {
        let deadline = clock().saturating_add(timeout_ms * 1_000_000);
        let piece = (proto::MAX_STREAM as usize).min(self.pool_bytes / 2);
        let mut sent = 0;
        while sent < data.len() {
            let chunk = data.get(sent..).unwrap_or(&[]);
            let chunk = chunk.get(..chunk.len().min(piece)).unwrap_or(&[]);
            self.pools.write(0, 0, chunk).map_err(|_| Error::Ring)?;
            let tag = self.tag();
            let raw = Raw {
                opcode: op::SEND,
                tag,
                length: chunk.len() as u32,
                offset: 0,
                inline: [u64::from(handle), 0, 0, 0],
                ..Raw::default()
            };
            self.submit(raw)?;
            let d = self.complete(tag, deadline)?;
            match status(d.inline[0] as u32) {
                Ok(()) => sent += (d.length as usize).min(chunk.len()),
                Err(Error::Refused(Status::Full)) => {
                    if clock() >= deadline {
                        return Err(Error::TimedOut);
                    }
                    // No room yet: the peer's window opens as it reads.
                    wait_until(self.note, 0, clock().saturating_add(1_000_000)).ok();
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Reads stream data from the TCP socket `handle` into `out`, waiting up
    /// to `timeout_ms`. `Some(0)` is the end of the stream (the peer's FIN);
    /// `None` is a timeout (the buffer stays posted). A reset is
    /// `Refused(Reset)`.
    pub fn read(&mut self, handle: u16, out: &mut [u8], timeout_ms: u64) -> Result<Option<usize>, Error> {
        let tag = self.post_recv(handle)?;
        let d = match self.complete(tag, clock().saturating_add(timeout_ms * 1_000_000)) {
            Ok(d) => d,
            Err(Error::TimedOut) => return Ok(None),
            Err(e) => return Err(e),
        };
        let piece = self.answers.piece(handle);
        self.answers.done(Wait::Recv, handle);
        status(d.inline[0] as u32)?;
        let piece = piece.ok_or(Error::Ring)?;
        let length = (d.length as usize).min(out.len());
        let source = Descriptor { pool: 0, offset: self.piece_at(piece), length: length as u32, ..d };
        self.pools.copy_out(&source, out).map_err(|_| Error::Ring)?;
        Ok(Some(length))
    }

    /// Reads exactly `out.len()` bytes (or fails at the end of the stream with
    /// `Refused(Closed)`), waiting at most `timeout_ms` in all.
    pub fn read_exact(&mut self, handle: u16, out: &mut [u8], timeout_ms: u64) -> Result<(), Error> {
        let deadline = clock().saturating_add(timeout_ms * 1_000_000);
        let mut got = 0;
        while got < out.len() {
            let left = deadline.saturating_sub(clock()) / 1_000_000;
            let Some(rest) = out.get_mut(got..) else { break };
            match self.read(handle, rest, left)? {
                None => return Err(Error::TimedOut),
                Some(0) => return Err(Error::Refused(Status::Closed)),
                Some(n) => got += n,
            }
        }
        Ok(())
    }

    /// Closes our side of the connection (a FIN after the data sent); the
    /// socket can still be read.
    pub fn shutdown(&mut self, handle: u16) -> Result<(), Error> {
        let tag = self.tag();
        let raw = Raw { opcode: op::SHUTDOWN, tag, inline: [u64::from(handle), 1, 0, 0], ..Raw::default() };
        self.done(raw, 5_000).map(drop)
    }

    /// An echo request to `dst` under `grant`; the round trip in
    /// milliseconds, or `Refused(Timeout)`.
    pub fn ping(&mut self, grant: u64, dst: Ipv4Addr, seq: u16, data: &[u8]) -> Result<u32, Error> {
        if data.len() > proto::MAX_PING || data.len() > self.pool_bytes / 2 {
            return Err(Error::TooLarge);
        }
        self.pools.write(0, 0, data).map_err(|_| Error::Ring)?;
        let tag = self.tag();
        let raw = Raw {
            opcode: op::PING,
            tag,
            length: data.len() as u32,
            offset: 0,
            inline: [grant, u64::from(u32::from_be_bytes(dst.0)), u64::from(seq), 0],
            ..Raw::default()
        };
        let d = self.done(raw, 10_000)?;
        Ok(d.inline[2] as u32)
    }

    /// The addresses of `name` (at most 253 bytes of text) under `grant`,
    /// which must allow `resolve`. The service asks the resolver its lease
    /// names; the answer may come from the session's own cache. A name that
    /// does not exist is `Refused(NoName)`, no answer in time
    /// `Refused(Timeout)`.
    pub fn resolve(&mut self, grant: u64, name: &str) -> Result<Resolution, Error> {
        if name.is_empty() || name.len() > proto::MAX_NAME || name.len() > self.pool_bytes / 2 {
            return Err(Error::TooLarge);
        }
        self.pools.write(0, 0, name.as_bytes()).map_err(|_| Error::Ring)?;
        let tag = self.tag();
        let raw = Raw {
            opcode: op::RESOLVE,
            tag,
            length: name.len() as u32,
            offset: 0,
            inline: [grant, 0, 0, 0],
            ..Raw::default()
        };
        // Three tries of two seconds, and the service's own pace.
        let d = self.done(raw, 12_000)?;
        let (addrs, count) = proto::unpack_addrs(d.inline[1] as usize, d.inline[2], d.inline[3]);
        Ok(Resolution { addrs, count, ttl_secs: d.length })
    }

    /// The address, router and resolvers the service has; `Refused(NoLease)`
    /// while DHCP has not finished, `Refused(Down)` while there is neither an
    /// address nor a link to ask for one over. `grant` must be one this session holds
    /// that allows something.
    pub fn lease(&mut self, grant: u64) -> Result<Lease, Error> {
        let tag = self.tag();
        let raw = Raw { opcode: op::LEASE, tag, inline: [grant, 0, 0, 0], ..Raw::default() };
        let d = self.done(raw, 5_000)?;
        let ip = |w: u64| Ipv4Addr((w as u32).to_be_bytes());
        let (a, b) = (d.inline[2], d.inline[3]);
        let router = ip(a >> 32);
        Ok(Lease {
            address: ip(a),
            prefix: d.inline[1] as u8,
            router: (router != Ipv4Addr::UNSPECIFIED).then_some(router),
            dns: [ip(b), ip(b >> 32)],
            remaining_secs: d.length,
        })
    }

    /// The pool region, for programs that fill buffers themselves.
    pub fn pool(&self) -> Result<&Pool, Error> {
        self.pools.get(0).map_err(|_| Error::Ring)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Revoking the memory removes the service's copy of it, which maps
        // it, and that is the service's unmap notice. (`delete` alone would
        // leave the service's copy, and so its mapping, where it is: a
        // delete removes only this program's capability, docs/domains.md.)
        let _ = revoke(self.memory);
        let _ = delete(self.memory);
        let _ = delete(self.note);
        let _ = delete(self.doorbell);
        TAKEN.fetch_and(!(1 << self.place), Relaxed);
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[AT];
