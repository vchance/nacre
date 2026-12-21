//! Round trips, hostile tables and properties for every format (stage N1).

use nacre_net::checksum;
use nacre_net::{arp, ethernet, frame, icmp, ipv4, udp, Error, Ipv4Addr, Mac};
use proptest::prelude::*;

const A: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const B: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const M1: Mac = Mac([2, 0, 0, 0, 0, 1]);
const M2: Mac = Mac([2, 0, 0, 0, 0, 2]);

fn repr(protocol: u8) -> ipv4::Repr {
    ipv4::Repr { tos: 0, id: 7, dont_fragment: true, ttl: 64, protocol, src: A, dst: B }
}

// ---- checksum ----

#[test]
fn checksum_rfc1071_example() {
    // RFC 1071 section 3: 00 01 f2 03 f4 f5 f6 f7 sums to ddf2 (ones' complement).
    let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
    assert_eq!(checksum::fold(checksum::sum(&data, 0)), 0xddf2);
    assert_eq!(checksum::checksum(&data), !0xddf2);
}

#[test]
fn checksum_edges() {
    assert_eq!(checksum::checksum(&[]), 0xffff);
    assert_eq!(checksum::checksum(&[0x12]), !0x1200);
    assert_eq!(checksum::checksum(&[0x12, 0x34, 0x56]), !(0x1234u16 + 0x5600));
    // All ones does not overflow: the maximum length of an IP datagram.
    let big = vec![0xffu8; 65534];
    assert_eq!(checksum::fold(checksum::sum(&big, 0)), 0xffff);
    assert!(checksum::verify(&[0xff, 0xff]));
    assert!(!checksum::verify(&[]));
}

#[test]
fn checksum_pieces_equal_whole() {
    let data: Vec<u8> = (0..101u8).collect();
    let whole = checksum::sum(&data, 0);
    let split = checksum::sum(&data[50..], checksum::sum(&data[..50], 0));
    assert_eq!(checksum::fold(whole), checksum::fold(split));
}

// ---- Ethernet ----

#[test]
fn ethernet_round_trip_and_hostile() {
    let mut buf = [0u8; 64];
    let n = ethernet::emit(&mut buf, M1, M2, 0x0800, b"hello").unwrap();
    let f = ethernet::parse(&buf[..n]).unwrap();
    assert_eq!((f.dst, f.src, f.ethertype, f.payload), (M1, M2, 0x0800, &b"hello"[..]));
    // Zero-length payload.
    let n = ethernet::emit(&mut buf, M1, M2, 0x0806, b"").unwrap();
    assert!(ethernet::parse(&buf[..n]).unwrap().payload.is_empty());
    // Truncated at every length below the header.
    for len in 0..ethernet::HEADER_LEN {
        assert_eq!(ethernet::parse(&buf[..len]), Err(Error::Truncated));
    }
    // 802.3 length, and VLAN tags.
    for t in [0u16, 46, 1500, 0x05ff, 0x8100, 0x88a8] {
        let mut b = buf;
        b[12..14].copy_from_slice(&t.to_be_bytes());
        assert_eq!(ethernet::parse(&b[..20]), Err(Error::Unsupported), "{t:#x}");
    }
    // Output buffer too small.
    assert_eq!(ethernet::emit(&mut buf[..15], M1, M2, 0x0800, b"ab"), Err(Error::BufferTooSmall));
    assert_eq!(ethernet::emit_header(&mut buf[..13], M1, M2, 0x0800), Err(Error::BufferTooSmall));
}

// ---- ARP ----

fn arp_packet(op: arp::Operation) -> arp::Packet {
    arp::Packet { operation: op, sender_mac: M1, sender_ip: A, target_mac: Mac::ZERO, target_ip: B }
}

