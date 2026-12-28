//! A hostile server against the whole client (`nacre_tls::get`), with a provider whose records are not
//! encrypted (it is made here, and the library has it only when built with `test-provider`): so that
//! the fuzzer's bytes are what the handshake parser, the state machine and the driving loop read,
//! not a ciphertext they would reject. The ServerHello is made right (it echoes the ClientHello's
//! session id); the input is then cut into records: two bytes of length, a byte of inner type, the
//! payload. Nothing may panic, memory is bounded by the limits, and an answer the server did not give
//! must never be taken for one.
//!
//! Run with `cargo +nightly fuzz run tls_records` from the repository root.
#![no_main]

use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use nacre_tls::{Clock, Config, Io, IoError, Limits};
use rustls::crypto::cipher::{
    AeadKey, InboundOpaqueMessage, InboundPlainMessage, Iv, MessageDecrypter, MessageEncrypter, OutboundOpaqueMessage,
    OutboundPlainMessage, PrefixedPayload, Tls13AeadAlgorithm, UnsupportedOperationError,
};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuiteCommon, ConnectionTrafficSecrets, ContentType, ProtocolVersion, SupportedCipherSuite, Tls13CipherSuite};

/// Records with the inner content type at the end and nothing else: no key, no tag.
struct Identity;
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

static IDENTITY: Identity = Identity;

fn fill(b: &mut [u8]) -> bool {
    b.iter_mut().enumerate().for_each(|(i, x)| *x = (i as u8).wrapping_mul(7).wrapping_add(13));
    true
}

struct Fixed;
impl Clock for Fixed {
    fn unix_time(&self) -> Option<u64> {
        Some(1_811_851_200)
    }
    fn source(&self) -> &str {
        "fuzz"
    }
}

fn config() -> &'static Config {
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

/// What the client says first, which does not change from one run to the next.
fn client_hello() -> &'static [u8] {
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
fn server_hello(hello: &[u8], random: [u8; 32], key: [u8; 32]) -> Option<Vec<u8>> {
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

fuzz_target!(|data: &[u8]| {
    let hello = client_hello();
    if data.len() < 66 {
        return;
    }
    let (random, rest) = data.split_at(32);
    let (key, rest) = rest.split_at(32);
    let (chunk, mut rest) = rest.split_first().unwrap();
    let Some(mut stream) = server_hello(hello, random.try_into().unwrap(), key.try_into().unwrap()) else { return };
    // The rest, as records of the inner kind and size the input says.
    while rest.len() >= 3 {
        let n = ((usize::from(rest[0]) << 8 | usize::from(rest[1])) % 1500).min(rest.len() - 3);
        let typ = rest[2];
        let payload = &rest[3..3 + n];
        stream.extend_from_slice(&[0x17, 3, 3, ((n + 1) >> 8) as u8, (n + 1) as u8]);
        stream.extend_from_slice(payload);
        stream.push(typ);
        rest = &rest[3 + n..];
    }
    let mut io = Script { data: stream, at: 0, clock: 0, chunk: 1 + usize::from(*chunk) * 7 };
    let mut got = 0usize;
    let r = nacre_tls::get(config(), "good.test", &mut io, b"GET / HTTP/1.1\r\n\r\n", &Limits::DEFAULT, &mut |b| {
        got += b.len();
        true
    });
    // Nobody signed anything: there is no certificate the roots (none) would take, so no answer.
    assert!(r.is_err() && got == 0, "an answer from nothing: {r:?} {got}");
});
