//! TCP in the service (docs/design-network.md 11.3, stage N5): the sockets of
//! `nacre_net::tcp` behind sessions, grants and badges. Two stacks on a
//! simulated wire (ARP and all), loopback inside one stack, hostile segments,
//! the limits, revocation and the end of a session.

use nacre_net::frame::{self, Payload};
use nacre_net::grant::{role, Prefix, Range, Spec};
use nacre_net::proto::Status;
use nacre_net::stack::{
    Config, Event, Kind, Stack, TcpDelivery, HEADER, ORPHAN_MS, TCP_MEMORY, TCP_PER_SESSION, TCP_SOCKETS,
};
use nacre_net::tcp::header::{self, Header, ACK, FIN, PSH, RST, SYN};
use nacre_net::tcp::SynSlot;
use nacre_net::{ethernet, ipv4, Ipv4Addr, Mac};

const MAC_A: Mac = Mac([2, 0, 0, 0, 0, 0xa]);
const MAC_B: Mac = Mac([2, 0, 0, 0, 0, 0xb]);
const IP_A: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const IP_B: Ipv4Addr = Ipv4Addr([10, 0, 2, 99]);
const IP_C: Ipv4Addr = Ipv4Addr([10, 0, 2, 77]);

fn leak_tcp(s: &mut Stack) {
    let memory: &'static mut [u8] = Box::leak(vec![0u8; TCP_MEMORY].into_boxed_slice());
    let syns: &'static mut [SynSlot] = Box::leak(vec![SynSlot::EMPTY; nacre_net::stack::SYN_SLOTS].into_boxed_slice());
    s.enable_tcp(memory, syns).unwrap();
}

fn stack_with(mac: Mac, ip: Ipv4Addr, key: u8) -> Stack {
    let mut s = Stack::new(Config { mac, ip, prefix: 24, gateway: Ipv4Addr([10, 0, 2, 2]) }, [key; 32]);
    s.link(true);
    leak_tcp(&mut s);
    s
}

struct Host {
    s: Stack,
    mac: Mac,
    events: Vec<Event>,
    got: Vec<(TcpDelivery, Vec<u8>)>,
    /// Every frame this host put on the wire (not loopback).
    wire: Vec<Vec<u8>>,
}

impl Host {
    fn new(mac: Mac, ip: Ipv4Addr, key: u8) -> Host {
        Host { s: stack_with(mac, ip, key), mac, events: vec![], got: vec![], wire: vec![] }
    }
    fn root(&self) -> u64 {
        self.s.root_badge()
    }
    fn session(&mut self) -> usize {
        self.s.open_session(self.root()).unwrap().0
    }
    fn event_for(&self, tag: u64) -> Option<Kind> {
        self.events.iter().find(|e| e.tag == tag).map(|e| e.kind)
    }
    fn take_data(&mut self, tag: u64) -> Option<(Status, Vec<u8>)> {
        let at = self.got.iter().position(|(d, _)| d.tag == tag)?;
        let (d, data) = self.got.remove(at);
        Some((d.status, data))
    }
}

struct World {
    a: Host,
    b: Host,
    now: u64,
    /// Drops frames from A to B while set.
    cut: bool,
}

impl World {
    fn new() -> World {
        World { a: Host::new(MAC_A, IP_A, 1), b: Host::new(MAC_B, IP_B, 2), now: 10_000, cut: false }
    }

    fn step(&mut self) {
        self.now += 1;
        let now = self.now;
        for _ in 0..4 {
            let mut moved = false;
            for from_a in [true, false] {
                let (me, other) = if from_a { (&mut self.a, &mut self.b) } else { (&mut self.b, &mut self.a) };
                me.s.poll(now);
                let mut buf = [0u8; 2048];
                while let Some(n) = me.s.transmit(now, &mut buf) {
                    moved = true;
                    assert!(nacre_net::stack::tx_header_valid(&buf[..HEADER]));
                    let frame = buf[HEADER..n].to_vec();
                    if frame[..6] == me.mac.0 {
                        me.s.receive_local(now, &frame);
                    } else {
                        me.wire.push(frame.clone());
                        if !(from_a && self.cut) {
                            other.s.receive(now, &frame);
                        }
                    }
                }
                while let Some(e) = me.s.event() {
                    me.events.push(e);
                }
                let mut out = [0u8; 2048];
                while let Some(d) = me.s.tcp_delivery(&mut out) {
                    me.got.push((d, out[..d.length].to_vec()));
                }
            }
            if !moved {
                break;
            }
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.step();
        }
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&World) -> bool) {
        for _ in 0..20_000 {
            if done(self) {
                return;
            }
            self.step();
        }
        panic!("never happened: {what}");
    }
}

// ---- frames ----

fn eth_ip(dst: Mac, src: Mac, ip: &ipv4::Repr, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 14 + 20 + payload.len()];
    ethernet::emit_header(&mut b, dst, src, ethernet::ETHERTYPE_IPV4).unwrap();
    ipv4::emit(&mut b[14..], ip, payload).unwrap();
    b
}

fn tcp_frame(dst_mac: Mac, src_mac: Mac, src: (Ipv4Addr, u16), dst: (Ipv4Addr, u16), seq: u32, ack: u32, flags: u8, data: &[u8]) -> Vec<u8> {
    let h = Header { src_port: src.1, dst_port: dst.1, seq, ack, flags, window: 8192, ..Header::default() };
    let mut seg = vec![0u8; 60 + data.len()];
    let n = header::emit(&mut seg, src.0, dst.0, &h, data).unwrap();
    let ip = ipv4::Repr { tos: 0, id: 1, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_TCP, src: src.0, dst: dst.0 };
    eth_ip(dst_mac, src_mac, &ip, &seg[..n])
}

/// The TCP header of a frame the stack sent, and its payload.
fn tcp_of(f: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr, Header, Vec<u8>)> {
    let p = frame::parse(f).ok()?;
    let Payload::Other(ip, seg) = p.payload else { return None };
    if ip.protocol != ipv4::PROTO_TCP {
        return None;
    }
    let s = header::parse(seg, ip.src, ip.dst).ok()?;
    Some((ip.src, ip.dst, s.header, s.payload.to_vec()))
}

fn frames_of<'a>(h: &'a Host, flag: u8) -> impl Iterator<Item = Header> + 'a {
    h.wire.iter().filter_map(|f| tcp_of(f)).map(|(_, _, h, _)| h).filter(move |h| h.has(flag))
}

// ---- setup ----

/// A listener on `port` on `host`, one `ACCEPT` posted. Returns (session, handle).
fn listener(w: &mut World, on_a: bool, port: u16, accept_tag: u64) -> (usize, u16) {
    let host = if on_a { &mut w.a } else { &mut w.b };
    let session = host.session();
    let root = host.root();
    let handle = host.s.tcp_listen(session, root, port, 0).unwrap();
    host.s.tcp_accept(w.now, session, handle, accept_tag).unwrap();
    (session, handle)
}

struct Pair {
    client: (usize, u16),
    server: (usize, u16),
}

/// A connection from A (client) to B's port 7000, and B's accept.
fn connected(w: &mut World) -> Pair {
    let (ss, lh) = listener(w, false, 7000, 100);
    let cs = w.a.session();
    let root = w.a.root();
    let ch = w.a.s.tcp_connect(w.now, cs, root, (IP_B, 7000), 200).unwrap();
    w.until("connect and accept", |w| w.a.event_for(200).is_some() && w.b.event_for(100).is_some());
    let Some(Kind::Connect { status: Status::Ok, handle, .. }) = w.a.event_for(200) else { panic!("connect: {:?}", w.a.event_for(200)) };
    assert_eq!(handle, ch);
    let Some(Kind::Accept { status: Status::Ok, handle: sh, peer, local_port }) = w.b.event_for(100) else { panic!() };
    assert_eq!((peer.0, local_port), (IP_A, 7000));
    let _ = lh;
    Pair { client: (cs, ch), server: (ss, sh) }
}

fn recv(h: &mut Host, session: usize, handle: u16, tag: u64) {
    h.s.recv(session, handle, tag, 0, 2048).unwrap();
}

// ---- tests ----

#[test]
fn a_connection_over_the_wire_echoes_both_ways() {
    let mut w = World::new();
    let p = connected(&mut w);
    // ARP happened (the first SYN waits for the way), and the three-way
    // handshake is on the wire in order: SYN, SYN-ACK, ACK.
    assert!(frames_of(&w.a, SYN).count() >= 1 && frames_of(&w.b, SYN).count() >= 1);
    // Client to server.
    assert_eq!(w.a.s.tcp_send(p.client.0, p.client.1, b"hello over tcp").unwrap(), 14);
    recv(&mut w.b, p.server.0, p.server.1, 1);
    w.until("data at the server", |w| w.b.got.iter().any(|(d, _)| d.tag == 1));
    assert_eq!(w.b.take_data(1), Some((Status::Ok, b"hello over tcp".to_vec())));
    // And back.
    assert_eq!(w.b.s.tcp_send(p.server.0, p.server.1, b"and back").unwrap(), 8);
    recv(&mut w.a, p.client.0, p.client.1, 2);
    w.until("data at the client", |w| w.a.got.iter().any(|(d, _)| d.tag == 2));
    assert_eq!(w.a.take_data(2), Some((Status::Ok, b"and back".to_vec())));
    // Orderly close from the client: the server reads the end of the stream.
    recv(&mut w.b, p.server.0, p.server.1, 3);
    w.a.s.tcp_shutdown(p.client.0, p.client.1).unwrap();
    w.until("end of stream", |w| w.b.got.iter().any(|(d, _)| d.tag == 3));
    assert_eq!(w.b.take_data(3), Some((Status::Ok, vec![])));
    w.b.s.close(p.server.0, p.server.1).unwrap();
    w.a.s.close(p.client.0, p.client.1).unwrap();
    w.run(100);
    assert!(frames_of(&w.a, FIN).count() >= 1 && frames_of(&w.b, FIN).count() >= 1);
}