#[test]
fn arp_round_trip_and_hostile() {
    for op in [arp::Operation::Request, arp::Operation::Reply] {
        let mut buf = [0u8; 60];
        let p = arp_packet(op);
        assert_eq!(arp::emit(&mut buf, &p), Ok(arp::LEN));
        assert_eq!(arp::parse(&buf), Ok(p)); // trailing padding ignored
        assert_eq!(arp::parse(&buf[..28]), Ok(p));
    }
    let mut buf = [0u8; 28];
    arp::emit(&mut buf, &arp_packet(arp::Operation::Request)).unwrap();
    for len in 0..28 {
        assert_eq!(arp::parse(&buf[..len]), Err(Error::Truncated));
    }
    // Wrong hardware type, protocol type, address lengths.
    for (at, v) in [(1usize, 6u8), (2, 1), (3, 6), (4, 8), (5, 6)] {
        let mut b = buf;
        b[at] = v;
        assert_eq!(arp::parse(&b), Err(Error::BadField), "byte {at}");
    }
    // Other operations (RARP, inverse ARP) and zero.
    for op in [0u16, 3, 4, 8, 0xffff] {
        let mut b = buf;
        b[6..8].copy_from_slice(&op.to_be_bytes());
        assert_eq!(arp::parse(&b), Err(Error::Unsupported));
    }
    assert_eq!(arp::emit(&mut [0u8; 27], &arp_packet(arp::Operation::Reply)), Err(Error::BufferTooSmall));
}

// ---- IPv4 ----

fn ip_bytes(payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; 20 + payload.len()];
    let n = ipv4::emit(&mut buf, &repr(17), payload).unwrap();
    assert_eq!(n, buf.len());
    buf
}

/// Rewrites a header byte range and fixes the checksum so only that field is wrong.
fn with_header(mut pkt: Vec<u8>, edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    edit(&mut pkt);
    let ihl = usize::from(pkt[0] & 0xf) * 4;
    if ihl >= 20 && ihl <= pkt.len() {
        pkt[10] = 0;
        pkt[11] = 0;
        let c = checksum::checksum(&pkt[..ihl]);
        pkt[10..12].copy_from_slice(&c.to_be_bytes());
    }
    pkt
}

#[test]
fn ipv4_round_trip() {
    for payload in [&b""[..], b"x", b"abc", &[7u8; 1480]] {
        let pkt = ip_bytes(payload);
        let p = ipv4::parse(&pkt).unwrap();
        assert_eq!((p.repr, p.header_len, p.payload), (repr(17), 20, payload));
    }
    // The maximum: 65 515 bytes of payload.
    let big = vec![1u8; 65535 - 20];
    let pkt = ip_bytes(&big);
    assert_eq!(ipv4::parse(&pkt).unwrap().payload.len(), big.len());
    // One more is refused.
    let mut buf = vec![0u8; 70000];
    assert_eq!(ipv4::emit(&mut buf, &repr(17), &vec![0u8; 65536 - 20]), Err(Error::BadLength));
    assert_eq!(ipv4::emit_header(&mut buf, &repr(17), 65536 - 20), Err(Error::BadLength));
    assert_eq!(ipv4::emit_header(&mut buf, &repr(17), usize::MAX), Err(Error::BadLength));
}

