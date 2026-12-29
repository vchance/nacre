//! The channel between the shell and the `tls` program (docs/design-tls.md 4, `tls_wire`).
//!
//! The shell makes a memory object of `POOL_PAGES` pages, maps it, and writes a [`Job`] into the first
//! page: the host name, the port and the request. It gives `tls` the object, an endpoint to call and
//! the rest of what it holds (a grant for one address, the generator, the clock), and starts it. `tls`
//! reads the job, makes the connection, and calls the endpoint:
//!
//! * [`Message::Data`]: the plaintext it has put at the start of the data pages (`len` bytes). The
//!   shell copies it out, and answers [`Answer::More`] or [`Answer::Stop`];
//! * [`Message::End`]: the connection is over, and why ([`Code`] and two numbers of detail). The shell
//!   answers `More` and `tls` ends.
//!
//! The shell trusts nothing in it: `tls` holds a parser of what a server sends, and what the server can
//! make it do is to send the shell what it likes (docs/design-tls.md 4). So every number that comes from
//! the other side is checked here, nothing is printed that a server chose, and the words of a refusal are
//! the shell's own ([`Refused`] and its `Display`).
#![no_std]
#![forbid(unsafe_code)]

use core::fmt;

/// The pages of the first stack the shell gives `tls`, for a fetch and for `run tls` alike; the program prints what it used.
pub const STACK_PAGES: u64 = 32;
/// Pages of the pool: the job, then the plaintext.
pub const POOL_PAGES: usize = 5;
/// The bytes of one page.
pub const PAGE: usize = 4096;
/// Where the plaintext of a [`Message::Data`] is, in the pool.
pub const DATA_AT: usize = PAGE;
/// The most plaintext one message carries.
pub const DATA_MOST: usize = (POOL_PAGES - 1) * PAGE;
/// The longest host name (the network service's).
pub const NAME_MOST: usize = 253;
/// The longest request the job carries: a path of 2 048 bytes and a host name of 253 fit (`nacre_net::http::MAX_REQUEST`,
/// which the shell checks against this). The job is one page of the pool.
pub const REQUEST_MOST: usize = 2560;

/// The slots `tls` is started with. Slot 0 is the console `run tls` lends and the program does not use
/// in a fetch; `abi::BUDGET_SLOT` is its budget.
pub mod slot {
    /// The endpoint it calls (`SEND`).
    pub const WIRE: u64 = 1;
    /// The pool (`READ | WRITE`, to map).
    pub const POOL: u64 = 2;
    /// The grant for one address and port, and the badge its requests are named by in `BADGE`.
    pub const GRANT: u64 = 3;
    /// The generator (`READ`).
    pub const ENTROPY: u64 = 4;
    /// The wall clock (`READ`).
    pub const CLOCK: u64 = 5;
}

/// The labels of the calls.
pub mod label {
    pub const DATA: u32 = 0x7501;
    pub const END: u32 = 0x7502;
    pub const NOTE: u32 = 0x7503;
}

/// What the shell says back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Answer {
    More = 0,
    /// Stop: the sink said no (a file that cannot be written, Ctrl-C).
    Stop = 1,
}

/// The job: what the shell hands over in the first page of the pool.
pub struct Job<'a> {
    pub name: &'a str,
    pub port: u16,
    /// The badge of the grant, which the service names its requests by.
    pub badge: u64,
    pub request: &'a [u8],
}

const MAGIC: u32 = 0x544c_5331; // "TLS1"
const NAME_AT: usize = 32;
const REQUEST_AT: usize = NAME_AT + NAME_MOST + 3;
const _: () = assert!(REQUEST_AT + REQUEST_MOST <= PAGE);

