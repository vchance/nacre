//! Known-answer tests of every primitive in the provider, as a function a program can call:
//! `run_embedded()` runs a selection of cases, `run(name, text)` runs a file of any size.
//! The `tls` program calls it inside a boot, on the same LTO build that fetches; the host
//! tests call it with the whole of each file.
//!
//! The cases are not ours: Wycheproof (Apache-2.0), RFC 8448 and FIPS 180 examples, converted
//! to one line a case by `scripts/make-vectors.py` (see the header of each file in `kat/` and
//! `tls/vectors/`). Every kind of failure Wycheproof has is in the selection, the invalid
//! cases among them: a signature, tag or point that is wrong must be refused, and a case that
//! should be refused and is accepted is a failure of this test.
//!
//! What is tested is the code the provider calls: for the AEADs and X25519 and ECDH the crates
//! (the record layer is rustls and is tested by whole handshakes in the host tests); for
//! signatures, hashes, HMAC and HKDF the provider's own objects.
use alloc::string::String;
use alloc::vec::Vec;

use digest::Digest;
use pki_types::SignatureVerificationAlgorithm;
use rustls::crypto::tls13::Hkdf;

/// The selection that is part of every image: (name, text, what a run of it must come to). The counts are
/// fixed so that a case that starts or stops being skipped, accepted or refused is noticed: of the skipped
/// ones, an AES-GCM case with a nonce that is not 12 bytes or a 192-bit key (TLS has neither), a ChaCha20 case with a nonce
/// that is not 12 bytes (all invalid), and the one PKCS#1 case per RSA file that Wycheproof marks "acceptable"
/// (a missing NULL in the algorithm identifier).
pub const EMBEDDED: &[(&str, &str, Report)] = &[
    ("sha2", include_str!("../kat/sha2.kat"), Report { cases: 5, accepted: 5, refused: 0, skipped: 0 }),
    ("hmac-sha256", include_str!("../kat/hmac-sha256.kat"), Report { cases: 16, accepted: 5, refused: 11, skipped: 0 }),
    ("hmac-sha384", include_str!("../kat/hmac-sha384.kat"), Report { cases: 12, accepted: 4, refused: 8, skipped: 0 }),
    ("hkdf-sha256", include_str!("../kat/hkdf-sha256.kat"), Report { cases: 16, accepted: 15, refused: 1, skipped: 0 }),
    ("hkdf-sha384", include_str!("../kat/hkdf-sha384.kat"), Report { cases: 10, accepted: 9, refused: 1, skipped: 0 }),
    ("aes-gcm", include_str!("../kat/aes-gcm.kat"), Report { cases: 30, accepted: 9, refused: 5, skipped: 16 }),
    ("chacha20-poly1305", include_str!("../kat/chacha20-poly1305.kat"), Report { cases: 30, accepted: 24, refused: 5, skipped: 1 }),
    ("x25519", include_str!("../kat/x25519.kat"), Report { cases: 24, accepted: 13, refused: 11, skipped: 0 }),
    ("ecdh-p256", include_str!("../kat/ecdh-p256.kat"), Report { cases: 24, accepted: 19, refused: 5, skipped: 0 }),
    ("ecdsa-p256-sha256", include_str!("../kat/ecdsa-p256-sha256.kat"), Report { cases: 20, accepted: 8, refused: 12, skipped: 0 }),
    ("ecdsa-p384-sha256", include_str!("../kat/ecdsa-p384-sha256.kat"), Report { cases: 16, accepted: 6, refused: 10, skipped: 0 }),
    ("ecdsa-p384-sha384", include_str!("../kat/ecdsa-p384-sha384.kat"), Report { cases: 20, accepted: 8, refused: 12, skipped: 0 }),
    ("rsa-pkcs1-sha256", include_str!("../kat/rsa-pkcs1-sha256.kat"), Report { cases: 10, accepted: 1, refused: 8, skipped: 1 }),
    ("rsa-pkcs1-sha384", include_str!("../kat/rsa-pkcs1-sha384.kat"), Report { cases: 6, accepted: 1, refused: 4, skipped: 1 }),
    ("rsa-pkcs1-sha256-3072", include_str!("../kat/rsa-pkcs1-sha256-3072.kat"), Report { cases: 6, accepted: 1, refused: 4, skipped: 1 }),
    ("rsa-pss-sha256", include_str!("../kat/rsa-pss-sha256.kat"), Report { cases: 9, accepted: 6, refused: 3, skipped: 0 }),
    ("rsa-pss-sha384", include_str!("../kat/rsa-pss-sha384.kat"), Report { cases: 6, accepted: 4, refused: 2, skipped: 0 }),
    ("rsa-pkcs1-sha512", include_str!("../kat/rsa-pkcs1-sha512.kat"), Report { cases: 6, accepted: 1, refused: 4, skipped: 1 }),
    ("rsa-pss-sha512", include_str!("../kat/rsa-pss-sha512.kat"), Report { cases: 6, accepted: 4, refused: 2, skipped: 0 }),
    ("rfc8448", include_str!("../kat/rfc8448.kat"), Report { cases: 1, accepted: 1, refused: 0, skipped: 0 }),
];

