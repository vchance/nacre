//! The provider on its own: it does not panic on what a peer can send, and its cipher suites say
//! the numbers they should.
use nacre_tls_provider::{provider, verify};
use rustls::crypto::cipher::{AeadKey, Iv, MessageDecrypter, InboundOpaqueMessage};
use rustls::{ContentType, ProtocolVersion};

fn fill(b: &mut [u8]) -> bool {
    b.iter_mut().enumerate().for_each(|(i, x)| *x = i as u8);
    true
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    fn upto(&mut self, n: u64) -> Vec<u8> {
        let k = (self.next() % n) as usize;
        self.bytes(k)
    }
}

#[test]
fn the_provider_offers_three_tls13_suites_and_two_groups_and_no_keys() {
    let p = provider(fill);
    assert_eq!(p.cipher_suites.len(), 3);
    assert!(p.cipher_suites.iter().all(|s| s.tls13().is_some()), "no TLS 1.2 suite");
    assert_eq!(p.kx_groups.len(), 2);
    assert!(p.key_provider.load_private_key(rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(vec![1u8; 40]))).is_err());
}

#[test]
fn verification_does_not_panic_on_any_input() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let algs: Vec<_> = verify::ALGORITHMS.all.to_vec();
    assert!(algs.len() >= 6);
    for round in 0..2000 {
        let key = rng.upto(600);
        let msg = rng.upto(100);
        let sig = rng.upto(600);
        for a in &algs {
            // Whatever they are, a random key, message and signature are not a valid one.
            assert!(a.verify_signature(&key, &msg, &sig).is_err(), "round {round}");
        }
    }
    // Keys that are a bit nearer to valid: a P-256 point prefix, a DER sequence.
    let mut key = vec![4u8];
    key.extend(rng.bytes(64));
    for a in &algs {
        assert!(a.verify_signature(&key, b"m", &[0x30, 0x06, 0x02, 0x01, 1, 0x02, 0x01, 1]).is_err());
        assert!(a.verify_signature(&[0x30, 0x82, 0xff, 0xff], b"m", &[]).is_err());
    }
}

#[test]
fn the_record_layer_does_not_panic_on_any_record_and_opens_none_it_did_not_make() {
    let p = provider(fill);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for suite in &p.cipher_suites {
        let t13 = suite.tls13().unwrap();
        let key = AeadKey::from([7u8; 32]);
        let mut dec: Box<dyn MessageDecrypter> = t13.aead_alg.decrypter(key, Iv::from([9u8; 12]));
        for seq in 0..500u64 {
            let mut payload = rng.upto(300);
            let m = InboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, &mut payload);
            assert!(dec.decrypt(m, seq).is_err());
        }
    }
}

#[test]
fn rsa_keys_outside_2048_to_8192_bits_are_refused() {
    use rsa::pkcs1::EncodeRsaPublicKey;
    use rsa::signature::{SignatureEncoding, Signer};
    let alg = verify::rsa::RSA_PKCS1_SHA256;
    let mut rng = rand::thread_rng();
    let msg = b"a message to sign";
    for (bits, ok) in [(1024usize, false), (2048, true)] {
        let key = rsa::RsaPrivateKey::new(&mut rng, bits).unwrap();
        let signer = rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(key.clone());
        let sig = signer.sign(msg).to_bytes();
        let public = key.to_public_key().to_pkcs1_der().unwrap();
        let got = alg.verify_signature(public.as_bytes(), msg, &sig);
        assert_eq!(got.is_ok(), ok, "a {bits}-bit key: {got:?}");
    }
}
