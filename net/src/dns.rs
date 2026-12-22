//! A DNS stub resolver for A records (RFC 1035, 2181, 6891;
//! docs/design-network.md 5.3), sans-I/O, one configured server.
//!
//! The caller owns the UDP socket, the clock (milliseconds, monotonic) and
//! the randomness: each query is started with a transaction id, a source port
//! and 64 bits for 0x20 case randomisation, all from the caller's generator.
//! The caller sends what `poll` hands out to the server's port 53 from that
//! source port, and gives every datagram that arrives to `receive`.
//!
//! A response is accepted only if all of this holds, and ignored (the query
//! stays open) otherwise: it came from the server's address and port 53 to
//! the port the query used; it has the query's id; it has QR set, opcode 0,
//! exactly one question, and that question is byte for byte the one sent,
//! case included; it was not truncated (that fails the query). Only the
//! answer section is read, and only records that follow from the question
//! (the name, or the target of a CNAME chain of at most 8 links, in order).
//! The authority and additional sections are never looked at, so nothing in
//! them can be cached. TTLs are clamped to one hour (a value with the top bit
//! set counts as 0, RFC 2181 8) and the cache holds 64 names of up to 64 wire
//! bytes; a longer name is resolved but not cached. NXDOMAIN and empty
//! answers are cached for 10 s. A query is sent up to 3 times, 2 s apart.
//!
//! The cache belongs to the [`Resolver`], and a `Resolver` belongs to the
//! caller: one per session or one for all is the caller's policy.
//!
//! Names are compressed with pointers that must point strictly backwards, at
//! most 16 are followed, and a name is at most 255 bytes on the wire.

use crate::bytes::{array_at, put, put_u16, put_u8, slice, u16_at, u8_at};
use crate::{Error, Ipv4Addr};

pub const PORT: u16 = 53;
pub const MAX_WIRE_NAME: usize = 255;
pub const MAX_ADDRS: usize = 4;
pub const CACHE_ENTRIES: usize = 64;
pub const CACHE_NAME_MAX: usize = 64;
pub const MAX_PENDING: usize = 8;
pub const MAX_TTL_SECS: u32 = 3600;
pub const NEGATIVE_TTL_SECS: u32 = 10;
pub const TIMEOUT_MS: u64 = 2_000;
pub const TRIES: u8 = 3;
pub const EDNS_SIZE: u16 = 1232;
/// Room `poll` needs in its buffer.
pub const MIN_BUFFER: usize = 300;
const MAX_RECORDS: usize = 32;
const MAX_CNAME: u8 = 8;
const MAX_POINTERS: u8 = 16;
const MAX_LABEL: usize = 63;

/// A name in wire format (length-prefixed labels, ending in a zero byte).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WireName {
    len: u8,
    bytes: [u8; MAX_WIRE_NAME],
}

impl core::fmt::Debug for WireName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "WireName({} bytes)", self.len)
    }
}

