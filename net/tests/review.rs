//! What an independent review of the N3 service found (hostile clients,
//! hostile network, hostile vnet): each test fails on the code it was
//! written against and passes on the fix.

use nacre_net::frame::{self, Payload};
use nacre_net::grant::{self, role, Prefix, Range, Spec};
use nacre_net::proto::Status;
use nacre_net::stack::{Config, Event, Sent, Stack, HEADER};
use nacre_net::{arp, ethernet, icmp, ipv4, udp, Ipv4Addr, Mac};

const ME: Mac = Mac([2, 0, 0, 0, 0, 1]);
const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const GW_MAC: Mac = Mac([2, 0, 0, 0, 0, 2]);
const DNS: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);

fn stack() -> Stack {
    let mut s = Stack::new(Config { mac: ME, ip: US, prefix: 24, gateway: GW }, [7; 32]);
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

fn udp_from(dst_mac: Mac, src_mac: Mac, src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, data: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 8 + data.len()];
    let n = udp::emit(&mut d, src, dst, &udp::Datagram { src_port: sport, dst_port: dport, payload: data }).unwrap();
    eth_ip(dst_mac, src_mac, &repr(src, dst, ipv4::PROTO_UDP), &d[..n])
}

fn udp_frame(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, data: &[u8]) -> Vec<u8> {
    udp_from(ME, GW_MAC, src, sport, dst, dport, data)
}

fn echo_from(dst_mac: Mac, src_mac: Mac, src: Ipv4Addr, dst: Ipv4Addr) -> Vec<u8> {
    let mut m = vec![0u8; 8 + 1];
    let n = icmp::emit(&mut m, &icmp::Echo { kind: icmp::Kind::Request, ident: 1, seq: 1, data: b"x" }).unwrap();
    eth_ip(dst_mac, src_mac, &repr(src, dst, ipv4::PROTO_ICMP), &m[..n])
}

fn arp_request(from: (Mac, Ipv4Addr)) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 28];
    ethernet::emit_header(&mut b, Mac::BROADCAST, from.0, ethernet::ETHERTYPE_ARP).unwrap();
    let p = arp::Packet { operation: arp::Operation::Request, sender_mac: from.0, sender_ip: from.1, target_mac: Mac::ZERO, target_ip: US };
    arp::emit(&mut b[14..], &p).unwrap();
    b
}