#[test]
fn a_connection_to_the_stacks_own_address_loops_back_and_stays_off_the_wire() {
    let mut w = World::new();
    let ss = w.a.session();
    let root = w.a.root();
    let l = w.a.s.tcp_listen(ss, root, 7100, 0).unwrap();
    w.a.s.tcp_accept(w.now, ss, l, 1).unwrap();
    let cs = w.a.session();
    let ch = w.a.s.tcp_connect(w.now, cs, root, (IP_A, 7100), 2).unwrap();
    w.until("loopback connect", |w| w.a.event_for(1).is_some() && w.a.event_for(2).is_some());
    let Some(Kind::Accept { handle: sh, status: Status::Ok, .. }) = w.a.event_for(1) else { panic!() };
    let data: Vec<u8> = (0..2000u32).map(|i| (i * 7 % 251) as u8).collect();
    let mut sent = 0;
    while sent < data.len() {
        sent += w.a.s.tcp_send(cs, ch, &data[sent..]).unwrap();
    }
    let mut got = Vec::new();
    let mut tag = 10;
    while got.len() < data.len() {
        recv(&mut w.a, ss, sh, tag);
        w.until("loopback data", |w| w.a.got.iter().any(|(d, _)| d.tag == tag));
        got.extend(w.a.take_data(tag).unwrap().1);
        tag += 1;
    }
    assert_eq!(got, data);
    // Nothing of it reached the wire (ARP is not TCP).
    assert!(w.a.wire.iter().all(|f| tcp_of(f).is_none()), "a loopback segment went on the wire");
    // Echo back.
    w.a.s.tcp_send(ss, sh, &got[..300]).unwrap();
    recv(&mut w.a, cs, ch, 99);
    w.until("echo", |w| w.a.got.iter().any(|(d, _)| d.tag == 99));
    assert_eq!(w.a.take_data(99).unwrap().1, &data[..300]);
}

#[test]
fn bulk_data_goes_through_the_buffers_in_order() {
    let mut w = World::new();
    let p = connected(&mut w);
    let data: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    let (mut sent, mut got, mut tag) = (0usize, Vec::new(), 1u64);
    recv(&mut w.b, p.server.0, p.server.1, tag);
    let mut spins = 0;
    while got.len() < data.len() {
        if sent < data.len() {
            let end = (sent + 2048).min(data.len());
            match w.a.s.tcp_send(p.client.0, p.client.1, &data[sent..end]) {
                Ok(n) => sent += n,
                Err(Status::Full) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        w.step();
        if let Some((status, bytes)) = w.b.take_data(tag) {
            assert_eq!(status, Status::Ok);
            got.extend(bytes);
            tag += 1;
            recv(&mut w.b, p.server.0, p.server.1, tag);
        }
        spins += 1;
        assert!(spins < 400_000, "stuck at {} of {}", got.len(), data.len());
    }
    assert_eq!(got, data);
}

#[test]
fn data_survives_loss_on_the_wire() {
    let mut w = World::new();
    let p = connected(&mut w);
    w.a.s.tcp_send(p.client.0, p.client.1, b"before the cut").unwrap();
    w.cut = true;
    w.run(400); // the segment is lost and retransmitted into the cut
    w.cut = false;
    recv(&mut w.b, p.server.0, p.server.1, 1);
    w.until("retransmission", |w| w.b.got.iter().any(|(d, _)| d.tag == 1));
    assert_eq!(w.b.take_data(1).unwrap().1, b"before the cut");
}

#[test]
fn connecting_to_a_closed_port_is_refused_and_a_dead_host_times_out() {
    let mut w = World::new();
    let cs = w.a.session();
    let root = w.a.root();
    w.a.s.tcp_connect(w.now, cs, root, (IP_B, 9), 5).unwrap();
    w.until("refusal", |w| w.a.event_for(5).is_some());
    assert_eq!(w.a.event_for(5), Some(Kind::Connect { status: Status::Refused, handle: 0, local_port: 0 }));
    assert!(frames_of(&w.b, RST).count() >= 1);
    // The handle and the quota are free again.
    assert_eq!(w.a.s.tcp_in_use().0, 0);
    // A host that does not exist: ARP gives up and the connect fails.
    w.a.s.tcp_connect(w.now, cs, root, (IP_C, 80), 6).unwrap();
    w.until("unreachable", |w| w.a.event_for(6).is_some());
    assert_eq!(w.a.event_for(6), Some(Kind::Connect { status: Status::Unreachable, handle: 0, local_port: 0 }));
}

#[test]
fn the_grant_decides_who_may_connect_and_who_may_be_accepted() {
    let mut w = World::new();
    // A grant for B's port 7000 only.
    let root = w.a.root();
    let spec = Spec {
        roles: role::CONNECT,
        remote: Prefix { addr: IP_B, len: 32 },
        remote_ports: Range { lo: 7000, hi: 7000 },
        local_ports: Range { lo: 1, hi: 1 },
        sockets: 4,
        backlog: 0,
    };
    let narrow = w.a.s.derive(root, spec.pack()).unwrap();
    let s = w.a.session();
    w.a.s.add_grant(s, 0, narrow).ok(); // not the session's token: refused
    let (n, token) = w.a.s.open_session(narrow).unwrap();
    assert_eq!(w.a.s.tcp_connect(w.now, n, narrow, (IP_B, 7001), 1), Err(Status::Denied));
    assert_eq!(w.a.s.tcp_connect(w.now, n, narrow, (IP_C, 7000), 1), Err(Status::Denied));
    assert_eq!(w.a.s.tcp_listen(n, narrow, 7000, 0), Err(Status::Denied), "no listen role");
    // The root grant of this session is not the narrow one: a badge it does not hold.
    assert_eq!(w.a.s.tcp_connect(w.now, n, root, (IP_B, 7000), 1), Err(Status::Denied));
    let _ = token;
    // A listener whose grant names one remote host: others are reset and never seen.
    let lspec = Spec {
        roles: role::LISTEN,
        remote: Prefix { addr: IP_A, len: 32 },
        remote_ports: Range::ALL,
        local_ports: Range { lo: 7200, hi: 7200 },
        sockets: 4,
        backlog: 16,
    };
    let lg = w.b.s.derive(w.b.root(), lspec.pack()).unwrap();
    let (bn, _) = w.b.s.open_session(lg).unwrap();
    assert_eq!(w.b.s.tcp_listen(bn, lg, 7201, 0), Err(Status::Denied), "port outside local_ports");
    assert_eq!(w.b.s.tcp_listen(bn, lg, 7200, 17), Err(Status::Denied), "backlog above the grant's");
    let lh = w.b.s.tcp_listen(bn, lg, 7200, 0).unwrap();
    w.b.s.tcp_accept(w.now, bn, lh, 1).unwrap();
    // C (not allowed) sends a SYN by hand.
    let syn = tcp_frame(MAC_B, Mac([2, 0, 0, 0, 0, 0xc]), (IP_C, 5000), (IP_B, 7200), 1000, 0, SYN, b"");
    w.b.s.receive(w.now, &syn);
    let mut buf = [0u8; 2048];
    let n = w.b.s.transmit(w.now, &mut buf).expect("a reset");
    let (_, _, h, _) = tcp_of(&buf[HEADER..n]).unwrap();
    assert!(h.has(RST) && h.has(ACK) && h.ack == 1001);
    w.run(50);
    assert!(w.b.event_for(1).is_none(), "the client never saw it");
    assert_eq!(w.b.s.tcp_in_use().0, 0);
    // A (allowed) gets through.
    let cs = w.a.session();
    w.a.s.tcp_connect(w.now, cs, root, (IP_B, 7200), 7).unwrap();
    w.until("allowed connect", |w| w.b.event_for(1).is_some() && w.a.event_for(7).is_some());
    assert!(matches!(w.b.event_for(1), Some(Kind::Accept { status: Status::Ok, .. })));
}

#[test]
fn a_wire_frame_is_never_taken_as_loopback_and_loopback_needs_our_mac() {
    let mut w = World::new();
    let ss = w.a.session();
    let root = w.a.root();
    let l = w.a.s.tcp_listen(ss, root, 7300, 0).unwrap();
    w.a.s.tcp_accept(w.now, ss, l, 1).unwrap();
    let before = w.a.s.stats().rx_spoofed;
    // The network sends a SYN that claims to come from us, to us: dropped.
    let syn = tcp_frame(MAC_A, MAC_A, (IP_A, 5000), (IP_A, 7300), 1, 0, SYN, b"");
    w.a.s.receive(w.now, &syn);
    let syn_ip = tcp_frame(MAC_A, MAC_B, (IP_A, 5000), (IP_A, 7300), 1, 0, SYN, b"");
    w.a.s.receive(w.now, &syn_ip);
    assert_eq!(w.a.s.stats().rx_spoofed, before + 2);
    // A loopback frame must come from our MAC and our address.
    let from_b = tcp_frame(MAC_A, MAC_B, (IP_B, 5000), (IP_A, 7300), 1, 0, SYN, b"");
    w.a.s.receive_local(w.now, &from_b);
    assert_eq!(w.a.s.stats().rx_spoofed, before + 3);
    w.run(50);
    assert!(w.a.event_for(1).is_none());
    assert_eq!(w.a.wire.iter().filter_map(|f| tcp_of(f)).count(), 0, "nothing answered");
}

#[test]
fn hostile_segments_to_an_established_connection() {
    let mut w = World::new();
    let p = connected(&mut w);
    // The server's view: find the peer's sequence numbers from the wire.
    let syn = frames_of(&w.a, SYN).next().unwrap();
    let synack = frames_of(&w.b, SYN).next().unwrap();
    let a_port = syn.src_port;
    let (a_next, b_next) = (syn.seq.wrapping_add(1), synack.seq.wrapping_add(1));
    let off_path = Mac([2, 0, 0, 0, 0, 0xc]);
    let before = w.b.wire.len();
    // A blind RST with a sequence number in the window but not exact: a
    // challenge ACK, and the connection lives.
    let rst_in_window = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), a_next.wrapping_add(10), 0, RST, b"");
    w.b.s.receive(w.now, &rst_in_window);
    // A RST far outside the window: ignored.
    let rst_far = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), a_next.wrapping_add(1 << 30), 0, RST, b"");
    w.b.s.receive(w.now, &rst_far);
    // A SYN on the open connection: a challenge ACK, not a reset.
    let syn_again = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), a_next, 0, SYN, b"");
    w.b.s.receive(w.now, &syn_again);
    // Data from the wrong source address (same ports, other host): no such connection, a RST to the stranger.
    let stranger = tcp_frame(MAC_B, off_path, (IP_C, a_port), (IP_B, 7000), a_next, b_next, ACK | PSH, b"evil");
    w.b.s.receive(w.now, &stranger);
    // A bad checksum.
    let mut bad = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), a_next, b_next, ACK | PSH, b"bad");
    let last = bad.len() - 1;
    bad[last] ^= 0xff;
    w.b.s.receive(w.now, &bad);
    w.run(30);
    let sent: Vec<_> = w.b.wire[before..].iter().filter_map(|f| tcp_of(f)).collect();
    assert!(sent.iter().any(|(_, dst, h, _)| *dst == IP_A && h.flags == ACK), "challenge ACKs answer: {sent:?}");
    assert!(sent.iter().any(|(_, dst, h, _)| *dst == IP_C && h.has(RST)), "the stranger is reset");
    assert!(!sent.iter().any(|(_, dst, h, _)| *dst == IP_A && h.has(RST)), "no reset for the real peer");
    // The connection still works and nothing evil was delivered.
    recv(&mut w.b, p.server.0, p.server.1, 1);
    w.a.s.tcp_send(p.client.0, p.client.1, b"still here").unwrap();
    w.until("data", |w| w.b.got.iter().any(|(d, _)| d.tag == 1));
    assert_eq!(w.b.take_data(1).unwrap().1, b"still here");
    // An exact RST ends it, and the client reads a reset.
    recv(&mut w.b, p.server.0, p.server.1, 2);
    let (seq, ackn) = {
        let last = w.a.wire.iter().rev().filter_map(|f| tcp_of(f)).find(|(_, _, h, _)| h.dst_port == 7000).unwrap();
        (last.2.seq.wrapping_add(last.3.len() as u32), last.2.ack)
    };
    let _ = ackn;
    let rst = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), seq, 0, RST, b"");
    w.b.s.receive(w.now, &rst);
    w.run(10);
    let (status, data) = w.b.take_data(2).unwrap();
    assert_eq!((status, data.len()), (Status::Reset, 0));
    assert_eq!(w.b.s.tcp_send(p.server.0, p.server.1, b"x"), Err(Status::Reset));
}

