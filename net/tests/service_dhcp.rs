//! The service's core with DHCP and DNS (docs/design-network.md 11.2, stage
//! N4): a stack with no address that gets one from a scripted server, keeps
//! it (renew, rebind), loses it (expiry, NAK), and resolves names through
//! a scripted resolver. Hostile frames, the wire's door against the
//! loopback's, and what a client may ask.

use nacre_net::dhcp::{self, MessageType};
use nacre_net::dns;
use nacre_net::frame::{self, Payload};
use nacre_net::grant::{role, Spec};
use nacre_net::proto::{self, Op, Raw, Status};
use nacre_net::stack::{Event, Kind, Resolved, Sent, Stack, HEADER, RESOLVES_PER_SESSION};
use nacre_net::{arp, ethernet, icmp, ipv4, udp, Ipv4Addr, Mac};

const ME: Mac = Mac([2, 0, 0, 0, 0, 1]);
const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const GW_MAC: Mac = Mac([2, 0, 0, 0, 0, 2]);
const DNS: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
const DNS_MAC: Mac = Mac([2, 0, 0, 0, 0, 3]);
const OTHER: Ipv4Addr = Ipv4Addr([10, 0, 2, 99]);
const LEASE_SECS: u32 = 3600;

// ---- frames ----

fn eth_ip(dst: Mac, src: Mac, ip: &ipv4::Repr, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 20 + payload.len()];
    ethernet::emit_header(&mut b, dst, src, ethernet::ETHERTYPE_IPV4).unwrap();
    ipv4::emit(&mut b[14..], ip, payload).unwrap();
    b
}

fn udp_frame(dst_mac: Mac, src_mac: Mac, src: (Ipv4Addr, u16), dst: (Ipv4Addr, u16), data: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 8 + data.len()];
    let n = udp::emit(&mut d, src.0, dst.0, &udp::Datagram { src_port: src.1, dst_port: dst.1, payload: data }).unwrap();
    let ip = ipv4::Repr { tos: 0, id: 1, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_UDP, src: src.0, dst: dst.0 };
    eth_ip(dst_mac, src_mac, &ip, &d[..n])
}

fn arp_frame(op: arp::Operation, sender: (Mac, Ipv4Addr), target: (Mac, Ipv4Addr), dst: Mac) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 28];
    ethernet::emit_header(&mut b, dst, sender.0, ethernet::ETHERTYPE_ARP).unwrap();
    let p = arp::Packet { operation: op, sender_mac: sender.0, sender_ip: sender.1, target_mac: target.0, target_ip: target.1 };
    arp::emit(&mut b[14..], &p).unwrap();
    b
}

fn echo_request(src: Ipv4Addr, dst: Ipv4Addr) -> Vec<u8> {
    let mut m = vec![0u8; 8];
    let n = icmp::emit(&mut m, &icmp::Echo { kind: icmp::Kind::Request, ident: 1, seq: 1, data: b"" }).unwrap();
    let ip = ipv4::Repr { tos: 0, id: 1, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_ICMP, src, dst };
    eth_ip(ME, GW_MAC, &ip, &m[..n])
}

fn parse(f: &[u8]) -> frame::Parsed<'_> {
    frame::parse(f).expect("a frame the stack sends parses")
}

// ---- the scripted server ----

struct Reply {
    kind: u8,
    xid: u32,
    yiaddr: Ipv4Addr,
    server: Ipv4Addr,
    lease: u32,
    router: Option<Ipv4Addr>,
    dns: Vec<u8>,
}

impl Reply {
    fn new(kind: u8, xid: u32) -> Self {
        Reply { kind, xid, yiaddr: US, server: GW, lease: LEASE_SECS, router: Some(GW), dns: DNS.0.to_vec() }
    }
    fn bytes(&self) -> Vec<u8> {
        let mut b = vec![0u8; 236];
        b[0] = 2;
        b[1] = 1;
        b[2] = 6;
        b[4..8].copy_from_slice(&self.xid.to_be_bytes());
        b[16..20].copy_from_slice(&self.yiaddr.0);
        b[28..34].copy_from_slice(&ME.0);
        b.extend_from_slice(&[99, 130, 83, 99, 53, 1, self.kind]);
        let mut opt = |c: u8, v: &[u8]| {
            b.push(c);
            b.push(v.len() as u8);
            b.extend_from_slice(v);
        };
        opt(54, &self.server.0);
        opt(51, &self.lease.to_be_bytes());
        opt(1, &[255, 255, 255, 0]);
        if let Some(r) = self.router {
            opt(3, &r.0);
        }
        if !self.dns.is_empty() {
            opt(6, &self.dns);
        }
        b.push(255);
        b
    }
}

const OFFER: u8 = 2;
const ACK: u8 = 5;
const NAK: u8 = 6;

/// A stack, a clock, and what the network would say.
struct Net {
    s: Stack,
    now: u64,
}

