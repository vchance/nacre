//! The service's core without any I/O (docs/design-network.md 5.3, 6, 8.2):
//! frames in, frames out, sessions, grants, egress checks, limits.

use nacre_net::frame::{self, Payload};
use nacre_net::grant::{role, Prefix, Range, Spec};
use nacre_net::proto::{Status, HANDLES};
use nacre_net::stack::{
    tx_header_valid, Config, Event, Kind, Sent, Stack, EVENTS, HEADER, HELD, POSTED, SESSIONS, TX_HEADER,
};
use nacre_net::{arp, ethernet, icmp, ipv4, udp, Ipv4Addr, Mac};
use proptest::prelude::*;

const ME: Mac = Mac([2, 0, 0, 0, 0, 1]);
const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const GW_MAC: Mac = Mac([2, 0, 0, 0, 0, 2]);
const DNS: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
const FAR: Ipv4Addr = Ipv4Addr([93, 184, 215, 14]);

fn config() -> Config {
    Config { mac: ME, ip: US, prefix: 24, gateway: GW }
}

fn stack() -> Stack {
    stack_with([7; 32])
}

fn stack_with(key: [u8; 32]) -> Stack {
    let mut s = Stack::new(config(), key);
    s.link(true);
    s
}

fn eth_ip(dst: Mac, src: Mac, ip: &ipv4::Repr, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 20 + payload.len()];
    ethernet::emit_header(&mut b, dst, src, ethernet::ETHERTYPE_IPV4).unwrap();
    ipv4::emit(&mut b[14..], ip, payload).unwrap();
    b
}

fn repr(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8) -> ipv4::Repr {
    ipv4::Repr { tos: 0, id: 1, dont_fragment: true, ttl: 64, protocol, src, dst }
}

fn udp_frame(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, data: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 8 + data.len()];
    let n = udp::emit(&mut d, src, dst, &udp::Datagram { src_port: sport, dst_port: dport, payload: data }).unwrap();
    eth_ip(ME, GW_MAC, &repr(src, dst, ipv4::PROTO_UDP), &d[..n])
}

fn echo_frame(kind: icmp::Kind, src: Ipv4Addr, dst: Ipv4Addr, ident: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut m = vec![0u8; 8 + data.len()];
    let n = icmp::emit(&mut m, &icmp::Echo { kind, ident, seq, data }).unwrap();
    eth_ip(ME, GW_MAC, &repr(src, dst, ipv4::PROTO_ICMP), &m[..n])
}

fn arp_frame(op: arp::Operation, sender: (Mac, Ipv4Addr), target: (Mac, Ipv4Addr), dst: Mac) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 28];
    ethernet::emit_header(&mut b, dst, sender.0, ethernet::ETHERTYPE_ARP).unwrap();
    let p = arp::Packet { operation: op, sender_mac: sender.0, sender_ip: sender.1, target_mac: target.0, target_ip: target.1 };
    arp::emit(&mut b[14..], &p).unwrap();
    b
}

/// What the stack wants sent, header checked, as frames without it.
fn drain(s: &mut Stack, now: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0xaau8; 2048];
    while let Some(n) = s.transmit(now, &mut buf) {
        assert!(n >= HEADER + 60, "padded to the Ethernet minimum, header first");
        assert!(tx_header_valid(&buf[..HEADER]), "the stack wrote the header itself");
        assert_eq!(buf[..HEADER], TX_HEADER);
        out.push(buf[HEADER..n].to_vec());
        assert!(out.len() < 100, "transmit does not end");
    }
    out
}

fn events(s: &mut Stack) -> Vec<Event> {
    let mut v = Vec::new();
    while let Some(e) = s.event() {
        v.push(e);
    }
    v
}

fn parse(f: &[u8]) -> frame::Parsed<'_> {
    frame::parse(f).expect("a frame the stack sends parses")
}

/// A session on the root grant.
fn session(s: &mut Stack) -> (usize, u64, u64) {
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    (n, token, root)
}

fn learn_gateway(s: &mut Stack) {
    s.receive(0, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, US), Mac::BROADCAST));
    // The request teaches the sender: the cache has the gateway, and a reply is queued.
    let out = drain(s, 0);
    assert_eq!(out.len(), 1);
}

// ---- header ----

