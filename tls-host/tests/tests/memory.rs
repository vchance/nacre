//! Memory is bounded whatever the server sends: a fetch of an answer that never ends, cut at the
//! content limit, holds a fixed amount.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nacre_tls::{Limits, Refusal, Size};
use nacre_tls_host_tests::pki::{Alg, HOST, Node, chain};
use nacre_tls_host_tests::server::Setup;
use nacre_tls_host_tests::{TcpIo, config_with, unix};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, and only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is the system allocator's.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(now, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: as above.
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;

/// The counters are the process's: one test at a time.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn an_answer_that_never_ends_costs_a_fixed_amount_of_memory() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let root = Node::root("root", Alg::P256);
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("endless").start();
    let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
    let mut io = TcpIo::connect(server.port);
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let mut limits = Limits::DEFAULT;
    limits.content_bytes = 32 << 20;
    let mut total = 0usize;
    let r = nacre_tls::get(&config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &limits, &mut |b| {
        total += b.len();
        total < (64 << 20) // see `fetch`: a limit that is gone must fail the test, not run it for ever
    });
    assert_eq!(r, Err(Refusal::TooLarge(Size::Content)));
    assert!(total + 16_384 >= 32 << 20, "{total}");
    let extra = PEAK.load(Relaxed) - before;
    eprintln!("peak above the start: {extra} bytes for {total} bytes of answer");
    // The incoming buffer (97.5 KiB: six records, so that a handshake message of 65 535 bytes fits), the outgoing one
    // and rustls' state; and nothing that grows with the answer (32 MiB went through).
    assert!(extra < 192 * 1024, "{extra}");
}

#[test]
fn a_handshake_message_of_the_largest_size_costs_a_fixed_amount_of_memory_too() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let root = Node::root("root", Alg::Rsa);
    let leaf = root.leaf_of_len(&[HOST], Alg::Rsa, 0xffff - 9);
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).start();
    let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
    let mut io = TcpIo::connect(server.port);
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let r = nacre_tls::get(&config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &Limits::DEFAULT, &mut |_| true);
    assert!(r.is_ok(), "{r:?}");
    let extra = PEAK.load(Relaxed) - before;
    eprintln!("peak above the start: {extra} bytes for a handshake with a certificate message of 65 535 bytes");
    // The same buffers as above, and the message kept whole by rustls while it checks it.
    assert!(extra < 384 * 1024, "{extra}");
}

// ---- S1 of the reviews of T3: what rustls allocates for a message before anything of it is checked ----
//
// The guest has about 612 KiB of heap beside the image and the stack (docs/design-tls.md, "T3 as built"). Each case below is a message that
// rustls would take whole and allocate an entry for each of its parts, and the peak is that of the host's allocator above the start. The messages
// are the ones the test server really sends (before a version is agreed rustls reads them in the layout of TLS 1.2, which is the one used).
// The ceiling is 192 KiB above the start: the peaks with the limits are the figures printed below (the buffers of the connection), so that a
// limit that is gone shows as a peak several times over it, and the guest's room is not touched.

const CEILING: usize = 192 * 1024;

fn peak_of(server_port: u16, config: &nacre_tls::Config) -> (Result<nacre_tls::Outcome, Refusal>, usize) {
    let mut io = TcpIo::connect(server_port);
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let r = nacre_tls::get(config, HOST, &mut io, nacre_tls_host_tests::io::REQUEST, &Limits::DEFAULT, &mut |_| true);
    (r, PEAK.load(Relaxed) - before)
}

fn good_config() -> (Node, nacre_tls::Config) {
    let root = Node::root("root", Alg::P256);
    let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
    (root, config)
}

fn clear_case(mode: &str) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode(mode).start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("{mode}: {r:?}, peak {extra} bytes");
    assert!(matches!(r, Err(Refusal::Protocol(_))), "{mode}: {r:?}");
    assert!(extra < CEILING, "{mode}: {extra}");
}

#[test]
fn a_certificate_of_empty_entries_in_the_clear_costs_little_and_is_refused() {
    clear_case("clear-certificate");
}

#[test]
fn a_certificate_request_of_one_byte_names_in_the_clear_costs_little_and_is_refused() {
    clear_case("clear-request");
}

#[test]
fn the_same_after_a_warning_alert_costs_little_and_is_refused() {
    clear_case("clear-alert-certificate");
    clear_case("clear-alert-request");
}

#[test]
fn the_same_after_a_hello_retry_request_with_or_without_a_change_cipher_spec_costs_little_and_is_refused() {
    for mode in ["clear-hrr-certificate", "clear-hrr-request", "clear-hrr-ccs-certificate", "clear-hrr-ccs-request"] {
        clear_case(mode);
    }
}