fn drain(s: &mut Stack, now: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0xaau8; 2048];
    while let Some(n) = s.transmit(now, &mut buf) {
        assert!(nacre_net::stack::tx_header_valid(&buf[..HEADER]));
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

/// The DHCP message in a frame the stack sent, if it is one.
fn dhcp_of(f: &[u8]) -> Option<(dhcp::Message, ipv4::Repr, Mac)> {
    let p = frame::parse(f).ok()?;
    let Payload::Udp(ip, d) = p.payload else { return None };
    if (d.src_port, d.dst_port) != (68, 67) {
        return None;
    }
    Some((dhcp::parse(d.payload).unwrap(), ip, p.eth.dst))
}

impl Net {
    fn new() -> Net {
        let mut s = Stack::new_dhcp(ME, 0, [9; 32]);
        s.link(true);
        Net { s, now: 0 }
    }

    /// Time moves to the stack's next deadline (at most `limit` away).
    fn advance(&mut self) {
        let next = self.s.next_deadline().expect("something is due");
        self.now = next.max(self.now);
    }

    fn send_dhcp(&mut self, reply: &Reply, dst: Ipv4Addr) {
        let f = udp_frame(ME, GW_MAC, (GW, 67), (dst, 68), &reply.bytes());
        assert!(self.s.receive(self.now, &f).is_none());
    }

    /// DISCOVER, OFFER, REQUEST, ACK. Returns the xid.
    fn bind(&mut self) -> u32 {
        self.advance();
        let out = drain(&mut self.s, self.now);
        let (discover, ip, mac) = out.iter().find_map(|f| dhcp_of(f)).expect("a DISCOVER");
        assert_eq!(discover.kind, MessageType::Discover);
        assert_eq!((ip.src, ip.dst, mac), (Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, Mac::BROADCAST));
        let xid = discover.xid;
        self.send_dhcp(&Reply::new(OFFER, xid), Ipv4Addr::BROADCAST);
        let out = drain(&mut self.s, self.now);
        let (request, ..) = out.iter().find_map(|f| dhcp_of(f)).expect("a REQUEST");
        assert_eq!(request.kind, MessageType::Request);
        assert_eq!(request.requested_ip, Some(US));
        assert!(!self.s.bound(), "not before the ACK");
        self.send_dhcp(&Reply::new(ACK, xid), Ipv4Addr::BROADCAST);
        drain(&mut self.s, self.now);
        assert!(self.s.bound());
        xid
    }

    /// Teaches the stack the MACs of the router and the resolver the way a
    /// real network does: their requests for us (answered) are the lesson.
    fn learn_neighbours(&mut self) {
        for (mac, ip) in [(GW_MAC, GW), (DNS_MAC, DNS)] {
            self.s.receive(self.now, &arp_frame(arp::Operation::Request, (mac, ip), (Mac::ZERO, US), Mac::BROADCAST));
        }
        let out = drain(&mut self.s, self.now);
        assert_eq!(out.len(), 2, "two ARP replies");
    }
}

fn session(s: &mut Stack) -> (usize, u64, u64) {
    let root = s.root_badge();
    let (n, token) = s.open_session(root).unwrap();
    (n, token, root)
}

// ---- DHCP ----

#[test]
fn nothing_but_dhcp_leaves_until_there_is_an_address_and_requests_say_why() {
    let mut net = Net::new();
    let (n, _, root) = session(&mut net.s);
    assert!(!net.s.bound() && net.s.lease_info(0).is_none());
    // Sockets can be made (they are local), nothing can be sent or asked.
    let h = net.s.udp_open(n, root, 5000, None).unwrap();
    assert_eq!(net.s.send_to(0, n, h, Some((GW, 53)), b"x", 1), Err(Status::NoLease));
    assert_eq!(net.s.ping(0, n, root, GW, 1, b"", 1), Err(Status::NoLease));
    assert_eq!(net.s.resolve(0, n, root, b"example.com", 1), Err(Status::NoLease));
    // Not even the first second: DISCOVER only when it is due, and nothing else.
    net.advance();
    let out = drain(&mut net.s, net.now);
    assert_eq!(out.len(), 1);
    assert_eq!(dhcp_of(&out[0]).unwrap().0.kind, MessageType::Discover);
    // Asked for ARP or echo with no address: no answer, even addressed to 0.0.0.0.
    net.s.receive(net.now, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, Ipv4Addr::UNSPECIFIED), Mac::BROADCAST));
    net.s.receive(net.now, &echo_request(GW, Ipv4Addr::UNSPECIFIED));
    net.s.receive(net.now, &echo_request(GW, Ipv4Addr::BROADCAST));
    assert!(drain(&mut net.s, net.now).is_empty());
}

#[test]
fn a_lease_gives_the_address_the_router_and_the_resolver() {
    let mut net = Net::new();
    net.bind();
    let cfg = net.s.config();
    assert_eq!((cfg.ip, cfg.prefix, cfg.gateway), (US, 24, GW));
    let info = net.s.lease_info(net.now).unwrap();
    assert_eq!((info.address, info.prefix, info.router, info.dhcp), (US, 24, Some(GW), true));
    assert_eq!(&info.dns[..info.dns_count as usize], &[DNS]);
    assert!(info.remaining_secs <= LEASE_SECS && info.remaining_secs > LEASE_SECS - 5);
    // It answers ARP for the new address, and echo.
    net.s.receive(net.now, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, US), Mac::BROADCAST));
    let out = drain(&mut net.s, net.now);
    assert_eq!(out.len(), 1);
    let Payload::Arp(p) = parse(&out[0]).payload else { panic!("an ARP reply") };
    assert_eq!((p.operation, p.sender_mac, p.sender_ip), (arp::Operation::Reply, ME, US));
    // The ping goes out over ARP, as before.
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.ping(net.now, n, root, GW, 1, b"", 5), Ok(Sent::Done), "the request taught the router's MAC");
    let out = drain(&mut net.s, net.now);
    let Payload::Icmp(ip, e) = parse(&out[0]).payload else { panic!("an echo request") };
    assert_eq!((ip.src, ip.dst, e.kind), (US, GW, icmp::Kind::Request));
    // Nothing more of DHCP until T1.
    assert!(drain(&mut net.s, net.now + 1000).iter().all(|f| dhcp_of(f).is_none()));
}

