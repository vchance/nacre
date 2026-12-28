//! What the TLS fuzz targets share (`tls_records`, `tls_session`): a provider whose records are not
//! encrypted, a clock, a transport that reads from a script, and a ServerHello the client takes. All of it is
//! in the fuzz build only: the library has no such provider (`test-provider`, scripts/check-tls.py).
#![allow(dead_code)]

use std::sync::{Arc, OnceLock};

use nacre_tls::{Clock, Config, Io, IoError, Limits};
use rustls::crypto::cipher::{
    AeadKey, InboundOpaqueMessage, InboundPlainMessage, Iv, MessageDecrypter, MessageEncrypter, OutboundOpaqueMessage,
    OutboundPlainMessage, PrefixedPayload, Tls13AeadAlgorithm, UnsupportedOperationError,
};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuiteCommon, ConnectionTrafficSecrets, ContentType, ProtocolVersion, SupportedCipherSuite, Tls13CipherSuite};

/// Records with the inner content type at the end and nothing else: no key, no tag.
pub struct Identity;
struct Seal;
struct Open;

impl Tls13AeadAlgorithm for Identity {
    fn encrypter(&self, _: AeadKey, _: Iv) -> Box<dyn MessageEncrypter> {
        Box::new(Seal)
    }
    fn decrypter(&self, _: AeadKey, _: Iv) -> Box<dyn MessageDecrypter> {
        Box::new(Open)
    }
    fn key_len(&self) -> usize {
        16
    }
    fn extract_keys(&self, _: AeadKey, _: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Err(UnsupportedOperationError)
    }
}

impl MessageEncrypter for Seal {
    fn encrypt(&mut self, m: OutboundPlainMessage<'_>, _: u64) -> Result<OutboundOpaqueMessage, rustls::Error> {
        let mut payload = PrefixedPayload::with_capacity(m.payload.len() + 1);
        payload.extend_from_chunks(&m.payload);
        payload.extend_from_slice(&m.typ.to_array());
        Ok(OutboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, payload))
    }
    fn encrypted_payload_len(&self, n: usize) -> usize {
        n + 1
    }
}

impl MessageDecrypter for Open {
    fn decrypt<'a>(&mut self, m: InboundOpaqueMessage<'a>, _: u64) -> Result<InboundPlainMessage<'a>, rustls::Error> {
        m.into_tls13_unpadded_message()
    }
}

pub static IDENTITY: Identity = Identity;

pub fn fill(b: &mut [u8]) -> bool {
    b.iter_mut().enumerate().for_each(|(i, x)| *x = (i as u8).wrapping_mul(7).wrapping_add(13));
    true
}

pub struct Fixed;
impl Clock for Fixed {
    fn unix_time(&self) -> Option<u64> {
        Some(1_811_851_200)
    }
    fn source(&self) -> &str {
        "fuzz"
    }
}

pub fn config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let base = nacre_tls_provider::provider(fill);
        let s = base.cipher_suites[0].tls13().unwrap(); // TLS_AES_128_GCM_SHA256: the suite whose id we send
        let suite: &'static Tls13CipherSuite = Box::leak(Box::new(Tls13CipherSuite {
            common: CipherSuiteCommon { suite: s.common.suite, hash_provider: s.common.hash_provider, confidentiality_limit: u64::MAX },
            hkdf_provider: s.hkdf_provider,
            aead_alg: &IDENTITY,
            quic: None,
        }));
        let provider = CryptoProvider { cipher_suites: vec![SupportedCipherSuite::Tls13(suite)], ..base };
        Config::with_test_provider(provider, &[], Arc::new(Fixed)).unwrap()
    })
}

/// HMAC that makes zeros whatever the key and the message: with it every secret of the key schedule is a
/// known one and a Finished message is 32 zero bytes, so the fuzzer's "server" can finish a handshake it cannot
/// compute. In the fuzz build only (see the header).
struct ZeroHmac;
struct ZeroKey;
impl rustls::crypto::hmac::Hmac for ZeroHmac {
    fn with_key(&self, _: &[u8]) -> Box<dyn rustls::crypto::hmac::Key> {
        Box::new(ZeroKey)
    }
    fn hash_output_len(&self) -> usize {
        32
    }
}
impl rustls::crypto::hmac::Key for ZeroKey {
    fn sign_concat(&self, _: &[u8], _: &[&[u8]], _: &[u8]) -> rustls::crypto::hmac::Tag {
        rustls::crypto::hmac::Tag::new(&[0u8; 32])
    }
    fn tag_len(&self) -> usize {
        32
    }
}

