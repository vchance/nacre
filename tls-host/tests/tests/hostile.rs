//! A hostile or broken peer: bounds on memory, size, count and time, and nothing that panics.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use nacre_tls::{Clock, Config, Io, IoError, Limits, Phase, Refusal, Size};
use nacre_tls_host_tests::pki::{Alg, HOST, Node, chain};
use nacre_tls_host_tests::server::Setup;
use nacre_tls_host_tests::{Fixed, TcpIo, config_with, fetch, os_fill, unix};

fn now() -> Option<u64> {
    Some(unix(2027, 6, 1, 12))
}

fn small(f: impl FnOnce(&mut Limits)) -> Limits {
    let mut l = Limits::DEFAULT;
    f(&mut l);
    l
}

/// A good server in `mode`, and a configuration that trusts it.
struct Rig {
    server: nacre_tls_host_tests::server::Server,
    config: Config,
}

fn rig(mode: &str, alg: Alg, body: usize) -> Rig {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], alg, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode(mode).body(body).start();
    Rig { server, config: config_with(&[&root.der], now()) }
}

/// A server that is not TLS: `script` gets the connection.
fn raw(script: impl FnOnce(TcpStream) + Send + 'static) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((s, _)) = l.accept() {
            script(s);
        }
    });
    port
}

fn raw_config() -> Config {
    let root = Node::root("root", Alg::P256);
    config_with(&[&root.der], now())
}

// ---- time ----

#[test]
fn a_server_that_says_nothing_ends_the_handshake_in_time() {
    let port = raw(|mut s| {
        let mut b = [0u8; 4096];
        let _ = s.read(&mut b);
        std::thread::sleep(Duration::from_secs(10));
    });
    let got = fetch(&raw_config(), HOST, port, &small(|l| l.handshake_ms = 300));
    assert_eq!(got.result, Err(Refusal::Timeout(Phase::Handshake)));
    assert!(got.millis < 3000, "{} ms", got.millis);
}

#[test]
fn a_server_that_goes_quiet_after_the_handshake_ends_in_the_silence_limit() {
    let r = rig("hang-after", Alg::P256, 1000);
    let got = fetch(&r.config, HOST, r.server.port, &small(|l| l.silence_ms = 300));
    assert_eq!(got.result, Err(Refusal::Timeout(Phase::Silence)));
    assert!(got.millis < 3000, "{} ms", got.millis);
}

#[test]
fn a_server_that_trickles_ends_at_the_total_limit() {
    let r = rig("trickle", Alg::P256, 0);
    let got = fetch(&r.config, HOST, r.server.port, &small(|l| l.total_ms = 600));
    assert_eq!(got.result, Err(Refusal::Timeout(Phase::Total)));
    assert!(got.millis < 3000, "{} ms", got.millis);
    assert!(!got.body.is_empty(), "the trickle did arrive until the limit");
}

// ---- size ----

#[test]
fn an_answer_that_never_ends_ends_at_the_content_limit() {
    let r = rig("endless", Alg::P256, 0);
    let got = fetch(&r.config, HOST, r.server.port, &small(|l| l.content_bytes = 1 << 20));
    assert_eq!(got.result, Err(Refusal::TooLarge(Size::Content)));
    // The sink was given no more than the limit and a record.
    assert!(got.body.len() <= (1 << 20) + 16_384, "{}", got.body.len());
}

#[test]
fn a_handshake_that_is_too_big_is_refused() {
    // An RSA certificate and its chain are more than 1 KiB; the limit is 1 KiB.
    let r = rig("normal", Alg::Rsa, 1000);
    let got = fetch(&r.config, HOST, r.server.port, &small(|l| l.handshake_bytes = 1024));
    assert_eq!(got.result, Err(Refusal::TooLarge(Size::Handshake)));
    assert!(got.written > 0);
    assert!(got.body.is_empty());
}