#[test]
fn the_lease_is_renewed_at_t1_by_unicast_and_rebound_at_t2_by_broadcast() {
    let mut net = Net::new();
    let xid = net.bind();
    let bound_at = net.now;
    // T1 is half the lease.
    net.now = bound_at + u64::from(LEASE_SECS) * 500;
    let out = drain(&mut net.s, net.now);
    let (renew, ip, mac) = out.iter().find_map(|f| dhcp_of(f)).expect("a renewal");
    assert_eq!(renew.kind, MessageType::Request);
    assert_eq!((ip.src, ip.dst), (US, GW), "unicast to the server, from our address");
    assert_eq!(mac, GW_MAC, "to the MAC the ACK came from");
    assert!(net.s.bound(), "still bound while renewing");
    // No answer: at T2 it asks everyone.
    net.now = bound_at + u64::from(LEASE_SECS) * 875;
    let out = drain(&mut net.s, net.now);
    let (rebind, ip, mac) = out.iter().find_map(|f| dhcp_of(f)).expect("a rebind");
    assert_eq!((ip.src, ip.dst, mac), (US, Ipv4Addr::BROADCAST, Mac::BROADCAST));
    assert_ne!(rebind.xid, xid);
    // An ACK renews: still the same address, a fresh lease, no loss.
    let before = net.s.stats().leases;
    net.send_dhcp(&Reply::new(ACK, rebind.xid), US);
    drain(&mut net.s, net.now);
    assert!(net.s.bound());
    assert_eq!(net.s.stats().leases, before + 1);
    // The lease runs from the first REQUEST of the exchange (at T1).
    let left = net.s.lease_info(net.now).unwrap().remaining_secs;
    assert!(left > LEASE_SECS / 2 - 5 && left < LEASE_SECS, "{left}");
    assert_eq!(net.s.stats().leases_lost, 0);
}

#[test]
fn an_expired_lease_ends_what_waited_on_it_and_dhcp_starts_over() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    // A name in flight, and a send held for ARP on a host the stack has not met.
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 7), Ok(Resolved::Pending));
    let h = net.s.udp_open(n, root, 5000, None).unwrap();
    assert_eq!(net.s.send_to(net.now, n, h, Some((OTHER, 9)), b"x", 8), Ok(Sent::Pending));
    net.now += u64::from(LEASE_SECS) * 1000 + 1;
    let out = drain(&mut net.s, net.now);
    assert!(!net.s.bound(), "no address after the lease ran out");
    assert_eq!(net.s.stats().leases_lost, 1);
    let ended = events(&mut net.s);
    assert!(ended.contains(&Event { session: n, tag: 8, kind: Kind::Send(Status::NoLease) }), "{ended:?}");
    assert!(
        ended.iter().any(|e| e.tag == 7 && matches!(e.kind, Kind::Resolve(Err(Status::NoLease)))),
        "the name ends: {ended:?}"
    );
    // It asks again, from nothing.
    assert!(out.iter().all(|f| dhcp_of(f).is_none_or(|(m, ..)| m.kind != MessageType::Discover)), "after a pause");
    net.advance();
    let out = drain(&mut net.s, net.now);
    let (msg, ip, _) = out.iter().find_map(|f| dhcp_of(f)).expect("a DISCOVER");
    assert_eq!((msg.kind, ip.src), (MessageType::Discover, Ipv4Addr::UNSPECIFIED));
    assert_eq!(net.s.send_to(net.now, n, h, Some((GW, 9)), b"x", 9), Err(Status::NoLease));
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 10), Err(Status::NoLease));
    // And answers nothing for the old address.
    net.s.receive(net.now, &arp_frame(arp::Operation::Request, (GW_MAC, GW), (Mac::ZERO, US), Mac::BROADCAST));
    assert!(drain(&mut net.s, net.now).iter().all(|f| matches!(parse(f).payload, Payload::Other(..)) || dhcp_of(f).is_some()));
}

#[test]
fn a_nak_while_renewing_loses_the_lease_and_a_new_one_may_differ() {
    let mut net = Net::new();
    net.bind();
    net.now += u64::from(LEASE_SECS) * 500;
    let out = drain(&mut net.s, net.now);
    let (renew, ..) = out.iter().find_map(|f| dhcp_of(f)).unwrap();
    let nak = Reply { yiaddr: Ipv4Addr::UNSPECIFIED, ..Reply::new(NAK, renew.xid) };
    net.send_dhcp(&nak, US);
    let out = drain(&mut net.s, net.now);
    assert!(!net.s.bound());
    assert!(out.iter().all(|f| dhcp_of(f).is_none_or(|(m, ..)| m.kind == MessageType::Discover)));
    // A new exchange hands out another address: the stack takes it.
    net.advance();
    let out = drain(&mut net.s, net.now);
    let (discover, ..) = out.iter().find_map(|f| dhcp_of(f)).expect("a DISCOVER");
    let other = Ipv4Addr([10, 0, 2, 40]);
    net.send_dhcp(&Reply { yiaddr: other, ..Reply::new(OFFER, discover.xid) }, Ipv4Addr::BROADCAST);
    drain(&mut net.s, net.now);
    net.send_dhcp(&Reply { yiaddr: other, ..Reply::new(ACK, discover.xid) }, Ipv4Addr::BROADCAST);
    drain(&mut net.s, net.now);
    assert_eq!(net.s.config().ip, other);
}