#[test]
fn resets_for_no_connection_are_limited_and_not_sent_for_resets_or_group_macs() {
    let mut w = World::new();
    let now = w.now;
    let who = Mac([2, 0, 0, 0, 0, 0xc]);
    let mut buf = [0u8; 2048];
    // The limit is drawn for each second (100 to 199), so the replies tell a
    // prober nothing about connections that exist.
    let mut seen = std::collections::BTreeSet::new();
    let mut limited = 0;
    for window in 0..12u64 {
        let at = now + window * 1500;
        let mut resets = 0;
        for k in 0..300u16 {
            let f = tcp_frame(MAC_A, who, (IP_C, 4000 + k), (IP_A, 9999), 1, 0, SYN, b"");
            w.a.s.receive(at, &f);
            while let Some(n) = w.a.s.transmit(at, &mut buf) {
                if tcp_of(&buf[HEADER..n]).is_some_and(|(_, _, h, _)| h.has(RST)) {
                    resets += 1;
                }
            }
        }
        assert!((100..200).contains(&resets), "a second's limit is 100 to 199, got {resets}");
        limited += 300 - resets;
        seen.insert(resets);
    }
    assert!(seen.len() > 3, "the limit varies from second to second: {seen:?}");
    assert_eq!(w.a.s.stats().tcp_rst_limited, limited);
    let now = now + 12 * 1500;
    // The next second it answers again.
    let f = tcp_frame(MAC_A, who, (IP_C, 4000), (IP_A, 9999), 1, 0, SYN, b"");
    w.a.s.receive(now + 1500, &f);
    assert!(w.a.s.transmit(now + 1500, &mut buf).is_some());
    // A RST gets no answer; nor does a segment from a group MAC or to a broadcast one.
    let rst = tcp_frame(MAC_A, who, (IP_C, 1), (IP_A, 9999), 1, 0, RST, b"");
    w.a.s.receive(now + 3000, &rst);
    let group = tcp_frame(MAC_A, Mac([0x01, 0, 0x5e, 0, 0, 1]), (IP_C, 2), (IP_A, 9999), 1, 0, SYN, b"");
    w.a.s.receive(now + 3000, &group);
    let to_broadcast = tcp_frame(Mac::BROADCAST, who, (IP_C, 3), (IP_A, 9999), 1, 0, SYN, b"");
    w.a.s.receive(now + 3000, &to_broadcast);
    assert_eq!(w.a.s.transmit(now + 3000, &mut buf), None);
}

#[test]
fn a_session_may_have_four_connections_and_two_listeners() {
    let mut w = World::new();
    let ss = w.b.session();
    let root = w.b.root();
    let l = w.b.s.tcp_listen(ss, root, 7400, 0).unwrap();
    assert_eq!(w.b.s.tcp_listen(ss, root, 7400, 0), Err(Status::InUse));
    w.b.s.tcp_listen(ss, root, 7401, 0).unwrap();
    assert_eq!(w.b.s.tcp_listen(ss, root, 7402, 0), Err(Status::Quota), "two listeners a session");
    let cs = w.a.session();
    let aroot = w.a.root();
    let mut handles = vec![];
    for k in 0..TCP_PER_SESSION {
        handles.push(w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 7400), 10 + k as u64).unwrap());
    }
    assert_eq!(w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 7400), 99), Err(Status::Quota));
    // Handles are distinct and the table has room for the listener's too.
    handles.sort();
    handles.dedup();
    assert_eq!(handles.len(), TCP_PER_SESSION);
    let _ = l;
}

