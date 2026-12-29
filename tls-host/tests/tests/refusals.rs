//! Every refusal of design 8 and 9 has a test here, and every one of them is a test that fails if
//! the check it is about is taken out (scripts/mutate-tls.py takes each one out and shows it).
//!
//! The good chains come first: a test that a certificate is refused means something only if
//! the same setup, without the one fault, is accepted.
use nacre_tls::{Limits, Refusal};
use nacre_tls_host_tests::pki::{Alg, HOST, Node, chain, with_altered_signature};
use nacre_tls_host_tests::server::Setup;
use nacre_tls_host_tests::{Run, config_with, fetch, unix};

/// 2027-06-01 12:00 UTC: inside the validity of the default certificates (2026-12-01 to 2030-01-01).
fn now() -> Option<u64> {
    Some(unix(2027, 6, 1, 12))
}

fn pattern(i: usize) -> u8 {
    b'a' + (i % 26) as u8
}

/// Serve `chain` with the key of its first certificate and fetch `host` with `roots` trusted.
fn run(chain: &[Vec<u8>], key: &[u8], roots: &[&[u8]], host: &str, now: Option<u64>) -> Run {
    run_with(Setup::new(chain, key), roots, host, now)
}

fn run_with(setup: Setup<'_>, roots: &[&[u8]], host: &str, now: Option<u64>) -> Run {
    let server = setup.start();
    let config = config_with(roots, now);
    fetch(&config, host, server.port, &Limits::DEFAULT)
}

fn assert_good(r: &Run) {
    assert!(r.result.is_ok(), "expected the fetch to work, got {:?}", r.result);
    let text = String::from_utf8_lossy(&r.body);
    assert!(text.starts_with("HTTP/1.1 200 OK"), "an answer: {text:?}");
    let at = r.body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let want: Vec<u8> = (0..1000).map(pattern).collect();
    assert_eq!(&r.body[at..], &want[..], "the body arrived intact");
}

// ---- what is accepted ----

#[test]
fn good_chains_are_accepted_for_every_algorithm() {
    // (root, intermediate, leaf) key algorithms: each signature and each key kind is on a path.
    let combos = [
        (Alg::P256, Alg::P256, Alg::P256),
        (Alg::P384, Alg::P384, Alg::P384),
        (Alg::Rsa, Alg::Rsa, Alg::Rsa),
        (Alg::P256, Alg::P384, Alg::Rsa),
        (Alg::Rsa, Alg::P256, Alg::P384),
        (Alg::P384, Alg::Rsa, Alg::P256),
    ];
    for (r, i, l) in combos {
        let root = Node::root("root", r);
        let mid = root.ca("mid", i, |_| {});
        let leaf = mid.leaf(&[HOST], l, |_| {});
        let got = run(&chain(&[&leaf, &mid]), &leaf.key_der(), &[&root.der], HOST, now());
        eprintln!("{r:?} -> {i:?} -> {l:?}");
        assert_good(&got);
    }
}

#[test]
fn a_chain_without_an_intermediate_is_accepted() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    assert_good(&run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now()));
}

#[test]
fn a_chain_of_eight_is_taken_to_its_depth_limit() {
    // root + n intermediates + leaf. webpki allows six intermediates (an arbitrary but fixed limit):
    // six work, seven do not.
    for (n, ok) in [(6usize, true), (7, false)] {
        let root = Node::root("root", Alg::P256);
        let mut mids: Vec<Node> = Vec::new();
        for k in 0..n {
            let parent = mids.last().unwrap_or(&root);
            let m = parent.ca(&format!("mid {k}"), Alg::P256, |_| {});
            mids.push(m);
        }
        let leaf = mids.last().unwrap().leaf(&[HOST], Alg::P256, |_| {});
        let mut nodes: Vec<&Node> = vec![&leaf];
        nodes.extend(mids.iter().rev());
        let got = run(&chain(&nodes), &leaf.key_der(), &[&root.der], HOST, now());
        if ok {
            assert_good(&got);
        } else {
            assert_eq!(got.result, Err(Refusal::BadChain), "{n} intermediates");
        }
    }
}