#[test]
fn dhcp_is_taken_from_the_wire_only_and_hostile_messages_change_nothing() {
    let mut net = Net::new();
    net.advance();
    let out = drain(&mut net.s, net.now);
    let (discover, ..) = out.iter().find_map(|f| dhcp_of(f)).unwrap();
    let offer = Reply::new(OFFER, discover.xid);
    // From the loopback's door, even dressed as us: refused.
    let f = udp_frame(ME, ME, (US, 67), (Ipv4Addr::BROADCAST, 68), &offer.bytes());
    assert!(net.s.receive_local(net.now, &f).is_none());
    // From the wire with our own MAC, a group MAC, a source port that is not
    // 67, the wrong xid, a source that is a broadcast address: all dropped.
    for f in [
        udp_frame(ME, ME, (GW, 67), (Ipv4Addr::BROADCAST, 68), &offer.bytes()),
        udp_frame(ME, Mac([1, 0, 0x5e, 0, 0, 1]), (GW, 67), (Ipv4Addr::BROADCAST, 68), &offer.bytes()),
        udp_frame(ME, GW_MAC, (GW, 6667), (Ipv4Addr::BROADCAST, 68), &offer.bytes()),
        udp_frame(ME, GW_MAC, (GW, 67), (Ipv4Addr::BROADCAST, 68), &Reply::new(OFFER, discover.xid ^ 1).bytes()),
        udp_frame(ME, GW_MAC, (Ipv4Addr::BROADCAST, 67), (Ipv4Addr::BROADCAST, 68), &offer.bytes()),
        // To someone else's address.
        udp_frame(ME, GW_MAC, (GW, 67), (OTHER, 68), &offer.bytes()),
    ] {
        net.s.receive(net.now, &f);
    }
    let out = drain(&mut net.s, net.now);
    assert!(out.iter().all(|f| dhcp_of(f).is_none_or(|(m, ..)| m.kind != MessageType::Request)), "no offer was taken");
    assert!(!net.s.bound());
    // An ACK with no REQUEST outstanding is the wrong state.
    net.s.receive(net.now, &udp_frame(ME, GW_MAC, (GW, 67), (Ipv4Addr::BROADCAST, 68), &Reply::new(ACK, discover.xid).bytes()));
    drain(&mut net.s, net.now);
    assert!(!net.s.bound());
    // Port 68 is DHCP's: no client socket may take it.
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.udp_open(n, root, 68, None), Err(Status::InUse));
    // Once bound, a reply to port 68 that is not DHCP's (an unsolicited
    // unicast from anyone) changes nothing either.
    net.bind_from(discover.xid);
    let lost = net.s.stats().leases_lost;
    net.s.receive(net.now, &udp_frame(ME, GW_MAC, (OTHER, 67), (US, 68), &Reply::new(NAK, 1).bytes()));
    drain(&mut net.s, net.now);
    assert!(net.s.bound() && net.s.stats().leases_lost == lost);
    assert!(net.s.stats().dhcp_dropped >= 3);
}

impl Net {
    /// The REQUEST and ACK after an OFFER the test sent itself.
    fn bind_from(&mut self, xid: u32) {
        self.send_dhcp(&Reply::new(OFFER, xid), Ipv4Addr::BROADCAST);
        drain(&mut self.s, self.now);
        self.send_dhcp(&Reply::new(ACK, xid), Ipv4Addr::BROADCAST);
        drain(&mut self.s, self.now);
        assert!(self.s.bound());
    }
}

#[test]
fn a_link_that_comes_back_starts_dhcp_over() {
    let mut net = Net::new();
    net.bind();
    net.s.link(false);
    assert!(drain(&mut net.s, net.now).is_empty(), "nothing leaves without a link");
    net.now += 10;
    net.s.link(true);
    let out = drain(&mut net.s, net.now);
    assert!(!net.s.bound(), "the old network's address is not kept");
    assert!(out.iter().all(|f| dhcp_of(f).is_none_or(|(m, ..)| m.kind == MessageType::Discover)));
    net.advance();
    let out = drain(&mut net.s, net.now);
    assert!(out.iter().any(|f| dhcp_of(f).is_some_and(|(m, ..)| m.kind == MessageType::Discover)));
}

/// A driver replaced under the stack (`docs/restart-w1.md`): the service does
/// not tell the stack the link went (that would start DHCP over), it only
/// stops sending and starts again with a new ring. The lease and the ARP
/// cache are what they were; frames lost in the gap are the network's.
#[test]
fn a_driver_replaced_under_the_stack_keeps_the_lease_and_the_arp_cache() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    let h = net.s.udp_open(n, root, 5000, None).unwrap();
    let before = net.s.lease_info(net.now).unwrap();
    // The gap: time passes, nothing is sent or received, the same link value
    // is reported again by the new driver's first answer.
    net.now += 3_000;
    net.s.link(true);
    net.s.poll(net.now);
    net.s.send_to(net.now, n, h, Some((GW, 53)), b"x", 1).unwrap();
    let out = drain(&mut net.s, net.now);
    assert_eq!(out.len(), 1, "one frame: the datagram, no ARP needed, no DISCOVER");
    assert!(matches!(parse(&out[0]).payload, Payload::Udp(..)));
    assert!(out.iter().all(|f| dhcp_of(f).is_none()));
    assert!(net.s.bound());
    assert_eq!(net.s.lease_info(net.now).unwrap().address, before.address);
}