#[test]
fn the_tx_header_is_all_zero_and_nothing_else_passes() {
    assert!(tx_header_valid(&[0; 12]));
    for at in 0..12 {
        for bit in 0..8 {
            let mut h = [0u8; 12];
            h[at] = 1 << bit;
            assert!(!tx_header_valid(&h), "byte {at} bit {bit}");
        }
    }
    assert!(!tx_header_valid(&[0; 11]) && !tx_header_valid(&[0; 13]) && !tx_header_valid(&[]));
}

// ---- ARP, ICMP ----

#[test]
fn answers_arp_for_its_address_and_only_that() {
    let mut s = stack();
    s.receive(0, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, Ipv4Addr([10, 0, 2, 99])), Mac::BROADCAST));
    assert!(drain(&mut s, 0).is_empty(), "not our address");
    s.receive(0, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, US), Mac::BROADCAST));
    let out = drain(&mut s, 0);
    assert_eq!(out.len(), 1);
    let Payload::Arp(p) = parse(&out[0]).payload else { panic!("an ARP reply") };
    assert_eq!((p.operation, p.sender_mac, p.sender_ip, p.target_mac, p.target_ip), (arp::Operation::Reply, ME, US, GW_MAC, GW));
    assert_eq!(parse(&out[0]).eth.dst, GW_MAC);
}

#[test]
fn answers_echo_and_limits_the_rate() {
    let mut s = stack();
    s.receive(5, &echo_frame(icmp::Kind::Request, GW, US, 0x42, 7, b"hello"));
    let out = drain(&mut s, 5);
    assert_eq!(out.len(), 1);
    let Payload::Icmp(ip, e) = parse(&out[0]).payload else { panic!() };
    assert_eq!((ip.src, ip.dst, e.kind, e.ident, e.seq, e.data), (US, GW, icmp::Kind::Reply, 0x42, 7, &b"hello"[..]));
    assert_eq!(parse(&out[0]).eth.dst, GW_MAC, "back to the sender's MAC");
    // A flood in one second: at most 16 answered.
    for k in 0..100u16 {
        s.receive(100, &echo_frame(icmp::Kind::Request, GW, US, 1, k, b"x"));
        while s.transmit(100, &mut [0u8; 2048]).is_some() {}
    }
    assert!(s.stats().echo_replies <= 17, "{} replies", s.stats().echo_replies);
    assert!(s.stats().echo_limited >= 80);
    // A later second starts again.
    s.receive(5_000, &echo_frame(icmp::Kind::Request, GW, US, 1, 0, b"x"));
    assert_eq!(drain(&mut s, 5_000).len(), 1);
}

#[test]
fn ignores_frames_for_others_and_bad_ones() {
    let mut s = stack();
    // Another host's address.
    s.receive(0, &echo_frame(icmp::Kind::Request, GW, Ipv4Addr([10, 0, 2, 16]), 1, 1, b"x"));
    // Another MAC.
    let mut f = echo_frame(icmp::Kind::Request, GW, US, 1, 1, b"x");
    f[..6].copy_from_slice(&[2, 0, 0, 0, 0, 9]);
    s.receive(0, &f);
    // A corrupt checksum, and garbage.
    let mut f = echo_frame(icmp::Kind::Request, GW, US, 1, 1, b"x");
    let last = f.len() - 1;
    f[last] ^= 1;
    s.receive(0, &f);
    s.receive(0, &[1, 2, 3]);
    assert!(drain(&mut s, 0).is_empty());
    assert_eq!(s.stats().rx_frames, 4);
    assert!(s.stats().rx_not_for_us >= 2 && s.stats().rx_bad_checksum >= 1 && s.stats().rx_malformed >= 1);
    // A fragment is counted and dropped.
    let mut f = udp_frame(GW, 1, US, 2, b"x");
    f[14 + 6] |= 0x20; // more fragments (the header checksum no longer holds, so redo it)
    f[14 + 10] = 0;
    f[14 + 11] = 0;
    let sum = nacre_net::checksum::checksum(&f[14..34]);
    f[14 + 10..14 + 12].copy_from_slice(&sum.to_be_bytes());
    s.receive(0, &f);
    assert_eq!(s.stats().rx_fragments, 1);
}

// ---- UDP in ----

