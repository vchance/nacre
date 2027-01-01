//! One NTPv4 question and its answer, protected by NTS (RFC 8915 section 5).
//! Times here are nanoseconds since 1970 UTC.

use alloc::vec::Vec;

use crate::{Key, open, seal};

pub const PORT: u16 = 123;
const HEADER: usize = 48;
const UNIQUE: u16 = 0x0104;
const COOKIE: u16 = 0x0204;
const AUTHENTICATOR: u16 = 0x0404;
/// Bytes of the random identifier of a question, and of its nonce.
pub const ID: usize = 32;
pub const NONCE: usize = 16;
/// The most of an answer that is read.
pub const ANSWER_MOST: usize = 2048;

/// Seconds from 1900, which NTP counts from, to 1970.
const ERA: u64 = 2_208_988_800;
const NS: u64 = 1_000_000_000;

/// What must be new and random for every question. The transmit time is
/// random too: our clock is not told to anybody.
pub struct Question {
    pub id: [u8; ID],
    pub nonce: [u8; NONCE],
    pub transmit: [u8; 8],
}

fn field(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    let padded = body.len().next_multiple_of(4);
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&((4 + padded) as u16).to_be_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + padded - body.len(), 0);
}

/// The question's packet, spending `cookie`.
pub fn question(question: &Question, cookie: &[u8], key: &Key) -> Option<Vec<u8>> {
    let mut out = alloc::vec![0; HEADER];
    // No leap, version 4, mode 3 (client).
    out[0] = 0x23;
    out[40..48].copy_from_slice(&question.transmit);
    field(&mut out, UNIQUE, &question.id);
    field(&mut out, COOKIE, cookie);
    let sealed = seal(key, &[&out, &question.nonce], &[])?;
    let mut body = Vec::new();
    body.extend_from_slice(&(NONCE as u16).to_be_bytes());
    body.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
    body.extend_from_slice(&question.nonce);
    body.extend_from_slice(&sealed);
    field(&mut out, AUTHENTICATOR, &body);
    Some(out)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    /// When the server got the question and when it sent the answer.
    pub received: u64,
    pub sent: u64,
    /// The server's own distance from true time: half its root delay and its
    /// root dispersion, in nanoseconds.
    pub root: u64,
    /// New cookies, which came encrypted.
    pub cookies: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not an answer to this question, or not one at all.
    Other,
    /// Not authentic.
    Forged,
    /// The server does not take the cookie (`NTSN`). It is not authenticated,
    /// so it is no reason to give up: if no authentic answer comes in the
    /// time, establish keys again.
    Cookie,
    /// Authentic `DENY` or `RSTR`: ask this server no more.
    Stop,
    /// Authentic `RATE`: ask less often.
    Slower,
    /// The server has no good time, or what it says cannot be.
    Unsynchronised,
}

impl Refused {
    /// Whether the packet says nothing: anybody on the path can make one (the
    /// identifier and the transmit time travel in the clear), so the caller
    /// goes on waiting for the answer until the time for it is up.
    pub fn wait_on(self) -> bool {
        matches!(self, Refused::Other | Refused::Forged | Refused::Cookie)
    }
}

/// A field at `at`: its kind, its body and where the next begins.
fn field_at(packet: &[u8], at: usize) -> Option<(u16, &[u8], usize)> {
    let head: [u8; 4] = packet.get(at..at + 4)?.try_into().ok()?;
    let length = usize::from(u16::from_be_bytes([head[2], head[3]]));
    if length < 4 || length % 4 != 0 {
        return None;
    }
    Some((u16::from_be_bytes([head[0], head[1]]), packet.get(at + 4..at + length)?, at + length))
}

/// An NTP timestamp as nanoseconds since 1970. The era is the one that puts
/// it between 1968 and 2104.
fn time(bytes: &[u8]) -> u64 {
    let whole = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let part = u64::from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]));
    let seconds = if whole < 1 << 31 { whole + (1 << 32) } else { whole };
    seconds.saturating_sub(ERA) * NS + ((part * NS) >> 32)
}

/// A short NTP interval (16.16 seconds) in nanoseconds.
fn short(bytes: &[u8]) -> u64 {
    (u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])) * NS) >> 16
}

/// Reads the answer to `asked`.
pub fn reply(packet: &[u8], asked: &Question, key: &Key) -> Result<Reply, Refused> {
    // Version 4, mode 4 (server), answering our transmit time.
    if packet.len() < HEADER || packet.len() > ANSWER_MOST || packet[0] & 0x3f != 0x24 || packet[24..32] != asked.transmit {
        return Err(Refused::Other);
    }
    let kiss = (packet[1] == 0).then(|| &packet[12..16]);
    let mut at = HEADER;
    let mut same = false;
    let mut cookies = Vec::new();
    let mut authentic = false;
    while let Some((kind, body, next)) = field_at(packet, at) {
        if kind == UNIQUE {
            same = body == asked.id;
        } else if kind == AUTHENTICATOR {
            let lengths: [u8; 4] = body.get(..4).and_then(|b| b.try_into().ok()).ok_or(Refused::Forged)?;
            let nonce_length = usize::from(u16::from_be_bytes([lengths[0], lengths[1]]));
            let sealed_length = usize::from(u16::from_be_bytes([lengths[2], lengths[3]]));
            let start = 4 + nonce_length.next_multiple_of(4);
            let nonce = body.get(4..4 + nonce_length).ok_or(Refused::Forged)?;
            let sealed = body.get(start..start + sealed_length).ok_or(Refused::Forged)?;
            let inside = open(key, &[&packet[..at], nonce], sealed).ok_or(Refused::Forged)?;
            let mut within = 0;
            while let Some((kind, body, next)) = field_at(&inside, within) {
                if kind == COOKIE && !body.is_empty() && body.len() <= crate::ke::COOKIE_MOST && cookies.len() < crate::ke::COOKIES_MOST {
                    cookies.push(body.to_vec());
                }
                within = next;
            }
            authentic = true;
            // What follows the authenticator is not authenticated: not read.
            break;
        }
        at = next;
    }
    if !same {
        return Err(Refused::Other);
    }
    if !authentic {
        return Err(if kiss == Some(b"NTSN") { Refused::Cookie } else { Refused::Forged });
    }
    match kiss {
        Some(b"DENY" | b"RSTR") => return Err(Refused::Stop),
        Some(b"RATE") => return Err(Refused::Slower),
        // Any other code: no time in this answer (RFC 5905 section 7.4).
        Some(_) => return Err(Refused::Unsynchronised),
        None => {}
    }
    // Leap indicator 3 is an unsynchronised server, as is a stratum past 15.
    if packet[0] >> 6 == 3 || packet[1] > 15 {
        return Err(Refused::Unsynchronised);
    }
    let (received, sent) = (time(&packet[32..40]), time(&packet[40..48]));
    // A zero timestamp is "none", not a day in 2036.
    if sent < received || packet[32..40] == [0; 8] || packet[40..48] == [0; 8] {
        return Err(Refused::Unsynchronised);
    }
    let root = short(&packet[4..8]) / 2 + short(&packet[8..12]);
    Ok(Reply { received, sent, root, cookies })
}