/// What the service avoids: reporting the link down and up (as a new driver's
/// first `LINK` would be read if the service took the link down for the gap)
/// ends the lease and starts DHCP over (`a_link_that_comes_back_starts_dhcp_over`).
#[test]
fn a_link_reported_down_for_the_gap_would_cost_the_lease() {
    let mut net = Net::new();
    net.bind();
    net.s.link(false);
    net.now += 3_000;
    net.s.link(true);
    let out = drain(&mut net.s, net.now);
    assert!(!net.s.bound());
    assert!(out.iter().all(|f| dhcp_of(f).is_none_or(|(m, ..)| m.kind == MessageType::Discover)));
}

#[test]
fn a_down_link_has_no_deadline_to_spin_on() {
    let mut net = Net::new();
    net.s.link(false);
    net.now = 1_000_000;
    assert_eq!(net.s.next_deadline(), None);
}

#[test]
fn a_lease_past_its_end_is_no_address_even_with_the_link_down() {
    let mut net = Net::new();
    net.bind();
    net.s.link(false);
    net.now += u64::from(LEASE_SECS) * 1000;
    // Nothing runs the client's timers while the link is down.
    assert!(net.s.lease_info(net.now).is_none());
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.lease_for(net.now, n, root), Err(Status::Down));
    net.s.link(true);
    assert_eq!(net.s.lease_for(net.now, n, root), Err(Status::NoLease));
}

// ---- DNS ----

fn grant_for(s: &mut Stack, session: usize, token: u64, spec: Spec) -> u64 {
    let root = s.root_badge();
    let g = s.derive(root, spec.pack()).unwrap();
    s.add_grant(session, token, g).unwrap();
    g
}

/// The query in a frame the stack sent to the resolver, if it is one:
/// (source port, the DNS message).
fn query_of(f: &[u8]) -> Option<(u16, Vec<u8>, Ipv4Addr, Mac)> {
    let p = frame::parse(f).ok()?;
    let Payload::Udp(ip, d) = p.payload else { return None };
    (d.dst_port == 53).then(|| (d.src_port, d.payload.to_vec(), ip.dst, p.eth.dst))
}

fn wire_name(name: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for l in name.split('.') {
        v.push(l.len() as u8);
        v.extend_from_slice(l.as_bytes());
    }
    v.push(0);
    v
}

/// A response to `query`: its question echoed, one A record per address.
fn answer(query: &[u8], rcode: u16, ips: &[[u8; 4]], ttl: u32) -> Vec<u8> {
    let (_, q_end) = dns::decode_name(query, 12).unwrap();
    let mut v = query[..2].to_vec();
    v.extend_from_slice(&(0x8180u16 | rcode).to_be_bytes());
    v.extend_from_slice(&[0, 1]);
    v.extend_from_slice(&(ips.len() as u16).to_be_bytes());
    v.extend_from_slice(&[0, 0, 0, 0]);
    v.extend_from_slice(&query[12..q_end + 4]);
    for ip in ips {
        v.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        v.extend_from_slice(&ttl.to_be_bytes());
        v.extend_from_slice(&[0, 4]);
        v.extend_from_slice(ip);
    }
    v
}

fn respond(net: &mut Net, port: u16, message: &[u8]) {
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 53), (US, port), message));
}

fn one_query(net: &mut Net) -> (u16, Vec<u8>) {
    let out = drain(&mut net.s, net.now);
    let queries: Vec<_> = out.iter().filter_map(|f| query_of(f)).collect();
    assert_eq!(queries.len(), 1, "exactly one query: {} frames", out.len());
    let (port, msg, dst, mac) = queries.into_iter().next().unwrap();
    assert_eq!((dst, mac), (DNS, DNS_MAC), "to the resolver the lease named, at its MAC");
    (port, msg)
}

fn resolved(e: &Event) -> Result<dns::Answer, Status> {
    match e.kind {
        Kind::Resolve(r) => r,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_name_is_resolved_through_the_resolver_the_lease_named() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, n, root, b"Example.COM", 42), Ok(Resolved::Pending));
    let (port, query) = one_query(&mut net);
    assert!((49_152..65_536).contains(&(port as u32)), "an ephemeral source port");
    // The question carries the name (case may differ: 0x20).
    let (name, _) = dns::decode_name(&query, 12).unwrap();
    assert!(name.eq_ignore_case(&wire_name("example.com")));
    respond(&mut net, port, &answer(&query, 0, &[[93, 184, 216, 34], [1, 2, 3, 4]], 300));
    let e = events(&mut net.s);
    assert_eq!(e.len(), 1);
    assert_eq!((e[0].session, e[0].tag), (n, 42));
    let a = resolved(&e[0]).unwrap();
    assert_eq!(a.addresses(), &[Ipv4Addr([93, 184, 216, 34]), Ipv4Addr([1, 2, 3, 4])]);
    // The session's cache answers the next one, with no traffic.
    let again = net.s.resolve(net.now, n, root, b"example.com", 43);
    let Ok(Resolved::Done(a2)) = again else { panic!("{again:?}") };
    assert_eq!(a2.addresses(), a.addresses());
    assert!(drain(&mut net.s, net.now).is_empty());
    // Another session has its own cache: it asks again.
    let (m, _, _) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, m, root, b"example.com", 1), Ok(Resolved::Pending));
    assert_eq!(drain(&mut net.s, net.now).iter().filter(|f| query_of(f).is_some()).count(), 1);
}

