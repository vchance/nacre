//! The test authority of the QEMU boots.
//!
//!   nacre-tls-test-pki make-root DIR            writes DIR/test-root.der and DIR/test-root-key.der (done once; the certificate goes to tls/program/test-root.der and the key to tls-host/pki/, both checked in)
//!   nacre-tls-test-pki issue KEY OUT KIND [IP]  writes OUT/chain.bin and OUT/key.der for the test server (`--chain`, `--key`)
//!
//! KEY is `test-root-key.der`. KIND: `good` (valid on the boots' clock), `expired`, `notyet`, `name` (a good certificate for another
//! address), `stranger` (good, signed by an authority the image does not trust). The certificates are for the IP address
//! the guest connects to (10.0.2.2 by default: QEMU's user network names the host so), because the boots need no name service.
//! The clock of the boots is `CLOCK`: 2027-03-01 12:00 UTC.
//!
//! The root's key is in this repository, in the open: it is the key of a test authority that only a test image of `tls`
//! trusts, and that image says so when it starts (design 10). `kernel/build.rs` refuses it in any other kernel.
use std::net::IpAddr;

use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType, date_time_ymd};

const ROOT_NAME: &str = "Nacre TLS test authority (trusted by the test image only)";

fn dn(name: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    dn
}

/// The root's parameters: the same every time, so that a leaf it signs names it as its issuer whatever made the root's DER.
fn root_params(name: &str) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.distinguished_name = dn(name);
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = date_time_ymd(2026, 1, 1);
    p.not_after = date_time_ymd(2047, 1, 1);
    p
}

fn leaf_params(ip: IpAddr, from: (i32, u8, u8), to: (i32, u8, u8)) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.subject_alt_names = vec![SanType::IpAddress(ip)];
    p.distinguished_name = dn("test server");
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.not_before = date_time_ymd(from.0, from.1, from.2);
    p.not_after = date_time_ymd(to.0, to.1, to.2);
    p
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("make-root") => {
            let dir = &args[2];
            let key = KeyPair::generate().unwrap();
            let cert = root_params(ROOT_NAME).self_signed(&key).unwrap();
            std::fs::write(format!("{dir}/test-root.der"), cert.der().as_ref()).unwrap();
            std::fs::write(format!("{dir}/test-root-key.der"), key.serialize_der()).unwrap();
        }
        Some("issue") => {
            let (key_file, out, kind) = (&args[2], &args[3], args[4].as_str());
            let ip: IpAddr = args.get(5).map_or("10.0.2.2", String::as_str).parse().unwrap();
            let bytes = std::fs::read(key_file).unwrap();
            let root_key = KeyPair::try_from(bytes.as_slice()).unwrap();
            let (ip, from, to, root_key) = match kind {
                "good" => (ip, (2027, 1, 1), (2037, 1, 1), root_key),
                "expired" => (ip, (2026, 6, 1), (2027, 2, 1), root_key),
                "notyet" => (ip, (2028, 1, 1), (2038, 1, 1), root_key),
                "name" => ("10.0.2.77".parse().unwrap(), (2027, 1, 1), (2037, 1, 1), root_key),
                "stranger" => (ip, (2027, 1, 1), (2037, 1, 1), KeyPair::generate().unwrap()),
                other => panic!("no kind {other}"),
            };
            let leaf_key = KeyPair::generate().unwrap();
            // The stranger is an authority of another name: a chain the image has no issuer for, not a wrong signature.
            let params = root_params(if kind == "stranger" { "Some other authority" } else { ROOT_NAME });
            let issuer = Issuer::from_params(&params, &root_key);
            let leaf = leaf_params(ip, from, to).signed_by(&leaf_key, &issuer).unwrap();
            let der = leaf.der();
            let mut chain = (der.len() as u32).to_be_bytes().to_vec();
            chain.extend_from_slice(der.as_ref());
            std::fs::write(format!("{out}/chain.bin"), chain).unwrap();
            std::fs::write(format!("{out}/key.der"), leaf_key.serialize_der()).unwrap();
        }
        _ => panic!("make-root DIR | issue KEY OUT KIND [IP]"),
    }
}