/// What a run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Cases run.
    pub cases: u32,
    /// Cases that had to be accepted and were.
    pub accepted: u32,
    /// Cases that had to be refused and were: the invalid ones.
    pub refused: u32,
    /// Cases the primitive does not offer (an IV that is not 12 bytes), and `acceptable` ones.
    pub skipped: u32,
}

impl Report {
    fn add(&mut self, o: Report) {
        self.cases += o.cases;
        self.accepted += o.accepted;
        self.refused += o.refused;
        self.skipped += o.skipped;
    }
}

/// A case that did not come out as it must, or a file that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub file: String,
    pub id: u32,
    pub what: &'static str,
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "known answer {} case {}: {}", self.file, self.id, self.what)
    }
}

/// How long, in the unit of `now`, each cipher suite takes to protect `bytes` bytes of application data in records of 16 000 bytes:
/// the speed of the software record layer, for the measurement of docs/design-tls.md 3.4 (and no more: no network, no file, no handshake).
pub fn cipher_speed(now: &dyn Fn() -> u64, bytes: usize) -> Vec<(&'static str, u64)> {
    use rustls::crypto::cipher::{AeadKey, Iv, OutboundChunks, OutboundPlainMessage};
    use rustls::{ContentType, ProtocolVersion};
    let plain = alloc::vec![0x5au8; 16_000];
    let mut out = Vec::new();
    for (name, suite) in [
        ("AES-128-GCM", crate::TLS13_AES_128_GCM_SHA256),
        ("AES-256-GCM", crate::TLS13_AES_256_GCM_SHA384),
        ("ChaCha20-Poly1305", crate::TLS13_CHACHA20_POLY1305_SHA256),
    ] {
        let Some(t13) = suite.tls13() else { continue };
        let mut encrypter = t13.aead_alg.encrypter(AeadKey::from([7u8; 32]), Iv::from([9u8; 12]));
        let started = now();
        for seq in 0..(bytes / plain.len()) as u64 {
            let message = OutboundPlainMessage { typ: ContentType::ApplicationData, version: ProtocolVersion::TLSv1_2, payload: OutboundChunks::Single(&plain) };
            if encrypter.encrypt(message, seq).is_err() {
                break;
            }
        }
        out.push((name, now().saturating_sub(started)));
    }
    out
}

/// Every embedded file.
pub fn run_embedded() -> Result<Report, Failure> {
    let mut all = Report::default();
    for (name, text, want) in EMBEDDED {
        let got = run(name, text)?;
        if got != *want {
            return Err(fail(name, 0, "the counts of accepted, refused and skipped are not what they were made to be"));
        }
        all.add(got);
    }
    Ok(all)
}

/// One file, as `scripts/make-vectors.py` writes it.
pub fn run(file: &str, text: &str) -> Result<Report, Failure> {
    let mut report = Report::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let case = Case::parse(line).ok_or_else(|| fail(file, 0, "a line that cannot be read"))?;
        let outcome = case.run().map_err(|what| fail(file, case.id, what))?;
        report.cases += 1;
        match outcome {
            Outcome::Accepted => report.accepted += 1,
            Outcome::Refused => report.refused += 1,
            Outcome::Skipped => report.skipped += 1,
        }
    }
    if report.cases == 0 {
        return Err(fail(file, 0, "no cases"));
    }
    Ok(report)
}