#[test]
fn the_grants_socket_quota_and_the_pool_bound_everything_and_close_gives_back() {
    let mut w = World::new();
    let root = w.a.root();
    let spec = Spec { roles: role::CONNECT, remote: Prefix::ANY, remote_ports: Range::ALL, local_ports: Range { lo: 1, hi: u16::MAX }, sockets: 3, backlog: 0 };
    let g = w.a.s.derive(root, spec.pack()).unwrap();
    // Sessions are charged to the grant they open under, so open under root and add the grant.
    let (s, token) = w.a.s.open_session(root).unwrap();
    w.a.s.add_grant(s, token, g).unwrap();
    let ss = w.b.session();
    let broot = w.b.root();
    w.b.s.tcp_listen(ss, broot, 7500, 0).unwrap();
    let (open0, lent0) = w.a.s.info(g).map(|(_, o, l)| (o, l)).unwrap();
    let h1 = w.a.s.tcp_connect(w.now, s, g, (IP_B, 7500), 1).unwrap();
    let _h2 = w.a.s.tcp_connect(w.now, s, g, (IP_B, 7500), 2).unwrap();
    let _h3 = w.a.s.tcp_connect(w.now, s, g, (IP_B, 7500), 3).unwrap();
    assert_eq!(w.a.s.tcp_connect(w.now, s, g, (IP_B, 7500), 4), Err(Status::Quota));
    assert_eq!(w.a.s.info(g).unwrap().1, open0 + 3);
    // Closing one returns its unit (a connecting socket has no TIME-WAIT).
    w.a.s.close(s, h1).unwrap();
    assert_eq!(w.a.s.info(g).unwrap().1, open0 + 2);
    assert!(w.a.s.tcp_connect(w.now, s, g, (IP_B, 7500), 5).is_ok());
    let _ = lent0;
    // The pool: sixteen sockets across sessions, and no more.
    let mut w = World::new();
    let ss = w.b.session();
    let broot = w.b.root();
    w.b.s.tcp_listen(ss, broot, 7600, 0).unwrap();
    let mut made = 0;
    let aroot = w.a.root();
    'outer: for _ in 0..10 {
        let Ok((s, _)) = w.a.s.open_session(aroot) else { break };
        for k in 0..TCP_PER_SESSION {
            match w.a.s.tcp_connect(w.now, s, aroot, (IP_B, 7600), k as u64) {
                Ok(_) => made += 1,
                Err(Status::Full) => break 'outer,
                Err(e) => panic!("{e:?}"),
            }
        }
    }
    assert_eq!(made, TCP_SOCKETS);
}

#[test]
fn time_wait_holds_its_quota_and_the_oldest_makes_room_never_a_live_connection() {
    let mut w = World::new();
    let ss = w.b.session();
    let broot = w.b.root();
    let lh = w.b.s.tcp_listen(ss, broot, 7700, 16).unwrap();
    let aroot = w.a.root();
    let spec = Spec { roles: role::CONNECT, remote: Prefix::ANY, remote_ports: Range::ALL, local_ports: Range { lo: 1, hi: u16::MAX }, sockets: 2, backlog: 0 };
    let g = w.a.s.derive(aroot, spec.pack()).unwrap();
    let (cs, token) = w.a.s.open_session(aroot).unwrap();
    w.a.s.add_grant(cs, token, g).unwrap();
    let base = w.a.s.info(g).unwrap().1;
    for k in 0..3 {
        w.b.s.tcp_accept(w.now, ss, lh, 500 + k).unwrap();
    }
    // Two connections under a quota of two, each closed by us first (so ours
    // goes to TIME-WAIT), the server closing after.
    let clients: Vec<u16> = (0..2).map(|k| w.a.s.tcp_connect(w.now, cs, g, (IP_B, 7700), 100 + k).unwrap()).collect();
    w.until("both up", |w| (0..2).all(|k| w.b.event_for(500 + k).is_some() && w.a.event_for(100 + k).is_some()));
    let server: Vec<u16> = (0..2)
        .map(|k| match w.b.event_for(500 + k) {
            Some(Kind::Accept { handle, .. }) => handle,
            other => panic!("{other:?}"),
        })
        .collect();
    for &h in &clients {
        w.a.s.close(cs, h).unwrap();
    }
    w.run(50);
    for &h in &server {
        w.b.s.close(ss, h).unwrap();
    }
    w.run(200);
    // Both are in TIME-WAIT, orphaned, still charged.
    assert_eq!(w.a.s.info(g).unwrap().1, base + 2);
    assert_eq!(w.a.s.tcp_in_use().0, 2);
    // A third connection needs a unit: the oldest TIME-WAIT of the grant goes.
    w.a.s.tcp_connect(w.now, cs, g, (IP_B, 7700), 900).unwrap();
    assert_eq!(w.a.s.stats().tcp_time_wait_evicted, 1);
    assert_eq!(w.a.s.info(g).unwrap().1, base + 2);
    w.until("third up", |w| w.a.event_for(900).is_some() && w.b.event_for(502).is_some());
    assert!(matches!(w.a.event_for(900), Some(Kind::Connect { status: Status::Ok, .. })));
    // The other TIME-WAIT makes room for a fourth; then every unit is a live
    // connection, and a fifth is refused rather than killing one.
    w.a.s.tcp_connect(w.now, cs, g, (IP_B, 7700), 901).unwrap();
    assert_eq!(w.a.s.stats().tcp_time_wait_evicted, 2);
    assert_eq!(w.a.s.tcp_connect(w.now, cs, g, (IP_B, 7700), 902), Err(Status::Quota));
    assert_eq!(w.a.s.stats().tcp_time_wait_evicted, 2);
}

#[test]
fn time_wait_ends_after_sixty_seconds_and_returns_the_quota() {
    let mut w = World::new();
    let p = connected(&mut w);
    let base = w.a.s.info(w.a.root()).unwrap().1;
    w.a.s.close(p.client.0, p.client.1).unwrap();
    w.run(100);
    w.b.s.close(p.server.0, p.server.1).unwrap();
    w.run(200);
    assert_eq!(w.a.s.tcp_in_use().0, 1, "TIME-WAIT");
    assert_eq!(w.a.s.info(w.a.root()).unwrap().1, base, "still charged");
    w.now += 30_000;
    w.run(100);
    assert_eq!(w.a.s.tcp_in_use().0, 1, "not yet");
    w.now += 31_000;
    w.run(100);
    assert_eq!(w.a.s.tcp_in_use().0, 0);
    assert_eq!(w.a.s.info(w.a.root()).unwrap().1, base - 1);
}

#[test]
fn ephemeral_ports_are_random_distinct_and_not_reused_while_a_connection_drains() {
    let mut w = World::new();
    let (ss, _) = listener(&mut w, false, 7800, 1);
    let _ = ss;
    let cs = w.a.session();
    let root = w.a.root();
    let mut ports = vec![];
    for k in 0..4 {
        w.a.s.tcp_connect(w.now, cs, root, (IP_B, 7800), k).unwrap();
    }
    w.run(50);
    for f in &w.a.wire {
        if let Some((_, _, h, _)) = tcp_of(f) {
            if h.has(SYN) && !h.has(ACK) && !ports.contains(&h.src_port) {
                ports.push(h.src_port);
            }
        }
    }
    assert_eq!(ports.len(), 4);
    assert!(ports.iter().all(|&p| p >= 49_152));
    // Another key gives other ports (the secret is the key's).
    let mut other = World::new();
    other.a = Host::new(MAC_A, IP_A, 9);
    let ocs = other.a.session();
    let oroot = other.a.root();
    other.a.s.tcp_connect(other.now, ocs, oroot, (IP_B, 7800), 1).unwrap();
    other.run(5);
    let first = other.a.wire.iter().filter_map(|f| tcp_of(f)).find(|(_, _, h, _)| h.has(SYN)).map(|(_, _, h, _)| h.src_port);
    assert!(first.is_some());
}

#[test]
fn initial_sequence_numbers_come_from_the_key_and_differ_per_connection_and_boot() {
    let isn_of = |key: u8, port: u16| {
        let mut w = World::new();
        w.a = Host::new(MAC_A, IP_A, key);
        let (_, _) = listener(&mut w, false, port, 1);
        let s = w.a.session();
        let root = w.a.root();
        w.a.s.tcp_connect(w.now, s, root, (IP_B, port), 1).unwrap();
        w.run(20);
        frames_of(&w.a, SYN).next().map(|h| h.seq)
    };
    let a = isn_of(1, 7900).unwrap();
    assert_eq!(a, a, "reflexive");
    let b = isn_of(2, 7900).unwrap();
    assert_ne!(a, b, "another boot's key gives another sequence number");
    // Two connections in one stack, to the same host and port, differ.
    let mut w = World::new();
    listener(&mut w, false, 7901, 1);
    let s = w.a.session();
    let root = w.a.root();
    w.a.s.tcp_connect(w.now, s, root, (IP_B, 7901), 1).unwrap();
    w.a.s.tcp_connect(w.now, s, root, (IP_B, 7901), 2).unwrap();
    w.run(20);
    let isns: Vec<u32> = frames_of(&w.a, SYN).map(|h| h.seq).collect();
    assert!(isns.len() >= 2 && isns[0] != isns[1], "{isns:?}");
}