fn drain(s: &mut Stack, now: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];
    while let Some(n) = s.transmit(now, &mut buf) {
        out.push(buf[HEADER..n].to_vec());
        assert!(out.len() < 100);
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

fn session(s: &mut Stack) -> (usize, u64, u64) {
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    (n, token, root)
}

fn learn(s: &mut Stack, ip: Ipv4Addr, mac: Mac) {
    s.receive(0, &arp_request((mac, ip)));
    drain(s, 0);
}

fn only_us() -> Spec {
    Spec { roles: role::UDP | role::PING, remote: Prefix { addr: US, len: 32 }, sockets: 2, ..Spec::everything(0) }
}

// ---- B1: the network cannot pose as us ----

#[test]
fn b1_a_frame_from_the_wire_cannot_pose_as_our_address() {
    let mut s = stack();
    let (n, token, root) = session(&mut s);
    // A grant that allows talking to our own address (the loopback grant).
    let g = s.derive(root, only_us().pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    let h = s.udp_open(n, g, 7000, None).unwrap();
    s.recv(n, h, 1, 0, 100).unwrap();
    // From the gateway's MAC, claiming to be us.
    assert!(s.receive(0, &udp_frame(US, 1, US, 7000, b"forged")).is_none(), "a UDP frame claiming our address reached a socket");
    // From our own MAC.
    assert!(s.receive(0, &udp_from(ME, ME, GW, 1, US, 7000, b"own mac")).is_none());
    // From a group MAC.
    assert!(s.receive(0, &udp_from(ME, Mac([0x01, 0, 0x5e, 0, 0, 1]), GW, 1, US, 7000, b"group")).is_none());
    assert!(s.receive(0, &udp_from(ME, Mac::BROADCAST, GW, 1, US, 7000, b"broadcast")).is_none());
    // An echo request that claims to be us is not answered (or the reply
    // would be a frame to ourselves, then looped).
    s.receive(0, &echo_from(ME, GW_MAC, US, US));
    s.receive(0, &echo_from(ME, Mac::BROADCAST, GW, US));
    assert!(drain(&mut s, 0).is_empty());
    // The honest one still arrives.
    assert!(s.receive(0, &udp_frame(GW, 1, US, 7000, b"x")).is_none(), "outside the grant: the gateway is not us");
}

// ---- S2: grant nodes are paid for ----

#[test]
fn s2_a_grant_with_no_sockets_cannot_make_nodes_for_free() {
    let mut s = stack();
    let root = s.root_badge();
    let g = s.derive(root, Spec { sockets: 3, ..Spec::everything(0) }.pack()).unwrap();
    let free = Spec { sockets: 0, ..Spec::everything(0) };
    let mut made = 0;
    for _ in 0..40 {
        match s.derive(g, free.pack()) {
            Ok(_) => made += 1,
            Err(e) => {
                assert_eq!(e, Status::Quota);
                break;
            }
        }
    }
    assert!(made <= 3, "{made} children from a grant of 3 sockets");
    // The root still has room for others.
    assert!(s.derive(root, free.pack()).is_ok());
}

// ---- S4: ephemeral ports under a narrow grant ----

#[test]
fn s4_an_ephemeral_socket_works_under_a_narrow_local_port_range() {
    let mut s = stack();
    let (n, token, root) = session(&mut s);
    let g = s.derive(root, Spec { roles: role::UDP, local_ports: Range { lo: 4000, hi: 4009 }, sockets: 2, ..Spec::everything(0) }.pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    learn(&mut s, GW, GW_MAC);
    let h = s.udp_open(n, g, 0, None).unwrap();
    assert_eq!(s.send_to(1, n, h, Some((GW, 53)), b"q", 1), Ok(Sent::Done), "the egress check knows the port was the stack's pick");
    let out = drain(&mut s, 1);
    let Payload::Udp(_, d) = frame::parse(&out[0]).unwrap().payload else { panic!() };
    s.recv(n, h, 2, 0, 100).unwrap();
    let reply = udp_frame(GW, 53, US, d.src_port, b"answer");
    assert!(s.receive(2, &reply).is_some(), "and the reply is heard");
}

// ---- S5: nothing is answered to a group address ----

#[test]
fn s5_a_frame_that_arrived_as_broadcast_gets_no_icmp_error() {
    let mut s = stack();
    // To a closed port, but sent to the broadcast MAC.
    s.receive(0, &udp_from(Mac::BROADCAST, GW_MAC, GW, 53, US, 9, b"x"));
    assert!(drain(&mut s, 0).is_empty(), "RFC 1122 3.2.2: no error for a link-layer broadcast");
    // The ordinary case still gets one.
    s.receive(0, &udp_frame(GW, 53, US, 9, b"x"));
    assert_eq!(drain(&mut s, 0).len(), 1);
}

// ---- S1: sessions are charged to, and end with, their grant ----

#[test]
fn s1_a_grant_with_no_sockets_cannot_take_every_session() {
    let mut s = stack();
    let root = s.root_badge();
    let g = s.derive(root, Spec { sockets: 0, ..Spec::everything(0) }.pack()).unwrap();
    assert!(s.open_session(g).is_ok());
    assert_eq!(s.open_session(g), Err(Status::Quota));
    // The rest of the table is the root's.
    assert!(s.open_session(root).is_ok());
}

#[test]
fn s1_revoking_the_grant_a_session_was_opened_under_ends_the_session() {
    let mut s = stack();
    let root = s.root_badge();
    let g = s.derive(root, Spec { sockets: 4, ..Spec::everything(0) }.pack()).unwrap();
    let (n, token) = s.open_session(g).unwrap();
    let h = s.udp_open(n, g, 4000, None).unwrap();
    s.recv(n, h, 5, 0, 10).unwrap();
    s.revoke(root, grant::split(g).0).unwrap();
    assert!(!s.session_open(n), "the session outlived its opener's grant");
    assert_eq!(s.close_session(n, token), Err(Status::Denied));
    assert_eq!(s.sockets_open(), 0);
    // A later session of the same number is not sent the old one's answers.
    assert!(events(&mut s).iter().all(|e| e.session != n));
}

// ---- S3: one session cannot fill the shared tables ----

#[test]
fn s3_one_session_holds_at_most_a_few_frames_pings_and_queued_frames() {
    let mut s = stack();
    let (a, _, root) = session(&mut s);
    let (b, _, _) = session(&mut s);
    let ha = s.udp_open(a, root, 4000, None).unwrap();
    let hb = s.udp_open(b, root, 4001, None).unwrap();
    // Held for ARP: a few, then Full, and the other session still goes.
    let mut held = 0;
    for k in 20..30u8 {
        if s.send_to(0, a, ha, Some((Ipv4Addr([10, 0, 2, k]), 9)), b"x", 1) == Ok(Sent::Pending) {
            held += 1;
        }
    }
    assert!(held <= 2, "{held} frames held for one session");
    assert_eq!(s.send_to(0, b, hb, Some((Ipv4Addr([10, 0, 2, 40]), 9)), b"x", 1), Ok(Sent::Pending));
    // Pings: one at a time per session.
    let mut s = stack();
    let (a, _, root) = session(&mut s);
    let (b, _, _) = session(&mut s);
    assert_eq!(s.ping(0, a, root, DNS, 1, b"", 2), Ok(Sent::Pending));
    assert_eq!(s.ping(0, a, root, DNS, 2, b"", 3), Err(Status::Full));
    assert!(s.ping(0, b, root, DNS, 1, b"", 4).is_ok());
    // Queued frames: with the gateway known, one session cannot fill OUT.
    let mut s = stack();
    let (a, _, root) = session(&mut s);
    let (b, _, _) = session(&mut s);
    learn(&mut s, GW, GW_MAC);
    let ha = s.udp_open(a, root, 4000, None).unwrap();
    let hb = s.udp_open(b, root, 4001, None).unwrap();
    let sent = (0..20).filter(|_| s.send_to(1, a, ha, Some((GW, 9)), b"x", 1) == Ok(Sent::Done)).count();
    assert!(sent < nacre_net::stack::OUT, "{sent} queued for one session");
    assert_eq!(s.send_to(1, b, hb, Some((GW, 9)), b"x", 1), Ok(Sent::Done));
    let _ = events(&mut s);
}

// ---- B2: a badge never names a grant made later ----

#[test]
fn b2_the_generation_has_59_bits_and_a_node_at_the_end_is_retired() {
    use nacre_net::grant::{Error, Tree, GEN_BITS, MAX_GENERATION, MAX_INSTANCE};
    assert_eq!(GEN_BITS, 59);
    assert_eq!(MAX_GENERATION, (1 << 59) - 1);
    // The old layout wrapped at 2^32 revocations of one node: that is no
    // longer within reach, and the badge's index bits stay out of the way.
    let wide = grant::badge(31, MAX_GENERATION);
    assert_eq!(grant::split(wide), (31, MAX_GENERATION));
    assert_eq!(grant::badge(32, 1), 0, "an index no node has names nothing");
    assert_eq!(grant::badge(1, 0), 0);
    assert_eq!(grant::badge(1, MAX_GENERATION + 1), 0);

    // The last instance's share of generations ends at the 59th bit.
    let mut t = Tree::with_instance(Spec::everything(10), MAX_INSTANCE).unwrap();
    let (a, first) = t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }).unwrap();
    t.age(a, MAX_GENERATION - 1);
    t.revoke(0, a).unwrap();
    assert!(!t.retired(a));
    // The last generation is made once...
    let (again, last) = t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }).unwrap();
    assert_eq!(again, a);
    assert_eq!(grant::split(last), (a as u32, MAX_GENERATION));
    // ...and then the node is retired: never made again, so no stale badge
    // can name a new grant.
    t.revoke(0, a).unwrap();
    assert!(t.retired(a));
    for _ in 0..40 {
        match t.derive(0, Spec { sockets: 0, ..Spec::everything(0) }) {
            Ok((i, b)) => assert!(i != a && b != first && b != last),
            Err(e) => {
                assert!(matches!(e, Error::Full | Error::Quota));
                break;
            }
        }
    }
    assert_eq!(t.find(first), Err(Error::Revoked));
    assert_eq!(t.find(last), Err(Error::Revoked));
}