/// S1 of the review of T3: a chain of one-byte entries after the leaf. Nothing is allocated for them: the filter in the decrypter refuses the
/// message at the eleventh certificate, with a refusal of its own, and a chain of the most is not refused for its number.
#[test]
fn a_chain_of_thousands_of_tiny_certificates_is_refused_by_number() {
    for (extra, refused) in [(10_500usize, true), (50, true), (9, false)] {
        let root = Node::root("root", Alg::P256);
        let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
        let mut certs = chain(&[&leaf]);
        certs.extend(std::iter::repeat_n(vec![0x30u8], extra));
        let server = Setup::new(&certs, &leaf.key_der()).mode("normal").body(1000).start();
        let config = config_with(&[&root.der], now());
        let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
        if refused {
            assert_eq!(got.result, Err(Refusal::TooLarge(Size::Chain)), "{extra} extra entries");
            assert!(got.body.is_empty());
        } else {
            // Not refused for the number (webpki may still say what it thinks of entries that are not certificates, and does not look at them).
            assert_ne!(got.result, Err(Refusal::TooLarge(Size::Chain)), "{extra} extra entries");
        }
    }
}

#[test]
fn a_record_that_claims_more_than_the_protocol_allows_is_refused() {
    let port = raw(|mut s| {
        let mut b = [0u8; 4096];
        let _ = s.read(&mut b);
        let mut rec = vec![0x16, 3, 3, 0xff, 0xff];
        rec.extend(std::iter::repeat_n(0u8, 70_000));
        let _ = s.write_all(&rec);
        std::thread::sleep(Duration::from_millis(500));
    });
    let got = fetch(&raw_config(), HOST, port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::TooLarge(Size::Record)));
}

#[test]
fn a_request_that_is_too_big_is_not_sent() {
    let r = rig("normal", Alg::P256, 1000);
    let got = fetch(&r.config, HOST, r.server.port, &small(|l| l.request_bytes = 10));
    assert_eq!(got.result, Err(Refusal::Usage("the request is too large")));
    assert_eq!(got.written, 0);
}

#[test]
fn a_host_name_that_is_not_one_is_not_connected_to() {
    let r = rig("normal", Alg::P256, 1000);
    let got = fetch(&r.config, "not a host name", r.server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::Usage("not a host name")));
    assert_eq!(got.written, 0);
}

// ---- nonsense ----

#[test]
fn garbage_instead_of_a_server_hello_is_an_error() {
    let port = raw(|mut s| {
        let mut b = [0u8; 4096];
        let _ = s.read(&mut b);
        let junk: Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let _ = s.write_all(&junk);
        std::thread::sleep(Duration::from_millis(500));
    });
    let got = fetch(&raw_config(), HOST, port, &Limits::DEFAULT);
    assert!(matches!(got.result, Err(Refusal::Protocol(_) | Refusal::TooLarge(_) | Refusal::Alert(_))), "{:?}", got.result);
    assert!(got.millis < 3000);
}

#[test]
fn a_flood_of_warning_alerts_ends() {
    let port = raw(|mut s| {
        let mut b = [0u8; 4096];
        let _ = s.read(&mut b);
        let alert = [0x15, 3, 3, 0, 2, 1, 90];
        for _ in 0..100_000 {
            if s.write_all(&alert).is_err() {
                break;
            }
        }
    });
    let got = fetch(&raw_config(), HOST, port, &small(|l| l.handshake_ms = 3000));
    assert_eq!(got.result, Err(Refusal::Protocol("peer misbehaved: TooManyWarningAlertsReceived".into())));
    assert!(got.millis < 5000, "{} ms", got.millis);
}

#[test]
fn a_close_notify_before_the_handshake_is_an_error_not_an_answer() {
    let port = raw(|mut s| {
        let mut b = [0u8; 4096];
        let _ = s.read(&mut b);
        let _ = s.write_all(&[0x15, 3, 3, 0, 2, 1, 0]);
        std::thread::sleep(Duration::from_millis(500));
    });
    let got = fetch(&raw_config(), HOST, port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::Closed));
    assert!(got.body.is_empty());
}

