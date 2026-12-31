//! The `tls` program (docs/design-tls.md 4): one TLS 1.3 connection for the shell's `fetch https://`.
//!
//! What it holds, and nothing more: a grant for one address and one port with one socket, the generator
//! and the clock (read only), its own budget, and the channel to the shell (an endpoint to call and a
//! pool of pages the shell made). It holds no file, no console (but the one `run tls` lends, for the
//! self-test), no image, no device. It stores nothing. The shell hands it the host name, the port and the
//! request; it gives back plaintext and, at the end, a refusal by number.
//!
//! With no job (`run tls`) it runs the known answers of the provider and says how many cases passed: the
//! same check the image carries into every boot, on both architectures.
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

use alloc::sync::Arc;

use nacre_tls::{Clock, Config, Io, IoError, Limits, Phase, Refusal, Size};
use nacre_tlswire::{Answer, Code, DATA_AT, DATA_MOST, JobRead, Message, Refused, fault, largest, slot, timing};
use nacre_rt::mapping::Spot;
use nacre_net::proto::Status;
use nacre_rt::net::{Error as NetError, Grant, Session};
use nacre_rt::{NEVER, call, clock, println};

/// What the shell passes when it starts a fetch (`run tls` passes 0).
const FETCH: usize = 1;
/// The pages of the session's pool with the network service.
const SESSION_PAGES: usize = 16;
/// How long the service may take to open a session, and to connect.
const OPEN_MS: u64 = 10_000;
const CONNECT_MS: u64 = 15_000;
/// Where the shell's pool is mapped.
const POOL: Spot = nacre_rt::spot!(0xf000_0000, nacre_tlswire::POOL_PAGES * 4096);
/// The pages of the first stack the shell gives (it measures what is used; `docs/design-tls.md` T2).
const STACK_PAGES: u64 = nacre_tlswire::STACK_PAGES;

/// The test image says so, and holds its marker: `kernel/build.rs` looks for the marker in every kernel and
/// refuses a normal one that has it (the same device as `check_what_writes`).
#[cfg(feature = "test-image")]
const TEST_ROOT: &[u8] = include_bytes!("../test-root.der");
#[cfg(feature = "test-image")]
static MARKER: &str = "NACRE-TLS-TEST-IMAGE: the only authority this image trusts is the test one";

nacre_rt::program!(main);

/// The wall clock, through the capability the shell gave.
struct Wall;

impl Clock for Wall {
    fn unix_time(&self) -> Option<u64> {
        nacre_rt::time::now(slot::CLOCK).ok().map(|t| t.seconds())
    }
    fn source(&self) -> &str {
        match nacre_rt::time::now(slot::CLOCK) {
            Ok(t) => nacre_tlswire::source_name(t.source),
            Err(_) => "no clock",
        }
    }
}

/// Random bytes fit for keys, or none: never weak ones (the weak call of `nacre-rt` is not used in this program).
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
            // A peer that closes is the end of the stream; a reset is not.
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