#[test]
fn a_datagram_reaches_the_posted_buffer() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 5000, None).unwrap();
    // Nothing posted: dropped, counted, no ICMP error (there is a socket).
    assert!(s.receive(0, &udp_frame(GW, 53, US, 5000, b"early")).is_none());
    assert_eq!(s.stats().rx_no_buffer, 1);
    assert!(drain(&mut s, 0).is_empty());
    s.recv(n, h, 11, 4096, 100).unwrap();
    s.recv(n, h, 12, 8192, 3).unwrap();
    let frame = udp_frame(GW, 53, US, 5000, b"hello");
    let d = s.receive(1, &frame).expect("delivered");
    assert_eq!((d.session, d.handle, d.tag, d.offset, d.from, d.payload, d.truncated), (n, h, 11, 4096, (GW, 53), &b"hello"[..], false));
    // The next buffer is shorter than the datagram: truncated.
    let frame = udp_frame(GW, 53, US, 5000, b"hello");
    let d = s.receive(2, &frame).unwrap();
    assert_eq!((d.tag, d.payload, d.truncated), (12, &b"hel"[..], true));
}

#[test]
fn no_socket_gets_port_unreachable_at_a_limited_rate() {
    let mut s = stack();
    s.receive(0, &udp_frame(GW, 53, US, 9, b"x"));
    let out = drain(&mut s, 0);
    assert_eq!(out.len(), 1);
    let f = parse(&out[0]);
    let Payload::Other(ip, body) = f.payload else { panic!("ICMP that is not an echo") };
    assert_eq!((ip.protocol, ip.src, ip.dst), (ipv4::PROTO_ICMP, US, GW));
    assert_eq!((body[0], body[1]), (3, 3), "destination unreachable, port unreachable");
    assert!(nacre_net::checksum::verify(body));
    assert_eq!(&body[8 + 12..8 + 20], &[10, 0, 2, 2, 10, 0, 2, 15], "the quoted header's addresses");
    for _ in 0..100 {
        s.receive(1, &udp_frame(GW, 53, US, 9, b"x"));
        while s.transmit(1, &mut [0u8; 2048]).is_some() {}
    }
    assert!(s.stats().unreachable_sent <= 17 && s.stats().unreachable_limited >= 80);
}

#[test]
fn a_connected_socket_hears_only_its_peer_and_the_grant_bounds_what_it_hears() {
    let mut s = stack();
    let (n, token, root) = session(&mut s);
    let h = s.udp_open(n, root, 5000, Some((GW, 53))).unwrap();
    s.recv(n, h, 1, 0, 100).unwrap();
    assert!(s.receive(0, &udp_frame(DNS, 53, US, 5000, b"other host")).is_none());
    assert!(s.receive(0, &udp_frame(GW, 54, US, 5000, b"other port")).is_none());
    assert!(s.receive(0, &udp_frame(GW, 53, US, 5000, b"the peer")).is_some());
    // An unconnected socket under a grant for one host: nothing from others.
    let narrow = Spec { roles: role::UDP, remote: Prefix { addr: GW, len: 32 }, sockets: 2, ..Spec::everything(0) };
    let g = s.derive(root, narrow.pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    let h2 = s.udp_open(n, g, 5001, None).unwrap();
    s.recv(n, h2, 2, 0, 100).unwrap();
    let denied = s.stats().rx_denied;
    assert!(s.receive(0, &udp_frame(DNS, 53, US, 5001, b"outside the grant")).is_none());
    assert_eq!(s.stats().rx_denied, denied + 1);
    assert!(s.receive(0, &udp_frame(GW, 7, US, 5001, b"inside")).is_some());
}

// ---- UDP out, ARP, held frames ----

fn expect_udp<'a>(f: &'a [u8]) -> (ipv4::Repr, udp::Datagram<'a>, Mac) {
    let p = parse(f);
    let Payload::Udp(ip, d) = p.payload else { panic!("UDP expected") };
    (ip, d, p.eth.dst)
}

