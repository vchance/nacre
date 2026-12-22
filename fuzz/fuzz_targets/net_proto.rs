//! Feeds the network service's client protocol and its stack arbitrary
//! requests and frames (docs/design-network.md 6, 8.2): nothing may panic,
//! `decode` accepts only what its docs say, a refused request leaves the
//! stack as it was (no socket, no grant, no quota gained or lost), and every
//! frame the stack emits has a valid TX header and fits a driver buffer.
//! Beyond that, as properties:
//!
//! * every UDP datagram or echo request the stack sends for a client is
//!   permitted by some live grant (`permits`, the one function that decides);
//! * a frame from the wire that poses as us (our MAC or a group MAC as its
//!   source, our address as its IP source) is dropped, never delivered;
//! * every DNS query is permitted by a live grant that has `resolve`, and
//!   the DHCP client sends only from port 68 to 67 (a first byte with the
//!   low bit set starts the stack on DHCP, and the target answers its
//!   DISCOVER and REQUEST and its DNS queries with well-formed replies when
//!   a record's bit says so, so leases, resolves and expiries are reached);
//! * a datagram is delivered only to a socket of the session that owns the
//!   destination port, into a buffer that session posted, and no larger than
//!   it (a frame for F writes only into F's session, design 6.5).
//!
//! The input is a script of records: a verb, four 8-byte fields, a count `n`
//! and `4 n` bytes of frame body. Frames are built from the fields (valid
//! checksums, so the receive path is reached) and then, for some, the body
//! overwrites bytes of them.
//!
//! Run with `cargo +nightly fuzz run net_proto` from the repository root.
#![no_main]

use std::collections::HashSet;

use libfuzzer_sys::fuzz_target;
use nacre_net::dhcp;
use nacre_net::dns;
use nacre_net::frame::{self, Payload};
use nacre_net::grant::{self, role, Flow, Prefix, Range, Spec};
use nacre_net::proto::{self, Op, Raw};
use nacre_net::stack::{tx_header_valid, Config, Stack, HEADER};
use nacre_net::{arp, ethernet, icmp, ipv4, udp, Ipv4Addr, Mac};

const ME: Mac = Mac([2, 0, 0, 0, 0, 1]);
const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const GW_MAC: Mac = Mac([2, 0, 0, 0, 0, 2]);
const DNS_SERVER: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
const IPS: [Ipv4Addr; 8] = [
    US,
    GW,
    Ipv4Addr([10, 0, 2, 3]),
    Ipv4Addr([10, 0, 2, 255]),
    Ipv4Addr([10, 0, 2, 0]),
    Ipv4Addr([93, 184, 215, 14]),
    Ipv4Addr([255, 255, 255, 255]),
    Ipv4Addr([127, 0, 0, 1]),
];
const MACS: [Mac; 5] = [GW_MAC, ME, Mac::BROADCAST, Mac([1, 0, 0x5e, 0, 0, 1]), Mac([2, 0, 0, 0, 0, 9])];

fn word(bytes: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    for (to, from) in w.iter_mut().zip(bytes.iter().skip(at)) {
        *to = *from;
    }
    u64::from_le_bytes(w)
}

/// A port a socket of the script is likely to own.
fn port(x: u64) -> u16 {
    // DHCP's and DNS's ports now and then (bits no other choice uses).
    match (x >> 40) & 7 {
        0 => return 67,
        1 => return 68,
        2 => return 53,
        _ => {}
    }
    if x & 8 == 0 { 4000 + (x >> 4) as u16 % 6 } else { (x >> 4) as u16 }
}