// ---- a peer that behaves, in awkward ways ----

/// A transport that gives one byte at a time.
struct OneByte(TcpIo);
impl Io for OneByte {
    fn now_ms(&mut self) -> u64 {
        self.0.now_ms()
    }
    fn read(&mut self, buf: &mut [u8], wait_ms: u64) -> Result<usize, IoError> {
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n], wait_ms)
    }
    fn write_all(&mut self, buf: &[u8], wait_ms: u64) -> Result<(), IoError> {
        self.0.write_all(buf, wait_ms)
    }
}

fn expect_body(body: &[u8], n: usize) {
    let at = body.windows(4).position(|w| w == b"\r\n\r\n").expect("a head") + 4;
    assert_eq!(body.len() - at, n);
    assert!(body[at..].iter().enumerate().all(|(i, b)| *b == b'a' + (i % 26) as u8), "the body is the one that was sent");
}

#[test]
fn an_answer_that_comes_a_byte_at_a_time_is_the_same_answer() {
    let r = rig("normal", Alg::P256, 2500);
    let mut io = OneByte(TcpIo::connect(r.server.port));
    let mut body = Vec::new();
    let out = nacre_tls::get(&r.config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &Limits::DEFAULT, &mut |b| {
        body.extend_from_slice(b);
        true
    });
    assert!(out.is_ok(), "{out:?}");
    expect_body(&body, 2500);
}

#[test]
fn records_of_one_byte_are_the_same_answer() {
    let r = rig("drip", Alg::P256, 3000);
    let got = fetch(&r.config, HOST, r.server.port, &Limits::DEFAULT);
    assert!(got.result.is_ok(), "{:?}", got.result);
    expect_body(&got.body, 3000);
}

#[test]
fn new_keys_in_the_middle_of_the_answer_are_the_same_answer() {
    let r = rig("keyupdate", Alg::P256, 5000);
    let got = fetch(&r.config, HOST, r.server.port, &Limits::DEFAULT);
    assert!(got.result.is_ok(), "{:?}", got.result);
    expect_body(&got.body, 5000);
}

#[test]
fn a_large_answer_in_many_records_arrives_whole() {
    let r = rig("normal", Alg::P256, 3_000_000);
    let got = fetch(&r.config, HOST, r.server.port, &Limits::DEFAULT);
    assert!(got.result.is_ok(), "{:?}", got.result);
    expect_body(&got.body, 3_000_000);
}

#[test]
fn the_sink_can_stop_the_answer() {
    let r = rig("endless", Alg::P256, 0);
    let mut io = TcpIo::connect(r.server.port);
    let mut seen = 0usize;
    let out = nacre_tls::get(&r.config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &Limits::DEFAULT, &mut |b| {
        seen += b.len();
        seen < 50_000
    });
    assert_eq!(out, Err(Refusal::Stopped));
    assert!((50_000..70_000).contains(&seen));
}

// ---- nothing panics ----