impl WireName {
    const EMPTY: WireName = WireName { len: 0, bytes: [0; MAX_WIRE_NAME] };

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or(&[])
    }

    fn push(&mut self, b: &[u8]) -> Result<(), Error> {
        let at = usize::from(self.len);
        let end = at.checked_add(b.len()).ok_or(Error::BadLength)?;
        self.bytes.get_mut(at..end).ok_or(Error::BadLength)?.copy_from_slice(b);
        self.len = u8::try_from(end).map_err(|_| Error::BadLength)?;
        Ok(())
    }

    /// Whether two names are equal ignoring ASCII case (label lengths are
    /// below 64 and so never letters).
    pub fn eq_ignore_case(&self, other: &[u8]) -> bool {
        self.as_bytes().eq_ignore_ascii_case(other)
    }

    /// `host.example.org` (an optional final dot) into wire format, with
    /// letters upper- or lower-cased by `case_bits`, one bit per letter in
    /// order (bit 0 first, wrapping after 64): the 0x20 mixing.
    pub fn from_text(text: &[u8], case_bits: u64) -> Result<WireName, NameError> {
        let text = text.strip_suffix(b".").unwrap_or(text);
        if text.is_empty() || text.len() > MAX_WIRE_NAME - 2 {
            return Err(NameError::BadName);
        }
        let mut out = WireName::EMPTY;
        let mut letter = 0u32;
        for label in text.split(|&c| c == b'.') {
            if label.is_empty() || label.len() > MAX_LABEL {
                return Err(NameError::BadName);
            }
            out.push(&[label.len() as u8]).map_err(|_| NameError::BadName)?;
            for &c in label {
                if !(c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                    return Err(NameError::BadName);
                }
                let c = if c.is_ascii_alphabetic() {
                    let up = (case_bits >> (letter % 64)) & 1 == 1;
                    letter += 1;
                    if up { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }
                } else {
                    c
                };
                out.push(&[c]).map_err(|_| NameError::BadName)?;
            }
        }
        out.push(&[0]).map_err(|_| NameError::BadName)?;
        Ok(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    BadName,
}

/// Reads the name at `at` in `msg`, following compression pointers. Returns
/// it and the offset just after it in the message (after the first pointer,
/// if one is used).
pub fn decode_name(msg: &[u8], at: usize) -> Result<(WireName, usize), Error> {
    let mut out = WireName::EMPTY;
    let mut pos = at;
    let mut after: Option<usize> = None;
    let mut jumps = 0u8;
    loop {
        let b = u8_at(msg, pos)?;
        match b & 0xc0 {
            0 if b == 0 => {
                out.push(&[0])?;
                return Ok((out, after.unwrap_or(pos + 1)));
            }
            0 => {
                let l = usize::from(b);
                let label = slice(msg, pos + 1, pos + 1 + l)?;
                // Leave room for the final zero byte.
                if usize::from(out.len) + 1 + l + 1 > MAX_WIRE_NAME {
                    return Err(Error::BadLength);
                }
                out.push(&[b])?;
                out.push(label)?;
                pos += 1 + l;
            }
            0xc0 => {
                let target = usize::from(u16_at(msg, pos)? & 0x3fff);
                jumps += 1;
                if target >= pos || jumps > MAX_POINTERS {
                    return Err(Error::BadField);
                }
                after.get_or_insert(pos + 2);
                pos = target;
            }
            _ => return Err(Error::BadField),
        }
    }
}

/// Builds an A query with an EDNS0 OPT record into `buf` (at least
/// [`MIN_BUFFER`] bytes). Returns the length.
pub fn build_query(buf: &mut [u8], id: u16, name: &WireName) -> Result<usize, Error> {
    put_u16(buf, 0, id)?;
    put_u16(buf, 2, 0x0100)?; // RD
    put_u16(buf, 4, 1)?;
    put_u16(buf, 6, 0)?;
    put_u16(buf, 8, 0)?;
    put_u16(buf, 10, 1)?;
    let n = name.as_bytes();
    put(buf, 12, n)?;
    let mut at = 12 + n.len();
    put_u16(buf, at, 1)?; // A
    put_u16(buf, at + 2, 1)?; // IN
    at += 4;
    put_u8(buf, at, 0)?; // OPT: root name
    put_u16(buf, at + 1, 41)?;
    put_u16(buf, at + 3, EDNS_SIZE)?;
    put(buf, at + 5, &[0, 0, 0, 0, 0, 0])?; // extended rcode, version, flags, rdlen
    Ok(at + 11)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub addrs: [Ipv4Addr; MAX_ADDRS],
    pub count: u8,
    /// Seconds the answer may be used for, at most [`MAX_TTL_SECS`].
    pub ttl_secs: u32,
}

impl Answer {
    pub fn addresses(&self) -> &[Ipv4Addr] {
        self.addrs.get(..usize::from(self.count)).unwrap_or(&[])
    }
}

/// A response, structurally valid and not yet matched to a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response {
    pub id: u16,
    pub rcode: u8,
    pub truncated: bool,
    pub question: WireName,
    pub answer: Answer,
}