/// A frame built from the fields, and what the receive path should make of
/// it if it is a datagram: the destination port and the source's address.
fn build(kind: u64, a: u64, b: u64, c: u64, d: u64, body: &[u8]) -> Vec<u8> {
    let dst_mac = if kind & 8 == 0 { ME } else { MACS[(a >> 8) as usize % MACS.len()] };
    let src_mac = MACS[(a >> 16) as usize % MACS.len()];
    let src = IPS[(b & 7) as usize];
    let dst = if kind & 16 == 0 { US } else { IPS[((b >> 3) & 7) as usize] };
    let mut f = vec![0u8; 14 + 20 + 8 + 12 + body.len().min(1400)];
    let payload_len;
    match kind & 7 {
        0 | 1 | 2 => {
            let data = body.get(..body.len().min(1400)).unwrap_or(&[]);
            let mut d8 = vec![0u8; 8 + data.len()];
            let Ok(n) = udp::emit(&mut d8, src, dst, &udp::Datagram { src_port: port(c), dst_port: port(d), payload: data }) else { return Vec::new() };
            let repr = ipv4::Repr { tos: 0, id: a as u16, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_UDP, src, dst };
            f.resize(14 + 20 + n, 0);
            let _ = ethernet::emit_header(&mut f, dst_mac, src_mac, ethernet::ETHERTYPE_IPV4);
            let Ok(m) = ipv4::emit(&mut f[14..], &repr, &d8[..n]) else { return Vec::new() };
            payload_len = 14 + m;
        }
        3 | 4 => {
            let kind = if kind & 7 == 3 { icmp::Kind::Request } else { icmp::Kind::Reply };
            let data = body.get(..body.len().min(64)).unwrap_or(&[]);
            let mut m = vec![0u8; 8 + data.len()];
            let Ok(n) = icmp::emit(&mut m, &icmp::Echo { kind, ident: c as u16, seq: d as u16, data }) else { return Vec::new() };
            let repr = ipv4::Repr { tos: 0, id: a as u16, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_ICMP, src, dst };
            f.resize(14 + 20 + n, 0);
            let _ = ethernet::emit_header(&mut f, dst_mac, src_mac, ethernet::ETHERTYPE_IPV4);
            let Ok(k) = ipv4::emit(&mut f[14..], &repr, &m[..n]) else { return Vec::new() };
            payload_len = 14 + k;
        }
        5 | 6 => {
            let p = arp::Packet {
                operation: if kind & 7 == 5 { arp::Operation::Request } else { arp::Operation::Reply },
                sender_mac: src_mac,
                sender_ip: src,
                target_mac: MACS[(c % 5) as usize],
                target_ip: dst,
            };
            f.resize(14 + 28, 0);
            let _ = ethernet::emit_header(&mut f, dst_mac, src_mac, ethernet::ETHERTYPE_ARP);
            let Ok(n) = arp::emit(&mut f[14..], &p) else { return Vec::new() };
            payload_len = 14 + n;
        }
        _ => {
            // Raw: the body is the frame.
            return body.to_vec();
        }
    }
    f.truncate(payload_len);
    // Some frames are then damaged by the body.
    if kind & 32 != 0 {
        for (k, byte) in body.iter().take(8).enumerate() {
            let at = (word(body, 8) as usize).wrapping_add(k * 7) % f.len().max(1);
            if let Some(x) = f.get_mut(at) {
                *x ^= byte;
            }
        }
    }
    f
}

fn spec_from(a: u64, b: u64, c: u64, d: u64) -> Spec {
    let lo = |x: u64| x as u16;
    Spec {
        roles: (a & 31) as u8,
        remote: Prefix { addr: IPS[(b & 7) as usize], len: if b & 8 == 0 { 32 } else { (b >> 4) as u8 % 33 } },
        remote_ports: if c & 1 == 0 { Range::ALL } else { Range { lo: lo(c >> 8).min(lo(c >> 24)), hi: lo(c >> 8).max(lo(c >> 24)) } },
        local_ports: if d & 1 == 0 { Range { lo: 1, hi: u16::MAX } } else { Range { lo: 4000, hi: 4000 + (d >> 8) as u16 % 8 } },
        sockets: (a >> 8) as u32 % 6,
        backlog: 0,
    }
}

struct Known {
    badge: u64,
    spec: Spec,
}