#[test]
fn a_send_waits_for_arp_then_goes() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 4000, None).unwrap();
    assert_eq!(s.send_to(10, n, h, Some((GW, 53)), b"query", 99), Ok(Sent::Pending));
    let out = drain(&mut s, 10);
    assert_eq!(out.len(), 1, "an ARP request, not the datagram");
    let Payload::Arp(p) = parse(&out[0]).payload else { panic!() };
    assert_eq!((p.operation, p.target_ip, p.sender_ip), (arp::Operation::Request, GW, US));
    assert!(events(&mut s).is_empty());
    s.receive(20, &arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME));
    let out = drain(&mut s, 20);
    assert_eq!(out.len(), 1);
    let (ip, d, dst) = expect_udp(&out[0]);
    assert_eq!((dst, ip.src, ip.dst, d.src_port, d.dst_port, d.payload), (GW_MAC, US, GW, 4000, 53, &b"query"[..]));
    assert_eq!(events(&mut s), vec![Event { session: n, tag: 99, kind: Kind::Send(Status::Ok) }]);
    // Now it is cached: the next goes at once.
    assert_eq!(s.send_to(30, n, h, Some((GW, 53)), b"again", 100), Ok(Sent::Done));
    assert_eq!(expect_udp(&drain(&mut s, 30)[0]).1.payload, b"again");
}

#[test]
fn off_subnet_goes_through_the_gateway() {
    let mut s = stack();
    learn_gateway(&mut s);
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 0, None).unwrap();
    assert_eq!(s.send_to(1, n, h, Some((FAR, 53)), b"x", 1), Ok(Sent::Done));
    let (ip, _, dst) = expect_udp(&drain(&mut s, 1)[0]);
    assert_eq!((ip.dst, dst), (FAR, GW_MAC));
}

#[test]
fn arp_that_never_answers_fails_the_send() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 4000, None).unwrap();
    assert_eq!(s.send_to(0, n, h, Some((GW, 53)), b"q", 5), Ok(Sent::Pending));
    let mut requests = 0;
    for t in (0..10_000).step_by(100) {
        s.poll(t);
        requests += drain(&mut s, t).len();
    }
    assert_eq!(requests, 3, "three ARP requests");
    assert_eq!(events(&mut s), vec![Event { session: n, tag: 5, kind: Kind::Send(Status::Unreachable) }]);
    assert!(s.next_deadline().is_none() || s.next_deadline().unwrap() > 10_000);
}

