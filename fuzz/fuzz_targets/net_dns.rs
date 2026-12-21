//! Feeds the DNS stub arbitrary responses (docs/design-network.md 5.3, 8.2):
//! nothing may panic; names decode within 255 bytes; an accepted answer has
//! at most 4 addresses and a TTL within the cap; the cache stays bounded.
//!
//! Run with `cargo +nightly fuzz run net_dns` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_net::dns::{self, Poll, Received, Resolver, Started};
use nacre_net::Ipv4Addr;

const SERVER: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);

fuzz_target!(|data: &[u8]| {
    let _ = dns::parse_response(data);
    for at in [0usize, 12, data.len() / 2] {
        if let Ok((name, end)) = dns::decode_name(data, at) {
            assert!(name.as_bytes().len() <= dns::MAX_WIRE_NAME && end <= data.len());
        }
    }

    // A real query, answered with the fuzzer's bytes patched to carry its id
    // and question, and also with the bytes unpatched.
    let mut r = Resolver::new(SERVER);
    let mut buf = [0u8; 512];
    let Ok(Started::Pending) = r.resolve(0, 1, b"www.example.org", 0x4242, 40_000, 0x55aa) else { panic!() };
    let Some(Poll::Send { len, .. }) = r.poll(0, &mut buf) else { panic!() };
    let query = buf[..len].to_vec();
    let mut patched = data.to_vec();
    if patched.len() >= 12 {
        patched[..2].copy_from_slice(&query[..2]);
        patched[2] |= 0x80; // QR
        patched[4..6].copy_from_slice(&[0, 1]);
        let q = &query[12..];
        let end = q.iter().position(|&b| b == 0).map_or(0, |i| i + 5);
        let mut with_q = patched[..12].to_vec();
        with_q.extend_from_slice(&q[..end]);
        with_q.extend_from_slice(&patched[12..]);
        patched = with_q;
    }
    for d in [data, &patched[..]] {
        match r.receive(10, SERVER, 53, 40_000, d) {
            Received::Done { result: Ok(a), .. } => {
                assert!(a.addresses().len() <= dns::MAX_ADDRS && a.ttl_secs <= dns::MAX_TTL_SECS);
            }
            _ => {}
        }
        assert!(r.cached() <= dns::CACHE_ENTRIES);
    }
});
