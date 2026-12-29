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

// ---- S1 of the review of T3: what rustls allocates for a message before anything of it is checked ----
//
// The guest has about 612 KiB of heap beside the image and the stack (docs/design-tls.md, "T3 as built"). Each case below is a message that
// rustls would take whole and allocate an entry for each of its parts, and the peak is that of the host's allocator above the start.
// Without the limit the peaks were: a `Certificate` of empty entries in the clear 1 255 KiB, a `CertificateRequest` of one-byte names in
// the clear 1 271 KiB, the same encrypted with 16 000 names 769 KiB (and 10 500 one-byte certificates in an encrypted `Certificate`, 1 255 KiB).
// The ceiling here is 192 KiB above the start: the peaks with the limits are 106 to 113 KiB (the buffers of the connection), so a limit that
// is gone shows as a peak several times over it, and 192 leaves the guest's 612 KiB room for the chain (448 KiB for the fattest that is taken).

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

#[test]
fn a_certificate_of_empty_entries_in_the_clear_costs_little_and_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("clear-certificate").start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("a Certificate of empty entries in the clear: {r:?}, peak {extra} bytes");
    assert!(matches!(r, Err(Refusal::Protocol(_))), "{r:?}");
    assert!(extra < CEILING, "{extra}");
}

#[test]
fn a_certificate_request_of_one_byte_names_in_the_clear_costs_little_and_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).mode("clear-request").start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("a CertificateRequest of one-byte names in the clear: {r:?}, peak {extra} bytes");
    assert!(matches!(r, Err(Refusal::Protocol(_))), "{r:?}");
    assert!(extra < CEILING, "{extra}");
}

#[test]
fn a_certificate_request_of_sixteen_thousand_names_encrypted_costs_little_and_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (root, config) = good_config();
    let leaf = root.leaf(&[HOST], Alg::P256, |_| {});
    let server = Setup::new(&chain(&[&leaf]), &leaf.key_der()).request_names(16_000, 1).start();
    let (r, extra) = peak_of(server.port, &config);
    eprintln!("a CertificateRequest of 16 000 names, encrypted: {r:?}, peak {extra} bytes");
    assert_eq!(r, Err(Refusal::TooLarge(Size::Message)));
    assert!(extra < CEILING, "{extra}");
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