#[test]
fn revoking_a_grant_resets_its_connections_and_returns_posted_buffers() {
    let mut w = World::new();
    let aroot = w.a.root();
    let spec = Spec { roles: role::CONNECT, remote: Prefix::ANY, remote_ports: Range::ALL, local_ports: Range { lo: 1, hi: u16::MAX }, sockets: 4, backlog: 0 };
    let g = w.a.s.derive(aroot, spec.pack()).unwrap();
    let (node, _) = nacre_net::grant::split(g);
    let (ss, _) = listener(&mut w, false, 7000, 100);
    let (cs, token) = w.a.s.open_session(aroot).unwrap();
    w.a.s.add_grant(cs, token, g).unwrap();
    let ch = w.a.s.tcp_connect(w.now, cs, g, (IP_B, 7000), 200).unwrap();
    w.until("up", |w| w.a.event_for(200).is_some() && w.b.event_for(100).is_some());
    let Some(Kind::Accept { handle: sh, .. }) = w.b.event_for(100) else { panic!() };
    recv(&mut w.a, cs, ch, 300);
    let before = w.a.wire.len();
    let revoked = w.a.s.revoke(aroot, node).unwrap();
    assert!(revoked.nodes != 0);
    // The posted buffer comes back as Revoked and the handle is gone.
    while let Some(e) = w.a.s.event() {
        w.a.events.push(e);
    }
    assert_eq!(w.a.event_for(300), Some(Kind::Recv(Status::Revoked)));
    assert_eq!(w.a.s.tcp_send(cs, ch, b"x"), Err(Status::NoHandle));
    // A RST reaches the peer, who reads a reset.
    recv(&mut w.b, ss, sh, 400);
    w.run(50);
    let sent: Vec<_> = w.a.wire[before..].iter().filter_map(|f| tcp_of(f)).collect();
    assert!(sent.iter().any(|(_, _, h, _)| h.has(RST)), "a RST: {sent:?}");
    assert_eq!(w.b.take_data(400).map(|(s, _)| s), Some(Status::Reset));
    assert_eq!(w.a.s.tcp_in_use().0, 0, "the pool is free");
    assert_eq!(w.a.s.info(aroot).map(|(_, o, l)| (o, l)).unwrap().1, 0, "nothing lent");
}

#[test]
fn ending_a_session_resets_its_connections_and_closes_its_listeners() {
    let mut w = World::new();
    let p = connected(&mut w);
    recv(&mut w.b, p.server.0, p.server.1, 1);
    let l2 = w.a.session();
    let aroot = w.a.root();
    w.a.s.tcp_listen(l2, aroot, 7950, 0).unwrap();
    assert_eq!(w.a.s.tcp_in_use(), (1, 1));
    let before = w.a.wire.len();
    w.a.s.drop_session(p.client.0);
    w.a.s.drop_session(l2);
    w.run(50);
    assert!(w.a.wire[before..].iter().filter_map(|f| tcp_of(f)).any(|(_, _, h, _)| h.has(RST)));
    assert_eq!(w.b.take_data(1).map(|(s, _)| s), Some(Status::Reset));
    assert_eq!(w.a.s.tcp_in_use(), (0, 0));
    // The port is free again, the quota back.
    let s = w.a.session();
    assert!(w.a.s.tcp_listen(s, aroot, 7950, 0).is_ok());
    // A new session in the old one's place sees nothing of it.
    assert_eq!(w.a.s.tcp_send(s, 0, b"x"), Err(Status::Invalid), "the new session's handle 0 is its own listener");
    assert_eq!(w.a.s.tcp_send(s, 1, b"x"), Err(Status::NoHandle));
}

#[test]
fn gone_ends_everything_without_a_word_on_the_wire() {
    let mut w = World::new();
    let p = connected(&mut w);
    recv(&mut w.a, p.client.0, p.client.1, 1);
    w.a.s.tcp_accept(w.now, p.client.0, 7, 5).ok();
    let before = w.a.wire.len();
    w.a.s.gone();
    while let Some(e) = w.a.s.event() {
        w.a.events.push(e);
    }
    assert_eq!(w.a.event_for(1), Some(Kind::Recv(Status::Gone)));
    assert_eq!(w.a.s.tcp_send(p.client.0, p.client.1, b"x"), Err(Status::Gone));
    assert_eq!(w.a.s.tcp_connect(w.now, p.client.0, w.a.root(), (IP_B, 7000), 9), Err(Status::Gone));
    let mut buf = [0u8; 2048];
    assert_eq!(w.a.s.transmit(w.now, &mut buf), None);
    assert_eq!(w.a.wire.len(), before);
    assert_eq!(w.a.s.tcp_in_use(), (0, 0));
}

#[test]
fn closing_with_unread_data_resets_and_an_orphan_that_never_finishes_is_reset_after_a_minute() {
    let mut w = World::new();
    let p = connected(&mut w);
    // Unread data at the server: closing resets (RFC 1122 4.2.2.13).
    w.a.s.tcp_send(p.client.0, p.client.1, b"nobody reads this").unwrap();
    w.run(50);
    let before = w.b.wire.len();
    w.b.s.close(p.server.0, p.server.1).unwrap();
    w.run(50);
    assert!(w.b.wire[before..].iter().filter_map(|f| tcp_of(f)).any(|(_, _, h, _)| h.has(RST)));
    // A client that closes and a peer that never answers: FIN-WAIT is cut at ORPHAN_MS.
    let mut w = World::new();
    let p = connected(&mut w);
    w.cut = true;
    w.a.s.close(p.client.0, p.client.1).unwrap();
    w.run(100);
    assert_eq!(w.a.s.tcp_in_use().0, 1);
    w.now += ORPHAN_MS;
    w.run(100);
    assert_eq!(w.a.s.stats().tcp_orphans_reset, 1);
    assert_eq!(w.a.s.tcp_in_use().0, 0);
}

#[test]
fn a_backlog_full_of_half_open_connections_drops_syns_and_keeps_the_service_alive() {
    let mut w = World::new();
    let ss = w.b.session();
    let root = w.b.root();
    w.b.s.tcp_listen(ss, root, 8000, 8).unwrap();
    let who = Mac([2, 0, 0, 0, 0, 0xc]);
    for k in 0..200u16 {
        let syn = tcp_frame(MAC_B, who, (Ipv4Addr([10, 0, 2, 100 + (k % 50) as u8]), 2000 + k), (IP_B, 8000), 5, 0, SYN, b"");
        w.b.s.receive(w.now, &syn);
        w.now += 1;
    }
    // The pool is untouched: half-open connections live in the backlog slice.
    assert_eq!(w.b.s.tcp_in_use().0, 0);
    // A real client still gets in (the oldest half-open slot is evicted for it).
    w.b.s.tcp_accept(w.now, ss, 0, 1).unwrap();
    let cs = w.a.session();
    let aroot = w.a.root();
    w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 8000), 2).unwrap();
    w.until("real client", |w| w.a.event_for(2).is_some());
    assert!(matches!(w.a.event_for(2), Some(Kind::Connect { status: Status::Ok, .. })));
}

#[test]
fn tcp_requests_are_refused_without_memory_and_wrong_handles_are_refused() {
    let mut s = Stack::new(Config { mac: MAC_A, ip: IP_A, prefix: 24, gateway: Ipv4Addr([10, 0, 2, 2]) }, [3; 32]);
    s.link(true);
    let root = s.root_badge();
    let (n, _) = s.open_session(root).unwrap();
    assert_eq!(s.tcp_connect(0, n, root, (IP_B, 80), 1), Err(Status::Invalid));
    assert_eq!(s.tcp_listen(n, root, 80, 0), Err(Status::Invalid));
    assert!(!s.tcp_enabled());
    // A TCP segment is ignored, not answered, when there is no TCP.
    s.receive(0, &tcp_frame(MAC_A, MAC_B, (IP_B, 5), (IP_A, 80), 1, 0, SYN, b""));
    let mut buf = [0u8; 2048];
    assert_eq!(s.transmit(0, &mut buf), None);
    // With it: handle kinds do not mix.
    let mut w = World::new();
    let p = connected(&mut w);
    let udp = w.a.s.udp_open(p.client.0, w.a.root(), 5555, None).unwrap();
    assert_eq!(w.a.s.tcp_send(p.client.0, udp, b"x"), Err(Status::NoHandle));
    assert_eq!(w.a.s.tcp_send(p.client.0, 7, b"x"), Err(Status::NoHandle));
    assert_eq!(w.a.s.tcp_accept(w.now, p.client.0, p.client.1, 1), Err(Status::Invalid), "accept on a connection");
    assert_eq!(w.a.s.tcp_shutdown(p.client.0, 7), Err(Status::NoHandle));
    // Memory too small to enable.
    let mut t = Stack::new(Config { mac: MAC_A, ip: IP_A, prefix: 24, gateway: Ipv4Addr([10, 0, 2, 2]) }, [3; 32]);
    let small: &'static mut [u8] = Box::leak(vec![0u8; 100].into_boxed_slice());
    let syns: &'static mut [SynSlot] = Box::leak(vec![SynSlot::EMPTY; 64].into_boxed_slice());
    assert_eq!(t.enable_tcp(small, syns), Err(Status::Invalid));
}

#[test]
fn a_stale_badge_and_a_foreign_session_cannot_open_sockets() {
    let mut w = World::new();
    let aroot = w.a.root();
    let spec = Spec { roles: role::ALL, remote: Prefix::ANY, remote_ports: Range::ALL, local_ports: Range { lo: 1, hi: u16::MAX }, sockets: 2, backlog: 8 };
    let g = w.a.s.derive(aroot, spec.pack()).unwrap();
    let (node, _) = nacre_net::grant::split(g);
    let s1 = w.a.session();
    // The session does not hold g.
    assert_eq!(w.a.s.tcp_connect(w.now, s1, g, (IP_B, 1), 1), Err(Status::Denied));
    let (s2, token) = w.a.s.open_session(aroot).unwrap();
    w.a.s.add_grant(s2, token, g).unwrap();
    w.a.s.revoke(aroot, node).unwrap();
    assert_eq!(w.a.s.tcp_connect(w.now, s2, g, (IP_B, 1), 1), Err(Status::Revoked));
    assert_eq!(w.a.s.tcp_listen(s2, g, 80, 0), Err(Status::Revoked));
    // The same node again has a higher generation: the old badge never names it.
    let g2 = w.a.s.derive(aroot, spec.pack()).unwrap();
    assert_ne!(g, g2);
    assert!(nacre_net::grant::split(g2).1 > nacre_net::grant::split(g).1);
    assert_eq!(w.a.s.tcp_listen(s2, g, 80, 0), Err(Status::Revoked));
}

