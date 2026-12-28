//! Key exchange: X25519 and secp256r1. Changes from upstream: the private key is made from
//! the caller's random function (an error, not a panic, when there is none); secp384r1 is
//! not offered; no `paste`.
use alloc::boxed::Box;

use crate::Entropy;
use rustls::crypto::{ActiveKeyExchange, SharedSecret, SupportedKxGroup};

#[derive(Debug)]
pub struct X25519(pub(crate) Entropy);

impl SupportedKxGroup for X25519 {
    fn name(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::X25519
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let mut seed = [0u8; 32];
        self.0.fill(&mut seed).map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        let priv_key = x25519_dalek::StaticSecret::from(seed);
        let pub_key = (&priv_key).into();
        Ok(Box::new(X25519KeyExchange { priv_key, pub_key }))
    }
}

/// The shared secret of `priv_key` and the peer's share. Used by the key exchange and by the
/// known-answer tests, so that what is tested is what runs.
pub(crate) fn x25519_shared(priv_key: &x25519_dalek::StaticSecret, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
    let peer_array: [u8; 32] = peer
        .try_into()
        .map_err(|_| rustls::Error::from(rustls::PeerMisbehaved::InvalidKeyShare))?;
    let secret = priv_key.diffie_hellman(&peer_array.into());
    // RFC 7748 section 6.1 makes a check for the all-zero output a MAY, RFC 8446 section 7.4.2 says
    // it SHOULD be done (a peer's share of low order gives a secret anyone can compute).
    if secret.as_bytes().iter().all(|b| *b == 0) {
        return Err(rustls::PeerMisbehaved::InvalidKeyShare.into());
    }
    Ok(secret.as_ref().into())
}

struct X25519KeyExchange {
    priv_key: x25519_dalek::StaticSecret,
    pub_key: x25519_dalek::PublicKey,
}

impl ActiveKeyExchange for X25519KeyExchange {
    fn complete(self: Box<X25519KeyExchange>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        x25519_shared(&self.priv_key, peer)
    }

    fn pub_key(&self) -> &[u8] {
        self.pub_key.as_bytes()
    }

    fn group(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::X25519
    }
}

#[derive(Debug)]
pub struct SecP256R1(pub(crate) Entropy);

impl SupportedKxGroup for SecP256R1 {
    fn name(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::secp256r1
    }

    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        use crypto_common::Generate;
        let mut rng = self.0;
        let priv_key = p256::ecdh::EphemeralSecret::try_generate_from_rng(&mut rng)
            .map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        let pub_key: p256::PublicKey = (&priv_key).into();
        Ok(Box::new(P256KeyExchange { priv_key, pub_key: pub_key.to_sec1_bytes() }))
    }
}

/// The peer's share: RFC 8446 section 4.2.8.2 says an uncompressed point and nothing else, so 65 bytes
/// that start with 0x04 (not a compressed point of 33 bytes, not the "hybrid" 0x06 and 0x07), and a
/// point on the curve (not the point at infinity), else an error. Upstream took any SEC1 encoding.
/// Used by the key exchange and the known-answer tests.
pub(crate) fn p256_peer(peer: &[u8]) -> Result<p256::PublicKey, rustls::Error> {
    if peer.len() != 65 || peer.first() != Some(&4) {
        return Err(rustls::PeerMisbehaved::InvalidKeyShare.into());
    }
    p256::PublicKey::from_sec1_bytes(peer).map_err(|_| rustls::Error::from(rustls::PeerMisbehaved::InvalidKeyShare))
}

struct P256KeyExchange {
    priv_key: p256::ecdh::EphemeralSecret,
    pub_key: Box<[u8]>,
}

impl ActiveKeyExchange for P256KeyExchange {
    fn complete(self: Box<P256KeyExchange>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let their_pub = p256_peer(peer)?;
        Ok(self.priv_key.diffie_hellman(&their_pub).raw_secret_bytes().as_slice().into())
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> rustls::NamedGroup {
        rustls::NamedGroup::secp256r1
    }
}

