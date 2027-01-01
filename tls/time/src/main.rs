//! The `time` program (docs/design-time.md 4 and 5): one round of network time, for the shell.
//!
//! What it holds, and nothing more: a grant to resolve names and connect to port 4460 with one socket, a grant for UDP to port 123
//! with one socket, the generator and the clock (read only), its own budget, and the shell's endpoint. It holds no file, no console,
//! no image, no device, and **no right to set the clock**: it asks the shell for the names, does NTS key establishment with each
//! of the two operators (TLS 1.3, ALPN `ntske/1`, RFC 8915), asks each for the time with an authenticated NTP packet, and tells the
//! shell what it found: a word for each operator (`Status`) and, where two operators agree within their certificates' validity, a
//! `Report`. The shell's `Guard` (`nacre-timerule`) decides whether the clock moves. It stores nothing: the cookies and keys of a round
//! end with it, and a round asks once an hour or so.
#![no_std]
#![no_main]
#![allow(unexpected_cfgs)]
#[cfg(all(
    target_os = "none",
    not(all(
        poly1305_backend = "soft",
        aes_backend = "soft",
        polyval_backend = "soft",
        chacha20_backend = "soft",
        sha2_backend = "soft",
        curve25519_dalek_backend = "serial"
    ))
))]
compile_error!(
    "the portable-backend cfgs of tls/.cargo/config.toml are not all set (a RUSTFLAGS in the environment replaces them): \
     the build would have vector code in it"
);

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use nacre_net::Ipv4Addr;
use nacre_nts::policy::{self, Disagreement, Estimate};
use nacre_nts::{Keys, Secret, cert, ke, ntp};
use nacre_rt::net::{Error as NetError, Grant, Session};
use nacre_rt::{Message, call, clock};
use nacre_timerule::Report;
use nacre_timerule::wire::{self, Status, Why, job, slot};
use nacre_tls::{Clock, Config, Io, IoError, Limits, Refusal};

const NS: u64 = 1_000_000_000;
/// The pages of a session's pool with the network service.
const SESSION_PAGES: usize = 16;
/// How long the service may take to open a session, and to connect.
const OPEN_MS: u64 = 10_000;
const CONNECT_MS: u64 = 10_000;
/// How long a packet is waited for, and how many are sent (each with a cookie of its own).
const PACKET_MS: u64 = 3_000;
const TRIES: usize = 2;
/// A round trip longer than this is not used.
const ROUND_MOST_MS: u64 = 2_000;
/// How long the shell may take to answer a word.
const SHELL_NS: u64 = 10 * NS;

/// The test image trusts the test authority and nothing else, and says so; `kernel/build.rs` refuses it in any other kernel by the marker.
#[cfg(feature = "test-image")]
const TEST_ROOT: &[u8] = include_bytes!("../../program/test-root.der");
#[cfg(feature = "test-image")]
static MARKER: &str = "NACRE-TIME-TEST-IMAGE: the only authority this image trusts is the test one";

nacre_rt::program!(main);

/// The wall clock, through the capability the shell gave: read only.
struct Wall;

impl Clock for Wall {
    fn unix_time(&self) -> Option<u64> {
        nacre_rt::time::now(slot::CLOCK).ok().map(|t| t.seconds())
    }
    fn source(&self) -> &str {
        match nacre_rt::time::now(slot::CLOCK) {
            Ok(t) => nacre_tlswire_name(t.source),
            Err(_) => "no clock",
        }
    }
}

/// Where a time came from, for the words of a refusal that the shell never prints (they are for the log of a test image).
fn nacre_tlswire_name(source: u64) -> &'static str {
    match source {
        1 => "the firmware's clock",
        2 | 3 => "the battery clock",
        4 => "set by hand",
        5 => "the network",
        _ => "the system clock",
    }
}

/// Random bytes fit for keys, or none.
fn fill(buf: &mut [u8]) -> bool {
    nacre_rt::entropy::fill(slot::ENTROPY, buf).is_ok()
}

/// One TCP connection through the network service.
struct Wire<'a> {
    session: &'a mut Session,
    socket: u16,
}

impl Io for Wire<'_> {
    fn now_ms(&mut self) -> u64 {
        clock() / 1_000_000
    }
    fn read(&mut self, buf: &mut [u8], wait_ms: u64) -> Result<usize, IoError> {
        match self.session.read(self.socket, buf, wait_ms) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(IoError::Timeout),
            Err(NetError::TimedOut) => Err(IoError::Timeout),
            Err(_) => Err(IoError::Failed),
        }
    }
    fn write_all(&mut self, buf: &[u8], wait_ms: u64) -> Result<(), IoError> {
        match self.session.send(self.socket, buf, wait_ms) {
            Ok(()) => Ok(()),
            Err(NetError::TimedOut) => Err(IoError::Timeout),
            Err(_) => Err(IoError::Failed),
        }
    }
}