fn usable_addr(a: Ipv4Addr) -> bool {
    let [x, ..] = a.0;
    x != 0 && x != 127 && x < 224
}

/// Parses a response: header, the one question, and the answers that follow
/// from it. The other sections are not read.
pub fn parse_response(msg: &[u8]) -> Result<Response, Error> {
    let flags = u16_at(msg, 2)?;
    if flags & 0x8000 == 0 || (flags >> 11) & 0xf != 0 {
        return Err(Error::BadField);
    }
    if u16_at(msg, 4)? != 1 {
        return Err(Error::BadField);
    }
    let ancount = usize::from(u16_at(msg, 6)?);
    let (question, mut at) = decode_name(msg, 12)?;
    if u16_at(msg, at)? != 1 || u16_at(msg, at + 2)? != 1 {
        return Err(Error::BadField);
    }
    at += 4;
    let rcode = (flags & 0xf) as u8;
    let mut addrs = [Ipv4Addr::UNSPECIFIED; MAX_ADDRS];
    let mut count = 0u8;
    let mut ttl = MAX_TTL_SECS;
    let mut current = question;
    let mut hops = 0u8;
    for _ in 0..ancount.min(MAX_RECORDS) {
        let (owner, next) = decode_name(msg, at)?;
        let rtype = u16_at(msg, next)?;
        let class = u16_at(msg, next + 2)?;
        let mut rttl = u32::from_be_bytes(array_at(msg, next + 4)?);
        if rttl > 0x7fff_ffff {
            rttl = 0;
        }
        let rdlen = usize::from(u16_at(msg, next + 8)?);
        let rdata = next + 10;
        let body = slice(msg, rdata, rdata.checked_add(rdlen).ok_or(Error::Truncated)?)?;
        at = rdata + rdlen;
        if class != 1 || !owner.eq_ignore_case(current.as_bytes()) {
            continue;
        }
        match rtype {
            5 if hops < MAX_CNAME => {
                // The target is decoded against the whole message (pointers).
                let (target, _) = decode_name(msg, rdata)?;
                current = target;
                hops += 1;
                ttl = ttl.min(rttl);
            }
            1 if rdlen == 4 => {
                let a = Ipv4Addr(array_at(body, 0)?);
                if usable_addr(a)
                    && !addrs.iter().take(usize::from(count)).any(|x| *x == a)
                    && let Some(slot) = addrs.get_mut(usize::from(count))
                {
                    *slot = a;
                    count += 1;
                    ttl = ttl.min(rttl);
                }
            }
            _ => {}
        }
    }
    Ok(Response {
        id: u16_at(msg, 0)?,
        rcode,
        truncated: flags & 0x0200 != 0,
        question,
        answer: Answer { addrs, count, ttl_secs: ttl },
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    NxDomain,
    /// The name exists but has no usable A record.
    NoData,
    /// Any other response code.
    ServerFailure,
    /// The answer did not fit (TC); there is no TCP fallback.
    Truncated,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    BadName,
    /// All [`MAX_PENDING`] query slots are in use.
    Busy,
    /// The id and port are those of a query in flight: draw again.
    Collision,
    /// Port 0.
    BadPort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Started {
    /// Answered from the cache, now.
    Done(Result<Answer, Failure>),
    /// `poll` will send it.
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// Send `len` bytes of the buffer to the server, port 53, from `src_port`.
    Send { token: u32, src_port: u16, len: usize },
    Done { token: u32, result: Result<Answer, Failure> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    WrongSource,
    Malformed,
    /// No query has this id on this port.
    NoQuery,
    /// Same id and port, different question.
    WrongQuestion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    Ignored(Ignored),
    Done { token: u32, result: Result<Answer, Failure> },
}

#[derive(Clone, Copy)]
struct Pending {
    token: u32,
    name: WireName,
    id: u16,
    port: u16,
    sent: u8,
    next: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    name: [u8; CACHE_NAME_MAX],
    len: u8,
    result: Result<Answer, Failure>,
    expires: u64,
}

/// A resolver with `C` cache entries and `P` queries in flight. The defaults
/// are the stub's own; a service that keeps one per client uses
/// [`Resolver::sized`] to keep each small.
#[derive(Clone, Copy)]
pub struct Resolver<const C: usize = CACHE_ENTRIES, const P: usize = MAX_PENDING> {
    server: Ipv4Addr,
    pending: [Option<Pending>; P],
    cache: [Option<Entry>; C],
}

impl Resolver {
    pub const fn new(server: Ipv4Addr) -> Self {
        Resolver { server, pending: [None; MAX_PENDING], cache: [None; CACHE_ENTRIES] }
    }
}

impl<const C: usize, const P: usize> Resolver<C, P> {
    /// As [`Resolver::new`], with this many cache entries and queries.
    pub const fn sized(server: Ipv4Addr) -> Self {
        Resolver { server, pending: [None; P], cache: [None; C] }
    }

    /// Ends the query `token` without a result: it is not sent again and a
    /// response to it is ignored. Whether there was one.
    pub fn cancel(&mut self, token: u32) -> bool {
        let mut found = false;
        for slot in self.pending.iter_mut() {
            if slot.as_ref().is_some_and(|p| p.token == token) {
                *slot = None;
                found = true;
            }
        }
        found
    }

    pub fn server(&self) -> Ipv4Addr {
        self.server
    }

    /// Changes the server (a new lease): queries in flight are abandoned
    /// (their tokens are returned as timeouts by `poll`) and the cache is
    /// emptied, since it came from the old server.
    pub fn set_server(&mut self, server: Ipv4Addr) {
        self.server = server;
        self.cache = [None; C];
        for p in self.pending.iter_mut().flatten() {
            p.sent = TRIES;
            p.next = 0;
        }
    }

    pub fn clear_cache(&mut self) {
        self.cache = [None; C];
    }

    pub fn cached(&self) -> usize {
        self.cache.iter().flatten().count()
    }

    pub fn in_flight(&self) -> usize {
        self.pending.iter().flatten().count()
    }

    fn lookup(&self, now: u64, name: &WireName) -> Option<Result<Answer, Failure>> {
        self.cache.iter().flatten().find(|e| {
            now < e.expires && e.name.get(..usize::from(e.len)).is_some_and(|n| name.eq_ignore_case(n))
        }).map(|e| match e.result {
            Ok(mut a) => {
                a.ttl_secs = u32::try_from((e.expires - now).div_ceil(1000)).unwrap_or(MAX_TTL_SECS).min(MAX_TTL_SECS);
                Ok(a)
            }
            Err(f) => Err(f),
        })
    }

    fn insert(&mut self, now: u64, name: &WireName, result: Result<Answer, Failure>, ttl_secs: u32) {
        let n = name.as_bytes();
        if ttl_secs == 0 || n.len() > CACHE_NAME_MAX {
            return;
        }
        let mut key = [0u8; CACHE_NAME_MAX];
        if let Some(k) = key.get_mut(..n.len()) {
            k.copy_from_slice(n);
        }
        let entry = Entry { name: key, len: n.len() as u8, result, expires: now.saturating_add(u64::from(ttl_secs) * 1000) };
        // The same name, else a free or expired slot, else the one that
        // expires first.
        let same = self.cache.iter().position(|e| e.as_ref().is_some_and(|e| name.eq_ignore_case(e.name.get(..usize::from(e.len)).unwrap_or(&[]))));
        let free = || self.cache.iter().position(|e| e.as_ref().is_none_or(|e| now >= e.expires));
        let oldest = || {
            self.cache.iter().enumerate().min_by_key(|(_, e)| e.as_ref().map_or(0, |e| e.expires)).map(|(i, _)| i)
        };
        if let Some(i) = same.or_else(free).or_else(oldest)
            && let Some(slot) = self.cache.get_mut(i)
        {
            *slot = Some(entry);
        }
    }

    /// Starts a query for `name`. `id`, `src_port` and `case_bits` must come
    /// from the caller's unpredictable generator; `token` is returned with
    /// the result.
    pub fn resolve(&mut self, now: u64, token: u32, name: &[u8], id: u16, src_port: u16, case_bits: u64) -> Result<Started, StartError> {
        if src_port == 0 {
            return Err(StartError::BadPort);
        }
        let name = WireName::from_text(name, case_bits).map_err(|_| StartError::BadName)?;
        if let Some(r) = self.lookup(now, &name) {
            return Ok(Started::Done(r));
        }
        if self.pending.iter().flatten().any(|p| p.id == id && p.port == src_port) {
            return Err(StartError::Collision);
        }
        let slot = self.pending.iter_mut().find(|p| p.is_none()).ok_or(StartError::Busy)?;
        *slot = Some(Pending { token, name, id, port: src_port, sent: 0, next: now });
        Ok(Started::Pending)
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.pending.iter().flatten().map(|p| p.next).min()
    }

    /// Call when a deadline has passed, until `None`. `buf` needs
    /// [`MIN_BUFFER`] bytes.
    pub fn poll(&mut self, now: u64, buf: &mut [u8]) -> Option<Poll> {
        for slot in self.pending.iter_mut() {
            let Some(p) = slot else { continue };
            if now < p.next {
                continue;
            }
            if p.sent >= TRIES {
                let token = p.token;
                *slot = None;
                return Some(Poll::Done { token, result: Err(Failure::Timeout) });
            }
            let Ok(len) = build_query(buf, p.id, &p.name) else { continue };
            p.sent += 1;
            p.next = now.saturating_add(TIMEOUT_MS);
            return Some(Poll::Send { token: p.token, src_port: p.port, len });
        }
        None
    }

    /// A datagram from `src_ip:src_port` to our `dst_port`.
    pub fn receive(&mut self, now: u64, src_ip: Ipv4Addr, src_port: u16, dst_port: u16, payload: &[u8]) -> Received {
        if src_ip != self.server || src_port != PORT {
            return Received::Ignored(Ignored::WrongSource);
        }
        let Ok(r) = parse_response(payload) else { return Received::Ignored(Ignored::Malformed) };
        let Some(idx) = self.pending.iter().position(|p| p.as_ref().is_some_and(|p| p.id == r.id && p.port == dst_port)) else {
            return Received::Ignored(Ignored::NoQuery);
        };
        let Some(Some(p)) = self.pending.get(idx).copied() else { return Received::Ignored(Ignored::NoQuery) };
        // Byte for byte, case included: this is what the 0x20 bits are for.
        if p.name.as_bytes() != r.question.as_bytes() {
            return Received::Ignored(Ignored::WrongQuestion);
        }
        if let Some(slot) = self.pending.get_mut(idx) {
            *slot = None;
        }
        let result = if r.truncated {
            Err(Failure::Truncated)
        } else {
            match r.rcode {
                0 if r.answer.count > 0 => Ok(r.answer),
                0 => Err(Failure::NoData),
                3 => Err(Failure::NxDomain),
                _ => Err(Failure::ServerFailure),
            }
        };
        match result {
            Ok(a) => self.insert(now, &p.name, result, a.ttl_secs),
            Err(Failure::NxDomain | Failure::NoData) => self.insert(now, &p.name, result, NEGATIVE_TTL_SECS),
            Err(_) => {}
        }
        Received::Done { token: p.token, result }
    }
}
