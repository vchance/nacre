//! The certificate checks against a chain that is nearly right: the input says which bytes of a good
//! chain (a root, an intermediate, a leaf for `good.test`, in `tls_seed.bin`) to change and how many
//! certificates to send. The checks must come back with an answer, never panic; and a chain the input
//! did not change must be accepted (so the target does reach the checks).
//!
//! The same for the proof of the key (`verify_tls13_signature`) with a signature the input makes.
//!
//! Run with `cargo +nightly fuzz run tls_chain` from the repository root.
#![no_main]

use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::RootCertStore;

static SEED: &[u8] = include_bytes!("../tls_seed.bin");

/// 2027-06-01 12:00 UTC.
const NOW: u64 = 1_811_851_200;

fn certs() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 2 <= SEED.len() {
        let n = u16::from_be_bytes([SEED[at], SEED[at + 1]]) as usize;
        out.push(SEED[at + 2..at + 2 + n].to_vec());
        at += 2 + n;
    }
    out
}

fn verifier() -> &'static Arc<WebPkiServerVerifier> {
    static V: OnceLock<Arc<WebPkiServerVerifier>> = OnceLock::new();
    V.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(certs()[0].clone())).unwrap();
        // The provider leaks its random source and key groups on purpose
        // (`nacre_tls_provider::provider`: rustls wants `&'static`), once for
        // the process. The verifier keeps only its algorithms and lets the
        // provider go, so the leak checker finds the three objects with
        // nothing pointing at them: this keeps the provider in a static, and
        // they stay reachable, as in a program that holds its provider.
        static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
        let provider = PROVIDER.get_or_init(|| {
            Arc::new(nacre_tls_provider::provider(|b| {
                b.iter_mut().enumerate().for_each(|(i, x)| *x = i as u8);
                true
            }))
        });
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().unwrap()
    })
}

fuzz_target!(|data: &[u8]| {
    let all = certs(); // root, intermediate, leaf
    let mut chain = vec![all[2].clone(), all[1].clone()];
    let Some((&keep, rest)) = data.split_first() else { return };
    let keep = (keep % 4) as usize; // how many intermediates to send (0 to 3; 2 sends the intermediate twice)
    chain.truncate(1 + keep.min(2));
    if keep == 3 {
        chain.push(all[0].clone());
    }
    let mut changed = 0;
    let (edits, tail) = rest.split_at(rest.len().min(3 * 8));
    for e in edits.chunks_exact(3) {
        let which = e[0] as usize % chain.len();
        let c = &mut chain[which];
        let at = (u16::from(e[1]) << 8 | u16::from(e[2])) as usize % c.len();
        c[at] ^= e[0] | 1;
        changed += 1;
    }
    let end = CertificateDer::from(chain[0].clone());
    let inter: Vec<CertificateDer<'_>> = chain[1..].iter().map(|c| CertificateDer::from(c.clone())).collect();
    let name = ServerName::try_from("good.test").unwrap();
    let r = verifier().verify_server_cert(&end, &inter, &name, &[], UnixTime::since_unix_epoch(std::time::Duration::from_secs(NOW)));
    if changed == 0 && keep == 1 {
        assert!(r.is_ok(), "the good chain was refused: {r:?}");
    }
    // The signature algorithms on their own: a key and a signature of the input's making (the proof of
    // the server's key is checked with these, over a key from a certificate).
    let (pick, tail) = tail.split_first().map_or((0, &[][..]), |(p, t)| (*p, t));
    let (klen, tail) = tail.split_first().map_or((0, &[][..]), |(k, t)| (*k as usize, t));
    let (key, sig) = tail.split_at(klen.min(tail.len()));
    let algs = nacre_tls_provider::verify::ALGORITHMS.all;
    let _ = algs[pick as usize % algs.len()].verify_signature(key, b"the transcript", sig);
});
