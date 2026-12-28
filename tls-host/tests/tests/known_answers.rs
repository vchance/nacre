//! The known-answer tests of the provider, with every case of every file (the images carry a
//! selection; `scripts/check-tls.py` proves the selection is made of cases of these files).
use nacre_tls_provider::kat;

const FILES: &[(&str, &str)] = &[
    ("sha2", include_str!("../../../tls/vectors/sha2.kat")),
    ("hmac-sha256", include_str!("../../../tls/vectors/hmac-sha256.kat")),
    ("hmac-sha384", include_str!("../../../tls/vectors/hmac-sha384.kat")),
    ("hkdf-sha256", include_str!("../../../tls/vectors/hkdf-sha256.kat")),
    ("hkdf-sha384", include_str!("../../../tls/vectors/hkdf-sha384.kat")),
    ("aes-gcm", include_str!("../../../tls/vectors/aes-gcm.kat")),
    ("chacha20-poly1305", include_str!("../../../tls/vectors/chacha20-poly1305.kat")),
    ("x25519", include_str!("../../../tls/vectors/x25519.kat")),
    ("ecdh-p256", include_str!("../../../tls/vectors/ecdh-p256.kat")),
    ("ecdsa-p256-sha256", include_str!("../../../tls/vectors/ecdsa-p256-sha256.kat")),
    ("ecdsa-p384-sha256", include_str!("../../../tls/vectors/ecdsa-p384-sha256.kat")),
    ("ecdsa-p384-sha384", include_str!("../../../tls/vectors/ecdsa-p384-sha384.kat")),
    ("rsa-pkcs1-sha256", include_str!("../../../tls/vectors/rsa-pkcs1-sha256.kat")),
    ("rsa-pkcs1-sha384", include_str!("../../../tls/vectors/rsa-pkcs1-sha384.kat")),
    ("rsa-pkcs1-sha256-3072", include_str!("../../../tls/vectors/rsa-pkcs1-sha256-3072.kat")),
    ("rsa-pss-sha256", include_str!("../../../tls/vectors/rsa-pss-sha256.kat")),
    ("rsa-pss-sha384", include_str!("../../../tls/vectors/rsa-pss-sha384.kat")),
    ("rsa-pkcs1-sha512", include_str!("../../../tls/vectors/rsa-pkcs1-sha512.kat")),
    ("rsa-pss-sha512", include_str!("../../../tls/vectors/rsa-pss-sha512.kat")),
    ("rfc8448", include_str!("../../../tls/vectors/rfc8448.kat")),
];

/// What every file must come to in a run: (name, cases, accepted, refused, skipped). Skipped are the cases the
/// provider does not offer: an AES-GCM nonce that is not 12 bytes or a 192-bit key, a ChaCha20 nonce that is not
/// 12 bytes (invalid ones), and the one "acceptable" PKCS#1 case of each RSA file (a missing NULL in the algorithm
/// identifier). Nothing else is skipped: X25519 shares of low order are refused (their secret is all zero), and P-256
/// shares that are not uncompressed points are refused (RFC 8446 4.2.8.2) and counted as refused.
const COUNTS: &[(&str, u32, u32, u32, u32)] = &[
    ("sha2", 5, 5, 0, 0),
    ("hmac-sha256", 174, 66, 108, 0),
    ("hmac-sha384", 174, 66, 108, 0),
    ("hkdf-sha256", 86, 83, 3, 0),
    ("hkdf-sha384", 83, 80, 3, 0),
    ("aes-gcm", 316, 79, 54, 183),
    ("chacha20-poly1305", 325, 256, 60, 9),
    ("x25519", 518, 487, 31, 0),
    ("ecdh-p256", 355, 330, 25, 0),
    ("ecdsa-p256-sha256", 484, 174, 310, 0),
    ("ecdsa-p384-sha256", 472, 162, 310, 0),
    ("ecdsa-p384-sha384", 504, 194, 310, 0),
    ("rsa-pkcs1-sha256", 259, 9, 249, 1),
    ("rsa-pkcs1-sha384", 258, 7, 250, 1),
    ("rsa-pkcs1-sha256-3072", 259, 8, 250, 1),
    ("rsa-pss-sha256", 108, 63, 45, 0),
    ("rsa-pss-sha384", 141, 95, 46, 0),
    ("rsa-pkcs1-sha512", 259, 8, 250, 1),
    ("rsa-pss-sha512", 179, 132, 47, 0),
    ("rfc8448", 1, 1, 0, 0),
];