/// A transport that plays back a script and then says the connection is closed.
struct Script {
    data: Vec<u8>,
    at: usize,
    clock: u64,
    chunk: usize,
}
impl Io for Script {
    fn now_ms(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn read(&mut self, buf: &mut [u8], _: u64) -> Result<usize, IoError> {
        let n = buf.len().min(self.chunk).min(self.data.len() - self.at);
        buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
    fn write_all(&mut self, _: &[u8], _: u64) -> Result<(), IoError> {
        Ok(())
    }
}

#[test]
fn nothing_the_server_sends_makes_the_client_panic() {
    let config = raw_config();
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut refused = 0;
    for round in 0..3000 {
        // Records with believable headers and random bodies, and sometimes pure noise.
        let mut data = Vec::new();
        if round % 4 == 0 {
            for _ in 0..(next() % 3000) {
                data.push(next() as u8);
            }
        } else {
            for _ in 0..(1 + next() % 6) {
                let typ = [0x14u8, 0x15, 0x16, 0x17][(next() % 4) as usize];
                let len = (next() % 400) as usize;
                data.extend_from_slice(&[typ, 3, 3, (len >> 8) as u8, len as u8]);
                for _ in 0..len {
                    data.push(next() as u8);
                }
            }
        }
        let mut io = Script { data, at: 0, clock: 0, chunk: 1 + (next() % 700) as usize };
        let mut sink_bytes = 0usize;
        let r = nacre_tls::get(&config, HOST, &mut io, b"GET / HTTP/1.1\r\n\r\n", &Limits::DEFAULT, &mut |b| {
            sink_bytes += b.len();
            true
        });
        // Nothing but the server's own noise can have come out of this: no answer.
        assert!(r.is_err(), "round {round}: noise was taken for an answer");
        assert_eq!(sink_bytes, 0);
        refused += 1;
    }
    assert_eq!(refused, 3000);
}

#[test]
fn a_clock_and_a_random_source_that_fail_are_refused_not_panicked_on() {
    struct Never;
    impl Clock for Never {
        fn unix_time(&self) -> Option<u64> {
            None
        }
        fn source(&self) -> &str {
            "nothing"
        }
    }
    let root = Node::root("root", Alg::P256);
    let config = Config::with_test_roots(&[&root.der], os_fill, Arc::new(Never)).unwrap();
    let mut io = Script { data: vec![], at: 0, clock: 0, chunk: 1 };
    let r = nacre_tls::get(&config, HOST, &mut io, b"x", &Limits::DEFAULT, &mut |_| true);
    assert_eq!(r, Err(Refusal::NoClock));
    let _ = Fixed(None);
}

// ---- what the client asks for, and says about itself ----

fn body_of(r: &nacre_tls_host_tests::Run) -> String {
    let at = r.body.windows(4).position(|w| w == b"\r\n\r\n").expect("a head") + 4;
    String::from_utf8_lossy(&r.body[at..]).into_owned()
}

#[test]
fn the_client_asks_for_http_1_1_and_nothing_else() {
    let r = rig("echo-alpn", Alg::P256, 0);
    let got = fetch(&r.config, HOST, r.server.port, &Limits::DEFAULT);
    assert!(got.result.is_ok(), "{:?}", got.result);
    assert_eq!(body_of(&got), "http/1.1");
}

#[test]
fn the_client_does_not_resume_a_session() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let (der, key) = (chain(&[&leaf]), leaf.key_der());
    let mut setup = Setup::new(&der, &key).mode("echo-kind");
    setup.accept = 3;
    let server = setup.start();
    let config = config_with(&[&root.der], now());
    // The same configuration, three times: a client that kept tickets would resume the second and third.
    for _ in 0..3 {
        let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
        assert!(got.result.is_ok(), "{:?}", got.result);
        let kind = body_of(&got);
        assert!(kind.contains("Full") && !kind.contains("Resumed"), "{kind}");
    }
}

// ---- time, for a peer that never makes us wait ----

/// A transport whose clock goes `step` ms forward at every look: what a slow machine, or a long
/// transfer, would take real time to show.
struct Jumpy<T> {
    inner: T,
    step: u64,
    looks: u64,
}
impl<T: Io> Io for Jumpy<T> {
    fn now_ms(&mut self) -> u64 {
        self.looks += 1;
        self.inner.now_ms() + self.looks * self.step
    }
    fn read(&mut self, buf: &mut [u8], w: u64) -> Result<usize, IoError> {
        self.inner.read(buf, w)
    }
    fn write_all(&mut self, buf: &[u8], w: u64) -> Result<(), IoError> {
        self.inner.write_all(buf, w)
    }
}

#[test]
fn a_peer_that_always_has_more_cannot_keep_the_handshake_past_its_limit() {
    // Handshake bytes that never end a message and never stop coming, with a clock that moves a second at each look.
    let config = raw_config();
    let mut data = vec![0x16, 3, 3, 0, 4, 2, 0, 0x04, 0x00]; // a ServerHello of 1 KiB that never comes whole
    for _ in 0..3000 {
        data.extend_from_slice(&[0x16, 3, 3, 0, 1, 0]);
    }
    let io = Script { data, at: 0, clock: 0, chunk: 6 };
    struct Fast(Script);
    impl Io for Fast {
        fn now_ms(&mut self) -> u64 {
            self.0.clock += 1000;
            self.0.clock
        }
        fn read(&mut self, buf: &mut [u8], w: u64) -> Result<usize, IoError> {
            self.0.read(buf, w)
        }
        fn write_all(&mut self, buf: &[u8], w: u64) -> Result<(), IoError> {
            self.0.write_all(buf, w)
        }
    }
    let r = nacre_tls::get(&config, HOST, &mut Fast(io), b"x", &Limits::DEFAULT, &mut |_| true);
    assert_eq!(r, Err(Refusal::Timeout(Phase::Handshake)));
}

#[test]
fn a_peer_that_always_has_more_cannot_keep_the_transfer_past_its_total_limit() {
    let r = rig("normal", Alg::P256, 3_000_000);
    let mut io = Jumpy { inner: TcpIo::connect(r.server.port), step: 1, looks: 0 };
    let mut body = 0usize;
    let out = nacre_tls::get(&r.config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &small(|l| l.total_ms = 60), &mut |b| {
        body += b.len();
        true
    });
    assert_eq!(out, Err(Refusal::Timeout(Phase::Total)));
}

// ---- the clock, in the middle ----

#[test]
fn a_clock_that_goes_back_in_the_middle_of_a_connection_is_no_clock() {
    use std::sync::atomic::{AtomicU32, Ordering};
    // Good for the first look (before anything is sent), too early at every look after.
    struct GoesBack(AtomicU32);
    impl Clock for GoesBack {
        fn unix_time(&self) -> Option<u64> {
            Some(if self.0.fetch_add(1, Ordering::Relaxed) == 0 { unix(2027, 6, 1, 12) } else { 5 })
        }
        fn source(&self) -> &str {
            "a clock that goes back"
        }
    }
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).start();
    let config = Config::with_test_roots(&[&root.der], os_fill, Arc::new(GoesBack(AtomicU32::new(0)))).unwrap();
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::NoClock));
}