#[test]
fn b2_the_grant_tree_keeps_working_with_a_retired_node() {
    use nacre_net::grant::{Tree, MAX_GENERATION, MAX_INSTANCE};
    let mut t = Tree::with_instance(Spec::everything(100), MAX_INSTANCE).unwrap();
    let (a, _) = t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }).unwrap();
    t.age(a, MAX_GENERATION);
    t.revoke(0, a).unwrap();
    assert!(t.retired(a));
    // Every other node can still be made, one fewer than before.
    let mut made = 0;
    while t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }).is_ok() {
        made += 1;
    }
    assert_eq!(made, grant::NODES - 2);
}

// ---- B1 again: loopback is its own entry ----

#[test]
fn b1_only_a_frame_from_us_to_us_enters_by_the_loopback() {
    let mut s = stack();
    let (n, token, root) = session(&mut s);
    let g = s.derive(root, only_us().pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    let h = s.udp_open(n, g, 7000, None).unwrap();
    s.recv(n, h, 1, 0, 100).unwrap();
    // Not from us: the wire's frames do not go in by this door.
    assert!(s.receive_local(0, &udp_frame(GW, 1, US, 7000, b"x")).is_none());
    assert!(s.receive_local(0, &udp_frame(US, 1, US, 7000, b"x")).is_none(), "from the gateway's MAC");
    // From us to us.
    assert!(s.receive_local(0, &udp_from(ME, ME, US, 1, US, 7000, b"x")).is_some());
}

// ---- nits ----

#[test]
fn a_subnets_network_and_broadcast_addresses_are_not_hosts() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    for bad in [[10, 0, 2, 0], [10, 0, 2, 255], [0, 1, 2, 3], [255, 255, 255, 255], [127, 0, 0, 1], [224, 0, 0, 1]] {
        assert_eq!(s.udp_open(n, root, 0, Some((Ipv4Addr(bad), 9))), Err(Status::Invalid), "{bad:?}");
    }
    let h = s.udp_open(n, root, 0, None).unwrap();
    assert_eq!(s.send_to(0, n, h, Some((Ipv4Addr([10, 0, 2, 255]), 9)), b"x", 1), Err(Status::Invalid));
    assert_eq!(s.ping(0, n, root, Ipv4Addr([10, 0, 2, 0]), 1, b"", 1), Err(Status::Invalid));
    assert!(s.udp_open(n, root, 0, Some((Ipv4Addr([10, 0, 2, 254]), 9))).is_ok());
}

