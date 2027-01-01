//! NTS key establishment (RFC 8915 section 4): the records of one exchange,
//! inside the TLS connection. Everything read here is the server's.

use alloc::vec::Vec;

use crate::AEAD_AES_SIV_CMAC_256;

/// The ALPN name of the protocol, and its port.
pub const ALPN: &[u8] = b"ntske/1";
pub const PORT: u16 = 4460;

const CRITICAL: u16 = 0x8000;
const END: u16 = 0;
const NEXT_PROTOCOL: u16 = 1;
const ERROR: u16 = 2;
const WARNING: u16 = 3;
const AEAD: u16 = 4;
const NEW_COOKIE: u16 = 5;
const SERVER: u16 = 6;
const PORT_RECORD: u16 = 7;
const NTPV4: u16 = 0;

/// The most of an answer that is read.
pub const ANSWER_MOST: usize = 16 * 1024;
/// The most cookies kept, and the longest one taken.
pub const COOKIES_MOST: usize = 8;
pub const COOKIE_MOST: usize = 256;
/// The longest server name taken (a DNS name).
const NAME_MOST: usize = 253;

fn record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// What the client sends: NTPv4, `AEAD_AES_SIV_CMAC_256`, end.
pub fn request() -> Vec<u8> {
    let mut out = Vec::new();
    record(&mut out, CRITICAL | NEXT_PROTOCOL, &NTPV4.to_be_bytes());
    record(&mut out, CRITICAL | AEAD, &AEAD_AES_SIV_CMAC_256.to_be_bytes());
    record(&mut out, CRITICAL | END, &[]);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub cookies: Vec<Vec<u8>>,
    /// The NTP server and port, where the answer names other than the
    /// server asked and 123. The caller refuses what its grant does not
    /// cover.
    pub server: Option<Vec<u8>>,
    pub port: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not all of it has come.
    Short,
    /// The server said so, with its code.
    Error(u16),
    Warning(u16),
    /// Not NTPv4, or not the one AEAD that was offered.
    Protocol,
    Aead,
    NoCookie,
    /// A record that cannot be, or a critical one not known.
    Malformed,
}

fn number(body: &[u8]) -> Result<u16, Refused> {
    Ok(u16::from_be_bytes(body.try_into().map_err(|_| Refused::Malformed)?))
}

/// Reads an answer, up to its end record. `Short` while the end has not come.
pub fn answer(bytes: &[u8]) -> Result<Answer, Refused> {
    if bytes.len() > ANSWER_MOST {
        return Err(Refused::Malformed);
    }
    let mut answer = Answer { cookies: Vec::new(), server: None, port: None };
    let (mut protocol, mut aead) = (false, false);
    let mut rest = bytes;
    loop {
        let (&[a, b, c, d], after) = rest.split_first_chunk().ok_or(Refused::Short)?;
        let kind = u16::from_be_bytes([a, b]);
        let length = usize::from(u16::from_be_bytes([c, d]));
        let (body, after) = after.split_at_checked(length).ok_or(Refused::Short)?;
        rest = after;
        match kind & !CRITICAL {
            END => break,
            NEXT_PROTOCOL if !protocol && number(body) == Ok(NTPV4) => protocol = true,
            NEXT_PROTOCOL => return Err(Refused::Protocol),
            AEAD if !aead && number(body) == Ok(AEAD_AES_SIV_CMAC_256) => aead = true,
            AEAD => return Err(Refused::Aead),
            ERROR => return Err(Refused::Error(number(body)?)),
            WARNING => return Err(Refused::Warning(number(body)?)),
            NEW_COOKIE => {
                // A cookie goes into a packet as a field: four bytes at a time.
                if body.is_empty() || body.len() > COOKIE_MOST || body.len() % 4 != 0 {
                    return Err(Refused::Malformed);
                }
                if answer.cookies.len() < COOKIES_MOST {
                    answer.cookies.push(body.to_vec());
                }
            }
            SERVER => {
                let printable = body.iter().all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':'));
                if body.is_empty() || body.len() > NAME_MOST || !printable || answer.server.is_some() {
                    return Err(Refused::Malformed);
                }
                answer.server = Some(body.to_vec());
            }
            PORT_RECORD => {
                let port = number(body)?;
                if port == 0 || answer.port.is_some() {
                    return Err(Refused::Malformed);
                }
                answer.port = Some(port);
            }
            _ if kind & CRITICAL != 0 => return Err(Refused::Malformed),
            _ => {}
        }
    }
    match (protocol, aead, answer.cookies.is_empty()) {
        (false, _, _) => Err(Refused::Protocol),
        (_, false, _) => Err(Refused::Aead),
        (_, _, true) => Err(Refused::NoCookie),
        _ => Ok(answer),
    }
}