// ---- a server that answers with another version ----

#[test]
fn a_server_hello_for_tls_1_2_is_refused_as_not_1_3() {
    let port = raw(|mut s| {
        let mut hello = vec![0u8; 4096];
        let n = s.read(&mut hello).unwrap_or(0);
        let hello = &hello[..n];
        if hello.len() < 5 + 4 + 2 + 32 + 1 {
            return;
        }
        let id_len = hello[5 + 4 + 2 + 32] as usize;
        let id = hello[5 + 4 + 2 + 32 + 1..5 + 4 + 2 + 32 + 1 + id_len].to_vec();
        // A TLS 1.2 ServerHello: version 3.3, no extensions, ECDHE-ECDSA-AES128-GCM.
        let mut body = vec![3, 3];
        body.extend_from_slice(&[7u8; 32]);
        body.push(id_len as u8);
        body.extend_from_slice(&id);
        body.extend_from_slice(&[0xc0, 0x2b, 0]);
        let mut hs = vec![2, 0, (body.len() >> 8) as u8, body.len() as u8];
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 3, 3, (hs.len() >> 8) as u8, hs.len() as u8];
        rec.extend_from_slice(&hs);
        let _ = s.write_all(&rec);
        std::thread::sleep(Duration::from_millis(300));
    });
    let got = fetch(&raw_config(), HOST, port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::NoTls13));
}