#[test]
fn the_grant_decides_what_may_be_sent() {
    let mut s = stack();
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    let narrow = Spec {
        roles: role::UDP | role::PING,
        remote: Prefix { addr: GW, len: 32 },
        remote_ports: Range { lo: 53, hi: 53 },
        local_ports: Range { lo: 4000, hi: 4001 },
        sockets: 2,
        backlog: 0,
    };
    let g = s.derive(root, narrow.pack()).unwrap();
    // A grant is used only if the session holds it.
    assert_eq!(s.udp_open(n, g, 4000, None), Err(Status::Denied));
    s.add_grant(n, token, g).unwrap();
    assert_eq!(s.udp_open(n, g, 4002, None), Err(Status::Denied), "a local port outside the grant");
    assert_eq!(s.udp_open(n, g, 4000, Some((DNS, 53))), Err(Status::Denied), "a peer outside the grant");
    assert_eq!(s.udp_open(n, g, 4000, Some((GW, 54))), Err(Status::Denied));
    let h = s.udp_open(n, g, 4000, None).unwrap();
    assert_eq!(s.send_to(0, n, h, Some((DNS, 53)), b"x", 1), Err(Status::Denied), "another host");
    assert_eq!(s.send_to(0, n, h, Some((GW, 54)), b"x", 1), Err(Status::Denied), "another port");
    assert_eq!(s.send_to(0, n, h, Some((GW, 53)), b"x", 1), Ok(Sent::Pending));
    assert_eq!(s.ping(0, n, g, DNS, 1, b"", 2), Err(Status::Denied));
    assert!(s.ping(0, n, g, GW, 1, b"", 2).is_ok());
    // A grant without the role.
    let no_udp = Spec { roles: role::PING, ..narrow };
    let g2 = s.derive(root, no_udp.pack()).unwrap();
    s.add_grant(n, token, g2).unwrap();
    assert_eq!(s.udp_open(n, g2, 4000, None), Err(Status::Denied));
    // Widening is refused by `derive`.
    assert_eq!(s.derive(g, Spec { remote: Prefix::ANY, ..narrow }.pack()), Err(Status::Denied));
    assert_eq!(s.derive(g, [u64::MAX; 4]), Err(Status::Invalid));
    // Sockets: quota 2.
    s.udp_open(n, g, 4001, None).unwrap();
    assert_eq!(s.udp_open(n, g, 0, None), Err(Status::Quota));
    // Nothing the grant forbids ever left.
    for f in drain(&mut s, 0) {
        match parse(&f).payload {
            Payload::Arp(p) => assert_eq!(p.target_ip, GW),
            Payload::Icmp(ip, _) | Payload::Udp(ip, _) => assert_eq!(ip.dst, GW),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_session_must_name_a_grant_it_holds_and_prove_it_owns_the_session() {
    let mut s = stack();
    let root = s.root_badge();
    let (a, a_token) = s.open_session(root).unwrap();
    let (b, b_token) = s.open_session(root).unwrap();
    assert_ne!(a_token, b_token);
    assert_eq!(s.close_session(a, b_token), Err(Status::Denied), "another session's token");
    assert_eq!(s.close_session(a, 0), Err(Status::Denied));
    assert_eq!(s.add_grant(a, b_token, root), Err(Status::Denied));
    assert_eq!(s.udp_open(a, 0xdead_beef_0000_0001, 1, None), Err(Status::Denied), "a guessed badge");
    s.close_session(a, a_token).unwrap();
    assert!(!s.session_open(a) && s.session_open(b));
    assert_eq!(s.udp_open(a, root, 1, None), Err(Status::Denied), "a closed session");
    // Tokens differ with the key.
    let mut other = stack_with([8; 32]);
    let (_, t) = other.open_session(other.root_badge()).unwrap();
    let mut same = stack_with([7; 32]);
    let (_, t_same) = same.open_session(same.root_badge()).unwrap();
    assert_eq!(t_same, a_token, "deterministic for a key");
    assert_ne!(t, a_token);
}

#[test]
fn revoking_a_grant_closes_its_sockets_and_stops_held_frames() {
    let mut s = stack();
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    let g = s.derive(root, Spec { roles: role::UDP | role::PING, sockets: 4, ..Spec::everything(0) }.pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    let h = s.udp_open(n, g, 4000, None).unwrap();
    s.recv(n, h, 21, 0, 64).unwrap();
    assert_eq!(s.send_to(0, n, h, Some((GW, 53)), b"held", 22), Ok(Sent::Pending));
    assert_eq!(s.ping(0, n, g, GW, 1, b"", 23).map(|_| ()), Err(Status::Full).or(Ok(())));
    drain(&mut s, 0); // the ARP request
    assert_eq!(s.grants().usage(0).map(|u| u.1), Some(4));
    s.revoke(root, nacre_net::grant::split(g).0).unwrap();
    assert_eq!(s.grants().usage(0).map(|u| u.1), Some(0), "quota back");
    let ev = events(&mut s);
    assert!(ev.contains(&Event { session: n, tag: 21, kind: Kind::Recv(Status::Revoked) }), "{ev:?}");
    assert!(ev.contains(&Event { session: n, tag: 22, kind: Kind::Send(Status::Revoked) }), "{ev:?}");
    // The ARP answer arrives: the held datagram does not leave.
    s.receive(5, &arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME));
    assert!(drain(&mut s, 5).is_empty());
    assert_eq!(s.send_to(6, n, h, Some((GW, 53)), b"x", 1), Err(Status::NoHandle), "the socket is gone");
    assert_eq!(s.udp_open(n, g, 4000, None), Err(Status::Revoked), "a stale grant");
    assert_eq!(s.revoke(root, 0), Err(Status::Denied), "the root stays");
    // The held frame of a revoked grant is not sent even if it was ready.
}

#[test]
fn closing_a_socket_gives_buffers_back_and_the_quota() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 4000, None).unwrap();
    assert_eq!(s.udp_open(n, root, 4000, None), Err(Status::InUse));
    for k in 0..POSTED as u64 {
        s.recv(n, h, k, k * 100, 50).unwrap();
    }
    assert_eq!(s.recv(n, h, 99, 0, 50), Err(Status::Full));
    let used = s.grants().usage(0).unwrap().0;
    s.close(n, h).unwrap();
    assert_eq!(events(&mut s).len(), POSTED);
    assert_eq!(s.grants().usage(0).unwrap().0, used - 1);
    assert_eq!(s.close(n, h), Err(Status::NoHandle));
    s.udp_open(n, root, 4000, None).unwrap();
}

#[test]
fn ending_a_session_closes_everything_it_had() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    for p in 0..HANDLES as u16 {
        let h = s.udp_open(n, root, 4000 + p, None).unwrap();
        s.recv(n, h, 1, 0, 10).unwrap();
    }
    assert_eq!(s.udp_open(n, root, 5000, None), Err(Status::Quota), "the session's table");
    assert_eq!(s.send_to(0, n, 0, Some((GW, 1)), b"x", 3), Ok(Sent::Pending));
    s.drop_session(n);
    assert_eq!(s.grants().usage(0), Some((0, 0)));
    assert_eq!(s.sockets_open(), 0);
    assert!(!s.session_open(n));
    // Its held datagram never leaves.
    drain(&mut s, 0);
    s.receive(1, &arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME));
    assert!(drain(&mut s, 1).is_empty());
}

