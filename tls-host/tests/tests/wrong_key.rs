//! A key of the wrong length makes a cipher that refuses everything: it never seals under a key of
//! zeros (`nacre_tls_provider::aead`).
use nacre_tls_provider::aead::chacha20::Chacha20Poly1305;
use nacre_tls_provider::aead::gcm::{Tls13Aes128Gcm, Tls13Aes256Gcm};
use rustls::crypto::cipher::{
    AeadKey, Iv, MessageEncrypter, OutboundChunks, OutboundPlainMessage, Tls13AeadAlgorithm,
};
use rustls::{ContentType, ProtocolVersion};

fn seal(encrypter: &mut dyn MessageEncrypter) -> Result<(), rustls::Error> {
    let message = OutboundPlainMessage {
        typ: ContentType::ApplicationData,
        version: ProtocolVersion::TLSv1_3,
        payload: OutboundChunks::Single(b"secret"),
    };
    encrypter.encrypt(message, 0).map(drop)
}

fn key() -> AeadKey {
    AeadKey::from([7u8; 32])
}

#[test]
fn a_key_of_the_right_length_seals() {
    for algorithm in [&Tls13Aes256Gcm as &dyn Tls13AeadAlgorithm, &Chacha20Poly1305] {
        let mut encrypter = algorithm.encrypter(key(), Iv::from([1u8; 12]));
        assert!(seal(&mut *encrypter).is_ok());
    }
}

/// A key of 32 bytes is the wrong length for AES-128: no cipher is made, and nothing is sealed
/// under a key of zeros.
#[test]
fn a_key_of_the_wrong_length_seals_nothing() {
    let mut encrypter = Tls13Aes128Gcm.encrypter(key(), Iv::from([1u8; 12]));
    assert!(matches!(seal(&mut *encrypter), Err(rustls::Error::EncryptError)));
}

#[test]
fn no_cipher_is_made_from_a_key_of_the_wrong_length() {
    use aes_gcm::Aes128Gcm;
    use nacre_tls_provider::aead::new_aead;
    for length in [0, 5, 15, 17, 32] {
        assert!(new_aead::<Aes128Gcm>(&vec![7u8; length]).is_none(), "{length} bytes");
    }
    assert!(new_aead::<Aes128Gcm>(&[7u8; 16]).is_some());
}