#[test]
fn ipv4_hostile() {
    let good = ip_bytes(b"payload!");
    for len in 0..good.len() {
        assert!(ipv4::parse(&good[..len]).is_err(), "len {len}");
    }
    assert_eq!(ipv4::parse(&[]), Err(Error::Truncated));
    // Version 6, version 0.
    for v in [0x65u8, 0x05, 0x85] {
        assert_eq!(ipv4::parse(&with_header(good.clone(), |p| p[0] = v)), Err(Error::BadField));
    }
    // IHL below 5.
    for ihl in 0..5u8 {
        assert_eq!(ipv4::parse(&with_header(good.clone(), |p| p[0] = 0x40 | ihl)), Err(Error::BadLength));
    }
    // IHL past the packet.
    assert_eq!(ipv4::parse(&with_header(good.clone(), |p| p[0] = 0x4f)), Err(Error::Truncated));
    // Total length: below the header, past the packet, 0, 65535.
    for t in [0u16, 19, 29, 30, 0xffff] {
        let pkt = with_header(good.clone(), |p| p[2..4].copy_from_slice(&t.to_be_bytes()));
        let r = ipv4::parse(&pkt);
        assert_eq!(r, Err(Error::BadLength), "total {t}");
    }
    // Bad checksum: any single bit of the header.
    for bit in 0..160 {
        let mut p = good.clone();
        p[bit / 8] ^= 1 << (bit % 8);
        assert!(ipv4::parse(&p).is_err(), "bit {bit}");
    }
    // Fragments: MF, offset, both; DF alone and the reserved bit are not.
    for fo in [0x2000u16, 0x0001, 0x1fff, 0x2001, 0x20ff] {
        let pkt = with_header(good.clone(), |p| p[6..8].copy_from_slice(&fo.to_be_bytes()));
        let r = ipv4::parse(&pkt);
        assert_eq!(r, Err(Error::Fragment), "{fo:#x}");
    }
    assert!(ipv4::parse(&with_header(good.clone(), |p| p[6] = 0x40)).is_ok());
    assert!(ipv4::parse(&with_header(good.clone(), |p| p[6] = 0x80)).is_ok());
    // Ethernet padding after the total length is cut off.
    let mut padded = good.clone();
    padded.extend_from_slice(&[0; 20]);
    assert_eq!(ipv4::parse(&padded).unwrap().payload, b"payload!");
}

#[test]
fn ipv4_options_are_skipped() {
    // IHL 6: four option bytes (NOP NOP NOP EOL), then 3 payload bytes.
    let pkt = with_header(
        {
            let mut p = ip_bytes(b"");
            p[0] = 0x46;
            p.splice(20..20, [1, 1, 1, 0]);
            p.extend_from_slice(b"abc");
            let t = (p.len() as u16).to_be_bytes();
            p[2..4].copy_from_slice(&t);
            p
        },
        |_| {},
    );
    let p = ipv4::parse(&pkt).unwrap();
    assert_eq!((p.header_len, p.payload), (24, &b"abc"[..]));
    // Maximum header, 60 bytes of garbage options, empty payload.
    let mut pkt = ip_bytes(b"");
    pkt[0] = 0x4f;
    pkt.splice(20..20, [0xff; 40]);
    let t = (pkt.len() as u16).to_be_bytes();
    let pkt = with_header(pkt, |p| p[2..4].copy_from_slice(&t));
    let p = ipv4::parse(&pkt).unwrap();
    assert_eq!((p.header_len, p.payload.len()), (60, 0));
}

// ---- ICMP ----

#[test]
fn icmp_round_trip_and_hostile() {
    for data in [&b""[..], b"a", b"ab", b"abc", &[9u8; 1472]] {
        for kind in [icmp::Kind::Request, icmp::Kind::Reply] {
            let e = icmp::Echo { kind, ident: 0x1234, seq: 0xfffe, data };
            let mut buf = vec![0u8; 8 + data.len()];
            assert_eq!(icmp::emit(&mut buf, &e), Ok(buf.len()));
            assert_eq!(icmp::parse(&buf), Ok(e));
        }
    }
    let e = icmp::Echo { kind: icmp::Kind::Request, ident: 1, seq: 2, data: b"odd" };
    let mut buf = [0u8; 11];
    icmp::emit(&mut buf, &e).unwrap();
    for len in 0..8 {
        assert_eq!(icmp::parse(&buf[..len]), Err(Error::Truncated));
    }
    // A shortened message fails its checksum.
    assert_eq!(icmp::parse(&buf[..10]), Err(Error::BadChecksum));
    for bit in 0..buf.len() * 8 {
        let mut b = buf;
        b[bit / 8] ^= 1 << (bit % 8);
        assert!(icmp::parse(&b).is_err(), "bit {bit}");
    }
    // Other types and codes with a good checksum.
    for (t, c) in [(3u8, 3u8), (11, 0), (8, 1), (0, 5), (255, 255)] {
        let mut b = [t, c, 0, 0, 0, 1, 0, 2];
        let s = checksum::checksum(&b);
        b[2..4].copy_from_slice(&s.to_be_bytes());
        assert_eq!(icmp::parse(&b), Err(Error::Unsupported));
    }
    assert_eq!(icmp::emit(&mut [0u8; 10], &e), Err(Error::BufferTooSmall));
}