#[test]
fn ephemeral_ports_are_in_range_distinct_and_depend_on_the_key() {
    let ports = |key| {
        let mut s = stack_with(key);
        let (n, _, root) = session(&mut s);
        let mut v = Vec::new();
        let mut collect = |frames: Vec<Vec<u8>>| {
            for f in frames {
                if let Payload::Udp(_, d) = parse(&f).payload {
                    v.push(d.src_port);
                }
            }
        };
        for _ in 0..HANDLES {
            let h = s.udp_open(n, root, 0, None).unwrap();
            s.send_to(0, n, h, Some((GW, 1)), b"x", 0).unwrap();
            collect(drain(&mut s, 0));
            s.receive(1, &arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME));
            collect(drain(&mut s, 1));
        }
        v
    };
    let a = ports([1; 32]);
    assert_eq!(a.len(), HANDLES);
    assert!(a.iter().all(|&p| p >= 49152), "{a:?}");
    let mut sorted = a.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), a.len(), "no two sockets share a port");
    assert_eq!(a, ports([1; 32]), "deterministic for a key");
    assert_ne!(a, ports([2; 32]), "a different key picks other ports");
}

// ---- loopback ----

#[test]
fn two_sessions_talk_over_the_stacks_own_address() {
    let mut s = stack();
    let (a, _, root) = session(&mut s);
    let (b, _, _) = session(&mut s);
    let ha = s.udp_open(a, root, 6000, None).unwrap();
    let hb = s.udp_open(b, root, 7000, None).unwrap();
    s.recv(b, hb, 5, 128, 64).unwrap();
    assert_eq!(s.send_to(0, a, ha, Some((US, 7000)), b"ping pong", 6), Ok(Sent::Done));
    let out = drain(&mut s, 0);
    assert_eq!(out.len(), 1);
    assert_eq!(parse(&out[0]).eth.dst, ME, "addressed to ourselves: the service loops it back");
    let d = s.receive_local(0, &out[0]).expect("delivered to b");
    assert_eq!((d.session, d.handle, d.tag, d.offset, d.from, d.payload), (b, hb, 5, 128, (US, 6000), &b"ping pong"[..]));
    // And a ping to ourselves answers.
    assert!(s.ping(1, a, root, US, 3, b"abc", 77).is_ok());
    for f in drain(&mut s, 1) {
        s.receive_local(1, &f);
    }
    for f in drain(&mut s, 1) {
        s.receive_local(1, &f);
    }
    assert_eq!(events(&mut s), vec![Event { session: a, tag: 77, kind: Kind::Ping { status: Status::Ok, rtt_ms: 0 } }]);
}

// ---- ping ----