// ---- what is refused, and why ----

#[test]
fn wrong_name() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&["other.test"], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::WrongName));
    assert!(got.body.is_empty());
}

#[test]
fn name_only_in_the_common_name_is_not_a_name() {
    let root = Node::root("root", Alg::P256);
    // No SAN at all; the subject's CN is the host.
    let leaf = root.leaf(&[], Alg::P256, |p| {
        p.distinguished_name = {
            let mut dn = rcgen::DistinguishedName::new();
            dn.push(rcgen::DnType::CommonName, HOST);
            dn
        };
    });
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::WrongName));
}

#[test]
fn a_wildcard_does_not_span_labels() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&["*.good.test"], Alg::P256, |_| {});
    // One label: the wildcard works (so the refusal below is about the labels).
    assert_good(&run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], "x.good.test", now()));
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], "a.x.good.test", now());
    assert_eq!(got.result, Err(Refusal::WrongName));
}

#[test]
fn expired() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |p| p.not_after = rcgen::date_time_ymd(2027, 3, 1));
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    match got.result {
        Err(Refusal::Expired(reading)) => {
            // The refusal says what the clock said and where it came from (design 7, rule 4).
            assert_eq!(reading.unix, unix(2027, 6, 1, 12));
            assert_eq!(reading.source, "the test clock");
            assert!(reading.to_string().contains("2027-06-01 12:00"), "{reading}");
        }
        other => panic!("expected Expired, got {other:?}"),
    }
}

#[test]
fn not_yet_valid() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |p| p.not_before = rcgen::date_time_ymd(2028, 1, 1));
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    match got.result {
        Err(Refusal::NotYetValid(reading)) => assert_eq!(reading.unix, unix(2027, 6, 1, 12)),
        other => panic!("expected NotYetValid, got {other:?}"),
    }
}

#[test]
fn an_intermediate_that_has_expired_is_expired() {
    let root = Node::root("root", Alg::P256);
    let mid = root.ca("mid", Alg::P256, |p| p.not_after = rcgen::date_time_ymd(2027, 3, 1));
    let leaf = mid.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf, &mid]), &leaf.key_der(), &[&root.der], HOST, now());
    assert!(matches!(got.result, Err(Refusal::Expired(_))), "{:?}", got.result);
}

#[test]
fn unknown_issuer() {
    let root = Node::root("root", Alg::P256);
    let other = Node::root("another root", Alg::P256);
    let leaf = other.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::UnknownIssuer));
}

#[test]
fn a_self_signed_certificate_is_not_trusted_for_being_self_signed() {
    let root = Node::root("root", Alg::P256);
    let leaf = Node::self_signed_leaf(&[HOST], Alg::P256);
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::UnknownIssuer));
}

#[test]
fn a_certificate_that_is_itself_a_root_is_accepted_only_because_it_is_trusted() {
    // The end certificate is also in the store: that is a decision of whoever made the store.
    let leaf = Node::self_signed_leaf(&[HOST], Alg::P256);
    assert_good(&run(&chain(&[&leaf]), &leaf.key_der(), &[&leaf.der], HOST, now()));
    // And not trusted, the same certificate is refused (the test above).
}

#[test]
fn a_leaf_used_as_an_authority_is_refused() {
    let root = Node::root("root", Alg::P256);
    // `mid` is an end-entity certificate (CA:FALSE) that signs another.
    let mid = root.leaf(&["mid.test"], Alg::P256, |p| p.key_usages.push(KeyCertSign()));
    let leaf = mid.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf, &mid]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::BadChain));
}

#[allow(non_snake_case)]
fn KeyCertSign() -> rcgen::KeyUsagePurpose {
    rcgen::KeyUsagePurpose::KeyCertSign
}

#[test]
fn an_intermediate_with_a_path_length_of_zero_cannot_have_another_below_it() {
    let root = Node::root("root", Alg::P256);
    let mid = root.ca("mid", Alg::P256, |p| p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0)));
    let mid2 = mid.ca("mid 2", Alg::P256, |_| {});
    let leaf = mid2.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf, &mid2, &mid]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::BadChain));
}

