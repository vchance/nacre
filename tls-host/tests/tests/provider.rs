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

/// A `Certificate` message (handshake type 11) of `entries` certificates of the given sizes, with a request context and extensions.
fn certificate_message(context: usize, entries: &[(usize, usize)]) -> Vec<u8> {
    let mut list = Vec::new();
    for &(cert, ext) in entries {
        list.extend([(cert >> 16) as u8, (cert >> 8) as u8, cert as u8]);
        list.extend(std::iter::repeat_n(0x30u8, cert));
        list.extend([(ext >> 8) as u8, ext as u8]);
        list.extend(std::iter::repeat_n(0u8, ext));
    }
    let mut body = vec![context as u8];
    body.extend(std::iter::repeat_n(7u8, context));
    body.extend([(list.len() >> 16) as u8, (list.len() >> 8) as u8, list.len() as u8]);
    body.extend(list);
    let mut out = vec![11, (body.len() >> 16) as u8, (body.len() >> 8) as u8, body.len() as u8];
    out.extend(body);
    out
}

#[test]
fn a_chain_is_limited_in_its_number_of_certificates_however_the_records_cut_it() {
    use nacre_tls_provider::aead::chain::{Chain, MOST};
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for count in [0, 1, 2, 5, MOST - 1, MOST, MOST + 1, MOST + 2, 200, 10_500] {
        for round in 0..6 {
            let entries: Vec<(usize, usize)> = (0..count).map(|_| ((rng.next() % 9) as usize + (round == 0) as usize, (rng.next() % 5) as usize)).collect();
            let message = certificate_message((rng.next() % 4) as usize, &entries);
            // Another message before it and one after it, as a record may hold several.
            let mut stream = vec![8, 0, 0, 2, 0, 0];
            stream.extend(&message);
            stream.extend([20, 0, 0, 3, 1, 2, 3]);
            // Cut into records of any size, one byte long ones among them.
            let mut chain = Chain::new();
            let (mut at, mut verdict) = (0, Ok(()));
            while at < stream.len() && verdict.is_ok() {
                let n = match rng.next() % 3 { 0 => 1, 1 => (rng.next() % 40) as usize + 1, _ => (rng.next() % 3000) as usize + 1 };
                let end = (at + n).min(stream.len());
                verdict = chain.feed(&stream[at..end]);
                at = end;
            }
            assert_eq!(verdict.is_ok(), count <= MOST, "{count} certificates, records cut at random");
        }
    }
}

#[test]
fn a_chain_of_the_most_is_followed_by_messages_that_are_not_counted_again() {
    use nacre_tls_provider::aead::chain::{Chain, MOST};
    let mut chain = Chain::new();
    let entries = vec![(10usize, 3usize); MOST];
    for _ in 0..5 {
        assert!(chain.feed(&certificate_message(0, &entries)).is_ok());
    }
    // Other kinds of message, large and small, are only skipped (not parsed): one at the limit of its kind.
    let mut other = vec![15, 0, 0x08, 0x00];
    other.extend(vec![0u8; 0x800]);
    assert!(chain.feed(&other).is_ok());
    assert!(chain.feed(&[0, 0, 0, 1, 0]).is_ok());
    assert!(chain.feed(&certificate_message(0, &entries)).is_ok());
    assert!(chain.feed(&certificate_message(0, &vec![(1, 0); MOST + 1])).is_err());
}

/// Bytes that are not a message at all: the filter does not panic, whatever it is fed.
#[test]
fn the_chain_filter_does_not_panic_on_noise() {
    use nacre_tls_provider::aead::chain::Chain;
    let mut rng = Rng(77);
    for _ in 0..2000 {
        let mut chain = Chain::new();
        for _ in 0..8 {
            let mut bytes = rng.upto(400);
            if rng.next() % 2 == 0 && bytes.len() > 4 {
                bytes[0] = 11;
            }
            let _ = chain.feed(&bytes);
        }
    }
}

/// The message that is `kind` with `len` bytes of body (a header and zeros).
fn message_of(kind: u8, len: usize) -> Vec<u8> {
    let mut out = vec![kind, (len >> 16) as u8, (len >> 8) as u8, len as u8];
    out.extend(vec![0u8; len]);
    out
}