/// S1 of the second review of T3: the first record is a handshake record that starts with a ServerHello, whose length is the limit of the
/// driver's (2 KiB with its header). One byte over is refused as too large a message, before rustls sees it; the limit itself is not
/// refused for its size (the server then ends, and the fetch ends for that).
#[test]
fn a_server_hello_over_the_limit_is_refused_by_its_size_and_one_at_it_is_not() {
    for (length, over) in [(2048 - 4, false), (2048 - 3, true), (60_000, true)] {
        let port = raw(move |mut s| {
            let mut b = [0u8; 4096];
            let _ = s.read(&mut b);
            let fragment = length.min(1000) + 4;
            let mut rec = vec![0x16, 3, 3, (fragment >> 8) as u8, fragment as u8, 2, (length >> 16) as u8, (length >> 8) as u8, length as u8];
            rec.extend(std::iter::repeat_n(0u8, fragment - 4));
            let _ = s.write_all(&rec);
            std::thread::sleep(Duration::from_millis(300));
        });
        let got = fetch(&raw_config(), HOST, port, &Limits::DEFAULT);
        assert_eq!(got.result == Err(Refusal::TooLarge(Size::Message)), over, "{length}: {:?}", got.result);
    }
}

/// What a TLS 1.2 server sends in one flight: a ServerHello and then a Certificate (3 bytes of list length, a certificate of 3 bytes). The
/// refusal of the Certificate in the clear must not take the place of the answer to the ServerHello: `NoTls13`, as rustls says it. `how`:
/// 0 the two in one record, 1 in two records, 2 every byte of both in a record of its own.
fn a_tls_12_flight(how: u8) -> u16 {
    raw(move |mut s| {
        let mut hello = vec![0u8; 4096];
        let n = s.read(&mut hello).unwrap_or(0);
        let hello = &hello[..n];
        if hello.len() < 5 + 4 + 2 + 32 + 1 {
            return;
        }
        let id_len = hello[5 + 4 + 2 + 32] as usize;
        let id = hello[5 + 4 + 2 + 32 + 1..5 + 4 + 2 + 32 + 1 + id_len].to_vec();
        let mut body = vec![3, 3];
        body.extend_from_slice(&[7u8; 32]);
        body.push(id_len as u8);
        body.extend_from_slice(&id);
        body.extend_from_slice(&[0xc0, 0x2b, 0]);
        let mut server_hello = vec![2, 0, (body.len() >> 8) as u8, body.len() as u8];
        server_hello.extend_from_slice(&body);
        let certificate = vec![11, 0, 0, 6, 0, 0, 3, 0, 0, 0];
        let record = |bytes: &[u8]| {
            let mut r = vec![0x16, 3, 3, (bytes.len() >> 8) as u8, bytes.len() as u8];
            r.extend_from_slice(bytes);
            r
        };
        let mut out = Vec::new();
        match how {
            0 => out.extend(record(&[server_hello.clone(), certificate.clone()].concat())),
            1 => {
                out.extend(record(&server_hello));
                out.extend(record(&certificate));
            }
            _ => {
                for byte in server_hello.iter().chain(&certificate) {
                    out.extend(record(&[*byte]));
                }
            }
        }
        let _ = s.write_all(&out);
        std::thread::sleep(Duration::from_millis(300));
    })
}

#[test]
fn a_tls_12_server_that_sends_a_certificate_with_its_hello_is_still_reported_as_not_1_3() {
    for how in 0..3 {
        let got = fetch(&raw_config(), HOST, a_tls_12_flight(how), &Limits::DEFAULT);
        // `how` 2 is a ServerHello cut in records of one byte, which is judged as it comes too (and refused for the Certificate after it, which
        // rustls would not have been given: but it has said what it thinks of the ServerHello by then).
        assert_eq!(got.result, Err(Refusal::NoTls13), "how {how}");
    }
}