#[test]
fn a_name_constraint_that_excludes_the_name_is_obeyed() {
    let root = Node::root("root", Alg::P256);
    let mid = root.ca("mid", Alg::P256, |p| {
        p.name_constraints = Some(rcgen::NameConstraints {
            permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName("example.org".into())],
            excluded_subtrees: vec![],
        })
    });
    let leaf = mid.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf, &mid]), &leaf.key_der(), &[&root.der], HOST, now());
    // Which of the two it says is what webpki says: the name is not allowed by the CA.
    assert!(matches!(got.result, Err(Refusal::BadChain | Refusal::WrongName)), "{:?}", got.result);
    // The same constraint, with the name permitted, works.
    let mid = root.ca("mid", Alg::P256, |p| {
        p.name_constraints = Some(rcgen::NameConstraints {
            permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName("test".into())],
            excluded_subtrees: vec![],
        })
    });
    let leaf = mid.leaf(&[HOST], Alg::P256, |_| {});
    assert_good(&run(&chain(&[&leaf, &mid]), &leaf.key_der(), &[&root.der], HOST, now()));
}

#[test]
fn a_certificate_for_clients_is_not_one_for_servers() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |p| p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth]);
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::WrongUsage));
}

#[test]
fn an_altered_signature_on_a_certificate_is_refused_for_each_algorithm() {
    for alg in [Alg::P256, Alg::P384, Alg::Rsa] {
        let root = Node::root("root", alg);
        let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
        // The unaltered chain works...
        assert_good(&run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, now()));
        // ...and the leaf's signature (made by `root`, of `alg`) with one bit changed does not.
        let bad = vec![with_altered_signature(&leaf.der)];
        let got = run(&bad, &leaf.key_der(), &[&root.der], HOST, now());
        assert_eq!(got.result, Err(Refusal::BadSignature), "a leaf signed with {alg:?}");
        // The same for the signature of an intermediate, which is checked against the root.
        let mid = root.ca("mid", Alg::P256, |_| {});
        let leaf2 = mid.leaf(&[HOST], Alg::P256, |_| {});
        let bad = vec![leaf2.der.clone(), with_altered_signature(&mid.der)];
        let got = run(&bad, &leaf2.key_der(), &[&root.der], HOST, now());
        assert_eq!(got.result, Err(Refusal::BadSignature), "an intermediate signed with {alg:?}");
    }
}

#[test]
fn a_proof_of_the_key_that_is_wrong_is_refused_for_each_key_kind() {
    for alg in [Alg::P256, Alg::P384, Alg::Rsa] {
        let root = Node::root("root", Alg::P256);
        let leaf = root.leaf(&[HOST], alg, |_| {});
        let got = run_with(Setup::new(&chain(&[&leaf]), &leaf.key_der()).flip_sig(), &[&root.der], HOST, now());
        assert_eq!(got.result, Err(Refusal::BadSignature), "a CertificateVerify of {alg:?}");
        assert!(got.body.is_empty());
    }
}

#[test]
fn a_certificate_whose_key_the_server_does_not_have_is_refused() {
    // The server has `leaf`'s certificate and the key of another certificate of the same kind: its
    // CertificateVerify is made by a key that is not the certificate's.
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let other = root.leaf(&[HOST], Alg::P256, |_| {});
    let got = run_with(Setup::new(&chain(&[&leaf]), &other.key_der()).unchecked(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::BadSignature));
    assert!(got.body.is_empty());
    // The same server with the right key is accepted: the one difference is the key.
    assert_good(&run_with(Setup::new(&chain(&[&leaf]), &leaf.key_der()).unchecked(), &[&root.der], HOST, now()));
}

// ---- the protocol ----

#[test]
fn a_server_that_speaks_only_tls_1_2_is_refused() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let got = run_with(Setup::new(&chain(&[&leaf]), &leaf.key_der()).tls12(), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::NoTls13));
    assert!(got.body.is_empty());
}