/// What a round says to the shell: a call, answered at once. `false` where the shell said no, or nobody answered.
fn tell(label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
    let answer = call(slot::WIRE, &Message::new(label, words), 0, clock().saturating_add(SHELL_NS)).ok()?;
    (answer.label == wire::answer::OK).then_some(answer.words)
}

fn say(status: Status) -> bool {
    tell(job::STATUS, status.pack()).is_some()
}

/// A name from the shell, of `length` bytes: whole, or none.
fn name_of(which: u64, length: usize) -> Option<String> {
    let mut bytes = [0u8; wire::NAME_MOST];
    for index in 0..length.div_ceil(wire::CHUNK) {
        let [a, b, c, _] = tell(job::NAME, [which, index as u64, 0, 0])?;
        if !wire::put_chunk(&mut bytes, index, [a, b, c]) {
            return None;
        }
    }
    let text = core::str::from_utf8(bytes.get(..length)?).ok()?;
    // The shell checked it; a name with anything else in it is not followed.
    let host = text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    (host && !text.is_empty()).then(|| String::from(text))
}

/// What an operator gave: its estimate at a moment of our clock, and the round trip in milliseconds.
type Gave = (Estimate, u64);

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    fill(&mut bytes).then_some(bytes)
}

/// A name that is not there, no address, no answer, a refused connection: nobody is there to ask.
fn net_failed(_: &NetError) -> Why {
    Why::Unreachable
}

/// How a refusal of the TLS client reads for the owner: the certificate, a server that does not do this, or nobody there.
fn why(refusal: &Refusal) -> Why {
    match refusal {
        Refusal::NoClock
        | Refusal::ClockTooEarly { .. }
        | Refusal::Expired(_)
        | Refusal::NotYetValid(_)
        | Refusal::WrongName
        | Refusal::UnknownIssuer
        | Refusal::BadSignature
        | Refusal::BadChain
        | Refusal::WrongUsage
        | Refusal::BadEncoding
        | Refusal::UnsupportedSignature
        | Refusal::BadCertificate => Why::Certificate,
        // A server that does not select `ntske/1`, does not do TLS 1.3, or says so with an alert.
        Refusal::Protocol(_) | Refusal::NoTls13 | Refusal::Alert(_) => Why::NoNts,
        Refusal::Io | Refusal::Timeout(_) | Refusal::Closed | Refusal::Truncated => Why::Unreachable,
        #[allow(unreachable_patterns)]
        _ => Why::Protocol,
    }
}

fn config() -> Result<Config, Refusal> {
    #[cfg(feature = "test-image")]
    {
        // Kept in the image, which `kernel/build.rs` reads for it; the program prints nothing: it has no console.
        core::hint::black_box(MARKER);
        Config::with_test_roots(&[core::hint::black_box(TEST_ROOT)], fill, Arc::new(Wall))
    }
    #[cfg(not(feature = "test-image"))]
    {
        Config::new(fill, Arc::new(Wall))
    }
}

/// Key establishment with one operator: the keys, the cookies, the address, and when its certificate holds.
struct Established {
    keys: Keys,
    cookies: Vec<Vec<u8>>,
    address: Ipv4Addr,
    valid: (u64, u64),
}