#[test]
fn a_query_waits_for_arp_to_the_resolver_and_is_not_spent_on_it() {
    let mut net = Net::new();
    net.bind();
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 1), Ok(Resolved::Pending));
    // The resolver's MAC is not known: an ARP request goes, no query.
    let out = drain(&mut net.s, net.now);
    assert_eq!(out.len(), 1);
    let Payload::Arp(p) = parse(&out[0]).payload else { panic!("ARP first") };
    assert_eq!((p.operation, p.target_ip), (arp::Operation::Request, DNS));
    // The wait is ARP's, not the resolver's: the next deadline is ARP's retry.
    let due = net.s.next_deadline().unwrap();
    assert!(due > net.now, "no spinning on a query that cannot go yet: {due}");
    net.s.receive(net.now, &arp_frame(arp::Operation::Reply, (DNS_MAC, DNS), (ME, US), ME));
    let (_, query) = one_query(&mut net);
    // The first of three tries is spent on the wire, so two more remain.
    net.now += dns::TIMEOUT_MS;
    let _ = query;
    assert_eq!(drain(&mut net.s, net.now).iter().filter(|f| query_of(f).is_some()).count(), 1);
}

#[test]
fn an_unreachable_resolver_fails_the_name() {
    let mut net = Net::new();
    net.bind();
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 1), Ok(Resolved::Pending));
    // Three ARP requests, no answer.
    for _ in 0..8 {
        drain(&mut net.s, net.now);
        net.advance();
        net.now += 1;
    }
    drain(&mut net.s, net.now);
    let e = events(&mut net.s);
    assert!(e.iter().any(|e| e.tag == 1 && resolved(e).is_err()), "{e:?}");
}

#[test]
fn no_router_and_an_off_subnet_resolver_means_no_way_and_no_arp_for_nothing() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    net.now += u64::from(LEASE_SECS) * 500;
    let out = drain(&mut net.s, net.now);
    let (renew, ..) = out.iter().find_map(|f| dhcp_of(f)).unwrap();
    let far = Reply { router: None, dns: vec![8, 8, 8, 8], ..Reply::new(ACK, renew.xid) };
    net.send_dhcp(&far, US);
    let out = drain(&mut net.s, net.now);
    assert!(net.s.bound());
    let (n, _, root) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 1), Err(Status::Unreachable));
    for _ in 0..4 {
        net.now += 1000;
        let more = drain(&mut net.s, net.now);
        for f in out.iter().chain(&more) {
            if let Payload::Arp(p) = parse(f).payload {
                assert_ne!(p.target_ip, Ipv4Addr::UNSPECIFIED, "an ARP request for 0.0.0.0");
            }
        }
    }
}

#[test]
fn an_unreachable_resolver_fails_the_query_but_keeps_the_sessions_cache() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 1).unwrap();
    let (port, query) = one_query(&mut net);
    respond(&mut net, port, &answer(&query, 0, &[[1, 2, 3, 4]], 3000));
    events(&mut net.s);
    // The ARP entry for the resolver ages out and the resolver is silent.
    net.now += 61_000;
    assert_eq!(net.s.resolve(net.now, n, root, b"other.test", 2), Ok(Resolved::Pending));
    for _ in 0..8 {
        drain(&mut net.s, net.now);
        net.now += 1000;
    }
    drain(&mut net.s, net.now);
    let e = events(&mut net.s);
    assert!(e.iter().any(|e| e.tag == 2 && resolved(e) == Err(Status::Unreachable)), "{e:?}");
    assert!(matches!(net.s.resolve(net.now, n, root, b"example.com", 3), Ok(Resolved::Done(_))), "the cache survived");
}

#[test]
fn a_silent_resolver_times_out_after_three_tries() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 5).unwrap();
    let mut sent = 0;
    for _ in 0..4 {
        sent += drain(&mut net.s, net.now).iter().filter(|f| query_of(f).is_some()).count();
        net.now += dns::TIMEOUT_MS;
    }
    assert_eq!(sent, 3);
    let e = events(&mut net.s);
    assert_eq!(e.len(), 1);
    assert_eq!(resolved(&e[0]), Err(Status::Timeout));
}

#[test]
fn what_the_resolver_answers_maps_to_what_the_client_sees() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    for (rcode, ips, want) in [(3u16, &[][..], Status::NoName), (0, &[][..], Status::NoName), (2, &[][..], Status::DnsFailed)] {
        net.s.resolve(net.now, n, root, format!("host{rcode}x{}.test", ips.len()).as_bytes(), 9).unwrap();
        let (port, query) = one_query(&mut net);
        respond(&mut net, port, &answer(&query, rcode, ips, 60));
        let e = events(&mut net.s);
        assert_eq!(resolved(&e[0]), Err(want), "rcode {rcode}");
    }
    // A negative answer is cached: the same name fails at once.
    assert_eq!(net.s.resolve(net.now, n, root, b"host3x0.test", 1), Err(Status::NoName));
    assert!(drain(&mut net.s, net.now).is_empty());
}