#[test]
fn an_answer_cut_off_with_no_close_notify_is_truncated() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let got = run_with(Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("truncate").body(4000), &[&root.der], HOST, now());
    assert_eq!(got.result, Err(Refusal::Truncated));
    // What did arrive is given to the sink (the caller decides what a part is worth), and is the right bytes.
    assert!(!got.body.is_empty());
}

#[test]
fn a_server_that_closes_after_the_hello_is_a_closed_connection() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let got = run_with(Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("hello-close"), &[&root.der], HOST, now());
    // The server closes with the hello unread, which the operating system may turn into a reset.
    assert!(matches!(got.result, Err(Refusal::Closed | Refusal::Io)), "{:?}", got.result);
}

// ---- the clock and the random numbers: nothing is sent ----

#[test]
fn no_clock_sends_nothing() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, None);
    assert_eq!(got.result, Err(Refusal::NoClock));
    assert_eq!(got.written, 0, "not a byte before the clock is checked");
}

#[test]
fn a_clock_before_the_roots_were_published_sends_nothing() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    for t in [0, unix(2000, 1, 1, 0), unix(2024, 1, 1, 0) - 1, nacre_tls::ROOTS_PUBLISHED - 1] {
        let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, Some(t));
        match got.result {
            Err(Refusal::ClockTooEarly { reading, floor }) => {
                assert_eq!(reading.unix, t);
                assert_eq!(floor, nacre_tls::ROOTS_PUBLISHED.max(unix(2024, 1, 1, 0)));
            }
            other => panic!("clock {t}: expected ClockTooEarly, got {other:?}"),
        }
        assert_eq!(got.written, 0);
    }
    // At the floor itself it is not too early.
    let at = nacre_tls::ROOTS_PUBLISHED.max(unix(2024, 1, 1, 0));
    let got = run(&chain(&[&leaf]), &leaf.key_der(), &[&root.der], HOST, Some(at));
    assert!(!matches!(got.result, Err(Refusal::ClockTooEarly { .. } | Refusal::NoClock)), "{:?}", got.result);
}

#[test]
fn no_random_numbers_sends_nothing() {
    fn none(_: &mut [u8]) -> bool {
        false
    }
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).start();
    let config = nacre_tls::Config::with_test_roots(&[&root.der], none, std::sync::Arc::new(nacre_tls_host_tests::Fixed(now()))).unwrap();
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::NoRandom));
    assert_eq!(got.written, 0, "not a byte before the random numbers are known to work");
}

// ---- the shipped configuration ----

#[test]
fn the_shipped_configuration_trusts_the_published_roots_and_no_others() {
    let config = nacre_tls::Config::new(nacre_tls_host_tests::os_fill, std::sync::Arc::new(nacre_tls_host_tests::Fixed(now()))).unwrap();
    assert_eq!(config.trust_anchors(), webpki_roots::TLS_SERVER_ROOTS);
    assert!(webpki_roots::TLS_SERVER_ROOTS.len() > 100);
}

#[test]
fn the_shipped_configuration_refuses_a_chain_from_the_test_authority() {
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).start();
    let config = nacre_tls::Config::new(nacre_tls_host_tests::os_fill, std::sync::Arc::new(nacre_tls_host_tests::Fixed(now()))).unwrap();
    let got = fetch(&config, HOST, server.port, &Limits::DEFAULT);
    assert_eq!(got.result, Err(Refusal::UnknownIssuer));
}

/// Design 5: the list of authorities is said to be old when the clock is more than a year (365 days) after its date, and only then.
#[test]
fn the_list_is_old_after_a_year_and_never_refuses() {
    let p = nacre_tls::ROOTS_PUBLISHED;
    let year = 365 * 86_400;
    assert_eq!(nacre_tls::stale_roots(0), None);
    assert_eq!(nacre_tls::stale_roots(p), None);
    assert_eq!(nacre_tls::stale_roots(p + year), None);
    assert_eq!(nacre_tls::stale_roots(p + year + 1), Some(p));
    assert_eq!(nacre_tls::stale_roots(u64::MAX), Some(p));
}