fn establish(who: u8, name: &str, base: &Config, keys_grant: &Grant) -> Result<Established, Status> {
    let fail = |why| Status::Refused { who, why };
    let info = keys_grant.info().map_err(|_| fail(Why::Unreachable))?;
    let mut session = keys_grant.open_within(SESSION_PAGES, OPEN_MS).map_err(|e| fail(net_failed(&e)))?;
    let resolved = session.resolve(info.badge, name).map_err(|e| fail(net_failed(&e)))?;
    let address = *resolved.addresses().first().ok_or(fail(Why::Unreachable))?;
    let (socket, _) = session.connect_within(info.badge, (address, ke::PORT), CONNECT_MS).map_err(|e| fail(net_failed(&e)))?;
    let secret = Arc::new(Secret::new());
    let config = base.for_key_establishment(secret.clone());
    let mut got = Vec::new();
    let outcome = {
        let mut io = Wire { session: &mut session, socket };
        // The answer is judged by what it says, never by the connection having ended well: the sink stops the reading
        // when the record that ends it has come, and whatever follows a server that hangs up is no concern.
        let mut sink = |bytes: &[u8]| {
            got.extend_from_slice(bytes);
            ke::answer(&got) == Err(ke::Refused::Short)
        };
        nacre_tls::get(&config, name, &mut io, &ke::request(), &Limits::DEFAULT, &mut sink)
    };
    let _ = session.close_socket(socket);
    let answer = match ke::answer(&got) {
        Ok(answer) => answer,
        Err(ke::Refused::Short) | Err(ke::Refused::Malformed) => {
            return Err(fail(match outcome {
                Err(refusal) => why(&refusal),
                Ok(_) => Why::Protocol,
            }));
        }
        Err(ke::Refused::Protocol | ke::Refused::Aead | ke::Refused::NoCookie | ke::Refused::Error(_) | ke::Refused::Warning(_)) => {
            return Err(fail(Why::NoNts));
        }
    };
    // The certificate as verified, which the key establishment of this connection has: a connection that ended rudely after a whole answer
    // has none here, and gives no time.
    let certificate = match outcome {
        Ok(outcome) => outcome.certificate.ok_or(fail(Why::Protocol))?,
        Err(refusal) => return Err(fail(why(&refusal))),
    };
    let valid = cert::validity(&certificate).ok_or(fail(Why::Protocol))?;
    if let Some(server) = &answer.server
        && !server.eq_ignore_ascii_case(name.as_bytes())
    {
        return Err(fail(Why::OtherServer));
    }
    if answer.port.is_some_and(|port| port != ntp::PORT) {
        return Err(fail(Why::OtherPort));
    }
    let keys = secret.take_keys().ok_or(fail(Why::Protocol))?;
    Ok(Established { keys, cookies: answer.cookies, address, valid })
}

/// One authenticated question to the operator, its answer as an estimate.
fn ask(who: u8, established: &mut Established, time_grant: &Grant) -> Result<Gave, Status> {
    let fail = |why| Status::Refused { who, why };
    let info = time_grant.info().map_err(|_| fail(Why::Unreachable))?;
    let mut session = time_grant.open_within(SESSION_PAGES, OPEN_MS).map_err(|e| fail(net_failed(&e)))?;
    // A port that is not the same every time (RFC 9109).
    let port = 49_152 + (u16::from_le_bytes(random::<2>().ok_or(fail(Why::Protocol))?) % 16_000);
    let socket = session.udp(info.badge, port, Some((established.address, ntp::PORT))).map_err(|e| fail(net_failed(&e)))?;
    let mut buffer = [0u8; ntp::ANSWER_MOST];
    let mut result = Err(fail(Why::Unreachable));
    'tries: for _ in 0..TRIES {
        let Some(cookie) = established.cookies.pop() else { break };
        let (Some(id), Some(nonce), Some(transmit)) = (random::<{ ntp::ID }>(), random::<{ ntp::NONCE }>(), random::<8>()) else {
            return Err(fail(Why::Protocol));
        };
        let question = ntp::Question { id, nonce, transmit };
        let Some(packet) = ntp::question(&question, &cookie, &established.keys.to_server) else { return Err(fail(Why::Protocol)) };
        let sent = clock();
        if session.send_to(socket, None, &packet).is_err() {
            continue;
        }
        let until = sent.saturating_add(PACKET_MS * 1_000_000);
        loop {
            let now = clock();
            if now >= until {
                continue 'tries;
            }
            let wait = (until - now) / 1_000_000 + 1;
            let Ok(Some(datagram)) = session.recv(socket, &mut buffer, wait) else { continue 'tries };
            if datagram.from != (established.address, ntp::PORT) || datagram.truncated {
                continue;
            }
            let arrived = clock();
            match ntp::reply(&buffer[..datagram.length.min(buffer.len())], &question, &established.keys.to_client) {
                Ok(reply) => {
                    let round = arrived - sent;
                    if round / 1_000_000 > ROUND_MOST_MS {
                        result = Err(Status::Slow { who, millis: round / 1_000_000 });
                        break 'tries;
                    }
                    result = match policy::estimate(reply.received, reply.sent, reply.root, round) {
                        Some((time, bound)) => Ok((Estimate { at: arrived, time, bound, valid: established.valid }, round / 1_000_000)),
                        None => Err(fail(Why::Protocol)),
                    };
                    break 'tries;
                }
                Err(ntp::Refused::Stop) => {
                    result = Err(Status::Stopped(who));
                    break 'tries;
                }
                Err(ntp::Refused::Slower) => {
                    result = Err(Status::Rate(who));
                    break 'tries;
                }
                Err(ntp::Refused::Unsynchronised) => {
                    result = Err(fail(Why::Protocol));
                    break 'tries;
                }
                // Says nothing: anybody on the path can make one. Wait on for the answer.
                Err(other) if other.wait_on() => continue,
                Err(_) => continue,
            }
        }
    }
    let _ = session.close_socket(socket);
    result
}