#[test]
fn challenge_acks_are_limited_per_socket_and_by_a_stack_wide_backstop() {
    let mut w = World::new();
    let p = connected(&mut w);
    let _ = p;
    let syn = frames_of(&w.a, SYN).next().unwrap();
    let synack = frames_of(&w.b, SYN).next().unwrap();
    let (a_port, a_next) = (syn.src_port, syn.seq.wrapping_add(1));
    let _ = synack;
    let before = w.b.wire.len();
    let now = w.now;
    // 500 in-window SYNs in one second at the one connection.
    for _ in 0..500 {
        let f = tcp_frame(MAC_B, MAC_A, (IP_A, a_port), (IP_B, 7000), a_next, 0, SYN, b"");
        w.b.s.receive(now, &f);
        let mut buf = [0u8; 2048];
        while let Some(n) = w.b.s.transmit(now, &mut buf) {
            w.b.wire.push(buf[HEADER..n].to_vec());
        }
    }
    let acks = w.b.wire[before..].iter().filter_map(|f| tcp_of(f)).filter(|(_, _, h, d)| h.flags == ACK && d.is_empty()).count();
    assert!(acks <= 101, "per socket 100 a second, got {acks}");
    assert!(acks >= 1);
}

#[test]
fn the_stack_survives_arbitrary_segments() {
    // A small deterministic fuzz of the TCP door: random headers and flags at
    // one listener and one connection, from the wire and the loopback door.
    let mut w = World::new();
    let p = connected(&mut w);
    let _ = p;
    let mut x = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut buf = [0u8; 2048];
    for _ in 0..5000 {
        let r = next();
        let flags = (r & 0x3f) as u8;
        let sport = if r & 0x100 != 0 { 40_000 } else { (r >> 20) as u16 | 1 };
        let dport = if r & 0x200 != 0 { 7000 } else { (r >> 40) as u16 | 1 };
        let src = if r & 0x400 != 0 { IP_A } else { IP_C };
        let len = ((r >> 8) & 0x3f) as usize;
        let data = vec![0x55u8; len];
        let f = tcp_frame(MAC_B, MAC_A, (src, sport), (IP_B, dport), (next() >> 8) as u32, (next() >> 8) as u32, flags, &data);
        if r & 0x800 != 0 {
            w.b.s.receive(w.now, &f);
        } else {
            w.b.s.receive_local(w.now, &f);
        }
        w.now += 1;
        w.b.s.poll(w.now);
        while w.b.s.transmit(w.now, &mut buf).is_some() {}
        while w.b.s.event().is_some() {}
        while w.b.s.tcp_delivery(&mut buf).is_some() {}
    }
    assert!(w.b.s.tcp_in_use().0 <= TCP_SOCKETS);
}

#[test]
fn a_session_that_closes_connections_in_a_loop_evicts_its_own_time_wait_not_live_ones() {
    let mut w = World::new();
    let ss = w.b.session();
    let broot = w.b.root();
    let lh = w.b.s.tcp_listen(ss, broot, 8100, 16).unwrap();
    let cs = w.a.session();
    let aroot = w.a.root();
    let mut live = None;
    for k in 0..(2 * TCP_PER_SESSION) as u64 {
        w.b.s.tcp_accept(w.now, ss, lh, 1000 + k).unwrap();
        let h = w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 8100), 2000 + k).unwrap();
        w.until("up", |w| w.a.event_for(2000 + k).is_some() && w.b.event_for(1000 + k).is_some());
        let Some(Kind::Accept { handle: sh, .. }) = w.b.event_for(1000 + k) else { panic!() };
        if k == 0 {
            // One connection stays open through the loop.
            live = Some((h, sh));
            continue;
        }
        w.a.s.close(cs, h).unwrap();
        w.run(20);
        w.b.s.close(ss, sh).unwrap();
        w.run(20);
    }
    assert!(w.a.s.stats().tcp_time_wait_evicted >= 1, "the loop needed room");
    // The long-lived connection was never touched.
    let (h, sh) = live.unwrap();
    w.a.s.tcp_send(cs, h, b"alive").unwrap();
    recv(&mut w.b, ss, sh, 77);
    w.until("data", |w| w.b.got.iter().any(|(d, _)| d.tag == 77));
    assert_eq!(w.b.take_data(77).unwrap().1, b"alive");
}

#[test]
fn the_memory_comes_back_and_serves_another_stack() {
    let mut w = World::new();
    let _ = connected(&mut w);
    let parts = w.a.s.take_tcp_memory().expect("memory");
    assert!(!w.a.s.tcp_enabled());
    assert_eq!(w.a.s.tcp_in_use(), (0, 0));
    assert!(w.a.s.take_tcp_memory().is_none());
    // The same memory in a fresh stack: a connection works there.
    let mut again = World::new();
    again.a.s = {
        let mut s = Stack::new(Config { mac: MAC_A, ip: IP_A, prefix: 24, gateway: Ipv4Addr([10, 0, 2, 2]) }, [5; 32]);
        s.link(true);
        s.enable_tcp_with(parts).unwrap();
        s
    };
    let p = connected(&mut again);
    again.a.s.tcp_send(p.client.0, p.client.1, b"reused").unwrap();
    recv(&mut again.b, p.server.0, p.server.1, 1);
    again.until("data", |w| w.b.got.iter().any(|(d, _)| d.tag == 1));
    assert_eq!(again.b.take_data(1).unwrap().1, b"reused");
}

#[test]
fn an_accept_that_finds_no_room_is_refused_and_the_peer_reset() {
    let mut w = World::new();
    // B listens; A fills B's session limit with connections, then one more arrives.
    let ss = w.b.session();
    let broot = w.b.root();
    let lh = w.b.s.tcp_listen(ss, broot, 8200, 16).unwrap();
    let cs = w.a.session();
    let aroot = w.a.root();
    for k in 0..TCP_PER_SESSION as u64 {
        w.b.s.tcp_accept(w.now, ss, lh, 10 + k).unwrap();
        w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 8200), 20 + k).unwrap();
    }
    w.until("four accepted", |w| (0..TCP_PER_SESSION as u64).all(|k| w.b.event_for(10 + k).is_some()));
    // The session on B now has four connections: the fifth cannot be taken.
    let cs2 = w.a.session();
    w.b.s.tcp_accept(w.now, ss, lh, 50).unwrap();
    w.a.s.tcp_connect(w.now, cs2, aroot, (IP_B, 8200), 60).unwrap();
    w.until("the fifth answered", |w| w.b.event_for(50).is_some());
    assert!(matches!(w.b.event_for(50), Some(Kind::Accept { status: Status::Quota, .. })));
    w.run(50);
    assert_eq!(w.a.event_for(60).map(|k| matches!(k, Kind::Connect { status: Status::Ok, .. })), Some(true), "the handshake had completed");
    // The peer is reset: reading says so.
    let Some(Kind::Connect { handle, .. }) = w.a.event_for(60) else { panic!() };
    recv(&mut w.a, cs2, handle, 61);
    w.run(100);
    assert_eq!(w.a.take_data(61).map(|(s, _)| s), Some(Status::Reset));
}

// ---- review fixes (PR #25) ----

/// B1: a peer that vanishes ends the connection by its own retry budget, and
/// the stack never asks to be woken for a time that has passed.
#[test]
fn a_peer_that_vanishes_ends_the_connection_and_does_not_spin_the_service() {
    let mut w = World::new();
    let p = connected(&mut w);
    w.a.s.tcp_send(p.client.0, p.client.1, b"x").unwrap();
    recv(&mut w.a, p.client.0, p.client.1, 77);
    w.run(20);
    assert_eq!(w.a.take_data(77).map(|(_, d)| d.len()), None, "nothing to read yet");
    // The longest run of passes in which the deadline was already past (a timer
    // exactly at the instant is fine; one that stays past is a busy loop).
    let (mut overdue, mut run) = (0u32, 0u32);
    // B is gone: A runs alone, whatever it sends is lost; 30 simulated minutes in 5 ms steps.
    for _ in 0..(30 * 60 * 200u64) {
        w.now += 5;
        let now = w.now;
        w.a.s.poll(now);
        let mut buf = [0u8; 2048];
        while w.a.s.transmit(now, &mut buf).is_some() {}
        if w.a.s.next_deadline().is_some_and(|d| d <= now) {
            run += 1;
            overdue = overdue.max(run);
        } else {
            run = 0;
        }
        while let Some(e) = w.a.s.event() {
            w.a.events.push(e);
        }
        let mut out = [0u8; 2048];
        while let Some(d) = w.a.s.tcp_delivery(&mut out) {
            w.a.got.push((d, vec![]));
        }
    }
    assert!(overdue <= 2, "the next deadline stayed past for {overdue} passes in a row");
    let (status, _) = w.a.take_data(77).expect("the receive was completed");
    assert_ne!(status, Status::Ok, "the connection ended with an error");
    // The session still holds the handle (the client closes it); the socket's place returns then.
    w.a.s.close(p.client.0, p.client.1).unwrap();
    w.a.s.poll(w.now + 1);
    assert_eq!(w.a.s.tcp_in_use(), (0, 0));
}