// ---- UDP ----

#[test]
fn udp_round_trip_and_hostile() {
    for payload in [&b""[..], b"x", b"odd", &[3u8; 1472], &[0u8; 65527]] {
        let d = udp::Datagram { src_port: 5353, dst_port: 53, payload };
        let mut buf = vec![0u8; 8 + payload.len()];
        assert_eq!(udp::emit(&mut buf, A, B, &d), Ok(buf.len()));
        assert_eq!(udp::parse(&buf, A, B), Ok(d));
        // The wrong addresses fail the pseudo-header.
        assert_eq!(udp::parse(&buf, B, B), Err(Error::BadChecksum));
    }
    // Too long for the length field.
    let mut big = vec![0u8; 70000];
    let d = udp::Datagram { src_port: 1, dst_port: 2, payload: &[0u8; 65528] };
    assert_eq!(udp::emit(&mut big, A, B, &d), Err(Error::BadLength));
    let d = udp::Datagram { src_port: 1, dst_port: 2, payload: b"hello" };
    let mut buf = [0u8; 13];
    udp::emit(&mut buf, A, B, &d).unwrap();
    for len in 0..8 {
        assert_eq!(udp::parse(&buf[..len], A, B), Err(Error::Truncated));
    }
    // Length field past the data, and below the header.
    for l in [14u16, 0xffff] {
        let mut b = buf;
        b[4..6].copy_from_slice(&l.to_be_bytes());
        assert_eq!(udp::parse(&b, A, B), Err(Error::BadLength));
    }
    for l in 0..8u16 {
        let mut b = buf;
        b[4..6].copy_from_slice(&l.to_be_bytes());
        assert_eq!(udp::parse(&b, A, B), Err(Error::BadLength));
    }
    // A bit flip anywhere is caught (or is the checksum field going to zero: not for one bit).
    for bit in 0..buf.len() * 8 {
        let mut b = buf;
        b[bit / 8] ^= 1 << (bit % 8);
        assert!(udp::parse(&b, A, B).is_err(), "bit {bit}");
    }
    // Checksum zero means none: accepted with any content.
    let mut b = buf;
    b[6] = 0;
    b[7] = 0;
    b[8] ^= 0xff;
    assert!(udp::parse(&b, A, B).is_ok());
    // Shorter length than the data: the rest is cut (IP padding).
    let mut b = [0u8; 20];
    let n = udp::emit(&mut b, A, B, &d).unwrap();
    assert_eq!(n, 13);
    assert_eq!(udp::parse(&b, A, B).unwrap().payload, b"hello");
    assert_eq!(udp::emit(&mut [0u8; 12], A, B, &d), Err(Error::BufferTooSmall));
}

#[test]
fn udp_checksum_never_emitted_as_zero() {
    // Search for a payload whose checksum computes to zero; it must go out as ffff.
    let mut found = false;
    for x in 0..=u16::MAX {
        let payload = x.to_be_bytes();
        let d = udp::Datagram { src_port: 1, dst_port: 2, payload: &payload };
        let mut buf = [0u8; 10];
        udp::emit(&mut buf, A, B, &d).unwrap();
        assert_ne!(&buf[6..8], &[0, 0]);
        found |= buf[6..8] == [0xff, 0xff];
        assert!(udp::parse(&buf, A, B).is_ok());
    }
    assert!(found);
}

// ---- whole frames ----

fn udp_frame(payload: &[u8]) -> Vec<u8> {
    let d = udp::Datagram { src_port: 1000, dst_port: 2000, payload };
    let mut u = vec![0u8; 8 + payload.len()];
    udp::emit(&mut u, A, B, &d).unwrap();
    let mut ip = vec![0u8; 20 + u.len()];
    ipv4::emit(&mut ip, &repr(17), &u).unwrap();
    let mut f = vec![0u8; 14 + ip.len()];
    ethernet::emit(&mut f, M1, M2, 0x0800, &ip).unwrap();
    f
}