#[test]
fn answers_that_are_not_for_the_query_are_ignored() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 1).unwrap();
    let (port, query) = one_query(&mut net);
    let good = answer(&query, 0, &[[1, 2, 3, 4]], 60);
    // From the loopback's door, even as the resolver: refused.
    net.s.receive_local(net.now, &udp_frame(ME, ME, (US, 53), (US, port), &good));
    // From another host, from another port of the resolver's, to another
    // port of ours, with another id, and as a datagram that is not DNS.
    net.s.receive(net.now, &udp_frame(ME, GW_MAC, (GW, 53), (US, port), &good));
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 5353), (US, port), &good));
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 53), (US, port.wrapping_add(1)), &good));
    let mut wrong_id = good.clone();
    wrong_id[0] ^= 0xff;
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 53), (US, port), &wrong_id));
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 53), (US, port), b"not dns"));
    // A question in the other case (0x20): not the query we sent.
    let mut flipped = good.clone();
    for b in flipped[13..24].iter_mut() {
        if b.is_ascii_alphabetic() {
            *b ^= 0x20;
        }
    }
    net.s.receive(net.now, &udp_frame(ME, DNS_MAC, (DNS, 53), (US, port), &flipped));
    assert!(events(&mut net.s).is_empty(), "none of it was taken");
    // The real one is.
    respond(&mut net, port, &good);
    assert_eq!(events(&mut net.s).len(), 1);
}

#[test]
fn resolve_needs_the_role_and_is_limited_per_session() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, token, root) = session(&mut net.s);
    let no_resolve = grant_for(&mut net.s, n, token, Spec { roles: role::UDP, sockets: 1, ..Spec::everything(0) });
    assert_eq!(net.s.resolve(net.now, n, no_resolve, b"example.com", 1), Err(Status::Denied));
    // A grant this session does not hold, and one that is not a grant.
    let (m, _, _) = session(&mut net.s);
    assert_eq!(net.s.resolve(net.now, m, no_resolve, b"example.com", 1), Err(Status::Denied));
    assert_eq!(net.s.resolve(net.now, n, 0x1234, b"example.com", 1), Err(Status::Revoked), "a badge of an old generation");
    // Bad names.
    for bad in [&b""[..], b"a..b", &[b'a'; 254], b"-\x00.x"] {
        assert_eq!(net.s.resolve(net.now, n, root, bad, 1), Err(Status::Invalid), "{bad:?}");
    }
    // Two in flight; the third is refused until one ends.
    let only = grant_for(&mut net.s, n, token, Spec { roles: role::RESOLVE, sockets: 0, ..Spec::everything(0) });
    for k in 0..RESOLVES_PER_SESSION {
        assert_eq!(net.s.resolve(net.now, n, only, format!("a{k}.test").as_bytes(), k as u64), Ok(Resolved::Pending));
    }
    assert_eq!(net.s.resolve(net.now, n, only, b"c.test", 9), Err(Status::Full));
    // The other session is not held back by it.
    assert_eq!(net.s.resolve(net.now, m, root, b"d.test", 1), Ok(Resolved::Pending));
}

#[test]
fn revoking_the_grant_ends_its_names_and_the_query_never_leaves() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, token, root) = session(&mut net.s);
    let only = grant_for(&mut net.s, n, token, Spec { roles: role::RESOLVE, sockets: 0, ..Spec::everything(0) });
    assert_eq!(net.s.resolve(net.now, n, only, b"example.com", 77), Ok(Resolved::Pending));
    let index = nacre_net::grant::split(only).0;
    net.s.revoke(root, index).unwrap();
    let e = events(&mut net.s);
    assert_eq!(e.len(), 1);
    assert_eq!((e[0].tag, resolved(&e[0])), (77, Err(Status::Revoked)));
    assert!(drain(&mut net.s, net.now).iter().all(|f| query_of(f).is_none()), "the query was never sent");
}

#[test]
fn a_session_that_ends_takes_its_names_and_its_cache() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, token, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 1).unwrap();
    let (port, query) = one_query(&mut net);
    net.s.close_session(n, token).unwrap();
    // The port is free again, the answer finds nothing, and the next session
    // in that place starts with no cache.
    respond(&mut net, port, &answer(&query, 0, &[[1, 2, 3, 4]], 600));
    assert!(events(&mut net.s).is_empty());
    let (n2, _, root) = session(&mut net.s);
    assert_eq!(n2, n);
    assert_eq!(net.s.udp_open(n2, root, port, None), Ok(0), "the query's port is a socket's to take again");
    assert_eq!(net.s.resolve(net.now, n2, root, b"example.com", 2), Ok(Resolved::Pending), "no cache from the last session");
}

#[test]
fn a_query_port_is_not_a_socket_s_to_take() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 1).unwrap();
    let (port, _) = one_query(&mut net);
    assert_eq!(net.s.udp_open(n, root, port, None), Err(Status::InUse));
}