/// What the shell is told of a refusal: a number from a fixed list and up to three numbers of detail.
fn refused(r: &Refusal) -> Refused {
    let reading = |r: &nacre_tls::clock::Reading| (r.unix, nacre_tlswire::source_number(&r.source));
    match r {
        Refusal::NoRandom => Refused::of(Code::NoRandom),
        Refusal::NoClock => Refused::of(Code::NoClock),
        Refusal::ClockTooEarly { reading: at, floor } => {
            let (a, b) = reading(at);
            Refused { code: Code::ClockTooEarly, a, b, c: *floor }
        }
        Refusal::Expired(at) => {
            let (a, b) = reading(at);
            Refused { code: Code::Expired, a, b, c: 0 }
        }
        Refusal::NotYetValid(at) => {
            let (a, b) = reading(at);
            Refused { code: Code::NotYetValid, a, b, c: 0 }
        }
        Refusal::WrongName => Refused::of(Code::WrongName),
        Refusal::UnknownIssuer => Refused::of(Code::UnknownAuthority),
        Refusal::BadSignature => Refused::of(Code::BadSignature),
        Refusal::BadChain => Refused { a: fault::CHAIN, ..Refused::of(Code::BadCertificate) },
        Refusal::WrongUsage => Refused { a: fault::USAGE, ..Refused::of(Code::BadCertificate) },
        Refusal::BadEncoding => Refused { a: fault::ENCODING, ..Refused::of(Code::BadCertificate) },
        Refusal::UnsupportedSignature => Refused { a: fault::ALGORITHM, ..Refused::of(Code::BadCertificate) },
        Refusal::BadCertificate => Refused::of(Code::BadCertificate),
        Refusal::NoTls13 => Refused::of(Code::NoTls13),
        Refusal::Alert(name) => Refused { a: nacre_tlswire::alert_number(name), ..Refused::of(Code::PeerAlert) },
        Refusal::Protocol(_) => Refused::of(Code::ProtocolError),
        Refusal::Truncated => Refused::of(Code::Truncated),
        Refusal::Closed => Refused::of(Code::Closed),
        Refusal::Io => Refused::of(Code::Connection),
        Refusal::Timeout(Phase::Handshake) => Refused { a: timing::HANDSHAKE, ..Refused::of(Code::Timeout) },
        Refusal::Timeout(Phase::Silence) => Refused { a: timing::SILENCE, ..Refused::of(Code::Timeout) },
        Refusal::Timeout(Phase::Total) => Refused { a: timing::TOTAL, ..Refused::of(Code::Timeout) },
        Refusal::TooLarge(Size::Content) => Refused { a: largest::CONTENT, ..Refused::of(Code::TooLarge) },
        Refusal::TooLarge(Size::Handshake) => Refused { a: largest::HANDSHAKE, ..Refused::of(Code::TooLarge) },
        Refusal::TooLarge(Size::Record) => Refused { a: largest::RECORD, ..Refused::of(Code::TooLarge) },
        Refusal::TooLarge(Size::Message) => Refused { a: largest::MESSAGE, ..Refused::of(Code::TooLarge) },
        Refusal::TooLarge(Size::Chain) => Refused { a: largest::CHAIN, ..Refused::of(Code::TooLarge) },
        Refusal::Usage(_) => Refused::of(Code::Usage),
        Refusal::Stopped => Refused::of(Code::Interrupted),
        // `Refusal` may grow; what this does not know is a refusal all the same.
        #[allow(unreachable_patterns)]
        _ => Refused::of(Code::ProtocolError),
    }
}

/// The configuration: the roots of this image (the published list, or in a test image the test authority
/// alone), the generator and the clock.
fn config() -> Result<Config, Refusal> {
    #[cfg(feature = "test-image")]
    {
        println!("tls: TEST IMAGE: {}", core::hint::black_box(MARKER));
        Config::with_test_roots(&[core::hint::black_box(TEST_ROOT)], fill, Arc::new(Wall))
    }
    #[cfg(not(feature = "test-image"))]
    {
        Config::new(fill, Arc::new(Wall))
    }
}

fn say(wire: u64, message: Message) -> Result<nacre_rt::Message, nacre_rt::Error> {
    let (l, words) = message.pack();
    call(wire, &nacre_rt::Message::new(l, words), 0, NEVER)
}

/// Sends the end of the connection, and says how many bytes of stack were used.
fn end(message: Message) {
    // What this program used, for the measuring of docs/design-tls.md (before the end is told: the shell then takes the budget back).
    #[cfg(feature = "test-image")]
    println!("tls: stack used {} of {} bytes, heap mapped {} bytes", nacre_rt::stack::used(STACK_PAGES), STACK_PAGES * 4096, nacre_rt::heap::mapped());
    let _ = say(slot::WIRE, message);
}