/// What a DHCP server would answer to `m`: an OFFER to a DISCOVER, an ACK
/// to a REQUEST (10.0.2.15/24, router and resolver as in the constants).
fn dhcp_reply(m: &dhcp::Message) -> Option<Vec<u8>> {
    let kind = match m.kind {
        dhcp::MessageType::Discover => 2,
        dhcp::MessageType::Request => 5,
        _ => return None,
    };
    let mut b = vec![0u8; 236];
    b[0] = 2;
    b[1] = 1;
    b[2] = 6;
    b[4..8].copy_from_slice(&m.xid.to_be_bytes());
    b[16..20].copy_from_slice(&US.0);
    b[28..34].copy_from_slice(&m.chaddr.0);
    b.extend_from_slice(&[99, 130, 83, 99, 53, 1, kind, 54, 4]);
    b.extend_from_slice(&GW.0);
    b.extend_from_slice(&[51, 4, 0, 0, 0x0e, 0x10, 1, 4, 255, 255, 255, 0, 3, 4]);
    b.extend_from_slice(&GW.0);
    b.extend_from_slice(&[6, 4]);
    b.extend_from_slice(&DNS_SERVER.0);
    b.push(255);
    Some(b)
}

/// A resolver's answer to `query`: its question and one A record.
fn dns_reply(query: &[u8]) -> Option<Vec<u8>> {
    let (_, end) = dns::decode_name(query, 12).ok()?;
    let mut v = query.get(..2)?.to_vec();
    v.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
    v.extend_from_slice(query.get(12..end + 4)?);
    v.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
    Some(v)
}

fn udp_from(src: (Ipv4Addr, u16), mac: Mac, dst: (Ipv4Addr, u16), payload: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 8 + payload.len()];
    let Ok(n) = udp::emit(&mut d, src.0, dst.0, &udp::Datagram { src_port: src.1, dst_port: dst.1, payload }) else { return Vec::new() };
    let repr = ipv4::Repr { tos: 0, id: 1, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_UDP, src: src.0, dst: dst.0 };
    let mut f = vec![0u8; 14 + 20 + n];
    let _ = ethernet::emit_header(&mut f, ME, mac, ethernet::ETHERTYPE_IPV4);
    let _ = ipv4::emit(&mut f[14..], &repr, &d[..n]);
    f
}

