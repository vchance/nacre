//! The chain the fuzz target `tls_chain` starts from (`fuzz/tls_seed.bin`: a root, an intermediate
//! and a leaf for `good.test`, each with a two-byte length before it). It is made here, once, and kept in
//! the repository so that the fuzz crate does not need a certificate library; this test says that it is a
//! good chain for the checks the target uses, on the day the target says.
use std::sync::Arc;

use nacre_tls_host_tests::pki::{Alg, HOST, Node};
use rustls::RootCertStore;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

fn seed_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/tls_seed.bin")
}

/// `cargo test -p nacre-tls-host-tests --test fuzz_seed -- --ignored` makes a new one (the keys are new).
#[test]
#[ignore]
fn make_the_fuzz_seed() {
    let root = Node::root("fuzz root", Alg::P256);
    let mid = root.ca("fuzz intermediate", Alg::P256, |_| {});
    let leaf = mid.leaf(&[HOST], Alg::P256, |_| {});
    let mut out = Vec::new();
    for c in [&root, &mid, &leaf] {
        out.extend_from_slice(&(c.der.len() as u16).to_be_bytes());
        out.extend_from_slice(&c.der);
    }
    std::fs::write(seed_path(), out).unwrap();
}

#[test]
fn the_fuzz_seed_is_a_good_chain_on_the_day_of_the_target() {
    let seed = std::fs::read(seed_path()).expect("fuzz/tls_seed.bin");
    let mut certs = Vec::new();
    let mut at = 0;
    while at + 2 <= seed.len() {
        let n = u16::from_be_bytes([seed[at], seed[at + 1]]) as usize;
        certs.push(seed[at + 2..at + 2 + n].to_vec());
        at += 2 + n;
    }
    assert_eq!(certs.len(), 3);
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(certs[0].clone())).unwrap();
    let provider = Arc::new(nacre_tls_provider::provider(|b| {
        b.fill(1);
        true
    }));
    let v = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build().unwrap();
    let end = CertificateDer::from(certs[2].clone());
    let mid = [CertificateDer::from(certs[1].clone())];
    let day = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_811_851_200));
    assert!(v.verify_server_cert(&end, &mid, &ServerName::try_from(HOST).unwrap(), &[], day).is_ok());
    // The day of the target is inside the validity (2026-12-01 to 2030-01-01) with room on both sides.
    assert!(nacre_tls_host_tests::unix(2027, 6, 1, 12) == 1_811_851_200);
}