#[test]
fn frame_udp_icmp_arp() {
    let f = udp_frame(b"data");
    match frame::parse(&f).unwrap().payload {
        frame::Payload::Udp(r, d) => assert_eq!((r, d.payload, d.dst_port), (repr(17), &b"data"[..], 2000)),
        other => panic!("{other:?}"),
    }
    // Every truncation of the frame is an error, never a panic.
    for len in 0..f.len() {
        assert!(frame::parse(&f[..len]).is_err());
    }
    let mut a = [0u8; 28];
    arp::emit(&mut a, &arp_packet(arp::Operation::Request)).unwrap();
    let mut f = [0u8; 60];
    ethernet::emit(&mut f, Mac::BROADCAST, M1, 0x0806, &a).unwrap();
    assert!(matches!(frame::parse(&f).unwrap().payload, frame::Payload::Arp(_)));
    // IPv6 ethertype.
    f[12..14].copy_from_slice(&[0x86, 0xdd]);
    assert_eq!(frame::parse(&f), Err(Error::Unsupported));
    // ICMP and an unknown protocol.
    let e = icmp::Echo { kind: icmp::Kind::Request, ident: 3, seq: 4, data: b"ping" };
    let mut i = [0u8; 12];
    icmp::emit(&mut i, &e).unwrap();
    let mut ip = [0u8; 32];
    ipv4::emit(&mut ip, &repr(1), &i).unwrap();
    let mut f = [0u8; 46];
    ethernet::emit(&mut f, M1, M2, 0x0800, &ip).unwrap();
    assert!(matches!(frame::parse(&f).unwrap().payload, frame::Payload::Icmp(_, e2) if e2 == e));
    let mut ip = [0u8; 24];
    ipv4::emit(&mut ip, &repr(6), b"tcp!").unwrap();
    let mut f = [0u8; 38];
    ethernet::emit(&mut f, M1, M2, 0x0800, &ip).unwrap();
    assert!(matches!(frame::parse(&f).unwrap().payload, frame::Payload::Other(_, b"tcp!")));
}

// ---- properties ----