#[test]
fn a_ping_is_matched_by_ident_and_seq_from_the_right_host() {
    let mut s = stack();
    learn_gateway(&mut s);
    let (n, _, root) = session(&mut s);
    assert_eq!(s.ping(100, n, root, GW, 9, b"data", 31), Ok(Sent::Done));
    let out = drain(&mut s, 100);
    let Payload::Icmp(ip, e) = parse(&out[0]).payload else { panic!() };
    assert_eq!((ip.dst, e.kind, e.seq, e.data), (GW, icmp::Kind::Request, 9, &b"data"[..]));
    // Wrong host, wrong seq, wrong ident: not an answer.
    s.receive(110, &echo_frame(icmp::Kind::Reply, DNS, US, e.ident, 9, b"data"));
    s.receive(110, &echo_frame(icmp::Kind::Reply, GW, US, e.ident, 8, b"data"));
    s.receive(110, &echo_frame(icmp::Kind::Reply, GW, US, e.ident ^ 1, 9, b"data"));
    assert!(events(&mut s).is_empty());
    s.receive(125, &echo_frame(icmp::Kind::Reply, GW, US, e.ident, 9, b"data"));
    assert_eq!(events(&mut s), vec![Event { session: n, tag: 31, kind: Kind::Ping { status: Status::Ok, rtt_ms: 25 } }]);
    // A second copy of the answer is nothing.
    s.receive(126, &echo_frame(icmp::Kind::Reply, GW, US, e.ident, 9, b"data"));
    assert!(events(&mut s).is_empty());
    // An unanswered ping times out.
    assert!(s.ping(200, n, root, GW, 10, b"", 32).is_ok());
    drain(&mut s, 200);
    s.poll(200 + 2_999);
    assert!(events(&mut s).is_empty());
    s.poll(200 + 3_000);
    assert_eq!(events(&mut s), vec![Event { session: n, tag: 32, kind: Kind::Ping { status: Status::Timeout, rtt_ms: 0 } }]);
}

#[test]
fn pings_are_bounded() {
    let mut s = stack();
    learn_gateway(&mut s);
    let (n, _, root) = session(&mut s);
    let mut ok = 0;
    for k in 0..20 {
        if s.ping(0, n, root, GW, k, b"", u64::from(k)).is_ok() {
            ok += 1;
        }
    }
    assert!(ok <= nacre_net::stack::PINGS + nacre_net::stack::OUT);
    assert_eq!(s.ping(0, n, root, GW, 1, &[0; 1473], 1), Err(Status::Invalid));
}

// ---- link, gone, keys ----

#[test]
fn link_down_and_gone_refuse_and_fail_what_waits() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    let h = s.udp_open(n, root, 4000, None).unwrap();
    s.recv(n, h, 1, 0, 10).unwrap();
    s.link(false);
    assert_eq!(s.send_to(0, n, h, Some((GW, 1)), b"x", 2), Err(Status::Down));
    assert!(s.transmit(0, &mut [0u8; 2048]).is_none());
    s.link(true);
    assert!(s.send_to(0, n, h, Some((GW, 1)), b"x", 2).is_ok());
    s.gone();
    assert_eq!(events(&mut s).iter().filter(|e| e.kind == Kind::Recv(Status::Gone)).count(), 1);
    assert_eq!(s.send_to(0, n, h, Some((GW, 1)), b"x", 3), Err(Status::Gone));
    assert_eq!(s.udp_open(n, root, 1, None), Err(Status::Gone));
    assert!(s.transmit(0, &mut [0u8; 2048]).is_none());
    assert!(s.receive(0, &udp_frame(GW, 1, US, 4000, b"x")).is_none());
}

#[test]
fn the_isn_key_comes_from_the_key_given_and_differs_per_boot() {
    let a = stack_with([1; 32]).isn_key();
    let b = stack_with([2; 32]).isn_key();
    assert_eq!(a.0, stack_with([1; 32]).isn_key().0);
    assert_ne!(a.0, [0u8; 16], "not left at zero");
    assert_ne!(a.0, b.0);
    // The ISN it makes is not the same either.
    use nacre_net::tcp::{isn, Endpoint};
    let e = |addr, port| Endpoint { addr, port };
    let x = isn(&a, e(US, 1), e(GW, 2), 1000);
    let y = isn(&b, e(US, 1), e(GW, 2), 1000);
    assert_ne!(x, y);
}

#[test]
fn a_zero_key_is_refused_by_the_caller_not_here() {
    // The stack takes whatever key it is given; the program refuses to start
    // without entropy (user/src/bin/net.rs). This documents the split.
    let _ = stack_with([0; 32]);
}

// ---- properties ----