#[test]
fn a_new_lease_with_another_resolver_abandons_the_old_queries_and_the_caches() {
    let mut net = Net::new();
    let xid = net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 1).unwrap();
    let (port, query) = one_query(&mut net);
    respond(&mut net, port, &answer(&query, 0, &[[1, 2, 3, 4]], 600));
    events(&mut net.s);
    assert!(matches!(net.s.resolve(net.now, n, root, b"example.com", 2), Ok(Resolved::Done(_))));
    net.s.resolve(net.now, n, root, b"other.test", 3).unwrap();
    // A renewal that names another resolver.
    net.now += u64::from(LEASE_SECS) * 500;
    let out = drain(&mut net.s, net.now);
    let (renew, ..) = out.iter().find_map(|f| dhcp_of(f)).unwrap();
    assert_ne!(renew.xid, xid);
    net.send_dhcp(&Reply { dns: GW.0.to_vec(), ..Reply::new(ACK, renew.xid) }, US);
    drain(&mut net.s, net.now);
    let e = events(&mut net.s);
    assert!(e.iter().any(|e| e.tag == 3 && resolved(e) == Err(Status::Timeout)), "{e:?}");
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 4), Ok(Resolved::Pending), "the cache came from the old server");
    // And no resolver at all: refused up front.
    net.now += u64::from(LEASE_SECS) * 500;
    let out = drain(&mut net.s, net.now);
    let (renew, ..) = out.iter().find_map(|f| dhcp_of(f)).unwrap();
    net.send_dhcp(&Reply { dns: vec![], ..Reply::new(ACK, renew.xid) }, US);
    drain(&mut net.s, net.now);
    events(&mut net.s);
    assert_eq!(net.s.resolve(net.now, n, root, b"x.test", 5), Err(Status::Unreachable));
}

#[test]
fn a_static_stack_has_no_resolver_and_no_dhcp() {
    let mut s = Stack::new(nacre_net::stack::Config { mac: ME, ip: US, prefix: 24, gateway: GW }, [1; 32]);
    s.link(true);
    let (n, _, root) = session(&mut s);
    assert_eq!(s.resolve(0, n, root, b"example.com", 1), Err(Status::Unreachable));
    assert!(drain(&mut s, 0).is_empty());
    let info = s.lease_info(0).unwrap();
    assert_eq!((info.address, info.remaining_secs, info.dhcp), (US, u32::MAX, false));
    // Port 68 is free: nothing here uses it.
    assert!(s.udp_open(n, root, 68, None).is_ok());
}

#[test]
fn the_device_going_away_ends_the_names_too() {
    let mut net = Net::new();
    net.bind();
    net.learn_neighbours();
    let (n, _, root) = session(&mut net.s);
    net.s.resolve(net.now, n, root, b"example.com", 6).unwrap();
    net.s.gone();
    let e = events(&mut net.s);
    assert_eq!(e.len(), 1);
    assert_eq!(resolved(&e[0]), Err(Status::Gone));
    assert_eq!(net.s.resolve(net.now, n, root, b"example.com", 7), Err(Status::Gone));
}

// ---- the client protocol ----

fn raw(opcode: u32, length: u32, inline: [u64; 4]) -> Raw {
    Raw { opcode, length, inline, ..Raw::default() }
}

#[test]
fn the_new_requests_are_decoded_strictly() {
    use proto::op;
    assert_eq!(proto::decode(&raw(op::RESOLVE, 11, [7, 0, 0, 0])), Ok(Op::Resolve { grant: 7, offset: 0, length: 11 }));
    assert_eq!(proto::decode(&raw(op::LEASE, 0, [7, 0, 0, 0])), Ok(Op::Lease { grant: 7 }));
    for bad in [
        raw(op::RESOLVE, 0, [7, 0, 0, 0]),
        raw(op::RESOLVE, 254, [7, 0, 0, 0]),
        raw(op::RESOLVE, 5, [7, 1, 0, 0]),
        raw(op::RESOLVE, 5, [7, 0, 1, 0]),
        raw(op::RESOLVE, 5, [7, 0, 0, 1]),
        raw(op::LEASE, 1, [7, 0, 0, 0]),
        raw(op::LEASE, 0, [7, 1, 0, 0]),
        Raw { offset: 8, ..raw(op::LEASE, 0, [7, 0, 0, 0]) },
        Raw { flags: 1, ..raw(op::LEASE, 0, [7, 0, 0, 0]) },
        Raw { pool: 1, ..raw(op::RESOLVE, 5, [7, 0, 0, 0]) },
        Raw { offset: u64::MAX, ..raw(op::RESOLVE, 5, [7, 0, 0, 0]) },
        raw(13, 0, [0; 4]),
    ] {
        assert_eq!(proto::decode(&bad), Err(Status::Invalid), "{bad:?}");
    }
    for code in 0..=17 {
        assert_eq!(Status::from_code(code).map(Status::code), Some(code));
    }
    assert_eq!(Status::from_code(18), None);
}

#[test]
fn addresses_pack_and_unpack() {
    let addrs = [Ipv4Addr([1, 2, 3, 4]), Ipv4Addr([5, 6, 7, 8]), Ipv4Addr([9, 10, 11, 12])];
    let (a, b) = proto::pack_addrs(&addrs);
    let (back, n) = proto::unpack_addrs(3, a, b);
    assert_eq!((&back[..n], back[3]), (&addrs[..], Ipv4Addr::UNSPECIFIED));
    assert_eq!(proto::unpack_addrs(9, a, b).1, 4, "never more than four");
}
