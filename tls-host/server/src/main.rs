//! The test server: a real TLS server (rustls with ring) that serves one scenario to the
//! tests of `nacre-tls`. It is a program of its own so that its rustls, with `std` and `ring`,
//! is not the rustls under test (which has neither).
//!
//!   nacre-tls-test-server --chain FILE --key FILE --mode MODE [--body N] [--accept N] [--tls12] [--flip-sig] [--suite NAME] [--group NAME] [--report FILE]
//!
//! FILE of the chain: certificates in DER, each with a 4-byte big-endian length before it, the
//! end certificate first. The key: PKCS#8 DER. The server prints `port N` on a line of its
//! own and serves N connections (default 1), one after the other.
//!
//! `--unchecked` serves the certificate with the key given even if it is not the certificate's (rustls would not start).
//! `--flip-sig` changes one bit of the signature the server makes in CertificateVerify (the proof that it
//! holds the key of its certificate): the certificates are good and the proof is not.
//!
//! `--suite` (TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256) and `--group`
//! (X25519, secp256r1) leave the server only that one: a client that does not offer it fails, and one that offers it
//! and is not first in line for it gets a HelloRetryRequest (the client's first share is X25519).
//!
//! `--request-names N [--name-len L]` asks the client for a certificate (it need not send one) and lists N names of L bytes (default 1) as
//! the authorities it accepts: a `CertificateRequest` as large as N makes it, encrypted. `--request-names 5 --name-len 100` is a normal one.
//!
//! `--report FILE`: when the one connection is over, the server writes what it saw of the client's end into FILE:
//! `clean` (the client sent a close_notify and then closed), or `error: ...` (an alert, or the end with no
//! close_notify, or what rustls said). The tests read it to see that the client says goodbye.
//!
//! Modes (what it does after the handshake, once it has read a request up to a blank line):
//!   normal     `HTTP/1.1 200`, `body` bytes (default 1000) of a known pattern, close_notify
//!   to         `HTTP/1.1 302` with the value of `--location` as its `Location`, no body; `empty`: nothing at all, a close_notify; `nostatus`: headers and a body with no status line
//!   hops       by the path asked: `/h/N` is a redirect to `/h/N-1` (301, 302, 303, 307 or 308 by N, the odd ones with the whole address), `/h/0` is as
//!              `normal`; `/again` is a redirect to itself
//!   expect     as `normal` if the path asked is the value of `--location`, else `404`
//!   truncate   half of the body, then the TCP connection is closed with no close_notify
//!   endless    body forever
//!   drip       the body, a byte per write
//!   trickle    body forever, a byte every 20 ms
//!   keyupdate  the body in pieces, asking for new keys between pieces
//!   echo-alpn  the protocol it agreed with the client (`http/1.1`, or `none`) as the body
//!   echo-kind  `Full` or `Resumed`, as the body: how the handshake was done
//!   negotiated the suite and the group the handshake came to, as `suite=NAME group=NAME kind=Full|FullWithHelloRetryRequest`, in pieces with new keys
//!              between (the answer of a test that says what was negotiated and that the keys work after an update)
//!   early-close   (no request is read) the flight of the handshake, then at once a close_notify, then the end
//!   early-data    the same, with 43 bytes of application data (0.5-RTT, which TLS 1.3 allows) before the close_notify
//!   mute       reads the request and says nothing, ever
//!   hang       does not even read the ClientHello (accepts, then sleeps)
//!   hang-after the handshake done, then says nothing for as long as the client waits
//!   hello-close reads the ClientHello and closes the TCP connection
//!   clear-certificate  reads the ClientHello and answers, in the clear and as the first handshake message, a `Certificate` of 64 803 bytes of empty
//!                      entries, in the layout of TLS 1.2 (which is how rustls reads it before a version is agreed)
//!   clear-request      the same with a `CertificateRequest` of 63 008 bytes of one-byte authority names
//!   clear-big-N-certificate (and -request, -alert-..., -hrr-...): the same in records of N bytes; clear-bigfirst-N-...: the first of N, the others of 16 000
//!   clear-alert-certificate, clear-alert-request   a warning alert first; clear-hrr-certificate, clear-hrr-request: a sound HelloRetryRequest first;
//!                      clear-hrr-ccs-...: and a change cipher spec after it; clear-messages: 4 096 empty ServerHellos in one record
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn read_chain(path: &str) -> Vec<CertificateDer<'static>> {
    let bytes = std::fs::read(path).expect("chain file");
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let n = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        out.push(CertificateDer::from(bytes[at + 4..at + 4 + n].to_vec()));
        at += 4 + n;
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let chain = read_chain(&arg(&args, "--chain").expect("--chain"));
    let key = std::fs::read(arg(&args, "--key").expect("--key")).expect("key file");
    let mode = arg(&args, "--mode").unwrap_or_else(|| "normal".into());
    let location = arg(&args, "--location").unwrap_or_default();
    let body: usize = arg(&args, "--body").map(|s| s.parse().unwrap()).unwrap_or(1000);
    let accept: usize = arg(&args, "--accept").map(|s| s.parse().unwrap()).unwrap_or(1);
    let versions: &[&rustls::SupportedProtocolVersion] =
        if args.iter().any(|a| a == "--tls12") { &[&rustls::version::TLS12] } else { &[&rustls::version::TLS13] };

    #[allow(deprecated)] // the ring provider without post-quantum groups is what is wanted: X25519 and P-256 only
    let mut provider = rustls::crypto::ring::default_provider();
    if let Some(s) = arg(&args, "--suite") {
        provider.cipher_suites.retain(|c| format!("{:?}", c.suite()) == s);
        assert!(!provider.cipher_suites.is_empty(), "no such suite {s}");
    }
    if let Some(g) = arg(&args, "--group") {
        provider.kx_groups.retain(|k| format!("{:?}", k.name()) == g);
        assert!(!provider.kx_groups.is_empty(), "no such group {g}");
    }
    let wants = rustls::ServerConfig::builder_with_provider(Arc::new(provider)).with_protocol_versions(versions).unwrap();
    let builder = match arg(&args, "--request-names") {
        Some(n) => {
            let len: usize = arg(&args, "--name-len").map(|s| s.parse().unwrap()).unwrap_or(1);
            // The names are the bytes asked for, as they are (`len` bytes and two of length on the wire, not wrapped in a SEQUENCE as a trust anchor's are):
            // the client is asked, and need not answer.
            let names: Vec<rustls::DistinguishedName> = (0..n.parse::<usize>().unwrap()).map(|i| rustls::DistinguishedName::from(vec![(i % 251) as u8; len])).collect();
            // The store needs one anchor to be built; its hint is cleared, and the names above are the hints.
            let anchor = rustls::pki_types::TrustAnchor {
                subject: rustls::pki_types::Der::from(vec![0x30, 0]),
                subject_public_key_info: rustls::pki_types::Der::from(vec![0u8; 4]),
                name_constraints: None,
            };
            let store = rustls::RootCertStore { roots: vec![anchor] };
            #[allow(deprecated)] // as above
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(store), Arc::new(rustls::crypto::ring::default_provider())).allow_unauthenticated().clear_root_hint_subjects().add_root_hint_subjects(names).build().unwrap();
            wants.with_client_cert_verifier(verifier)
        }
        None => wants.with_no_client_auth(),
    };
    let mut config = if args.iter().any(|a| a == "--flip-sig" || a == "--unchecked") {
        let signing = rustls::crypto::ring::sign::any_supported_type(&PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
            .expect("a key ring can sign with");
        let signing: Arc<dyn rustls::sign::SigningKey> = if args.iter().any(|a| a == "--flip-sig") { Arc::new(FlipKey(signing)) } else { signing };
        let certified = rustls::sign::CertifiedKey::new(chain, signing);
        builder.with_cert_resolver(Arc::new(Always(Arc::new(certified))))
    } else {
        builder
            .with_single_cert(chain, PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
            .expect("a certificate and a key that go together")
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.send_half_rtt_data = mode == "early-data";
    let config = Arc::new(config);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    println!("port {}", listener.local_addr().unwrap().port());
    std::io::stdout().flush().unwrap();
    let mut threads = Vec::new();
    for _ in 0..accept {
        let (tcp, _) = listener.accept().unwrap();
        // For a test that waits for the client to be there (the matrix's hostile boot): a line of its own on the standard output.
        announce("accepted");
        let (config, mode, report, location) = (config.clone(), mode.clone(), arg(&args, "--report"), location.clone());
        threads.push(std::thread::spawn(move || {
            let said = match serve(tcp, config, &mode, body, &location) {
                Ok(s) => s,
                Err(e) => format!("error: {e}"),
            };
            if let Some(path) = report {
                let _ = std::fs::write(path, said);
            }
        }));
    }
    for t in threads {
        let _ = t.join();
    }
}

/// A line on the standard output for a test that listens, and nothing if it does not (a closed pipe is not an error of the server).
fn announce(line: &str) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// The byte at `i` of every body: the tests check what arrived against it.
pub fn pattern(i: usize) -> u8 {
    b'a' + (i % 26) as u8
}

fn serve(mut tcp: TcpStream, config: Arc<rustls::ServerConfig>, mode: &str, body: usize, location: &str) -> std::io::Result<String> {
    let mut said = "done".to_string();
    serve_inner(&mut tcp, config, mode, body, location, &mut said)?;
    Ok(said)
}

fn serve_inner(tcp: &mut TcpStream, config: Arc<rustls::ServerConfig>, mode: &str, body: usize, location: &str, said: &mut String) -> std::io::Result<()> {
    let port = tcp.local_addr()?.port();
    tcp.set_nodelay(true)?;
    if mode == "hang" {
        std::thread::sleep(Duration::from_secs(30));
        return Ok(());
    }
    if let Some(kind) = mode.strip_prefix("clear-") {
        // `clear-certificate`, `clear-request`: that message, in the clear, as the first thing; `clear-alert-` and `clear-hrr-` before them a warning
        // alert, or a sound HelloRetryRequest, and `clear-hrr-ccs-` with a change cipher spec after it; `clear-messages`: 4 096 empty messages.
        let mut hello = [0u8; 4096];
        let n = tcp.read(&mut hello).unwrap_or(0);
        let mut out = Vec::new();
        let mut kind = kind;
        // `big-N-` : records of N bytes of plaintext (rustls lets those over 16 640 and under 18 432 pass unjudged before a key); `bigfirst-N-`: the first of N, the rest of 16 000.
        let (mut first, mut each) = (16_000, 16_000);
        for (prefix, all) in [("big-", true), ("bigfirst-", false)] {
            if let Some(rest) = kind.strip_prefix(prefix) {
                let (size, rest) = rest.split_once('-').expect("a size and a kind");
                first = size.parse().expect("a size");
                if all {
                    each = first;
                }
                kind = rest;
            }
        }
        if let Some(rest) = kind.strip_prefix("alert-") {
            out.extend([21, 3, 3, 0, 2, 1, 90]); // a warning: user_canceled
            kind = rest;
        } else if let Some(rest) = kind.strip_prefix("hrr-ccs-") {
            out.extend(retry_request(&hello[..n]));
            out.extend([20, 3, 3, 0, 1, 1]);
            kind = rest;
        } else if let Some(rest) = kind.strip_prefix("hrr-") {
            out.extend(retry_request(&hello[..n]));
            kind = rest;
        }
        // Before a version is agreed rustls reads these as TLS 1.2 does (by the record's version), which is the layout here.
        match kind {
            "certificate" => {
                // The length of the list (3 bytes), then 21 600 certificates of no bytes (3 bytes each).
                let list = 21_600 * 3;
                let mut body = vec![(list >> 16) as u8, (list >> 8) as u8, list as u8];
                body.extend(std::iter::repeat_n(0u8, list));
                out.extend(clear_records(11, &body, first, each));
            }
            "request" => {
                // Types of certificate (1: rsa_sign), signature schemes (2 bytes: 04 03), then the list of 21 000 names of one byte (00 01 xx).
                let list = 21_000 * 3;
                let mut body = vec![1, 1, 0, 2, 4, 3, (list >> 8) as u8, list as u8];
                for _ in 0..21_000 {
                    body.extend([0, 1, 7]);
                }
                out.extend(clear_records(13, &body, first, each));
            }
            "messages" => {
                // 4 096 handshake messages of type 2 and no bytes of body, in one record.
                let body: Vec<u8> = (0..4096).flat_map(|_| [2u8, 0, 0, 0]).collect();
                out.extend([22, 3, 3, (body.len() >> 8) as u8, body.len() as u8]);
                out.extend(body);
            }
            other => panic!("no such mode clear-{other}"),
        }
        let _ = tcp.write_all(&out);
        std::thread::sleep(Duration::from_secs(5));
        return Ok(());
    }
    if mode == "hello-close" {
        let mut b = [0u8; 1];
        let _ = tcp.read(&mut b);
        return Ok(());
    }
    let mut conn = rustls::ServerConnection::new(config).map_err(std::io::Error::other)?;
    if mode == "early-close" || mode == "early-data" {
        // Take the ClientHello in, so that the whole flight (to Finished) is queued; then what the mode says; then the flight goes out.
        while !conn.wants_write() {
            conn.read_tls(&mut *tcp)?;
            conn.process_new_packets().map_err(std::io::Error::other)?;
        }
        if mode == "early-data" {
            conn.writer().write_all(&[b'x'; 43])?;
        }
        conn.send_close_notify();
        while conn.wants_write() {
            conn.write_tls(&mut *tcp)?;
        }
        std::thread::sleep(Duration::from_millis(300));
        return Ok(());
    }
    // The handshake, and then the request up to the blank line.
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        if conn.is_handshaking() || !conn.wants_read() || conn.wants_write() {
            conn.complete_io(&mut *tcp)?;
        }
        let mut buf = [0u8; 2048];
        match conn.reader().read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => request.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                conn.complete_io(&mut *tcp)?;
            }
            Err(e) => return Err(e),
        }
    }
    let alpn = conn.alpn_protocol().map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_else(|| "none".into());
    let kind = format!("{:?}", conn.handshake_kind());
    let negotiated = format!(
        "suite={} group={} kind={}",
        conn.negotiated_cipher_suite().map(|s| format!("{:?}", s.suite())).unwrap_or_default(),
        conn.negotiated_key_exchange_group().map(|g| format!("{:?}", g.name())).unwrap_or_default(),
        conn.handshake_kind().map(|k| format!("{k:?}")).unwrap_or_default()
    );
    let asked = request.split(|&b| b == b' ').nth(1).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
    let mut w = Out { conn: &mut conn, tcp: &mut *tcp };
    // The modes that are a redirect for this request, and those that then are as `normal`.
    let moved = match mode {
        "to" => Some((302, location.to_string())),
        "hops" if asked == "/again" => Some((302, asked.clone())),
        "hops" => match asked.strip_prefix("/h/").and_then(|n| n.parse::<usize>().ok()) {
            Some(n) if n > 0 => {
                let next = if n % 2 == 1 { format!("https://10.0.2.2:{port}/h/{}", n - 1) } else { format!("/h/{}", n - 1) };
                Some(([301, 302, 303, 307, 308][n % 5], next))
            }
            _ => None,
        },
        _ => None,
    };
    if let Some((status, to)) = moved {
        write!(w.conn.writer(), "HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        w.conn.complete_io(w.tcp)?;
        w.close()?;
        *said = w.await_client_close();
        return Ok(());
    }
    if mode == "expect" && asked != location {
        w.conn.writer().write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
        w.conn.complete_io(w.tcp)?;
        return w.close();
    }
    match mode {
        "negotiated" => {
            w.head(negotiated.len())?;
            for piece in negotiated.as_bytes().chunks(8) {
                w.conn.writer().write_all(piece)?;
                w.conn.complete_io(w.tcp)?;
                w.conn.refresh_traffic_keys().map_err(std::io::Error::other)?;
            }
            w.close()
        }
        "echo-alpn" | "echo-kind" => {
            let text = if mode == "echo-alpn" { alpn } else { kind };
            w.head(text.len())?;
            w.conn.writer().write_all(text.as_bytes())?;
            w.conn.complete_io(w.tcp)?;
            w.close()
        }
        "mute" | "hang-after" => {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        }
        "normal" | "hops" | "expect" => {
            w.head(body)?;
            w.body(0, body, usize::MAX)?;
            w.close()?;
            *said = w.await_client_close();
            Ok(())
        }
        // What the shell's HTTP layer must refuse or report (docs/design-tls.md 7), said over a good connection:
        // an answer of no bytes, an answer that is not HTTP.
        "empty" | "nostatus" => {
            let text: &[u8] = match mode {
                "nostatus" => b"Content-Length: 5\r\n\r\nhello",
                _ => b"",
            };
            if !text.is_empty() {
                w.conn.writer().write_all(text)?;
                w.conn.complete_io(w.tcp)?;
            }
            w.close()?;
            *said = w.await_client_close();
            Ok(())
        }
        "truncate" => {
            w.head(body)?;
            w.body(0, body / 2, usize::MAX)?;
            // The TCP connection goes without a close_notify.
            Ok(())
        }
        "endless" => {
            w.head(usize::MAX)?;
            let mut at = 0;
            loop {
                w.body(at, 4096, usize::MAX)?;
                at += 4096;
            }
        }
        "trickle" => {
            w.head(usize::MAX)?;
            let mut at = 0;
            loop {
                w.body(at, 1, 1)?;
                if at == 0 {
                    announce("first-body");
                }
                at += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        "drip" => {
            w.head(body)?;
            w.body(0, body, 1)?;
            w.close()
        }
        "keyupdate" => {
            w.head(body)?;
            let mut at = 0;
            while at < body {
                let n = 100.min(body - at);
                w.body(at, n, usize::MAX)?;
                at += n;
                w.conn.refresh_traffic_keys().map_err(std::io::Error::other)?;
            }
            w.close()
        }
        _ => Err(std::io::Error::other("unknown mode")),
    }
}

struct Out<'a> {
    conn: &'a mut rustls::ServerConnection,
    tcp: &'a mut TcpStream,
}

impl Out<'_> {
    fn head(&mut self, len: usize) -> std::io::Result<()> {
        let head = if len == usize::MAX {
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
        } else {
            format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
        };
        self.conn.writer().write_all(head.as_bytes())?;
        self.conn.complete_io(self.tcp).map(|_| ())
    }

    /// `n` bytes of the pattern from `from`, in writes of at most `chunk`.
    fn body(&mut self, from: usize, n: usize, chunk: usize) -> std::io::Result<()> {
        let mut done = 0;
        while done < n {
            let k = chunk.min(n - done).min(16_000);
            let piece: Vec<u8> = (from + done..from + done + k).map(pattern).collect();
            self.conn.writer().write_all(&piece)?;
            self.conn.complete_io(self.tcp)?;
            done += k;
        }
        Ok(())
    }

    /// What the client's end of the connection was: `clean` after its close_notify, else what went wrong.
    fn await_client_close(&mut self) -> String {
        let _ = self.tcp.set_read_timeout(Some(Duration::from_secs(3)));
        loop {
            if let Err(e) = self.conn.complete_io(self.tcp) {
                return format!("error: {e}");
            }
            let mut b = [0u8; 64];
            match self.conn.reader().read(&mut b) {
                Ok(0) => return "clean".into(),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return format!("error: {e}"),
            }
        }
    }

    fn close(&mut self) -> std::io::Result<()> {
        self.conn.send_close_notify();
        while self.conn.wants_write() {
            self.conn.complete_io(self.tcp)?;
        }
        Ok(())
    }
}

