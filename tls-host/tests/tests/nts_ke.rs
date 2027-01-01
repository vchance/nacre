//! NTS key establishment against a server of rustls' own (its ring
//! provider, its exporter): the keys our exporter takes through the key log
//! are the keys the server has.
use std::io::{Read, Write};
use std::sync::Arc;

use nacre_nts::{Key, Secret, ke, seal};
use nacre_tls::{Io, IoError, Limits, Refusal, get};
use nacre_tls_host_tests::pki::{Alg, Node, chain};
use nacre_tls_host_tests::{config_with, unix};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

struct Server {
    conn: ServerConnection,
    asked: Vec<u8>,
    answered: bool,
    /// The server ends with no `close_notify`, and may end before the answer is whole.
    rude: bool,
    cut: bool,
}

impl Io for Server {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn write_all(&mut self, mut buf: &[u8], _: u64) -> Result<(), IoError> {
        while !buf.is_empty() {
            self.conn.read_tls(&mut buf).map_err(|_| IoError::Failed)?;
            self.conn.process_new_packets().map_err(|_| IoError::Failed)?;
            let mut got = [0; 64];
            while let Ok(n @ 1..) = self.conn.reader().read(&mut got) {
                self.asked.extend_from_slice(&got[..n]);
            }
        }
        if !self.answered && self.asked.len() >= ke::request().len() {
            assert_eq!(self.asked, ke::request());
            let mut answer = Vec::new();
            for (kind, body) in [(0x8001u16, &[0u8, 0][..]), (0x8004, &[0, 15]), (5, &[7; 100]), (0x8000, &[])] {
                answer.extend_from_slice(&kind.to_be_bytes());
                answer.extend_from_slice(&(body.len() as u16).to_be_bytes());
                answer.extend_from_slice(body);
            }
            if self.cut {
                answer.truncate(answer.len() - 1);
            }
            self.conn.writer().write_all(&answer).map_err(|_| IoError::Failed)?;
            if !self.rude {
                self.conn.send_close_notify();
            }
            self.answered = true;
        }
        Ok(())
    }

    fn read(&mut self, mut buf: &mut [u8], _: u64) -> Result<usize, IoError> {
        if !self.conn.wants_write() {
            // A rude server has hung up; any other is only silent.
            return if self.rude && self.answered { Ok(0) } else { Err(IoError::Timeout) };
        }
        self.conn.write_tls(&mut buf).map_err(|_| IoError::Failed)
    }
}

/// A server for `time.test` that offers `protocols`, and the root that signed it.
fn server(protocols: &[&[u8]]) -> (Server, Vec<u8>) {
    let root = Node::root("nts root", Alg::P256);
    let leaf = root.leaf(&["time.test"], Alg::P256, |_| {});
    #[allow(deprecated)] // no post-quantum groups: ours has none
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            chain(&[&leaf]).into_iter().map(Into::into).collect(),
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der())),
        )
        .expect("a certificate and its key");
    server.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    let conn = ServerConnection::new(Arc::new(server)).expect("a server");
    (Server { conn, asked: Vec::new(), answered: false, rude: false, cut: false }, root.der)
}

#[test]
fn nothing_is_asked_of_a_server_that_does_not_select_the_protocol() {
    let (mut server, root) = server(&[]);
    let config = config_with(&[&root], Some(unix(2027, 3, 1, 0))).for_key_establishment(Arc::new(Secret::new()));
    let got = get(&config, "time.test", &mut server, &ke::request(), &Limits::DEFAULT, &mut |_| true);
    assert!(matches!(got, Err(Refusal::Protocol(_))), "{got:?}");
    assert_eq!(server.asked, b"");
}

#[test]
fn the_keys_are_the_server_s_and_the_secret_is_gone() {
    let (mut server, root) = server(&[ke::ALPN]);

    let secret = Arc::new(Secret::new());
    let config = config_with(&[&root], Some(unix(2027, 3, 1, 0))).for_key_establishment(secret.clone());
    let mut got = Vec::new();
    let mut sink = |bytes: &[u8]| {
        got.extend_from_slice(bytes);
        true
    };
    let outcome = get(&config, "time.test", &mut server, &ke::request(), &Limits::DEFAULT, &mut sink).expect("key establishment");
    let leaf = outcome.certificate.expect("the server's certificate");
    let dates = (unix(2026, 12, 1, 0) * 1_000_000_000, unix(2030, 1, 1, 0) * 1_000_000_000);
    assert_eq!(nacre_nts::cert::validity(&leaf), Some(dates));
    for cut in 0..leaf.len() {
        assert_eq!(nacre_nts::cert::validity(&leaf[..cut]), None, "{cut}");
    }
    assert_eq!(ke::answer(&got).expect("an answer").cookies, vec![vec![7; 100]]);
    assert_eq!(server.conn.alpn_protocol(), Some(ke::ALPN));

    let keys = secret.take_keys().expect("the exporter secret was logged");
    assert!(secret.take_keys().is_none());
    // RFC 8915 section 5.1: protocol 0, AEAD 15, then 0 to the server, 1 to the client.
    for (way, ours) in [(0, &keys.to_server), (1, &keys.to_client)] {
        let mut theirs = [0; 32];
        server
            .conn
            .export_keying_material(&mut theirs, b"EXPORTER-network-time-security", Some(&[0, 0, 0, 15, way]))
            .expect("the server exports");
        assert_eq!(seal(ours, &[b"h"], b"p"), seal(&Key::new(&mut theirs), &[b"h"], b"p"), "way {way}");
    }
}

#[test]
fn a_server_that_hangs_up_loses_nothing_that_was_whole() {
    for cut in [false, true] {
        let (mut server, root) = server(&[ke::ALPN]);
        (server.rude, server.cut) = (true, cut);
        let config = config_with(&[&root], Some(unix(2027, 3, 1, 0))).for_key_establishment(Arc::new(Secret::new()));
        let mut got = Vec::new();
        let mut sink = |bytes: &[u8]| {
            got.extend_from_slice(bytes);
            ke::answer(&got) == Err(ke::Refused::Short)
        };
        let outcome = get(&config, "time.test", &mut server, &ke::request(), &Limits::DEFAULT, &mut sink);
        if cut {
            assert!(matches!(outcome, Err(Refusal::Truncated)), "{outcome:?}");
        } else {
            assert!(outcome.expect("whole").certificate.is_some());
            assert!(ke::answer(&got).is_ok());
        }
    }
}