/// A signature check that says yes to ECDSA P-256 with SHA-256 whatever the signature, so that the chain and the
/// CertificateVerify of a made-up server pass while the rest of the chain checks (names, dates, issuer, usage) stay.
#[derive(Debug)]
struct AcceptP256;
impl rustls::pki_types::SignatureVerificationAlgorithm for AcceptP256 {
    fn verify_signature(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<(), rustls::pki_types::InvalidSignature> {
        Ok(())
    }
    fn public_key_alg_id(&self) -> rustls::pki_types::AlgorithmIdentifier {
        rustls::pki_types::alg_id::ECDSA_P256
    }
    fn signature_alg_id(&self) -> rustls::pki_types::AlgorithmIdentifier {
        rustls::pki_types::alg_id::ECDSA_SHA256
    }
}
static ACCEPT_P256: AcceptP256 = AcceptP256;

/// The chain of `tls_seed.bin`: root, intermediate, leaf for `good.test`.
pub fn seed_certs() -> Vec<Vec<u8>> {
    static SEED: &[u8] = include_bytes!("tls_seed.bin");
    let mut out = Vec::new();
    let mut at = 0;
    while at + 2 <= SEED.len() {
        let n = u16::from_be_bytes([SEED[at], SEED[at + 1]]) as usize;
        out.push(SEED[at + 2..at + 2 + n].to_vec());
        at += 2 + n;
    }
    out
}

/// A configuration whose server can be made up by a script: records with no encryption, zero HMAC, signatures that
/// are accepted, and the root of the seed chain trusted. A handshake with the seed chain gets to the end.
pub fn session_config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let base = nacre_tls_provider::provider(fill);
        let s = base.cipher_suites[0].tls13().unwrap();
        let hkdf: &'static rustls::crypto::tls13::HkdfUsingHmac<'static> = Box::leak(Box::new(rustls::crypto::tls13::HkdfUsingHmac(&ZeroHmac)));
        let suite: &'static Tls13CipherSuite = Box::leak(Box::new(Tls13CipherSuite {
            common: CipherSuiteCommon { suite: s.common.suite, hash_provider: s.common.hash_provider, confidentiality_limit: u64::MAX },
            hkdf_provider: hkdf,
            aead_alg: &IDENTITY,
            quic: None,
        }));
        let algs: &'static [&'static dyn rustls::pki_types::SignatureVerificationAlgorithm] = Box::leak(Box::new([&ACCEPT_P256 as &dyn rustls::pki_types::SignatureVerificationAlgorithm]));
        let mapping: &'static [(rustls::SignatureScheme, &'static [&'static dyn rustls::pki_types::SignatureVerificationAlgorithm])] =
            Box::leak(Box::new([(rustls::SignatureScheme::ECDSA_NISTP256_SHA256, algs)]));
        let provider = CryptoProvider {
            cipher_suites: vec![SupportedCipherSuite::Tls13(suite)],
            signature_verification_algorithms: rustls::crypto::WebPkiSupportedAlgorithms { all: algs, mapping },
            ..base
        };
        let certs = seed_certs();
        Config::with_test_provider(provider, &[&certs[0]], Arc::new(Fixed)).unwrap()
    })
}

/// What the client says first, which does not change from one run to the next.
pub fn client_hello() -> &'static [u8] {
    static H: OnceLock<Vec<u8>> = OnceLock::new();
    H.get_or_init(|| {
        struct Capture(Vec<u8>);
        impl Io for Capture {
            fn now_ms(&mut self) -> u64 {
                0
            }
            fn read(&mut self, _: &mut [u8], _: u64) -> Result<usize, IoError> {
                Err(IoError::Failed)
            }
            fn write_all(&mut self, b: &[u8], _: u64) -> Result<(), IoError> {
                self.0.extend_from_slice(b);
                Ok(())
            }
        }
        let mut c = Capture(Vec::new());
        let _ = nacre_tls::get(config(), "good.test", &mut c, b"x", &Limits::DEFAULT, &mut |_| true);
        c.0
    })
}

/// A ServerHello that the client accepts as one: TLS 1.3, TLS_AES_128_GCM_SHA256, X25519 with `key`.
pub fn server_hello(hello: &[u8], random: [u8; 32], key: [u8; 32]) -> Option<Vec<u8>> {
    // record header (5), handshake header (4), version (2), random (32), session id length and id.
    let id_len = *hello.get(5 + 4 + 2 + 32)? as usize;
    let id = hello.get(5 + 4 + 2 + 32 + 1..5 + 4 + 2 + 32 + 1 + id_len)?;
    let mut body = vec![3, 3];
    body.extend_from_slice(&random);
    body.push(id_len as u8);
    body.extend_from_slice(id);
    body.extend_from_slice(&[0x13, 0x01, 0]);
    let mut ext = vec![0x00, 0x2b, 0, 2, 3, 4, 0x00, 0x33, 0, 36, 0x00, 0x1d, 0, 32];
    ext.extend_from_slice(&key);
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut hs = vec![2, 0, (body.len() >> 8) as u8, body.len() as u8];
    hs.extend_from_slice(&body);
    let mut rec = vec![0x16, 3, 3, (hs.len() >> 8) as u8, hs.len() as u8];
    rec.extend_from_slice(&hs);
    Some(rec)
}

pub struct Script {
    pub data: Vec<u8>,
    pub at: usize,
    pub clock: u64,
    pub chunk: usize,
    /// Writes the client made, and the size of the last.
    pub writes: usize,
    /// The size of each write, in order.
    pub sizes: Vec<usize>,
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
    fn write_all(&mut self, b: &[u8], _: u64) -> Result<(), IoError> {
        self.writes += 1;
        self.sizes.push(b.len());
        Ok(())
    }
}

