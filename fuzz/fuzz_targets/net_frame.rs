//! Feeds the network stack's parsers arbitrary frames (docs/design-network.md
//! 5.3, 8.2): nothing may panic, and whatever parses must be bounded by its
//! input and must build again into something that parses to the same.
//!
//! Run with `cargo +nightly fuzz run net_frame` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_net::frame::{self, Payload};
use nacre_net::{arp, ethernet, icmp, ipv4, udp};

fuzz_target!(|data: &[u8]| {
    // Each layer on its own, from the first byte, and then the whole stack.
    let _ = ethernet::parse(data);
    let _ = arp::parse(data);
    let _ = ipv4::parse(data);
    let _ = icmp::parse(data);
    let _ = udp::parse(data, nacre_net::Ipv4Addr([10, 0, 2, 15]), nacre_net::Ipv4Addr([10, 0, 2, 2]));

    let Ok(parsed) = frame::parse(data) else { return };
    assert!(parsed.eth.payload.len() + ethernet::HEADER_LEN == data.len());
    let mut buf = vec![0u8; data.len() + 64];
    match parsed.payload {
        Payload::Arp(p) => {
            let n = arp::emit(&mut buf, &p).unwrap();
            assert_eq!(arp::parse(&buf[..n]), Ok(p));
        }
        Payload::Icmp(_, e) => {
            assert!(e.data.len() <= data.len());
            let n = icmp::emit(&mut buf, &e).unwrap();
            assert_eq!(icmp::parse(&buf[..n]), Ok(e));
        }
        Payload::Udp(r, d) => {
            assert!(d.payload.len() <= data.len());
            let n = udp::emit(&mut buf, r.src, r.dst, &d).unwrap();
            assert_eq!(udp::parse(&buf[..n], r.src, r.dst), Ok(d));
        }
        Payload::Other(r, payload) => {
            assert!(payload.len() <= data.len());
            let n = ipv4::emit(&mut buf, &r, payload).unwrap();
            let again = ipv4::parse(&buf[..n]).unwrap();
            assert_eq!((again.repr, again.payload), (r, payload));
        }
    }
});