fn ipv4_repr() -> impl Strategy<Value = ipv4::Repr> {
    (any::<u8>(), any::<u16>(), any::<bool>(), any::<u8>(), any::<u8>(), any::<[u8; 4]>(), any::<[u8; 4]>()).prop_map(
        |(tos, id, dont_fragment, ttl, protocol, s, d)| ipv4::Repr { tos, id, dont_fragment, ttl, protocol, src: Ipv4Addr(s), dst: Ipv4Addr(d) },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn parse_never_panics(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let _ = frame::parse(&data);
        let _ = ethernet::parse(&data);
        let _ = arp::parse(&data);
        let _ = ipv4::parse(&data);
        let _ = icmp::parse(&data);
        let _ = udp::parse(&data, A, B);
    }

    /// Mutating a valid frame must never panic either, and the parsers must
    /// reach deeper than random bytes do.
    #[test]
    fn mutated_frames_never_panic(payload in proptest::collection::vec(any::<u8>(), 0..64), edits in proptest::collection::vec((any::<usize>(), any::<u8>()), 0..6), cut in any::<usize>()) {
        let mut f = udp_frame(&payload);
        for (at, v) in edits {
            let n = f.len();
            f[at % n] = v;
        }
        let keep = cut % (f.len() + 1);
        let _ = frame::parse(&f[..keep]);
    }

    #[test]
    fn checksum_of_message_with_checksum_verifies(data in proptest::collection::vec(any::<u8>(), 0..300)) {
        // Append the checksum as a trailing word (even length): the whole verifies.
        let mut d = data;
        if d.len() % 2 == 1 { d.push(0); }
        let c = checksum::checksum(&d);
        d.extend_from_slice(&c.to_be_bytes());
        prop_assert!(checksum::verify(&d));
    }

    #[test]
    fn ethernet_round_trip(dst in any::<[u8; 6]>(), src in any::<[u8; 6]>(), t in 0x0600u16.., payload in proptest::collection::vec(any::<u8>(), 0..1500)) {
        prop_assume!(t != 0x8100 && t != 0x88a8);
        let mut buf = vec![0u8; 14 + payload.len()];
        let n = ethernet::emit(&mut buf, Mac(dst), Mac(src), t, &payload).unwrap();
        let f = ethernet::parse(&buf[..n]).unwrap();
        prop_assert_eq!((f.dst, f.src, f.ethertype, f.payload), (Mac(dst), Mac(src), t, &payload[..]));
    }

    #[test]
    fn arp_round_trip(req in any::<bool>(), sm in any::<[u8; 6]>(), si in any::<[u8; 4]>(), tm in any::<[u8; 6]>(), ti in any::<[u8; 4]>()) {
        let p = arp::Packet { operation: if req { arp::Operation::Request } else { arp::Operation::Reply }, sender_mac: Mac(sm), sender_ip: Ipv4Addr(si), target_mac: Mac(tm), target_ip: Ipv4Addr(ti) };
        let mut buf = [0u8; 28];
        arp::emit(&mut buf, &p).unwrap();
        prop_assert_eq!(arp::parse(&buf), Ok(p));
    }

    #[test]
    fn ipv4_round_trip_any(r in ipv4_repr(), payload in proptest::collection::vec(any::<u8>(), 0..1500), pad in 0usize..30) {
        let mut buf = vec![0u8; 20 + payload.len() + pad];
        let n = ipv4::emit(&mut buf, &r, &payload).unwrap();
        let p = ipv4::parse(&buf).unwrap();
        prop_assert_eq!(n, 20 + payload.len());
        prop_assert_eq!((p.repr, p.header_len, p.payload), (r, 20, &payload[..]));
    }

    #[test]
    fn icmp_round_trip(req in any::<bool>(), ident in any::<u16>(), seq in any::<u16>(), data in proptest::collection::vec(any::<u8>(), 0..1500)) {
        let e = icmp::Echo { kind: if req { icmp::Kind::Request } else { icmp::Kind::Reply }, ident, seq, data: &data };
        let mut buf = vec![0u8; 8 + data.len()];
        icmp::emit(&mut buf, &e).unwrap();
        prop_assert_eq!(icmp::parse(&buf), Ok(e));
    }

    #[test]
    fn udp_round_trip(sp in any::<u16>(), dp in any::<u16>(), s in any::<[u8; 4]>(), d in any::<[u8; 4]>(), payload in proptest::collection::vec(any::<u8>(), 0..1500)) {
        let dg = udp::Datagram { src_port: sp, dst_port: dp, payload: &payload };
        let mut buf = vec![0u8; 8 + payload.len()];
        udp::emit(&mut buf, Ipv4Addr(s), Ipv4Addr(d), &dg).unwrap();
        prop_assert_eq!(udp::parse(&buf, Ipv4Addr(s), Ipv4Addr(d)), Ok(dg));
    }

    /// Emit into a buffer of any size: an error or exactly the bytes, no panic.
    #[test]
    fn emit_into_short_buffers(size in 0usize..80, payload in proptest::collection::vec(any::<u8>(), 0..40)) {
        let mut buf = vec![0u8; size];
        let _ = ethernet::emit(&mut buf, M1, M2, 0x0800, &payload);
        let _ = ipv4::emit(&mut buf, &repr(17), &payload);
        let _ = udp::emit(&mut buf, A, B, &udp::Datagram { src_port: 1, dst_port: 2, payload: &payload });
        let _ = icmp::emit(&mut buf, &icmp::Echo { kind: icmp::Kind::Reply, ident: 0, seq: 0, data: &payload });
        let _ = arp::emit(&mut buf, &arp_packet(arp::Operation::Reply));
    }
}