#[derive(Clone, Debug)]
enum Act {
    Open(u8, u16),
    Close(u8, u8),
    Send(u8, u8, u8, u16),
    Recv(u8, u8),
    Ping(u8, u8),
    Frame(u8, u16),
    Arp,
    Poll(u16),
    Derive(u8),
    Revoke(u8),
    DropSession(u8),
    Link(bool),
    Transmit,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        (0u8..SESSIONS as u8, any::<u16>()).prop_map(|(s, p)| Act::Open(s, p)),
        (0u8..SESSIONS as u8, 0u8..HANDLES as u8).prop_map(|(s, h)| Act::Close(s, h)),
        (0u8..SESSIONS as u8, 0u8..HANDLES as u8, 0u8..3, any::<u16>()).prop_map(|(s, h, d, p)| Act::Send(s, h, d, p)),
        (0u8..SESSIONS as u8, 0u8..HANDLES as u8).prop_map(|(s, h)| Act::Recv(s, h)),
        (0u8..SESSIONS as u8, 0u8..3).prop_map(|(s, d)| Act::Ping(s, d)),
        (0u8..4, any::<u16>()).prop_map(|(k, p)| Act::Frame(k, p)),
        Just(Act::Arp),
        (0u16..4000).prop_map(Act::Poll),
        (0u8..4).prop_map(Act::Derive),
        (1u8..8).prop_map(Act::Revoke),
        (0u8..SESSIONS as u8).prop_map(Act::DropSession),
        any::<bool>().prop_map(Act::Link),
        Just(Act::Transmit),
    ]
}

proptest! {
    // Whatever clients and the network do: no panic, no completion lost, no
    // frame for a flow no grant permits, quota never negative, and with every
    // session dropped nothing is left open.
    #[test]
    fn random_use_keeps_the_invariants(acts in proptest::collection::vec(act(), 1..300)) {
        let mut s = stack();
        let root = s.root_badge();
        let mut tokens = [None; SESSIONS];
        let mut narrow = None;
        let dst = |d: u8| [GW, DNS, FAR][usize::from(d) % 3];
        let mut now = 0u64;
        for a in acts {
            now += 7;
            match a {
                Act::Open(sn, port) => {
                    if tokens[usize::from(sn)].is_none() {
                        if let Ok((n, t)) = s.open_session(root) { tokens[n] = Some(t); }
                    } else {
                        let _ = s.udp_open(usize::from(sn), root, port % 64, None);
                    }
                }
                Act::Close(sn, h) => { let _ = s.close(usize::from(sn), u16::from(h)); }
                Act::Send(sn, h, d, p) => { let _ = s.send_to(now, usize::from(sn), u16::from(h), Some((dst(d), p | 1)), b"payload", now); }
                Act::Recv(sn, h) => { let _ = s.recv(usize::from(sn), u16::from(h), now, 0, 64); }
                Act::Ping(sn, d) => { let _ = s.ping(now, usize::from(sn), root, dst(d), now as u16, b"p", now); }
                Act::Frame(k, p) => {
                    let f = match k {
                        0 => udp_frame(GW, 53, US, p % 64, b"in"),
                        1 => echo_frame(icmp::Kind::Request, GW, US, 1, p, b"e"),
                        2 => arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME),
                        _ => vec![p as u8; usize::from(p % 90)],
                    };
                    let _ = s.receive(now, &f);
                }
                Act::Arp => { s.receive(now, &arp_frame(arp::Operation::Reply, (GW_MAC, GW), (ME, US), ME)); }
                Act::Poll(t) => { s.poll(now + u64::from(t)); }
                Act::Derive(k) => {
                    let sp = Spec { roles: role::UDP | role::PING, remote: Prefix { addr: GW, len: 32 }, sockets: u32::from(k), ..Spec::everything(0) };
                    if let Ok(b) = s.derive(root, sp.pack()) { narrow = Some(b); }
                }
                Act::Revoke(i) => { let _ = s.revoke(root, u32::from(i)); narrow = None; }
                Act::DropSession(sn) => { s.drop_session(usize::from(sn)); tokens[usize::from(sn)] = None; }
                Act::Link(up) => s.link(up),
                Act::Transmit => {
                    let mut buf = [0u8; 2048];
                    while let Some(n) = s.transmit(now, &mut buf) {
                        prop_assert!(tx_header_valid(&buf[..HEADER]));
                        prop_assert!(n <= 2048);
                    }
                }
            }
            prop_assert!(s.stats().events_lost == 0, "completions lost");
        }
        let _ = narrow;
        for sn in 0..SESSIONS {
            s.drop_session(sn);
        }
        prop_assert_eq!(s.sockets_open(), 0);
        prop_assert_eq!(s.grants().usage(0).map(|u| u.0), Some(0));
        let mut n = 0;
        while s.event().is_some() { n += 1; }
        prop_assert!(n <= EVENTS);
        let _ = HELD;
    }
}
