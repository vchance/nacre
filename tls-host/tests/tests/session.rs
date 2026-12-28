//! How a connection begins and ends: an answer to no request, a handshake message at the size limit, the
//! goodbye we send (a close_notify at the end, the alert of a refusal), and the keys that are used at the limit.
use nacre_tls::{Limits, Refusal, Size};
use nacre_tls_host_tests::pki::{Alg, HOST, Node, chain};
use nacre_tls_host_tests::server::Setup;
use nacre_tls_host_tests::{config_with, fetch, unix};

fn now() -> Option<u64> {
    Some(unix(2027, 6, 1, 12))
}

fn good(mode: &str) -> (nacre_tls_host_tests::server::Server, nacre_tls::Config) {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode(mode).start();
    (server, config_with(&[&root.der], now()))
}

// ---- an end that comes before the request has gone out ----

#[test]
fn a_close_notify_in_the_flight_of_the_servers_finished_is_not_an_answer() {
    // The server sends its Finished and, at once, a close_notify: we have said nothing yet. It used to
    // come back as success with nothing in it.
    let (server, config) = good("early-close");
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::Closed));
    assert!(got.body.is_empty());
}

#[test]
fn data_that_comes_before_the_request_is_refused() {
    // 0.5-RTT data (TLS 1.3 lets a server send it after its Finished) and a close_notify: 43 bytes of answer to a
    // question nobody asked. It used to come back as success with 43 bytes.
    let (server, config) = good("early-data");
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::Protocol("the server sent data before it was asked".into())));
    assert!(got.body.is_empty(), "nothing was given to the sink");
}

// ---- a handshake message at the limit ----

/// A chain of an RSA root and a leaf whose DER is `len` bytes, served and fetched.
fn fetch_with_certificate_of(len: usize) -> Result<u64, Refusal> {
    let root = Node::root("root", Alg::Rsa);
    let leaf = root.leaf_of_len(&[HOST], Alg::Rsa, len);
    assert_eq!(leaf.der.len(), len);
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).start();
    let config = config_with(&[&root.der], now());
    fetch(&config, HOST, server.port, &Limits::DEFAULT).result
}

// The Certificate message of one certificate is 4 bytes of header, 1 of request context, 3 of list length, 3 of
// certificate length, the certificate, 2 of extensions: its body is the certificate and 9 bytes, and rustls
// refuses a body above 65 535.
const FIXED: usize = 9;

#[test]
fn a_certificate_message_of_exactly_65535_bytes_is_accepted() {
    // Above 33 000 bytes this was refused as too large a record (the buffer held two records).
    assert!(fetch_with_certificate_of(0xffff - FIXED).is_ok());
}

#[test]
fn a_certificate_message_of_40000_bytes_is_accepted() {
    assert!(fetch_with_certificate_of(40_000).is_ok());
}

#[test]
fn a_certificate_message_one_byte_over_the_limit_is_refused_as_too_large_a_message() {
    let got = fetch_with_certificate_of(0xffff - FIXED + 1);
    assert_eq!(got, Err(Refusal::TooLarge(Size::Message)));
    assert_eq!(Refusal::TooLarge(Size::Message).to_string(), "the server sent a handshake message that is too large");
}

#[test]
fn a_certificate_message_far_over_the_limit_is_refused_as_too_large_a_message() {
    // Two certificates of 40 000 bytes: a message of 80 000.
    let root = Node::root("root", Alg::Rsa);
    let mid = root.ca_of_len("mid", Alg::Rsa, 40_000);
    let leaf = mid.leaf_of_len(&[HOST], Alg::Rsa, 40_000);
    let server = Setup::new(&chain(&[&leaf, &mid]), &leaf.key_der()).start();
    let config = config_with(&[&root.der], now());
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::TooLarge(Size::Message)));
}

// ---- the goodbye ----

#[test]
fn a_finished_fetch_ends_with_a_close_notify_the_server_sees() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).report().start();
    let config = config_with(&[&root.der], now());
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert!(got.result.is_ok(), "{:?}", got.result);
    assert_eq!(server.report(), "clean", "the server saw a close_notify from us");
    // An alert record with the tag of the cipher: 5 + 2 + 1 + 16.
    assert_eq!(got.writes.last(), Some(&24));
}

#[test]
fn a_refusal_ends_with_the_alert_rustls_queued_for_it() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&["other.test"], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).report().start();
    let config = config_with(&[&root.der], now());
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::WrongName), "the result is the refusal, not the goodbye");
    let said = server.report();
    assert!(said.contains("BadCertificate"), "the server was told why: {said}");
}

#[test]
fn a_goodbye_that_cannot_be_sent_changes_nothing() {
    // The server has gone by the time we would say goodbye (`truncate`: it closes the connection): the result is the
    // one the end of the answer gave, and the fetch does not wait.
    let (server, config) = good("truncate");
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::Truncated));
    assert!(got.millis < 3000, "{} ms", got.millis);
}

// ---- the record limit of AES-GCM ----

#[test]
fn aes_gcm_keys_are_replaced_before_2_to_the_24_records_and_chacha_is_not_limited() {
    use rustls::crypto::CryptoProvider;
    let p: CryptoProvider = nacre_tls_provider::provider(nacre_tls_host_tests::os_fill);
    let limits: Vec<(String, u64)> = p
        .cipher_suites
        .iter()
        .map(|s| (format!("{:?}", s.suite()), s.tls13().unwrap().common.confidentiality_limit))
        .collect();
    assert_eq!(
        limits,
        vec![
            ("TLS13_AES_128_GCM_SHA256".to_string(), 1 << 24),
            ("TLS13_AES_256_GCM_SHA384".to_string(), 1 << 24),
            ("TLS13_CHACHA20_POLY1305_SHA256".to_string(), u64::MAX),
        ]
    );
}