fn fail(file: &str, id: u32, what: &'static str) -> Failure {
    Failure { file: file.into(), id, what }
}

enum Outcome {
    Accepted,
    Refused,
    Skipped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Res {
    Valid,
    Invalid,
    Acceptable,
}

struct Case<'a> {
    kind: &'a str,
    id: u32,
    res: Res,
    fields: Vec<(&'a str, &'a str)>,
}

impl<'a> Case<'a> {
    fn parse(line: &'a str) -> Option<Case<'a>> {
        let mut parts = line.split(' ');
        let kind = parts.next()?;
        let mut id = 0;
        let mut res = Res::Valid;
        let mut fields = Vec::new();
        for p in parts {
            let (k, v) = p.split_once('=')?;
            match k {
                "id" => id = v.parse().ok()?,
                "res" => {
                    res = match v {
                        "valid" => Res::Valid,
                        "invalid" => Res::Invalid,
                        "acceptable" => Res::Acceptable,
                        _ => return None,
                    }
                }
                "flags" => {}
                _ => fields.push((k, v)),
            }
        }
        Some(Case { kind, id, res, fields })
    }

    fn hex(&self, name: &str) -> Option<Vec<u8>> {
        let (_, v) = self.fields.iter().find(|(k, _)| *k == name)?;
        decode(v)
    }

    /// Run the case. `Ok` says what happened and that it is what the file says must happen.
    fn run(&self) -> Result<Outcome, &'static str> {
        // `ok` is "the primitive agreed with the case's data": a tag that verified, a signature
        // that checked, an output that was equal.
        let ok = match self.kind {
            "sha256" | "sha384" | "sha512" => return self.hash(),
            "rfc8448" => return self.rfc8448(),
            "aes-gcm" | "chacha20-poly1305" => match self.aead()? {
                Some(ok) => ok,
                None => return Ok(Outcome::Skipped),
            },
            "x25519" => self.x25519()?,
            "ecdh-p256" => self.ecdh_p256()?,
            "ecdsa-p256-sha256" | "ecdsa-p384-sha256" | "ecdsa-p384-sha384" | "rsa-pkcs1-sha256" | "rsa-pkcs1-sha384"
            | "rsa-pkcs1-sha256-3072" | "rsa-pss-sha256" | "rsa-pss-sha384" | "rsa-pkcs1-sha512" | "rsa-pss-sha512" => self.verify()?,
            "hmac-sha256" | "hmac-sha384" => self.hmac()?,
            "hkdf-sha256" | "hkdf-sha384" => self.hkdf()?,
            _ => return Err("an unknown kind"),
        };
        // Key shares: RFC 8446 4.2.8.2 wants P-256 shares uncompressed and nothing else, and Wycheproof has
        // compressed points among its valid and acceptable cases. Ours refuse them, and that is the rule here.
        if self.kind == "ecdh-p256" && !self.hex("public").is_some_and(|p| p.len() == 65 && p.first() == Some(&4)) {
            return if ok { Err("a share that is not an uncompressed point was taken") } else { Ok(Outcome::Refused) };
        }
        match (self.res, ok) {
            (Res::Valid, true) => Ok(Outcome::Accepted),
            (Res::Valid, false) => Err("a valid case was refused"),
            (Res::Invalid, false) => Ok(Outcome::Refused),
            (Res::Invalid, true) => Err("an invalid case was accepted"),
            // X25519 shares of low order are "acceptable" to Wycheproof and have a published secret: either we
            // give that secret, or the secret is all zero and we refuse it (RFC 8446 section 7.4.2). Nothing else.
            (Res::Acceptable, true) if self.kind == "x25519" => Ok(Outcome::Accepted),
            (Res::Acceptable, false) if self.kind == "x25519" => {
                if self.hex("shared").is_some_and(|s| s.iter().all(|b| *b == 0)) {
                    Ok(Outcome::Refused)
                } else {
                    Err("an acceptable share with a secret was refused")
                }
            }
            // Every other acceptable case is counted as skipped: the count of each file is fixed (`EMBEDDED`, and `COUNTS` in the host tests), so a
            // case that starts or stops being skipped is noticed.
            (Res::Acceptable, _) => Ok(Outcome::Skipped),
        }
    }