fn fetch() {
    // The pool: the job, then the room for plaintext.
    if nacre_rt::map(slot::POOL, POOL.at(nacre_tlswire::POOL_PAGES * 4096)).is_err() {
        end(Message::End(Refused::of(Code::Usage)));
        return;
    }
    let page = POOL.here() as *mut u8;
    // SAFETY: the pool was just mapped at `POOL` for `POOL_PAGES` pages, readable and writable; the shell
    // wrote the job before it started this program and writes nothing more until the end. The page is read
    // once, copied into `job`, and the copy is what is checked and used.
    let job = JobRead::read(unsafe { core::slice::from_raw_parts(page, 4096) });
    let Some(job) = job else {
        end(Message::End(Refused::of(Code::Usage)));
        return;
    };
    match connect_and_get(&job, page) {
        Ok(bytes) => end(Message::Done { bytes }),
        Err(r) => end(Message::End(r)),
    }
}

fn connect_and_get(job: &JobRead, page: *mut u8) -> Result<u64, Refused> {
    #[cfg(feature = "test-image")]
    let started = clock();
    let config = config().map_err(|r| refused(&r))?;
    let grant = Grant::new(slot::GRANT);
    let mut session = grant.open_within(SESSION_PAGES, OPEN_MS).map_err(|e| connection(&e, 10))?;
    let address = job_address(&grant).map_err(|r| refused(&r))?;
    let (socket, _) = session.connect_within(job.badge, address, CONNECT_MS).map_err(|e| match e {
        NetError::TimedOut => Refused { a: timing::HANDSHAKE, ..Refused::of(Code::Timeout) },
        other => connection(&other, 0),
    })?;
    let mut io = Wire { session: &mut session, socket };
    // A list of authorities more than a year old is said once to the shell, which prints it; the fetch goes on (design 5).
    if let Some(published) = Wall.unix_time().and_then(nacre_tls::stale_roots) {
        match say(slot::WIRE, Message::Stale { published }) {
            Ok(answer) if answer.label == Answer::More as u32 => {}
            _ => return Err(Refused::of(Code::Interrupted)),
        }
    }
    // The hook of the crash boot (the test image only): a request for `/crash.test` makes this program fault once a megabyte of the answer is with the shell, which must say so, remove what it had begun and carry on.
    #[cfg(feature = "test-image")]
    let crash = job.request().windows(11).any(|w| w == b"/crash.test");
    // It faults after about a megabyte, so that the shell has put parts of the answer on the disk that it must take away.
    #[cfg(feature = "test-image")]
    let mut delivered = 0usize;
    // When the first of the answer was with the shell, for the speed measurement of docs/design-tls.md 3.4 (the test image only).
    #[cfg(feature = "test-image")]
    let mut first = 0u64;
    let mut sink = |bytes: &[u8]| -> bool {
        for chunk in bytes.chunks(DATA_MOST) {
            // SAFETY: the pool is mapped (see `fetch`); the data pages start at `DATA_AT` and hold
            // `DATA_MOST` bytes, and the shell does not read them until the call below.
            let room = unsafe { core::slice::from_raw_parts_mut(page.add(DATA_AT), DATA_MOST) };
            if let (Some(to), Some(from)) = (room.get_mut(..chunk.len()), chunk.get(..)) {
                to.copy_from_slice(from);
            }
            let sent = say(slot::WIRE, Message::Data { len: chunk.len() });
            match sent {
                Ok(answer) if answer.label == Answer::More as u32 => {}
                _ => return false,
            }
            #[cfg(feature = "test-image")]
            {
                delivered += chunk.len();
                if first == 0 {
                    first = clock();
                }
            }
            #[cfg(feature = "test-image")]
            if crash && delivered >= 1_000_000 {
                println!("tls: crashing on purpose (test image)");
                // SAFETY: none; it is to fault.
                unsafe { core::ptr::null_mut::<u8>().write_volatile(1) };
            }
        }
        true
    };
    let outcome = nacre_tls::get(&config, job.name(), &mut io, job.request(), &LIMITS, &mut sink);
    let _ = io.session.close_socket(socket);
    #[cfg(feature = "test-image")]
    if let Ok(o) = &outcome {
        let ms = |from: u64, to: u64| to.saturating_sub(from) / 1_000_000;
        println!("tls: fetched {} bytes in {} ms (the first of it after {} ms)", o.bytes, ms(started, clock()), ms(started, first));
    }
    outcome.map(|o| o.bytes).map_err(|r| refused(&r))
}