#[test]
fn four_thousand_empty_messages_in_the_clear_cost_little_and_are_refused_by_number() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("clear-messages").start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("clear-messages: {r:?}, peak {extra} bytes");
    // rustls refuses the first of the two it is given (an empty ServerHello is no message); what the number limit keeps it from is parsing 4 096 of
    // them first (343 KiB: 351 153 bytes, measured without the limit), so the peak is what is tested.
    assert!(matches!(r, Err(Refusal::Protocol(_))), "{r:?}");
    assert!(extra < CEILING, "{extra}");
}

/// A `CertificateRequest` of `names` authorities of one byte (5 bytes each in the message), sent encrypted.
fn request_case(names: usize) -> (Result<nacre_tls::Outcome, Refusal>, usize) {
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).request_names(names, 1).start();
    peak_of(server.port, &config)
}

#[test]
fn a_certificate_request_of_sixteen_thousand_names_encrypted_costs_little_and_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // 16 000 names of 3 bytes on the wire: a message of 48 000 bytes (769 KiB of heap in rustls without the limit, as the review measured it).
    let (r, extra) = request_case(16_000);
    eprintln!("a CertificateRequest of 16 000 names, encrypted: {r:?}, peak {extra} bytes");
    assert_eq!(r, Err(Refusal::TooLarge(Size::Message)));
    assert!(extra < CEILING, "{extra}");
}

/// The names are 3 bytes each on the wire (two of length and one of name): 2 700 of them are 8 100 bytes and a CertificateRequest of 8 150, under its
/// limit of 8 192, 3 000 are over it. They come in the same connection as the fattest chain that is taken (a Certificate of 65 535 bytes: the
/// message that follows the CertificateRequest in TLS 1.3), which is the worst that the limits let through together.
#[test]
fn a_certificate_request_at_the_limit_and_the_fattest_chain_in_one_connection_work_and_one_over_the_limit_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let case = |names: usize| {
        let root = Node::root("root", Alg::Rsa);
        let leaf = root.leaf_of_len(&[HOST], Alg::Rsa, 0xffff - 9);
        let config = config_with(&[&root.der], Some(unix(2027, 6, 1, 12)));
        let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).request_names(names, 1).start();
        peak_of(server.port, &config)
    };
    let (r, extra) = case(2_700);
    eprintln!("a CertificateRequest of 2 700 names of 3 bytes on the wire and a Certificate of 65 535 bytes, one connection: {r:?}, peak {extra} bytes");
    assert!(r.is_ok(), "{r:?}");
    // The Certificate alone is 232 KiB (237 692 bytes, the test above), and both together 250 KiB (256 072 bytes) on the host's allocator, not on
    // the guest's: what that gives in the guest is a model of its heap, not a measurement (docs/design-tls.md).
    assert!(extra < 384 * 1024, "{extra}");
    let (r, _) = case(3_000);
    assert_eq!(r, Err(Refusal::TooLarge(Size::Message)));
}

/// Records of 16 641 to 18 431 bytes in the clear: rustls refuses a record from its header only from 18 432, and before the first key it does
/// not look again, so they passed unjudged (the fourth review of T3, M1).
#[test]
fn records_of_the_sizes_rustls_lets_pass_in_the_clear_cost_little_and_are_refused_as_too_large() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    for size in [16_641, 17_000, 18_431] {
        // The Certificate and the CertificateRequest, alone, after a HelloRetryRequest, and the first record large with small ones after it.
        for mode in [format!("clear-big-{size}-certificate"), format!("clear-big-{size}-request"), format!("clear-big-{size}-hrr-certificate"), format!("clear-bigfirst-{size}-certificate"), format!("clear-bigfirst-{size}-hrr-request")] {
            let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode(&mode).start();
            let (r, extra) = peak_of(server.port, &config);
            eprintln!("{mode}: {r:?}, peak {extra} bytes");
            assert_eq!(r, Err(Refusal::TooLarge(Size::Record)), "{mode}");
            assert!(extra < CEILING, "{mode}: {extra}");
        }
    }
}

#[test]
fn a_certificate_request_of_normal_size_still_works() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    // 40 authorities of 100 bytes: about 4.2 KiB, more than most servers that ask send.
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).request_names(40, 100).start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("a CertificateRequest of 40 names of 100 bytes: {r:?}, peak {extra} bytes");
    assert!(r.is_ok(), "{r:?}");
    assert!(extra < CEILING, "{extra}");
}

#[test]
fn a_chain_of_ten_thousand_tiny_certificates_encrypted_costs_little_and_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let mut certs = chain(&[&leaf]);
    certs.extend(std::iter::repeat_n(vec![0x30u8], 10_500));
    let server = Setup::new(&certs, &leaf.key_der()).start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("a Certificate of 10 501 entries, encrypted: {r:?}, peak {extra} bytes");
    assert_eq!(r, Err(Refusal::TooLarge(Size::Chain)));
    assert!(extra < CEILING, "{extra}");
}
