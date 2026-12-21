//! Feeds the DHCP client arbitrary datagrams (docs/design-network.md 5.3,
//! 8.2): nothing may panic, a parsed message must build again into one that
//! parses the same, and a lease the client reports must satisfy its sanity
//! limits whatever the server sent.
//!
//! Run with `cargo +nightly fuzz run net_dhcp` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_net::dhcp::{self, Client, Output};
use nacre_net::Mac;

const MAC: Mac = Mac([2, 0, 0, 0, 0, 1]);

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = dhcp::parse(data) {
        let mut buf = [0u8; 600];
        if !m.reply {
            let n = dhcp::emit_request(&mut buf, &m).unwrap();
            // Re-emitting drops the options the client never sends.
            let again = dhcp::parse(&buf[..n]).unwrap();
            assert_eq!((again.xid, again.chaddr, again.kind, again.ciaddr), (m.xid, m.chaddr, m.kind, m.ciaddr));
        }
    }

    // Drive a client to the state that accepts the datagram, using the xid it
    // drew (the fuzzer cannot guess it, so patch the datagram's own).
    let mut c = Client::new(MAC, 0, 0x1111_2222_3333_4444);
    let mut out = [0u8; 600];
    let mut now = 2_000u64;
    let Some(Output::Transmit(_)) = c.poll(now, 5, &mut out) else { panic!("no DISCOVER") };
    let xid = dhcp::parse(&out).unwrap().xid;
    let mut patched = data.to_vec();
    if let Some(x) = patched.get_mut(4..8) {
        x.copy_from_slice(&xid.to_be_bytes());
    }
    if let Some(h) = patched.get_mut(28..34) {
        h.copy_from_slice(&MAC.0);
    }
    for round in 0..4u64 {
        for d in [data, &patched[..]] {
            let _ = c.receive(now, round, dhcp::SERVER_PORT, d);
            while let Some(o) = c.poll(now, round, &mut out) {
                if let Output::Bound(l) | Output::Renewed(l) = o {
                    assert!((dhcp::MIN_LEASE_SECS..=dhcp::MAX_LEASE_SECS).contains(&l.lease_secs));
                    assert!(l.t1_secs < l.t2_secs && l.t2_secs < l.lease_secs);
                    assert!((8..=30).contains(&l.prefix_len));
                    assert!(l.dns_servers().len() <= dhcp::MAX_DNS);
                }
            }
        }
        now += 4_000_000;
    }
});