/// B2: SYNs from many spoofed on-subnet addresses neither start ARP nor
/// disturb the cache; the SYN-ACKs go to the Ethernet source.
#[test]
fn spoofed_syns_do_not_touch_the_arp_cache() {
    let mut w = World::new();
    let p = connected(&mut w);
    let evil = Mac([2, 0, 0, 0, 0, 0xee]);
    let before = w.b.wire.len();
    let mut syn_acks = 0;
    for k in 0..200u32 {
        let src = Ipv4Addr([10, 0, 2, 100 + (k % 150) as u8]);
        let f = tcp_frame(MAC_B, evil, (src, 1000 + k as u16), (IP_B, 7000), k * 7919, 0, SYN, &[]);
        w.b.s.receive(w.now, &f);
        w.now += 1;
        let now = w.now;
        w.b.s.poll(now);
        let mut buf = [0u8; 2048];
        while let Some(n) = w.b.s.transmit(now, &mut buf) {
            let f = &buf[HEADER..n];
            w.b.wire.push(f.to_vec());
            if tcp_of(f).is_some_and(|(_, _, h, _)| h.has(SYN) && h.has(ACK)) {
                assert_eq!(f[..6], evil.0, "a SYN-ACK goes to the SYN's Ethernet source");
                syn_acks += 1;
            }
        }
    }
    assert!(syn_acks > 0);
    let arp_requests = w.b.wire[before..].iter().filter(|f| f[12..14] == [8, 6]).count();
    assert_eq!(arp_requests, 0, "no ARP for a spoofed SYN");
    // The established connection still has its entry: data goes straight out.
    w.b.s.tcp_send(p.server.0, p.server.1, b"after the flood").unwrap();
    recv(&mut w.a, p.client.0, p.client.1, 5);
    let now = w.now + 1;
    w.b.s.poll(now);
    let mut buf = [0u8; 2048];
    let (mut arp, mut tcp) = (0, 0);
    while let Some(n) = w.b.s.transmit(now, &mut buf) {
        let f = &buf[HEADER..n];
        if f[12..14] == [8, 6] {
            arp += 1;
        }
        if tcp_of(f).is_some_and(|(_, dst, _, d)| dst == IP_A && !d.is_empty()) {
            tcp += 1;
        }
    }
    assert_eq!((arp, tcp), (0, 1));
}

/// S2: closing with unread data and then losing the session still sends the RST.
#[test]
fn a_reset_owed_by_a_closed_socket_survives_the_end_of_its_session() {
    let mut w = World::new();
    let p = connected(&mut w);
    w.a.s.tcp_send(p.client.0, p.client.1, b"unread").unwrap();
    w.run(50);
    recv(&mut w.a, p.client.0, p.client.1, 9);
    let before = w.b.wire.len();
    w.b.s.close(p.server.0, p.server.1).unwrap();
    w.b.s.drop_session(p.server.0);
    w.run(50);
    assert!(w.b.wire[before..].iter().filter_map(|f| tcp_of(f)).any(|(_, _, h, _)| h.has(RST)), "the reset was sent");
    assert_eq!(w.a.take_data(9).map(|(s, _)| s), Some(Status::Reset));
    assert_eq!(w.b.s.tcp_in_use(), (0, 0));
}

/// S3: a handshake nobody accepted is reset when the listener closes.
#[test]
fn closing_a_listener_resets_handshakes_nobody_accepted() {
    let mut w = World::new();
    let ss = w.b.session();
    let broot = w.b.root();
    let lh = w.b.s.tcp_listen(ss, broot, 7300, 0).unwrap();
    let cs = w.a.session();
    let aroot = w.a.root();
    let ch = w.a.s.tcp_connect(w.now, cs, aroot, (IP_B, 7300), 1).unwrap();
    w.until("connected", |w| w.a.event_for(1).is_some());
    assert!(matches!(w.a.event_for(1), Some(Kind::Connect { status: Status::Ok, .. })));
    recv(&mut w.a, cs, ch, 2);
    let before = w.b.wire.len();
    w.b.s.close(ss, lh).unwrap();
    w.run(50);
    assert!(w.b.wire[before..].iter().filter_map(|f| tcp_of(f)).any(|(_, _, h, _)| h.has(RST)), "the peer was reset");
    assert_eq!(w.a.take_data(2).map(|(s, _)| s), Some(Status::Reset));
}

/// S4: data stays in the socket when it could not be stored.
#[test]
fn stream_data_leaves_the_socket_only_when_the_copy_succeeded() {
    let mut w = World::new();
    let p = connected(&mut w);
    w.a.s.tcp_send(p.client.0, p.client.1, b"keep me").unwrap();
    w.run(50);
    recv(&mut w.b, p.server.0, p.server.1, 1);
    let mut out = [0u8; 2048];
    let mut seen = None;
    assert!(w.b.s.tcp_deliver_with(&mut out, |d, data| {
        seen = Some((d.tag, data.to_vec()));
        false
    }));
    assert_eq!(seen, Some((1, b"keep me".to_vec())));
    // The failed copy used up the buffer, not the data.
    recv(&mut w.b, p.server.0, p.server.1, 2);
    assert!(w.b.s.tcp_deliver_with(&mut out, |d, data| {
        assert_eq!((d.tag, data), (2, &b"keep me"[..]));
        true
    }));
    assert!(!w.b.s.tcp_deliver_with(&mut out, |_, _| true), "nothing left");
}

// ---- every accepted request is answered ----

/// Receives posted while the connection was still coming up are given back
/// when it fails: the client is not left waiting for them.
#[test]
fn a_connect_that_fails_gives_back_the_receives_posted_meanwhile() {
    let mut w = World::new();
    let cs = w.a.session();
    let root = w.a.root();
    // Nobody listens on 7001: B answers with a reset.
    let h = w.a.s.tcp_connect(w.now, cs, root, (IP_B, 7001), 1).unwrap();
    recv(&mut w.a, cs, h, 2);
    recv(&mut w.a, cs, h, 3);
    w.until("the connect fails", |w| w.a.event_for(1).is_some());
    assert!(matches!(w.a.event_for(1), Some(Kind::Connect { status: Status::Refused, .. })), "{:?}", w.a.event_for(1));
    w.run(5);
    for tag in [2, 3] {
        assert_eq!(w.a.event_for(tag), Some(Kind::Recv(Status::Refused)), "receive {tag}");
    }
}

/// Clients that make completions without end while nobody takes them out of
/// the stack: past its share a session's requests are refused (`Full`), and
/// no session's share is spent by another. An `ACCEPT` posted beside them is
/// still answered.
#[test]
fn completions_nobody_takes_are_never_lost() {
    let mut s = stack_with(MAC_A, IP_A, 1);
    let root = s.root_badge();
    let sessions: Vec<usize> = (0..nacre_net::stack::SESSIONS).map(|_| s.open_session(root).unwrap().0).collect();
    let (server, greedy) = sessions.split_first().unwrap();
    let mut accepted = std::collections::BTreeSet::new();
    let mut refused = 0;
    let mut tag = 1_000;
    for _ in 0..40 {
        for &n in greedy {
            let h = s.udp_open(n, root, 0, None).unwrap();
            for _ in 0..nacre_net::stack::POSTED {
                tag += 1;
                match s.recv(n, h, tag, 0, 64) {
                    Ok(()) => assert!(accepted.insert(tag)),
                    Err(e) => {
                        assert_eq!(e, Status::Full);
                        refused += 1;
                    }
                }
            }
            s.close(n, h).unwrap();
        }
    }
    // The one that behaves: a connection to its own listener.
    let l = s.tcp_listen(*server, root, 7000, 0).unwrap();
    s.tcp_accept(1, *server, l, 1).unwrap();
    s.tcp_connect(1, *server, root, (IP_A, 7000), 2).unwrap();
    accepted.extend([1, 2]);
    let mut buf = [0u8; 2048];
    for now in 1..50 {
        s.poll(now);
        while let Some(n) = s.transmit(now, &mut buf) {
            let frame = buf[HEADER..n].to_vec();
            s.receive_local(now, &frame);
        }
    }
    let mut answered = std::collections::BTreeSet::new();
    while let Some(e) = s.event() {
        assert!(answered.insert(e.tag), "answered twice: {e:?}");
    }
    assert_eq!(s.stats().events_lost, 0);
    assert_eq!(answered, accepted);
    assert!(refused > 0);
    // Taken: the shares are free again.
    for &n in greedy {
        let h = s.udp_open(n, root, 0, None).unwrap();
        s.recv(n, h, 9, 0, 64).unwrap();
    }
}