fn operator(who: u8, name: &str, base: &Config, keys_grant: &Grant, time_grant: &Grant) -> Result<Gave, Status> {
    let mut established = establish(who, name, base, keys_grant)?;
    ask(who, &mut established, time_grant)
}

/// The estimate as of `now`.
fn as_of(estimate: &Estimate, now: u64) -> u64 {
    estimate.time.saturating_add(now.saturating_sub(estimate.at))
}

fn round() -> Option<()> {
    let [lengths, stopped, ..] = tell(job::INFO, [0; 4])?;
    let (lengths, stopped) = wire::unpack_info([lengths, stopped, 0, 0])?;
    let names = [name_of(0, lengths[0])?, name_of(1, lengths[1])?];
    let config = match config() {
        Ok(config) => config,
        Err(_) => {
            say(Status::Refused { who: 0, why: Why::Protocol });
            return tell(job::DONE, [0; 4]).map(drop);
        }
    };
    let (keys_grant, time_grant) = (Grant::new(slot::KEY_GRANT), Grant::new(slot::TIME_GRANT));
    let mut results: [Option<Result<Gave, Status>>; 2] = [None, None];
    for who in 0u8..2 {
        results[usize::from(who)] = Some(if stopped & (1 << who) != 0 {
            Err(Status::Stopped(who))
        } else {
            operator(who, &names[usize::from(who)], &config, &keys_grant, &time_grant)
        });
    }
    let now = clock();
    // What asks the shell to ask less, or to stop, comes first: it is kept whatever else is said.
    for result in results.iter().flatten() {
        if let Err(status @ (Status::Stopped(_) | Status::Rate(_))) = result {
            say(*status);
        }
    }
    let [Some(first), Some(second)] = results else { return None };
    let first_ok = first.is_ok();
    match (first, second) {
        (Ok((a, _)), Ok((b, _))) => match policy::agree(&a, &b) {
            Ok(best) => {
                let seconds = as_of(&best, now) / NS;
                say(Status::Agreed { bound: best.bound, seconds });
                let report = Report::new(best.time.saturating_sub(best.at), best.bound)?;
                tell(job::REPORT, report.pack())?;
            }
            Err(Disagreement::Apart) => {
                say(Status::Disagree { a: as_of(&a, now) / NS, b: as_of(&b, now) / NS });
            }
            Err(Disagreement::Uncertain) => {
                let (who, bound) = if a.bound >= b.bound { (0, a.bound) } else { (1, b.bound) };
                say(Status::Slow { who, millis: bound / 1_000_000 });
            }
            Err(Disagreement::Stale) => {
                say(Status::Refused { who: 1, why: Why::Unreachable });
            }
            Err(Disagreement::OutsideCertificate) => {
                let outside = |e: &Estimate| e.time < e.valid.0 || e.time > e.valid.1;
                say(Status::Refused { who: if outside(&a) { 0 } else { 1 }, why: Why::Certificate });
            }
        },
        (Ok((e, _)), Err(other)) | (Err(other), Ok((e, _))) => {
            let who = if first_ok { 0 } else { 1 };
            // Where the other one simply did not answer, that is what is said; where it refused, its word is.
            let unreachable = matches!(other, Status::Refused { why: Why::Unreachable, .. });
            say(if unreachable { Status::OnlyOne(who) } else { other });
            // One operator alone may only make a clock that the network set surer; the shell's rule decides, and ignores this otherwise.
            if e.time >= e.valid.0 && e.time <= e.valid.1 && !matches!(other, Status::Stopped(_)) {
                let report = Report::alone(e.time.saturating_sub(e.at), e.bound)?;
                tell(job::REPORT, report.pack())?;
            }
        }
        (Err(a), Err(b)) => {
            // The first word of an operator that refused says more than one that did not answer.
            let more = |s: &Status| !matches!(s, Status::Refused { why: Why::Unreachable, .. });
            say(if more(&a) { a } else { b });
        }
    }
    tell(job::DONE, [0; 4]).map(drop)
}

fn main(argument: usize) {
    // A program of the shell like any other started by hand has no round to do.
    if argument != 1 {
        return;
    }
    if round().is_none() {
        // What the shell said cannot be, or it is gone: there is nobody to tell.
    }
}
