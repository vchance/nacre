//! A test PKI with fixed dates. Every certificate says what the test needs it to say; the
//! defaults are a chain that is good on 2027-06-01.
use std::sync::OnceLock;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PKCS_RSA_SHA256, SanType, date_time_ymd,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alg {
    P256,
    P384,
    Rsa,
}

fn rsa_pkcs8() -> &'static [u8] {
    static KEY: OnceLock<Vec<u8>> = OnceLock::new();
    KEY.get_or_init(|| {
        use rsa::pkcs8::EncodePrivateKey;
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        key.to_pkcs8_der().unwrap().as_bytes().to_vec()
    })
}

pub fn key_pair(alg: Alg) -> KeyPair {
    match alg {
        Alg::P256 => KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap(),
        Alg::P384 => KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap(),
        Alg::Rsa => {
            let der = rustls::pki_types::PrivatePkcs8KeyDer::from(rsa_pkcs8().to_vec());
            KeyPair::from_pkcs8_der_and_sign_algo(&der, &PKCS_RSA_SHA256).unwrap()
        }
    }
}

/// One certificate, with the key that goes with it and the parameters it was made from.
pub struct Node {
    pub params: CertificateParams,
    pub key: KeyPair,
    pub der: Vec<u8>,
    pub alg: Alg,
}

pub const HOST: &str = "good.test";

fn dn(name: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    dn
}

fn ca_params(name: &str) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.distinguished_name = dn(name);
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = date_time_ymd(2026, 12, 1);
    p.not_after = date_time_ymd(2030, 1, 1);
    p
}

fn leaf_params(names: &[&str]) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.subject_alt_names = names.iter().map(|n| SanType::DnsName((*n).try_into().unwrap())).collect();
    p.distinguished_name = dn(names.first().copied().unwrap_or("no-name"));
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.not_before = date_time_ymd(2026, 12, 1);
    p.not_after = date_time_ymd(2030, 1, 1);
    p
}

impl Node {
    fn new(params: CertificateParams, alg: Alg, signer: Option<&Node>) -> Node {
        let key = key_pair(alg);
        let cert = match signer {
            None => params.self_signed(&key).unwrap(),
            Some(s) => params.signed_by(&key, &Issuer::from_params(&s.params, &s.key)).unwrap(),
        };
        let der = cert.der().to_vec();
        Node { params, key, der, alg }
    }

    /// A root authority, self-signed.
    pub fn root(name: &str, alg: Alg) -> Node {
        Node::new(ca_params(name), alg, None)
    }

    /// An authority signed by `self`; `edit` may change what it says.
    pub fn ca(&self, name: &str, alg: Alg, edit: impl FnOnce(&mut CertificateParams)) -> Node {
        let mut p = ca_params(name);
        edit(&mut p);
        Node::new(p, alg, Some(self))
    }

    /// A server certificate for `names`, signed by `self`.
    pub fn leaf(&self, names: &[&str], alg: Alg, edit: impl FnOnce(&mut CertificateParams)) -> Node {
        let mut p = leaf_params(names);
        edit(&mut p);
        Node::new(p, alg, Some(self))
    }

    /// A server certificate that signed itself.
    pub fn self_signed_leaf(names: &[&str], alg: Alg) -> Node {
        Node::new(leaf_params(names), alg, None)
    }

    pub fn key_der(&self) -> Vec<u8> {
        self.key.serialize_der()
    }
}

/// The DER of `nodes`, in order (end certificate first).
pub fn chain(nodes: &[&Node]) -> Vec<Vec<u8>> {
    nodes.iter().map(|n| n.der.clone()).collect()
}

/// A copy of a certificate whose signature has one bit changed: the last byte of a certificate is the
/// last byte of its signature (for ECDSA the end of `s`, for RSA of the signature value), and a changed
/// bit there leaves the structure as it was.
pub fn with_altered_signature(der: &[u8]) -> Vec<u8> {
    let mut d = der.to_vec();
    let n = d.len();
    d[n - 1] ^= 1;
    d
}