impl Job<'_> {
    /// Writes the job into `page` (a page of the pool). `false` if it does not fit.
    pub fn write(&self, page: &mut [u8]) -> bool {
        let fits = self.name.len() <= NAME_MOST && self.request.len() <= REQUEST_MOST && !self.name.is_empty();
        if !fits || page.len() < REQUEST_AT + REQUEST_MOST {
            return false;
        }
        page.fill(0);
        page[..4].copy_from_slice(&MAGIC.to_le_bytes());
        page[4..6].copy_from_slice(&self.port.to_le_bytes());
        page[6..8].copy_from_slice(&(self.name.len() as u16).to_le_bytes());
        page[8..10].copy_from_slice(&(self.request.len() as u16).to_le_bytes());
        page[16..24].copy_from_slice(&self.badge.to_le_bytes());
        page[NAME_AT..NAME_AT + self.name.len()].copy_from_slice(self.name.as_bytes());
        page[REQUEST_AT..REQUEST_AT + self.request.len()].copy_from_slice(self.request);
        true
    }
}

/// A job as read: it owns copies, so what is in shared memory is read once.
pub struct JobRead {
    pub name: [u8; NAME_MOST],
    pub name_len: usize,
    pub port: u16,
    pub badge: u64,
    pub request: [u8; REQUEST_MOST],
    pub request_len: usize,
}

impl JobRead {
    /// Reads and checks the first page of the pool.
    pub fn read(page: &[u8]) -> Option<JobRead> {
        if page.len() < REQUEST_AT + REQUEST_MOST || u32::from_le_bytes(page.get(..4)?.try_into().ok()?) != MAGIC {
            return None;
        }
        let port = u16::from_le_bytes(page.get(4..6)?.try_into().ok()?);
        let name_len = usize::from(u16::from_le_bytes(page.get(6..8)?.try_into().ok()?));
        let request_len = usize::from(u16::from_le_bytes(page.get(8..10)?.try_into().ok()?));
        let badge = u64::from_le_bytes(page.get(16..24)?.try_into().ok()?);
        if name_len == 0 || name_len > NAME_MOST || request_len > REQUEST_MOST || port == 0 {
            return None;
        }
        let mut job = JobRead { name: [0; NAME_MOST], name_len, port, badge, request: [0; REQUEST_MOST], request_len };
        job.name[..name_len].copy_from_slice(page.get(NAME_AT..NAME_AT + name_len)?);
        job.request[..request_len].copy_from_slice(page.get(REQUEST_AT..REQUEST_AT + request_len)?);
        // A host name is what the shell checked it to be; a name with anything else in it is refused here too.
        if !job.name.get(..name_len)?.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) {
            return None;
        }
        Some(job)
    }

    pub fn name(&self) -> &str {
        core::str::from_utf8(self.name.get(..self.name_len).unwrap_or(&[])).unwrap_or("")
    }

    pub fn request(&self) -> &[u8] {
        self.request.get(..self.request_len).unwrap_or(&[])
    }
}

/// A call from `tls`: the label and four words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    /// `len` bytes of plaintext are at `DATA_AT`.
    Data { len: usize },
    /// The connection is over: how.
    End(Refused),
    /// It ended well.
    Done { bytes: u64 },
    /// Before any data: the list of authorities in the image was published `published` (seconds since 1970, at 00:00 UTC) and is more than a
    /// year older than the clock (docs/design-tls.md 5). The shell says so, once; the fetch goes on.
    Stale { published: u64 },
}

/// The latest a list of authorities is said to be published: the year 2514. A larger number is not a date.
pub const PUBLISHED_LATEST: u64 = 1 << 34;

impl Message {
    pub fn pack(&self) -> (u32, [u64; 4]) {
        match *self {
            Message::Data { len } => (label::DATA, [len as u64, 0, 0, 0]),
            Message::Done { bytes } => (label::END, [Code::Ok as u64, bytes, 0, 0]),
            Message::End(r) => (label::END, [r.code as u64, r.a, r.b, r.c]),
            Message::Stale { published } => (label::NOTE, [published, 0, 0, 0]),
        }
    }

