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

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match content.len() {
        n if n < 128 => out.push(n as u8),
        n if n < 256 => out.extend([0x81, n as u8]),
        n if n < 65_536 => out.extend([0x82, (n >> 8) as u8, n as u8]),
        _ => unreachable!(),
    }
    out.extend_from_slice(content);
    out
}

fn der_uint(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    if bytes.first().is_some_and(|b| b & 0x80 != 0) {
        v.push(0);
    }
    v.extend_from_slice(bytes);
    der(2, &v)
}

/// A key whose modulus is a prime: 2^bits - 1 for a Mersenne exponent (so the private exponent is easy to find, with no
/// search for primes), and a good PKCS#1 v1.5 signature with it. The size check is then the only thing that tells these
/// keys apart: the signature is right for each.
fn mersenne_key_and_signature(bits: u32, msg: &[u8]) -> (Vec<u8>, Vec<u8>) {
    use num_bigint_dig::{BigInt, BigUint, ModInverse};
    use sha2::{Digest, Sha256};
    let n = (BigUint::from(1u8) << bits as usize) - 1u8;
    let e = BigUint::from(65_537u32);
    let phi = &n - 1u8;
    let d: BigInt = e.clone().mod_inverse(&phi).expect("65537 is prime and does not divide n - 1");
    let d = d.to_biguint().expect("positive");
    let k = (bits as usize).div_ceil(8);
    let mut em = vec![0u8, 1];
    let info = [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];
    em.resize(k - info.len() - 32 - 1, 0xff);
    em.push(0);
    em.extend_from_slice(&info);
    em.extend_from_slice(&Sha256::digest(msg));
    assert_eq!(em.len(), k);
    let s = BigUint::from_bytes_be(&em).modpow(&d, &n);
    let mut sig = s.to_bytes_be();
    while sig.len() < k {
        sig.insert(0, 0);
    }
    let public = der(0x30, &[der_uint(&n.to_bytes_be()), der_uint(&[1, 0, 1])].concat());
    (public, sig)
}

#[test]
fn the_size_of_an_rsa_key_decides_with_a_good_signature_on_both_sides_of_each_limit() {
    let alg = verify::rsa::RSA_PKCS1_SHA256;
    let msg = b"a message to sign";
    // 1279 bits: the rsa crate takes it (it takes from 1024), we do not. 2203 and 4423: inside. 9689: above
    // 8192, which the rsa crate does not take either (see CUT.md: the two limits cannot be told apart).
    for (bits, ok) in [(1279u32, false), (2203, true), (4423, true), (9689, false)] {
        let (public, sig) = mersenne_key_and_signature(bits, msg);
        let got = alg.verify_signature(&public, msg, &sig);
        assert_eq!(got.is_ok(), ok, "a key of {bits} bits: {got:?}");
        // The signature is for this message and no other.
        assert!(alg.verify_signature(&public, b"another message", &sig).is_err(), "{bits}");
    }
}

#[test]
fn a_p256_key_share_is_one_uncompressed_point_and_nothing_else() {
    use rustls::crypto::SupportedKxGroup;
    let p = provider(fill);
    let group: &dyn SupportedKxGroup = p.kx_groups.iter().copied().find(|g| g.name() == rustls::NamedGroup::secp256r1).unwrap();
    // A peer's key: ours, from another exchange.
    let peer = group.start().unwrap();
    let share = peer.pub_key().to_vec();
    assert_eq!(share.len(), 65);
    assert_eq!(share[0], 4);
    let ours = || group.start().unwrap();
    assert!(ours().complete(&share).is_ok(), "an uncompressed point is taken");
    // The same point compressed (33 bytes, 02 or 03) and "hybrid" (06 or 07): refused, though they are the same point.
    let mut compressed = vec![if share[64] & 1 == 0 { 2 } else { 3 }];
    compressed.extend_from_slice(&share[1..33]);
    assert!(ours().complete(&compressed).is_err(), "a compressed point");
    for lead in [6u8, 7] {
        let mut hybrid = share.clone();
        hybrid[0] = lead;
        assert!(ours().complete(&hybrid).is_err(), "a hybrid point {lead}");
    }
    let mut zero_lead = share.clone();
    zero_lead[0] = 0;
    assert!(ours().complete(&zero_lead).is_err());
    assert!(ours().complete(&share[..64]).is_err());
    assert!(ours().complete(&[]).is_err());
    let mut off_curve = share.clone();
    off_curve[64] ^= 1;
    assert!(ours().complete(&off_curve).is_err(), "a point that is not on the curve");
}
