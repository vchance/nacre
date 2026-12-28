//! The crypto provider of `nacre-tls`: our cut of `rustls-rustcrypto` 0.1.0-pre.0
//! (see `CUT.md` next to `Cargo.toml` for what was cut, changed, and why).
//!
//! TLS 1.3 client only: AES-128-GCM, AES-256-GCM and ChaCha20-Poly1305; SHA-256 and
//! SHA-384, HMAC, HKDF; key exchange X25519 and secp256r1; **verification only** of
//! ECDSA P-256 and P-384 and of RSA PKCS#1 v1.5 and PSS. No signing, no private keys, no
//! Ed25519, no QUIC, no TLS 1.2.
//!
//! Random bytes come from one function the caller gives to [`provider`]. It says `false`
//! when there is no good source; every use then fails with an error, never a panic and
//! never a weak value.
#![no_std]
#![forbid(unsafe_code)]
#![warn(clippy::unwrap_used, clippy::panic, clippy::expect_used, clippy::indexing_slicing)]
// The cfgs below are the crypto crates', set by the config; rustc does not know them.
#![allow(unexpected_cfgs)]

// The three bare targets are built with the portable backends of the crypto crates
// (docs/third-party.md): a cfg that is lost (a RUSTFLAGS in the environment replaces the
// config's) would give vector code, which a bare target must not have. Nothing else notices
// a lost cfg for these five and the one of curve25519-dalek, so this does.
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
    "the portable-backend cfgs of tls/.cargo/config.toml are not all set (a RUSTFLAGS in the environment \
     replaces them): the build would have vector code in it"
);


extern crate alloc;

use alloc::boxed::Box;
use alloc::sync::Arc;

use rustls::crypto::{CipherSuiteCommon, CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom};
use rustls::{CipherSuite, SupportedCipherSuite, Tls13CipherSuite};

pub mod aead;
pub mod hash;
pub mod kat;
pub mod hmac;
pub mod kx;
pub mod verify;

/// Where random bytes come from. Returns `false` if the system's generator is not seeded
/// (or failed): then nothing is made from it.
pub type Fill = fn(&mut [u8]) -> bool;

/// The `rand_core` face of a [`Fill`].
#[derive(Clone, Copy)]
pub struct Entropy(pub Fill);

/// "No good random source."
#[derive(Debug)]
pub struct NoEntropy;

impl core::fmt::Display for NoEntropy {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("no good random source")
    }
}
impl core::error::Error for NoEntropy {}

impl Entropy {
    pub(crate) fn fill(&self, dst: &mut [u8]) -> Result<(), NoEntropy> {
        if (self.0)(dst) { Ok(()) } else { Err(NoEntropy) }
    }
}

impl rand_core::TryRng for Entropy {
    type Error = NoEntropy;
    fn try_next_u32(&mut self) -> Result<u32, NoEntropy> {
        let mut b = [0; 4];
        self.fill(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn try_next_u64(&mut self) -> Result<u64, NoEntropy> {
        let mut b = [0; 8];
        self.fill(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), NoEntropy> {
        self.fill(dst)
    }
}
impl rand_core::TryCryptoRng for Entropy {}

#[derive(Debug)]
struct Random(Entropy);

impl core::fmt::Debug for Entropy {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Entropy")
    }
}

impl SecureRandom for Random {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), GetRandomFailed> {
        self.0.fill(bytes).map_err(|_| GetRandomFailed)
    }
}

/// A client proves nothing of itself, so no private key is ever loaded.
#[derive(Debug)]
struct NoKeys;

impl KeyProvider for NoKeys {
    fn load_private_key(
        &self,
        _key_der: pki_types::PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn rustls::sign::SigningKey>, rustls::Error> {
        Err(rustls::Error::General("this provider holds no private keys".into()))
    }
}

/// The provider. `rustls` wants `&'static` objects for the random source and the key
/// exchange groups, and these hold the function they draw from, so each call leaks a few
/// dozen bytes: make one provider for each process, not one for each connection.
pub fn provider(entropy: Fill) -> CryptoProvider {
    let e = Entropy(entropy);
    let random: &'static Random = Box::leak(Box::new(Random(e)));
    let x25519: &'static kx::X25519 = Box::leak(Box::new(kx::X25519(e)));
    let p256: &'static kx::SecP256R1 = Box::leak(Box::new(kx::SecP256R1(e)));
    CryptoProvider {
        cipher_suites: alloc::vec![TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256],
        kx_groups: alloc::vec![x25519, p256],
        signature_verification_algorithms: verify::ALGORITHMS,
        secure_random: random,
        key_provider: &NoKeys,
    }
}

/// AES-GCM may protect 2^24 records under one key (RFC 8446 section 5.5); rustls asks for a key
/// update before that. Upstream says `u64::MAX` for every suite.
const AES_GCM_LIMIT: u64 = 1 << 24;

pub const TLS13_AES_128_GCM_SHA256: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_128_GCM_SHA256,
        hash_provider: hash::SHA256,
        confidentiality_limit: AES_GCM_LIMIT,
    },
    hkdf_provider: &rustls::crypto::tls13::HkdfUsingHmac(hmac::SHA256),
    aead_alg: &aead::gcm::Tls13Aes128Gcm,
    quic: None,
});

pub const TLS13_AES_256_GCM_SHA384: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_256_GCM_SHA384,
        hash_provider: hash::SHA384,
        confidentiality_limit: AES_GCM_LIMIT,
    },
    hkdf_provider: &rustls::crypto::tls13::HkdfUsingHmac(hmac::SHA384),
    aead_alg: &aead::gcm::Tls13Aes256Gcm,
    quic: None,
});

pub const TLS13_CHACHA20_POLY1305_SHA256: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        hash_provider: hash::SHA256,
        confidentiality_limit: u64::MAX,
    },
    hkdf_provider: &rustls::crypto::tls13::HkdfUsingHmac(hmac::SHA256),
    aead_alg: &aead::chacha20::Chacha20Poly1305,
    quic: None,
});
