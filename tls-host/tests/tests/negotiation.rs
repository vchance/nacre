//! What was negotiated, and what the provider does with each suite and group: all six combinations of
//! a TLS 1.3 suite and a key exchange group run a whole connection with key updates in the answer, and the server
//! says what it came to. (Until these tests only AES-128-GCM with X25519 was ever negotiated: a wrong nonce in
//! ChaCha20, AES-256-GCM built on the 128-bit cipher, a P-256 exchange that always failed, and HMAC-SHA-256 under the
//! SHA-384 suite all passed every test. `scripts/mutate-tls.py` puts each of the four in.)
use nacre_tls::Limits;
use nacre_tls_host_tests::pki::{Alg, HOST, Node, chain};
use nacre_tls_host_tests::server::Setup;
use nacre_tls_host_tests::{config_with, fetch, unix};

const SUITES: [&str; 3] = ["TLS13_AES_128_GCM_SHA256", "TLS13_AES_256_GCM_SHA384", "TLS13_CHACHA20_POLY1305_SHA256"];
const GROUPS: [&str; 2] = ["X25519", "secp256r1"];

fn body_of(body: &[u8]) -> String {
    let at = body.windows(4).position(|w| w == b"\r\n\r\n").expect("a head") + 4;
    String::from_utf8_lossy(&body[at..]).into_owned()
}

#[test]
fn every_suite_with_every_group_connects_and_survives_a_key_update() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let (der, key) = (chain(&[&leaf]), leaf.key_der());
    let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
    for suite in SUITES {
        for group in GROUPS {
            // The client's first share is X25519: a server that has only P-256 sends a HelloRetryRequest, so the P-256
            // exchange is also the one that goes through it.
            let kind = if group == "X25519" { "Full" } else { "FullWithHelloRetryRequest" };
            let server = Setup::new(&der, &key).mode("negotiated").suite(suite).group(group).start();
            let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
            assert!(got.result.is_ok(), "{suite} with {group}: {:?}", got.result);
            // What the server says it negotiated, in pieces of 8 bytes with new keys between them: a whole sentence
            // in the right words means the keys of every update worked too.
            assert_eq!(body_of(&got.body), format!("suite={suite} group={group} kind={kind}"), "{suite} with {group}");
        }
    }
}

#[test]
fn a_server_that_offers_neither_is_refused() {
    // The provider offers three suites and two groups: a server with one it does not have ends in NoTls13, which is
    // how the code reports "no suite or group in common".
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let (der, key) = (chain(&[&leaf]), leaf.key_der());
    let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
    let server = Setup::new(&der, &key).mode("negotiated").group("secp384r1").start();
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert!(matches!(got.result, Err(nacre_tls::Refusal::NoTls13 | nacre_tls::Refusal::Alert(_))), "{:?}", got.result);
}