    /// What a call is, or `None` for anything the protocol does not have.
    pub fn unpack(label: u32, words: [u64; 4]) -> Option<Message> {
        match label {
            label::DATA => {
                let len = usize::try_from(words[0]).ok().filter(|&len| (1..=DATA_MOST).contains(&len))?;
                Some(Message::Data { len })
            }
            label::END => match Code::of(words[0])? {
                Code::Ok => Some(Message::Done { bytes: words[1] }),
                code => Some(Message::End(Refused { code, a: words[1], b: words[2], c: words[3] })),
            },
            label::NOTE if words[0] < PUBLISHED_LATEST && words[1..].iter().all(|&w| w == 0) => Some(Message::Stale { published: words[0] }),
            _ => None,
        }
    }
}

/// Why a connection ended without the file: a number from this list and up to three numbers of detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Code {
    /// Not a refusal: the answer came whole.
    Ok = 0,
    NoRandom = 1,
    NoClock = 2,
    ClockTooEarly = 3,
    Expired = 4,
    NotYetValid = 5,
    WrongName = 6,
    UnknownAuthority = 7,
    BadSignature = 8,
    BadCertificate = 9,
    NoTls13 = 10,
    PeerAlert = 11,
    ProtocolError = 12,
    Truncated = 13,
    TooLarge = 14,
    Timeout = 15,
    Interrupted = 16,
    /// The server closed before it answered.
    Closed = 17,
    /// The transport failed.
    Connection = 18,
    /// The job was wrong, or `tls` could not be what it must be (no job, no pool, no grant).
    Usage = 19,
}

impl Code {
    pub fn of(number: u64) -> Option<Code> {
        use Code::*;
        [Ok, NoRandom, NoClock, ClockTooEarly, Expired, NotYetValid, WrongName, UnknownAuthority, BadSignature, BadCertificate, NoTls13, PeerAlert, ProtocolError, Truncated, TooLarge, Timeout, Interrupted, Closed, Connection, Usage]
            .into_iter()
            .find(|c| *c as u64 == number)
    }
}

/// What the clock said, when the refusal is about a date: seconds since 1970 and where from
/// (`abi::time::source`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: Code,
    /// `Expired`, `NotYetValid`, `ClockTooEarly`: the clock's seconds. `PeerAlert`: the alert's number
    /// ([`alert_number`]). `Timeout`: which ([`Timing`]). `TooLarge`: which ([`Largest`]). `BadCertificate`: which ([`Fault`]).
    pub a: u64,
    /// The clock's source of the same, as `abi::time::source`.
    pub b: u64,
    /// `ClockTooEarly`: the date of the list of authorities, seconds since 1970.
    pub c: u64,
}

impl Refused {
    pub const fn of(code: Code) -> Refused {
        Refused { code, a: 0, b: 0, c: 0 }
    }
}

/// Which time limit.
pub mod timing {
    pub const HANDSHAKE: u64 = 0;
    pub const SILENCE: u64 = 1;
    pub const TOTAL: u64 = 2;
}

/// Which size limit.
pub mod largest {
    pub const CONTENT: u64 = 0;
    pub const HANDSHAKE: u64 = 1;
    pub const RECORD: u64 = 2;
    pub const MESSAGE: u64 = 3;
    pub const CHAIN: u64 = 4;
}

/// What is wrong with a certificate that has no code of its own.
pub mod fault {
    pub const OTHER: u64 = 0;
    pub const CHAIN: u64 = 1;
    pub const USAGE: u64 = 2;
    pub const ENCODING: u64 = 3;
    pub const ALGORITHM: u64 = 4;
}

/// The alerts a server may send that are told apart, by the name `rustls` gives them; any other is 255.
pub const ALERTS: [&str; 24] = [
    "CloseNotify", "UnexpectedMessage", "BadRecordMac", "RecordOverflow", "DecompressionFailure", "HandshakeFailure",
    "NoCertificate", "BadCertificate", "UnsupportedCertificate", "CertificateRevoked", "CertificateExpired",
    "CertificateUnknown", "IllegalParameter", "UnknownCA", "AccessDenied", "DecodeError", "DecryptError",
    "ProtocolVersion", "InsufficientSecurity", "InternalError", "InappropriateFallback", "UserCanceled",
    "MissingExtension", "UnrecognizedName",
];