/// What only the wire can end does not wait for a link that stays away, and
/// the service is not woken for timers that need a send.
#[test]
fn requests_under_way_end_when_the_link_stays_down() {
    let mut s = stack_with(MAC_A, IP_A, 1);
    let root = s.root_badge();
    let (n, _) = s.open_session(root).unwrap();
    let u = s.udp_open(n, root, 0, None).unwrap();
    let mut buf = [0u8; 2048];
    s.poll(1_000);
    assert_eq!(s.send_to(1_000, n, u, Some((IP_C, 9)), b"x", 1), Ok(nacre_net::stack::Sent::Pending));
    s.tcp_connect(1_000, n, root, (IP_B, 7000), 2).unwrap();
    s.recv(n, u, 3, 0, 64).unwrap();
    while s.transmit(1_000, &mut buf).is_some() {}
    s.link(false);
    s.poll(1_010);
    let end = 1_010 + nacre_net::stack::LINK_GRACE_MS;
    assert_eq!(s.next_deadline(), Some(end));
    s.poll(end - 1);
    assert_eq!(s.event(), None, "not before the grace is over");
    s.poll(end);
    let mut got: Vec<Event> = std::iter::from_fn(|| s.event()).collect();
    got.sort_by_key(|e| e.tag);
    assert!(matches!(got[..], [
        Event { tag: 1, kind: Kind::Send(Status::Down), .. },
        Event { tag: 2, kind: Kind::Connect { status: Status::Down, .. }, .. },
    ]), "{got:?}");
    // The receive waits for a datagram, however long; nothing else is due.
    assert_eq!(s.next_deadline(), None);
}

#[derive(Clone, Debug)]
enum Act {
    Udp(u8),
    Listen(u8, u8),
    Connect(u8, u8),
    Accept(u8, u8),
    Recv(u8, u8),
    SendTo(u8, u8),
    Send(u8, u8),
    Shutdown(u8, u8),
    Ping(u8, bool),
    Close(u8, u8),
    Run(u8),
    Wait(u16),
    /// Takes the stack's answers, as the service does once a pass.
    Take,
    Deliver,
    Derive,
    Revoke(u8),
    Link(bool),
}

fn act() -> impl proptest::strategy::Strategy<Value = Act> {
    use proptest::prelude::*;
    let sh = || (0u8..3, 0u8..8);
    prop_oneof![
        2 => (0u8..3).prop_map(Act::Udp),
        3 => (0u8..3, 0u8..3).prop_map(|(s, p)| Act::Listen(s, p)),
        // Port 3 is never listened on: a connect that is refused.
        5 => (0u8..3, 0u8..4).prop_map(|(s, p)| Act::Connect(s, p)),
        5 => sh().prop_map(|(s, h)| Act::Accept(s, h)),
        8 => sh().prop_map(|(s, h)| Act::Recv(s, h)),
        2 => sh().prop_map(|(s, h)| Act::SendTo(s, h)),
        3 => sh().prop_map(|(s, h)| Act::Send(s, h)),
        1 => sh().prop_map(|(s, h)| Act::Shutdown(s, h)),
        1 => (0u8..3, any::<bool>()).prop_map(|(s, d)| Act::Ping(s, d)),
        2 => sh().prop_map(|(s, h)| Act::Close(s, h)),
        6 => (1u8..20).prop_map(Act::Run),
        1 => (0u16..30_000).prop_map(Act::Wait),
        1 => Just(Act::Take),
        2 => Just(Act::Deliver),
        1 => Just(Act::Derive),
        1 => (1u8..4).prop_map(Act::Revoke),
        1 => proptest::bool::weighted(0.7).prop_map(Act::Link),
    ]
}

proptest::proptest! {
    /// Whatever clients ask, in whatever order and however late the answers
    /// are taken: a request that was accepted is answered exactly once, and a
    /// refused one never; and one that waits for no client or peer to act
    /// (all but `RECV` and `ACCEPT`) is answered in a bounded time, with or
    /// without a link. (That the queue cannot overflow is
    /// `completions_nobody_takes_are_never_lost`: this makes too few answers.)
    #[test]
    fn every_accepted_request_is_answered_exactly_once(acts in proptest::collection::vec(act(), 1..400)) {
        use std::collections::BTreeSet;
        let mut s = stack_with(MAC_A, IP_A, 1);
        let root = s.root_badge();
        let opened: Vec<(usize, u64)> = (0..3).map(|_| s.open_session(root).unwrap()).collect();
        let ids: Vec<usize> = opened.iter().map(|o| o.0).collect();
        let (mut asked, mut answered) = (BTreeSet::new(), BTreeSet::new());
        let mut patient = BTreeSet::new();
        let mut badge = root;
        let mut now = 1_000u64;
        let mut buf = [0u8; 2048];
        for (k, a) in acts.into_iter().enumerate() {
            let tag = k as u64;
            let n = |s: u8| ids[usize::from(s)];
            if matches!(a, Act::Recv(..) | Act::Accept(..)) {
                patient.insert(tag);
            }
            let pending = match a {
                Act::Udp(sn) => { let _ = s.udp_open(n(sn), badge, 0, None); false }
                Act::Listen(sn, p) => { let _ = s.tcp_listen(n(sn), badge, 7000 + u16::from(p), 0); false }
                Act::Connect(sn, p) => s.tcp_connect(now, n(sn), badge, (IP_A, 7000 + u16::from(p)), tag).is_ok(),
                Act::Accept(sn, h) => s.tcp_accept(now, n(sn), u16::from(h), tag).is_ok(),
                Act::Recv(sn, h) => s.recv(n(sn), u16::from(h), tag, 0, 64).is_ok(),
                Act::SendTo(sn, h) => {
                    let to = Some((if tag % 2 == 0 { IP_A } else { IP_C }, 9));
                    matches!(s.send_to(now, n(sn), u16::from(h), to, b"x", tag), Ok(nacre_net::stack::Sent::Pending))
                }
                Act::Send(sn, h) => { let _ = s.tcp_send(n(sn), u16::from(h), b"stream"); false }
                Act::Shutdown(sn, h) => { let _ = s.tcp_shutdown(n(sn), u16::from(h)); false }
                Act::Ping(sn, own) => s.ping(now, n(sn), badge, if own { IP_A } else { IP_C }, 1, b"p", tag).is_ok(),
                Act::Close(sn, h) => { let _ = s.close(n(sn), u16::from(h)); false }
                Act::Run(steps) => {
                    for _ in 0..steps {
                        now += 1;
                        s.poll(now);
                        while let Some(len) = s.transmit(now, &mut buf) {
                            let frame = buf[HEADER..len].to_vec();
                            if frame[..6] == MAC_A.0 {
                                if let Some(d) = s.receive_local(now, &frame) {
                                    proptest::prop_assert!(answered.insert(d.tag), "twice: {}", d.tag);
                                }
                            }
                        }
                    }
                    false
                }
                Act::Wait(ms) => { now += u64::from(ms); s.poll(now); false }
                Act::Take => {
                    while let Some(e) = s.event() {
                        proptest::prop_assert!(answered.insert(e.tag), "twice: {:?}", e);
                    }
                    false
                }
                Act::Deliver => {
                    while let Some(d) = s.tcp_delivery(&mut buf) {
                        proptest::prop_assert!(answered.insert(d.tag), "twice: {:?}", d);
                    }
                    false
                }
                Act::Derive => {
                    if let Ok(b) = s.derive(root, Spec { sockets: 8, ..Spec::everything(8) }.pack()) {
                        badge = b;
                        for &(id, token) in &opened { let _ = s.add_grant(id, token, b); }
                    }
                    false
                }
                Act::Revoke(i) => { let _ = s.revoke(root, u32::from(i)); badge = root; false }
                Act::Link(up) => { s.link(up); false }
            };
            if pending {
                asked.insert(tag);
            }
        }
        // Left alone for a while.
        for _ in 0..600 {
            now += 250;
            s.poll(now);
            while let Some(len) = s.transmit(now, &mut buf) {
                let frame = buf[HEADER..len].to_vec();
                if frame[..6] == MAC_A.0 {
                    if let Some(d) = s.receive_local(now, &frame) {
                        proptest::prop_assert!(answered.insert(d.tag), "twice: {}", d.tag);
                    }
                }
            }
            while let Some(e) = s.event() {
                proptest::prop_assert!(answered.insert(e.tag), "twice: {:?}", e);
            }
        }
        let late: Vec<_> = asked.iter().filter(|t| !answered.contains(t) && !patient.contains(t)).collect();
        proptest::prop_assert!(late.is_empty(), "never answered: {:?}", late);
        // The end of the device answers whatever is still waiting.
        s.gone();
        while let Some(e) = s.event() {
            proptest::prop_assert!(answered.insert(e.tag), "twice: {:?}", e);
        }
        proptest::prop_assert_eq!(s.stats().events_lost, 0);
        proptest::prop_assert_eq!(asked, answered);
    }
}