/// What went wrong with the network service, as numbers of a `Code::Connection` refusal: `a` says which words the shell prints (1 the server
/// refused, 2 nobody answered, 3 the service did not allow it, 4 or 5 the service failed, 6 anything else), `b` is the service's status for 3,
/// and `c` is where it happened (10: opening the session; 0: connecting).
fn connection(error: &NetError, c: u64) -> Refused {
    let (a, b) = match error {
        NetError::Refused(Status::Refused) => (1, 0),
        NetError::Refused(Status::Timeout | Status::Unreachable) => (2, 0),
        NetError::Refused(status) => (3, *status as u64),
        NetError::Call(_) => (4, 0),
        NetError::Ring => (5, 0),
        _ => (6, 0),
    };
    Refused { a, b, c, ..Refused::of(Code::Connection) }
}

/// The address the grant is for: the one it names, which the service holds (`INFO`), as far as the job's
/// badge goes. The shell derived it for one address and port; asking the grant says which.
fn job_address(grant: &Grant) -> Result<(nacre_net::Ipv4Addr, u16), Refusal> {
    let info = grant.info().map_err(|_| Refusal::Io)?;
    Ok((info.spec.remote.addr, info.spec.remote_ports.lo))
}

/// The library's limits, with the content limit the shell's: the shell counts 16 MiB of content (what the file gets, for `http://` and
/// `https://` alike), and the library counts everything it hands over, the head of the answer included, so it is given the head's room.
const LIMITS: Limits = Limits { content_bytes: 16 * 1024 * 1024 + nacre_net::http::MAX_HEAD as u64, ..Limits::DEFAULT };

fn self_test() {
    match nacre_tls::known_answers::run_embedded() {
        Ok(r) => println!("tls: known answers: {} cases, {} accepted, {} refused, {} skipped: all as published", r.cases, r.accepted, r.refused, r.skipped),
        Err(e) => println!("tls: WRONG, a known answer failed: {e:?}"),
    }
    // The speed of the record layer by itself (the test image only: a measurement, not a part of the program).
    #[cfg(feature = "test-image")]
    for (name, ns) in nacre_tls::known_answers::cipher_speed(&clock, 4 << 20) {
        println!("tls: cipher speed: {name} 4 MiB in {} ms", ns / 1_000_000);
    }
    // Other words than the helper's line, which the matrix counts as the figures of a fetch.
    println!("tls: self-test used {} of {} bytes of stack, heap mapped {} bytes", nacre_rt::stack::used(STACK_PAGES), STACK_PAGES * 4096, nacre_rt::heap::mapped());
}

fn main(argument: usize) {
    // `run tls` is a program of the shell like any other: what it says goes to the console it was lent. The
    // fetching helper is lent none, except in the test image (the shell's feature `tls-test-console`),
    // where the slot holds the console and the measurements are said; elsewhere a write finds nothing and is dropped.
    if argument != FETCH || cfg!(feature = "test-image") {
        nacre_rt::set_sink(nacre_rt::lent_console_write);
    }
    if argument != FETCH {
        self_test();
        return;
    }
    fetch();
}

const _: () = assert!(nacre_rt::mapping::apart(&[&[POOL], nacre_rt::net::SPOTS]));