    fn hash(&self) -> Result<Outcome, &'static str> {
        let msg = self.hex("msg").ok_or("no msg")?;
        let want = self.hex("digest").ok_or("no digest")?;
        let got: Vec<u8> = match self.kind {
            "sha256" => crate::hash::SHA256.hash(&msg).as_ref().into(),
            "sha384" => crate::hash::SHA384.hash(&msg).as_ref().into(),
            _ => sha2::Sha512::digest(&msg).to_vec(),
        };
        if got == want { Ok(Outcome::Accepted) } else { Err("a digest is wrong") }
    }

    /// `Some(true)`: the data checks out. `None`: not an operation we offer.
    fn aead(&self) -> Result<Option<bool>, &'static str> {
        use aead::AeadInOut;
        use crypto_common::KeyInit;
        let (key, iv, aad) = (self.hex("key").ok_or("key")?, self.hex("iv").ok_or("iv")?, self.hex("aad").ok_or("aad")?);
        let (msg, ct, tag) = (self.hex("msg").ok_or("msg")?, self.hex("ct").ok_or("ct")?, self.hex("tag").ok_or("tag")?);
        // TLS uses 96-bit nonces and 128-bit tags, and so do we.
        if iv.len() != 12 {
            return Ok(None);
        }
        macro_rules! go {
            ($cipher:ty) => {{
                let Ok(c) = <$cipher>::new_from_slice(&key) else { return Ok(None) };
                let nonce = aead::Nonce::<$cipher>::try_from(&iv[..]).map_err(|_| "nonce")?;
                // A tag of another size than the 16 bytes TLS uses: a case we cannot run if it is a valid one,
                // and one that must be refused if it is not.
                let Ok(tag) = aead::Tag::<$cipher>::try_from(&tag[..]) else {
                    return Ok(if self.res == Res::Valid { None } else { Some(false) });
                };
                let mut buf = ct.clone();
                let opened = c.decrypt_inout_detached(&nonce, &aad, (&mut buf[..]).into(), &tag).is_ok();
                let mut sealed = msg.clone();
                let new_tag = c.encrypt_inout_detached(&nonce, &aad, (&mut sealed[..]).into()).map_err(|_| "seal")?;
                let seals = sealed == ct && new_tag.as_slice() == &tag[..];
                // The two directions must agree: what opens is the message, and what we seal is
                // what the case holds.
                if opened && buf != msg {
                    return Err("opened to another message");
                }
                if self.res == Res::Valid && !seals {
                    return Err("sealed to another ciphertext");
                }
                Ok(Some(opened))
            }};
        }
        match (self.kind, key.len()) {
            ("aes-gcm", 16) => go!(aes_gcm::Aes128Gcm),
            ("aes-gcm", 32) => go!(aes_gcm::Aes256Gcm),
            ("chacha20-poly1305", 32) => go!(chacha20poly1305::ChaCha20Poly1305),
            _ => Ok(None),
        }
    }

    /// X25519 through the key exchange's own function; a zero result must be refused.
    fn x25519(&self) -> Result<bool, &'static str> {
        let private: [u8; 32] = self.hex("private").ok_or("private")?.try_into().map_err(|_| "private size")?;
        let public = self.hex("public").ok_or("public")?;
        let shared = self.hex("shared").ok_or("shared")?;
        let secret = x25519_dalek::StaticSecret::from(private);
        match crate::kx::x25519_shared(&secret, &public) {
            Ok(got) => Ok(got.secret_bytes() == &shared[..]),
            // The provider refuses the all-zero secret (low-order points): the case must say zero.
            Err(_) => {
                if !shared.iter().all(|b| *b == 0) && public.len() == 32 {
                    return Err("a share that gives a secret was refused");
                }
                Ok(false)
            }
        }
    }

    fn ecdh_p256(&self) -> Result<bool, &'static str> {
        let private = self.hex("private").ok_or("private")?;
        let shared = self.hex("shared").ok_or("shared")?;
        let public = self.hex("public").ok_or("public")?;
        // Wycheproof writes the private key as a big-endian integer of whatever length it has.
        let mut padded = alloc::vec![0u8; 32usize.saturating_sub(private.len())];
        padded.extend(private.iter().skip(private.len().saturating_sub(32)));
        let Ok(secret) = p256::SecretKey::from_slice(&padded) else { return Ok(false) };
        let Ok(public) = crate::kx::p256_peer(&public) else { return Ok(false) };
        let got = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine());
        Ok(got.raw_secret_bytes().as_slice() == &shared[..])
    }

    fn verify(&self) -> Result<bool, &'static str> {
        let (key, msg, sig) = (self.hex("key").ok_or("key")?, self.hex("msg").ok_or("msg")?, self.hex("sig").ok_or("sig")?);
        let alg: &dyn SignatureVerificationAlgorithm = match self.kind {
            "ecdsa-p256-sha256" => crate::verify::ecdsa::ECDSA_P256_SHA256,
            "ecdsa-p384-sha256" => crate::verify::ecdsa::ECDSA_P384_SHA256,
            "ecdsa-p384-sha384" => crate::verify::ecdsa::ECDSA_P384_SHA384,
            "rsa-pkcs1-sha256" | "rsa-pkcs1-sha256-3072" => crate::verify::rsa::RSA_PKCS1_SHA256,
            "rsa-pkcs1-sha384" => crate::verify::rsa::RSA_PKCS1_SHA384,
            "rsa-pkcs1-sha512" => crate::verify::rsa::RSA_PKCS1_SHA512,
            "rsa-pss-sha256" => crate::verify::rsa::RSA_PSS_SHA256,
            "rsa-pss-sha512" => crate::verify::rsa::RSA_PSS_SHA512,
            _ => crate::verify::rsa::RSA_PSS_SHA384,
        };
        Ok(alg.verify_signature(&key, &msg, &sig).is_ok())
    }

    fn hmac(&self) -> Result<bool, &'static str> {
        let (key, msg, tag) = (self.hex("key").ok_or("key")?, self.hex("msg").ok_or("msg")?, self.hex("tag").ok_or("tag")?);
        let (_, bits) = self.fields.iter().find(|(k, _)| *k == "tagbits").ok_or("tagbits")?;
        let n = bits.parse::<usize>().map_err(|_| "tagbits")? / 8;
        let alg = if self.kind == "hmac-sha256" { crate::hmac::SHA256 } else { crate::hmac::SHA384 };
        let got = alg.with_key(&key).sign(&[&msg]);
        let got = got.as_ref();
        Ok(tag.len() == n && got.get(..n) == Some(&tag[..]))
    }

    fn hkdf(&self) -> Result<bool, &'static str> {
        let (ikm, salt, info, okm) =
            (self.hex("ikm").ok_or("ikm")?, self.hex("salt").ok_or("salt")?, self.hex("info").ok_or("info")?, self.hex("okm").ok_or("okm")?);
        let (_, size) = self.fields.iter().find(|(k, _)| *k == "size").ok_or("size")?;
        let size = size.parse::<usize>().map_err(|_| "size")?;
        let hkdf = if self.kind == "hkdf-sha256" {
            rustls::crypto::tls13::HkdfUsingHmac(crate::hmac::SHA256)
        } else {
            rustls::crypto::tls13::HkdfUsingHmac(crate::hmac::SHA384)
        };
        let salt = if salt.is_empty() { None } else { Some(&salt[..]) };
        let expander = hkdf.extract_from_secret(salt, &ikm);
        let mut out = alloc::vec![0u8; size];
        if expander.expand_slice(&[&info], &mut out).is_err() {
            return Ok(false);
        }
        Ok(out == okm)
    }

    /// RFC 8448 section 3: the key agreement, the key schedule up to the server's handshake
    /// keys, and the opening of the server's first encrypted record.
    fn rfc8448(&self) -> Result<Outcome, &'static str> {
        use aead::AeadInOut;
        use crypto_common::KeyInit;
        let h = |n: &str| self.hex(n).ok_or("a field is missing");
        let (client_private, client_public) = (h("client_private")?, h("client_public")?);
        let (server_private, server_public) = (h("server_private")?, h("server_public")?);
        let shared = h("shared")?;
        // X25519, both directions.
        let dh = |private: &[u8], public: &[u8]| -> Result<Vec<u8>, &'static str> {
            let p: [u8; 32] = private.try_into().map_err(|_| "key size")?;
            let q: [u8; 32] = public.try_into().map_err(|_| "key size")?;
            Ok(x25519_dalek::StaticSecret::from(p).diffie_hellman(&x25519_dalek::PublicKey::from(q)).as_bytes().to_vec())
        };
        if dh(&client_private, &server_public)? != shared || dh(&server_private, &client_public)? != shared {
            return Err("x25519 does not give the RFC's shared secret");
        }
        // The key schedule, with the provider's HMAC: HKDF-Extract and HKDF-Expand-Label (RFC 8446 7.1).
        let hmac = crate::hmac::SHA256;
        let extract = |salt: &[u8], ikm: &[u8]| hmac.with_key(salt).sign(&[ikm]).as_ref().to_vec();
        let expand_label = |prk: &[u8], label: &str, context: &[u8], len: usize| -> Vec<u8> {
            let mut info = Vec::new();
            info.extend_from_slice(&(len as u16).to_be_bytes());
            info.push((6 + label.len()) as u8);
            info.extend_from_slice(b"tls13 ");
            info.extend_from_slice(label.as_bytes());
            info.push(context.len() as u8);
            info.extend_from_slice(context);
            info.push(1);
            hmac.with_key(prk).sign(&[&info]).as_ref().get(..len).unwrap_or_default().to_vec()
        };
        let empty_hash = crate::hash::SHA256.hash(&[]);
        let early = extract(&[0; 32], &[0; 32]);
        if early != h("early_secret")? {
            return Err("the early secret is not the RFC's");
        }
        let derived = expand_label(&early, "derived", empty_hash.as_ref(), 32);
        if derived != h("derived")? {
            return Err("the derived secret is not the RFC's");
        }
        let hs = extract(&derived, &shared);
        if hs != h("handshake_secret")? {
            return Err("the handshake secret is not the RFC's");
        }
        let th = h("transcript_hash")?;
        if expand_label(&hs, "c hs traffic", &th, 32) != h("client_hs_traffic")? {
            return Err("the client handshake traffic secret is not the RFC's");
        }
        let s_hs = expand_label(&hs, "s hs traffic", &th, 32);
        if s_hs != h("server_hs_traffic")? {
            return Err("the server handshake traffic secret is not the RFC's");
        }
        let key = expand_label(&s_hs, "key", &[], 16);
        let iv = expand_label(&s_hs, "iv", &[], 12);
        if key != h("server_key")? || iv != h("server_iv")? {
            return Err("the server handshake key or iv is not the RFC's");
        }
        // The record: header (5 bytes, the AAD), then ciphertext and tag. Sequence number 0, so the
        // nonce is the iv.
        let record = h("record")?;
        let (header, body) = record.split_at(5);
        let c = aes_gcm::Aes128Gcm::new_from_slice(&key).map_err(|_| "key")?;
        let nonce = aead::Nonce::<aes_gcm::Aes128Gcm>::try_from(&iv[..]).map_err(|_| "iv")?;
        let (ct, tag) = body.split_at(body.len() - 16);
        let tag = aead::Tag::<aes_gcm::Aes128Gcm>::try_from(tag).map_err(|_| "tag")?;
        let mut plain = ct.to_vec();
        c.decrypt_inout_detached(&nonce, header, (&mut plain[..]).into(), &tag)
            .map_err(|_| "the RFC's record does not open")?;
        // TLSInnerPlaintext: the payload, then the real content type (22, handshake), no padding.
        let payload = h("payload")?;
        if plain.last() != Some(&22) || plain.get(..plain.len() - 1) != Some(&payload[..]) {
            return Err("the RFC's record opens to something else");
        }
        // And the same record must be refused when one bit of it is changed.
        let mut bad = ct.to_vec();
        if let Some(b) = bad.first_mut() {
            *b ^= 1;
        }
        if c.decrypt_inout_detached(&nonce, header, (&mut bad[..]).into(), &tag).is_ok() {
            return Err("a changed record opened");
        }
        Ok(Outcome::Accepted)
    }
}

fn decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    s.as_bytes().chunks(2).map(|p| Some(nib(*p.first()?)? << 4 | nib(*p.get(1)?)?)).collect()
}