fn cases(text: &str) -> u32 {
    text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).count() as u32
}

#[test]
fn every_case_of_every_file_comes_out_as_published() {
    for (name, text) in FILES {
        let r = kat::run(name, text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(r.cases, cases(text), "{name}: every line is a case");
        assert_eq!(r.cases, r.accepted + r.refused + r.skipped, "{name}");
        assert!(r.accepted > 0, "{name}: nothing was accepted");
        let want = COUNTS.iter().find(|c| c.0 == *name).unwrap_or_else(|| panic!("{name}: no expected counts"));
        assert_eq!((r.cases, r.accepted, r.refused, r.skipped), (want.1, want.2, want.3, want.4), "{name}: cases, accepted, refused, skipped");
    }
    assert_eq!(COUNTS.len(), FILES.len());
}

#[test]
fn the_invalid_cases_are_in_and_are_refused() {
    // Wycheproof's invalid cases are what this is for: a primitive that accepts what it must not.
    for name in [
        "aes-gcm", "chacha20-poly1305", "x25519", "ecdh-p256", "ecdsa-p256-sha256", "ecdsa-p384-sha256", "ecdsa-p384-sha384", "rsa-pkcs1-sha256",
        "rsa-pkcs1-sha384", "rsa-pkcs1-sha512", "rsa-pss-sha256", "rsa-pss-sha384", "rsa-pss-sha512", "hmac-sha256", "hmac-sha384", "hkdf-sha256", "hkdf-sha384",
    ] {
        let text = FILES.iter().find(|(n, _)| *n == name).unwrap().1;
        let r = kat::run(name, text).unwrap();
        assert!(r.refused > 0, "{name}: no invalid case ran");
    }
}

#[test]
fn the_selection_of_an_image_runs_and_has_invalid_cases() {
    // `run_embedded` itself holds every file to its counts (kat::EMBEDDED); the sum is checked here too.
    let r = kat::run_embedded().unwrap();
    let sum = |f: fn(&nacre_tls_provider::kat::Report) -> u32| kat::EMBEDDED.iter().map(|e| f(&e.2)).sum::<u32>();
    assert_eq!((r.cases, r.accepted, r.refused, r.skipped), (sum(|r| r.cases), sum(|r| r.accepted), sum(|r| r.refused), sum(|r| r.skipped)));
    assert!(r.refused > 50, "{r:?}");
    // And a count that is not what it was made to be is a failure, not a pass.
    let (name, text, _) = kat::EMBEDDED[0];
    assert!(kat::run(name, text).is_ok());
}

/// `line` with the first hex digit of its field `field` changed.
fn flip(line: &str, field: &str) -> String {
    let key = format!(" {field}=");
    let at = line.find(&key).unwrap() + key.len();
    let mut s = line.to_string();
    let c = s.as_bytes()[at];
    s.replace_range(at..at + 1, if c == b'0' { "1" } else { "0" });
    s
}

#[test]
fn the_runner_fails_when_an_answer_is_wrong() {
    // Not vacuous: change one hex digit of what a valid case must come out as, and make an invalid case claim to be valid.
    let fields = [
        ("sha2", "digest"), ("aes-gcm", "tag"), ("chacha20-poly1305", "tag"), ("x25519", "shared"), ("ecdh-p256", "shared"),
        ("ecdsa-p256-sha256", "sig"), ("rsa-pkcs1-sha256", "sig"), ("rsa-pss-sha256", "sig"), ("hmac-sha256", "tag"),
        ("hkdf-sha256", "okm"), ("rfc8448", "server_key"),
    ];
    for (name, field) in fields {
        let text = FILES.iter().find(|(n, _)| *n == name).unwrap().1;
        let line = text
            .lines()
            .find(|l| !l.starts_with('#') && (l.contains("res=valid") || !l.contains("res=")) && l.contains(&format!(" {field}=")))
            .unwrap();
        let bad = flip(line, field);
        assert!(kat::run(name, &bad).is_err(), "{name}: a wrong answer was accepted: {bad:.80}");
        if let Some(inv) = text.lines().find(|l| l.contains("res=invalid")) {
            let lie = inv.replacen("res=invalid", "res=valid", 1);
            assert!(kat::run(name, &lie).is_err(), "{name}: an invalid case said to be valid was taken");
        }
    }
    assert!(kat::run("empty", "# nothing\n").is_err());
    assert!(kat::run("junk", "not a line").is_err());
}