/// The number of an alert by its name, 255 for any other.
pub fn alert_number(name: &str) -> u64 {
    ALERTS.iter().position(|a| *a == name).map_or(255, |n| n as u64)
}

/// The name of the clock's source, in words (`abi::time::source`).
pub fn source_name(source: u64) -> &'static str {
    match source {
        1 => "the firmware's clock",
        2 => "the PC's clock (CMOS)",
        3 => "the PL031 clock",
        4 => "a clock that was set",
        _ => "an unknown clock",
    }
}

/// The number of the source named by [`source_name`], 0 for any other text.
pub fn source_number(name: &str) -> u64 {
    (1..=4).find(|n| source_name(*n) == name).unwrap_or(0)
}

/// `YYYY-MM-DD HH:MM` for seconds since 1970.
pub struct Date(pub u64);

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = (self.0 / 86_400) as i64;
        let secs = self.0 % 86_400;
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        write!(f, "{y:04}-{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
    }
}

/// What the clock said, as a clause.
struct Clock(u64, u64);

impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the clock says {}, from {}, not confirmed as UTC", Date(self.0), source_name(self.1))
    }
}

/// The words of a refusal. Nothing in them is the server's.
impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Code::Ok => f.write_str("no refusal"),
            Code::NoRandom => f.write_str("no good random source on this machine"),
            Code::NoClock => f.write_str("this machine has no clock that is set, so certificates cannot be checked"),
            Code::ClockTooEarly => write!(
                f,
                "the clock is earlier than this system's list of authorities (from {}): set it ({})",
                Date(self.c),
                Clock(self.a, self.b)
            ),
            Code::Expired => write!(f, "the certificate has expired ({})", Clock(self.a, self.b)),
            Code::NotYetValid => write!(f, "the certificate is not valid yet ({})", Clock(self.a, self.b)),
            Code::WrongName => f.write_str("the certificate is for another name"),
            Code::UnknownAuthority => f.write_str("no known authority signed the certificate"),
            Code::BadSignature => f.write_str("a signature in the handshake is wrong"),
            Code::BadCertificate => f.write_str(match self.a {
                fault::CHAIN => "the certificate chain is not acceptable",
                fault::USAGE => "the certificate may not be used for a server",
                fault::ENCODING => "a certificate could not be read",
                fault::ALGORITHM => "the certificate is signed in a way this system does not accept",
                _ => "the certificate is not acceptable",
            }),
            Code::NoTls13 => f.write_str("this server does not speak TLS 1.3"),
            Code::PeerAlert => match ALERTS.get(self.a as usize) {
                Some(name) => write!(f, "the server refused with the alert {name}"),
                None => f.write_str("the server refused with an alert"),
            },
            Code::ProtocolError => f.write_str("the server broke the protocol"),
            Code::Truncated => f.write_str("the connection ended with no close_notify: the answer may be cut"),
            Code::TooLarge => f.write_str(match self.a {
                largest::CONTENT => "the answer is larger than the limit",
                largest::HANDSHAKE => "the server sent too much before the handshake was done",
                largest::RECORD => "the server sent a record that is too large",
                largest::CHAIN => "the server sent more than 10 certificates",
                _ => "the server sent a handshake message that is too large",
            }),
            Code::Timeout => f.write_str(match self.a {
                timing::HANDSHAKE => "the handshake took too long",
                timing::SILENCE => "the server was silent too long",
                _ => "the transfer took too long",
            }),
            Code::Interrupted => f.write_str("interrupted"),
            Code::Closed => f.write_str("the server closed the connection before it answered"),
            Code::Connection => match self.a {
                1 => f.write_str("the server refused the connection"),
                2 => f.write_str("no answer from the server"),
                3 => write!(f, "the network service did not allow the connection (status {})", self.b),
                4 | 5 => write!(f, "the network service failed (step {})", self.c),
                _ => write!(f, "the connection failed (step {})", self.c),
            },
            Code::Usage => f.write_str("the TLS helper could not start the connection"),
        }
    }
}