/// Handshake records in the clear: `message` (type, body) in records of `each` bytes of plaintext, the first of `first`.
fn clear_records(kind: u8, body: &[u8], first: usize, each: usize) -> Vec<u8> {
    let mut message = vec![kind, (body.len() >> 16) as u8, (body.len() >> 8) as u8, body.len() as u8];
    message.extend_from_slice(body);
    let mut out = Vec::new();
    let mut at = 0;
    while at < message.len() {
        let piece = &message[at..(at + if at == 0 { first } else { each }).min(message.len())];
        out.extend([22, 3, 3, (piece.len() >> 8) as u8, piece.len() as u8]);
        out.extend_from_slice(piece);
        at += piece.len();
    }
    out
}

/// A HelloRetryRequest that rustls takes as a sound one: it asks for P-256, echoes the session identifier of the ClientHello `hello` (a record).
fn retry_request(hello: &[u8]) -> Vec<u8> {
    let sid_len = hello.get(43).copied().unwrap_or(0) as usize;
    let sid = hello.get(44..44 + sid_len).unwrap_or(&[]);
    let mut body = vec![3, 3];
    body.extend([
        0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91, 0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e,
        0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
    ]);
    body.push(sid_len as u8);
    body.extend(sid);
    body.extend([0x13, 0x01, 0]); // TLS_AES_128_GCM_SHA256, no compression
    let extensions = [0, 0x2b, 0, 2, 3, 4, 0, 0x33, 0, 2, 0, 0x17]; // supported_versions 1.3, key_share: secp256r1
    body.extend([0, extensions.len() as u8]);
    body.extend(extensions);
    let mut message = vec![2, 0, (body.len() >> 8) as u8, body.len() as u8];
    message.extend(body);
    let mut out = vec![22, 3, 3, (message.len() >> 8) as u8, message.len() as u8];
    out.extend(message);
    out
}

/// A signing key whose signatures have one bit changed.
#[derive(Debug)]
struct FlipKey(Arc<dyn rustls::sign::SigningKey>);

#[derive(Debug)]
struct FlipSigner(Box<dyn rustls::sign::Signer>);

impl rustls::sign::SigningKey for FlipKey {
    fn choose_scheme(&self, offered: &[rustls::SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        self.0.choose_scheme(offered).map(|s| Box::new(FlipSigner(s)) as Box<dyn rustls::sign::Signer>)
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        self.0.algorithm()
    }
}

impl rustls::sign::Signer for FlipSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        let mut sig = self.0.sign(message)?;
        if let Some(b) = sig.last_mut() {
            *b ^= 1;
        }
        Ok(sig)
    }

    fn scheme(&self) -> rustls::SignatureScheme {
        self.0.scheme()
    }
}

#[derive(Debug)]
struct Always(Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for Always {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}