fuzz_target!(|data: &[u8]| {
    let on_dhcp = data.first().is_some_and(|b| b & 1 != 0);
    let mut stack = if on_dhcp {
        Stack::new_dhcp(ME, 0, [9; 32])
    } else {
        Stack::new(Config { mac: ME, ip: US, prefix: 24, gateway: GW }, [9; 32])
    };
    stack.link(true);
    let root = stack.root_badge();
    let mut sessions: Vec<(usize, u64)> = Vec::new();
    let mut grants: Vec<Known> = vec![Known { badge: root, spec: Spec::everything(0) }];
    // Which session owns which explicit local port, and the buffers posted.
    let mut owners: Vec<(u16, usize, u16)> = Vec::new();
    let mut posted: HashSet<(usize, u16, u64, u64)> = HashSet::new();
    let mut now = 0u64;
    let mut at = 1usize;
    while at < data.len() {
        let record = data.get(at..).unwrap_or(&[]);
        let blob = usize::from(record.get(33).copied().unwrap_or(0)) * 4;
        let body = record.get(34..(34 + blob).min(record.len())).unwrap_or(&[]);
        at += 34 + blob;
        now += 1 + u64::from(record.first().copied().unwrap_or(0));
        let verb = record.first().copied().unwrap_or(0) % 10;
        let a = word(record, 1);
        let b = word(record, 9);
        let c = word(record, 17);
        let d = word(record, 25);
        let raw = Raw {
            opcode: (a & 0xff) as u32,
            flags: ((a >> 8) & 1) as u32,
            tag: b,
            pool: ((a >> 9) & 1) as u32,
            length: (c & 0x7ff) as u32,
            offset: d & 0xffff,
            inline: [b, c, d, a],
        };
        let before = (stack.sockets_open(), stack.grants().usage(0));
        let pick = |x: u64| grants.get(x as usize % grants.len()).map_or(root, |k| k.badge);
        match verb {
            0 => {
                if let Ok(s) = stack.open_session(if a & 1 == 0 { root } else { pick(b) }) {
                    sessions.push(s);
                }
            }
            1 => {
                // Mostly a spec that can be a grant, sometimes four raw words.
                let words = if a & 0x100 == 0 { spec_from(a, b, c, d).pack() } else { [c, d, a, b] };
                let parent = if a & 1 == 0 { root } else { pick(b >> 8) };
                if let Ok(child) = stack.derive(parent, words) {
                    if let Ok(spec) = Spec::unpack(words) {
                        grants.push(Known { badge: child, spec });
                    }
                }
            }
            2 => {
                let victim = grants.get(1 + c as usize % grants.len().max(1));
                let (parent, index) = match victim {
                    Some(k) if a & 1 == 0 => (root, grant::split(k.badge).0),
                    _ => (pick(b), (c & 0x3f) as u32),
                };
                if let Ok(r) = stack.revoke(parent, index) {
                    grants.retain(|k| r.nodes & (1 << grant::split(k.badge).0) == 0 || k.badge == root);
                }
            }
            3 => {
                if let Some(&(n, token)) = sessions.get((a % 8) as usize) {
                    let _ = if b & 1 == 0 { stack.close_session(n, token) } else { stack.close_session(n, c) };
                }
            }
            9 => {
                if let Some(&(n, token)) = sessions.get((a % 8) as usize) {
                    let _ = stack.add_grant(n, if b & 1 == 0 { token } else { c }, pick(d));
                }
            }
            4 | 5 => {
                // A request as a session's ring would carry it.
                let (n, _) = sessions.get((a >> 16) as usize % sessions.len().max(1)).copied().unwrap_or((0, 0));
                match proto::decode(&raw) {
                    Ok(Op::Udp { grant, local_port, peer }) => {
                        let grant = if a & 0x1_0000_0000 != 0 { pick(grant) } else { grant };
                        if let Ok(h) = stack.udp_open(n, grant, local_port, peer) {
                            if (4000..4006).contains(&local_port) {
                                owners.push((local_port, n, h));
                            }
                        }
                    }
                    Ok(Op::SendTo { handle, to, length, .. }) => {
                        let payload = vec![0xa5; (length as usize).min(proto::MAX_PAYLOAD)];
                        let _ = stack.send_to(now, n, handle, to, &payload, raw.tag);
                    }
                    Ok(Op::Recv { handle, offset, length }) => {
                        if stack.recv(n, handle, raw.tag, offset, length).is_ok() {
                            posted.insert((n, handle, raw.tag, offset));
                        }
                    }
                    Ok(Op::Close { handle }) => {
                        let _ = stack.close(n, handle);
                    }
                    Ok(Op::Ping { grant, dst, seq, length, .. }) => {
                        let grant = if a & 0x1_0000_0000 != 0 { pick(grant) } else { grant };
                        let payload = vec![1; (length as usize).min(proto::MAX_PING)];
                        let _ = stack.ping(now, n, grant, dst, seq, &payload, raw.tag);
                    }
                    Ok(Op::Resolve { grant, length, .. }) => {
                        let grant = if a & 0x1_0000_0000 != 0 { pick(grant) } else { grant };
                        let name = body.get(..(length as usize).min(body.len())).unwrap_or(&[]);
                        let _ = stack.resolve(now, n, grant, name, raw.tag);
                    }
                    Ok(Op::Lease { grant }) => {
                        let grant = if a & 0x1_0000_0000 != 0 { pick(grant) } else { grant };
                        let _ = stack.lease_for(now, n, grant);
                    }
                    Err(_) => {
                        // A refused descriptor changes nothing.
                        assert_eq!(before, (stack.sockets_open(), stack.grants().usage(0)));
                    }
                }
            }
            6 => {
                let frame = build(a >> 56 | (b & 0xff00_0000_0000_0000) >> 48, a, b, c, d, body);
                let spoof = frame::parse(&frame).ok().is_some_and(|p| {
                    let ip_src = match p.payload {
                        Payload::Icmp(ip, _) | Payload::Udp(ip, _) | Payload::Other(ip, _) => Some(ip.src),
                        Payload::Arp(_) => None,
                    };
                    p.eth.src == ME || p.eth.src.0[0] & 1 != 0 || ip_src == Some(US)
                });
                let delivery = stack.receive(now, &frame);
                if spoof {
                    assert!(delivery.is_none(), "a frame posing as us was delivered");
                }
                if let (Some(dv), Ok(p)) = (delivery, frame::parse(&frame)) {
                    let Payload::Udp(ip, dg) = p.payload else { panic!("a delivery for a frame that is not a datagram") };
                    // Demux: the socket's session owns the port, the buffer was posted.
                    if let Some(&(_, n, h)) = owners.iter().rev().find(|(port, ..)| *port == dg.dst_port) {
                        assert_eq!((dv.session, dv.handle), (n, h), "a frame for another socket's port");
                    }
                    assert!(posted.contains(&(dv.session, dv.handle, dv.tag, dv.offset)), "a buffer nobody posted");
                    assert_eq!(dv.from, (ip.src, dg.src_port));
                    assert!(dg.payload.starts_with(dv.payload) && dv.payload.len() <= dg.payload.len());
                }
            }
            8 => {
                // What the stack sent to itself, fed back, and sometimes not.
                let frame = build(a >> 56 | 0x30, a, b, c, d, body);
                let _ = stack.receive_local(now, &frame);
            }
            _ => stack.poll(now),
        }
        let mut buf = [0u8; 2048];
        let mut replies: Vec<Vec<u8>> = Vec::new();
        // A bit of the record says the network answers what it is asked.
        let answers = a & 0x2_0000_0000 != 0;
        while let Some(n) = stack.transmit(now, &mut buf) {
            assert!(n >= HEADER + 14 && n <= HEADER + 1514);
            assert!(tx_header_valid(&buf[..HEADER]));
            // Everything a client caused to be sent is allowed by a live grant.
            let Some(frame) = buf.get(HEADER..n) else { continue };
            let allowed = |flow: &Flow| grants.iter().any(|k| stack.info(k.badge).is_ok() && grant::permits(&k.spec, flow));
            match frame::parse(frame).map(|p| p.payload) {
                Ok(Payload::Udp(ip, dg)) if (dg.src_port, dg.dst_port) == (68, 67) => {
                    // DHCP: the client's own, never a socket's (68 is taken).
                    assert!(on_dhcp, "a DHCP message from a stack with a static address");
                    if answers {
                        if let Some(reply) = dhcp::parse(dg.payload).ok().as_ref().and_then(dhcp_reply) {
                            replies.push(udp_from((GW, 67), GW_MAC, (Ipv4Addr::BROADCAST, 68), &reply));
                        }
                    }
                    let _ = ip;
                }
                Ok(Payload::Udp(ip, dg)) => {
                    let flow = Flow { role: role::UDP, remote: Some(ip.dst), remote_port: Some(dg.dst_port), local: None };
                    let resolve = Flow { role: role::RESOLVE, remote: None, remote_port: None, local: None };
                    assert!(allowed(&flow) || dg.dst_port == 53 && allowed(&resolve), "a datagram no grant permits");
                    if answers && dg.dst_port == 53 && ip.dst == DNS_SERVER {
                        if let Some(reply) = dns_reply(dg.payload) {
                            replies.push(udp_from((DNS_SERVER, 53), Mac([2, 0, 0, 0, 0, 3]), (US, dg.src_port), &reply));
                        }
                    }
                }
                Ok(Payload::Icmp(ip, e)) if e.kind == icmp::Kind::Request => {
                    let flow = Flow { role: role::PING, remote: Some(ip.dst), remote_port: None, local: None };
                    assert!(allowed(&flow), "an echo request no grant permits");
                }
                _ => {}
            }
            // And it was not sent from a stolen identity.
            if let Ok(p) = frame::parse(frame) {
                assert_eq!(p.eth.src, ME);
            }
        }
        for reply in replies {
            let _ = stack.receive(now, &reply);
        }
        while stack.event().is_some() {}
    }
});