#[test]
fn every_kind_of_message_but_a_certificate_is_limited_in_size_by_its_kind_however_the_records_cut_it() {
    use nacre_tls_provider::aead::chain::{Chain, body_most};
    // (type, the most that is taken): CertificateRequest, EncryptedExtensions, CertificateVerify, Finished, NewSessionTicket, KeyUpdate, others.
    for kind in [13u8, 8, 15, 20, 4, 24, 1, 2, 5, 22] {
        let most = body_most(kind);
        for (len, ok) in [(0, false), (1, true), (most / 2, true), (most, true), (most + 1, false), (0xffff, false)] {
            let mut chain = Chain::new();
            let stream = message_of(kind, len);
            let mut rng = Rng(u64::from(kind) * 31 + len as u64);
            let (mut at, mut verdict) = (0, Ok(()));
            while at < stream.len() && verdict.is_ok() {
                let end = (at + (rng.next() % 5000) as usize + 1).min(stream.len());
                verdict = chain.feed(&stream[at..end]);
                at = end;
            }
            assert_eq!(verdict.is_ok(), ok, "type {kind}, {len} bytes (most {most})");
        }
    }
    // A normal CertificateRequest: a context of none, an extension of signature schemes and one of 40 authorities of 100 bytes, 4.3 KiB.
    let mut chain = Chain::new();
    assert!(chain.feed(&message_of(13, 4_300)).is_ok());
    // The limits are those of a sound server's messages (docs/design-tls.md).
    assert!(body_most(13) >= 8 * 1024 && body_most(15) >= 1100 && body_most(20) >= 48 && body_most(8) >= 1024);
}

#[test]
fn one_certificate_entry_of_very_many_extensions_is_refused() {
    use nacre_tls_provider::aead::chain::{Chain, EXTENSIONS_BYTES_MOST, EXTENSIONS_MOST};
    // An entry whose extensions are `n` of one byte of body each (5 bytes each): about 13 000 inside 64 KiB, an allocation each in rustls.
    let entry = |n: usize, body: usize| -> Vec<u8> {
        let mut ext = Vec::new();
        for _ in 0..n {
            ext.extend([0, 0xfe, (body >> 8) as u8, body as u8]);
            ext.extend(vec![1u8; body]);
        }
        let mut list = vec![0, 0, 1, 0x30, (ext.len() >> 8) as u8, ext.len() as u8];
        list.extend(ext);
        let mut out = vec![11];
        let len = list.len() + 4;
        out.extend([(len >> 16) as u8, (len >> 8) as u8, len as u8, 0, (list.len() >> 16) as u8, (list.len() >> 8) as u8, list.len() as u8]);
        out.extend(list);
        out
    };
    for (n, body, ok) in [(0, 0, true), (1, 3000, true), (EXTENSIONS_MOST, 10, true), (EXTENSIONS_MOST + 1, 1, false), (13_000, 1, false), (3, 0, true)] {
        let mut chain = Chain::new();
        let message = entry(n, body);
        let mut verdict = Ok(());
        for piece in message.chunks(7) {
            verdict = verdict.and_then(|()| chain.feed(piece));
        }
        assert_eq!(verdict.is_ok(), ok, "{n} extensions of {body} bytes");
    }
    // The bytes of extensions of one entry are limited too: 1 more than the limit, in one extension (the length is read, nothing is kept).
    let mut chain = Chain::new();
    let mut message = entry(1, 0);
    // Rewrite the length of the extensions of the only entry to one over the limit.
    let at = 4 + 1 + 3 + 3 + 1;
    message[at] = ((EXTENSIONS_BYTES_MOST + 1) >> 8) as u8;
    message[at + 1] = (EXTENSIONS_BYTES_MOST + 1) as u8;
    assert!(chain.feed(&message).is_err());
}

#[test]
fn an_empty_handshake_message_is_refused_whatever_its_kind_and_however_the_records_cut_it() {
    use nacre_tls_provider::aead::chain::Chain;
    // No message of a TLS 1.3 server has an empty body (a Finished has the hash, a KeyUpdate a byte, the lists have their lengths).
    for kind in [0u8, 1, 2, 4, 8, 11, 13, 15, 20, 24, 255] {
        for cut in 1..=4 {
            let message = message_of(kind, 0);
            let mut chain = Chain::new();
            let verdict = message.chunks(cut).fold(Ok(()), |v, piece| v.and_then(|()| chain.feed(piece)));
            assert!(verdict.is_err(), "type {kind}, cut in {cut}");
            assert!(chain.feed(&[1]).is_err(), "and it stays refused");
        }
    }
}

#[test]
fn a_record_full_of_small_messages_is_refused_and_many_records_of_few_are_not() {
    use nacre_tls_provider::aead::chain::{Chain, RECORD_MESSAGES_MOST, Violation};
    // A KeyUpdate of its one byte, the smallest message there is.
    let small = [24, 0, 0, 1, 0];
    assert_eq!(Chain::new().feed(&small.repeat(RECORD_MESSAGES_MOST)), Ok(()));
    let mut chain = Chain::new();
    assert_eq!(chain.feed(&small.repeat(RECORD_MESSAGES_MOST + 1)), Err(Violation::Big));
    assert_eq!(chain.feed(&small), Err(Violation::Big), "and it stays refused");
    assert_eq!(Chain::new().feed(&small.repeat(3_200)), Err(Violation::Big));
    // The count is that of a record: a connection may go on for long.
    let mut chain = Chain::new();
    for _ in 0..1_000 {
        assert_eq!(chain.feed(&small.repeat(5)), Ok(()));
    }
}
