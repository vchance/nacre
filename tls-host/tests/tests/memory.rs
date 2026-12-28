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

#[test]
fn an_answer_that_never_ends_costs_a_fixed_amount_of_memory() {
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
    // The incoming buffer (about 33 KiB), the outgoing one, rustls' state: well under 512 KiB; and
    // nothing that grows with the answer (32 MiB went through).
    assert!(extra < 512 * 1024, "{extra}");
}