#[test]
fn a_frame_queued_for_a_grant_that_is_revoked_is_counted_when_dropped() {
    let mut s = stack();
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    let g = s.derive(root, Spec { sockets: 2, ..Spec::everything(0) }.pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    learn(&mut s, GW, GW_MAC);
    let h = s.udp_open(n, g, 4000, None).unwrap();
    assert_eq!(s.send_to(1, n, h, Some((GW, 9)), b"x", 1), Ok(Sent::Done));
    s.revoke(root, grant::split(g).0).unwrap();
    assert!(drain(&mut s, 1).is_empty());
    assert_eq!(s.stats().tx_revoked, 1);
}

#[test]
fn the_ip_identification_is_not_a_counter() {
    let mut s = stack();
    let (n, _, root) = session(&mut s);
    learn(&mut s, GW, GW_MAC);
    let h = s.udp_open(n, root, 4000, None).unwrap();
    let mut ids = Vec::new();
    for k in 0..6 {
        s.send_to(1, n, h, Some((GW, 9)), b"x", k).unwrap();
        for f in drain(&mut s, 1) {
            let Payload::Udp(ip, _) = frame::parse(&f).unwrap().payload else { panic!() };
            ids.push(ip.id);
        }
    }
    assert!(ids.windows(2).any(|w| w[1] != w[0].wrapping_add(1)), "{ids:?}");
}

#[test]
fn the_callers_copy_of_the_key_is_wiped() {
    let mut key = [0xa5u8; 32];
    let s = Stack::new_wiping(Config { mac: ME, ip: US, prefix: 24, gateway: GW }, &mut key);
    assert_eq!(key, [0u8; 32]);
    // And the stack still has it: tokens differ from those of a zero key.
    let mut a = s;
    let mut b = Stack::new(Config { mac: ME, ip: US, prefix: 24, gateway: GW }, [0; 32]);
    let ta = a.open_session(a.root_badge()).unwrap().1;
    let tb = b.open_session(b.root_badge()).unwrap().1;
    assert_ne!(ta, tb);
}

#[test]
fn s8_the_stop_badge_is_no_grant() {
    let mut s = stack();
    assert_eq!(s.open_session(grant::STOP_BADGE), Err(Status::Denied));
    assert_eq!(s.derive(grant::STOP_BADGE, Spec::everything(0).pack()), Err(Status::Denied));
    assert_eq!(s.info(grant::STOP_BADGE).map(|_| ()), Err(Status::Denied));
    assert_ne!(grant::STOP_BADGE, s.root_badge());
}

// ---- a prefix of 0 ----

#[test]
fn a_prefix_of_zero_does_not_overflow_a_shift() {
    // The whole address space is the subnet: the host part is all 32 bits. Opening a socket to a
    // peer asks whether it is a single host, which once shifted by 32.
    let mut s = Stack::new(Config { mac: ME, ip: US, prefix: 0, gateway: GW }, [7; 32]);
    s.link(true);
    let (n, token, root) = session(&mut s);
    let g = s.derive(root, Spec { roles: role::UDP, sockets: 2, ..Spec::everything(0) }.pack()).unwrap();
    s.add_grant(n, token, g).unwrap();
    assert!(s.udp_open(n, g, 7000, Some((Ipv4Addr([10, 0, 2, 9]), 80))).is_ok());
}
