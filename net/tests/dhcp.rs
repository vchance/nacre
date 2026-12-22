//! The DHCP client against a scripted server, and against hostile messages.

use nacre_net::dhcp::{self, Client, Dropped, Lease, Message, MessageType, Output, Tx};
use nacre_net::{Error, Ipv4Addr, Mac};
use proptest::prelude::*;

const MAC: Mac = Mac([2, 0, 0, 0, 0, 1]);
const SERVER: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const ADDR: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const RAND: u64 = 0x0000_0123_dead_beef;

/// A reply as a server would build it.
struct Reply {
    kind: u8,
    xid: u32,
    chaddr: Mac,
    yiaddr: Ipv4Addr,
    opts: Vec<(u8, Vec<u8>)>,
    cookie: [u8; 4],
}

impl Reply {
    fn new(kind: u8, xid: u32) -> Self {
        Reply {
            kind,
            xid,
            chaddr: MAC,
            yiaddr: ADDR,
            opts: vec![
                (54, SERVER.0.to_vec()),
                (51, 3600u32.to_be_bytes().to_vec()),
                (1, vec![255, 255, 255, 0]),
                (3, vec![10, 0, 2, 2]),
                (6, vec![10, 0, 2, 3, 8, 8, 8, 8]),
            ],
            cookie: [99, 130, 83, 99],
        }
    }
    fn without(mut self, code: u8) -> Self {
        self.opts.retain(|(c, _)| *c != code);
        self
    }
    fn with(mut self, code: u8, v: &[u8]) -> Self {
        self.opts.retain(|(c, _)| *c != code);
        self.opts.push((code, v.to_vec()));
        self
    }
    fn bytes(&self) -> Vec<u8> {
        let mut b = vec![0u8; 236];
        b[0] = 2;
        b[1] = 1;
        b[2] = 6;
        b[4..8].copy_from_slice(&self.xid.to_be_bytes());
        b[16..20].copy_from_slice(&self.yiaddr.0);
        b[28..34].copy_from_slice(&self.chaddr.0);
        b.extend_from_slice(&self.cookie);
        b.extend_from_slice(&[53, 1, self.kind]);
        for (c, v) in &self.opts {
            b.push(*c);
            b.push(v.len() as u8);
            b.extend_from_slice(v);
        }
        b.push(255);
        b
    }
}

const OFFER: u8 = 2;
const ACK: u8 = 5;
const NAK: u8 = 6;

struct Rig {
    c: Client,
    now: u64,
    buf: [u8; 600],
}

impl Rig {
    fn new() -> Self {
        Rig { c: Client::new(MAC, 0, RAND), now: 0, buf: [0; 600] }
    }
    /// Advances the clock to the next deadline and polls until quiet.
    fn run(&mut self) -> Vec<Output> {
        let mut v = Vec::new();
        while let Some(o) = self.c.poll(self.now, RAND, &mut self.buf) {
            v.push(o);
        }
        v
    }
    fn tick_to_deadline(&mut self) -> Vec<Output> {
        self.now = self.c.next_deadline().unwrap().max(self.now);
        self.run()
    }
    fn sent(&self, o: &Output) -> Message {
        let Output::Transmit(Tx { len, .. }) = o else { panic!("{o:?}") };
        dhcp::parse(&self.buf[..*len]).unwrap()
    }
    fn xid(&mut self) -> u32 {
        // The first DISCOVER's xid is whatever the client drew.
        let out = self.tick_to_deadline();
        self.sent(&out[0]).xid
    }
    fn give(&mut self, r: &Reply) -> Result<(), Dropped> {
        self.c.receive(self.now, RAND, 67, &r.bytes())
    }
    /// DISCOVER, OFFER, REQUEST, ACK; returns the lease.
    fn bind(&mut self) -> (u32, Lease) {
        let xid = self.xid();
        self.give(&Reply::new(OFFER, xid)).unwrap();
        let out = self.run();
        let req = self.sent(&out[0]);
        assert_eq!(req.kind, MessageType::Request);
        self.give(&Reply::new(ACK, xid)).unwrap();
        let out = self.run();
        let Output::Bound(l) = out[0] else { panic!("{out:?}") };
        (xid, l)
    }
}

#[test]
fn a_router_or_resolver_that_is_the_subnets_network_or_broadcast_address_is_dropped() {
    let mut rig = Rig::new();
    let xid = rig.xid();
    let bad = |r: Reply| r.with(3, &[10, 0, 2, 255]).with(6, &[10, 0, 2, 0, 10, 0, 2, 255, 10, 0, 2, 3, 8, 8, 8, 8]);
    rig.give(&bad(Reply::new(OFFER, xid))).unwrap();
    rig.run();
    rig.give(&bad(Reply::new(ACK, xid))).unwrap();
    let out = rig.run();
    let Output::Bound(l) = out[0] else { panic!("{out:?}") };
    assert_eq!(l.router, None);
    assert_eq!(l.dns_servers(), &[Ipv4Addr([10, 0, 2, 3])], "the first three were read, two are not hosts");
    let mut rig = Rig::new();
    let xid = rig.xid();
    let net = |r: Reply| r.with(3, &[10, 0, 2, 0]);
    rig.give(&net(Reply::new(OFFER, xid))).unwrap();
    rig.run();
    rig.give(&net(Reply::new(ACK, xid))).unwrap();
    let out = rig.run();
    let Output::Bound(l) = out[0] else { panic!("{out:?}") };
    assert_eq!(l.router, None);
}

#[test]
fn discover_offer_request_ack() {
    let mut r = Rig::new();
    let out = r.tick_to_deadline();
    assert!(r.now <= 1000);
    let Output::Transmit(tx) = out[0] else { panic!() };
    assert_eq!((tx.src_ip, tx.dst_ip), (Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST));
    assert!(tx.len >= dhcp::MIN_MESSAGE);
    let d = r.sent(&out[0]);
    assert_eq!((d.kind, d.chaddr, d.xid, d.reply, d.broadcast), (MessageType::Discover, MAC, RAND as u32, false, true));

    r.give(&Reply::new(OFFER, d.xid)).unwrap();
    let out = r.run();
    let q = r.sent(&out[0]);
    assert_eq!((q.kind, q.requested_ip, q.server_id), (MessageType::Request, Some(ADDR), Some(SERVER)));
    assert_eq!(q.xid, d.xid);

    r.give(&Reply::new(ACK, d.xid)).unwrap();
    let out = r.run();
    let Output::Bound(l) = out[0] else { panic!() };
    assert_eq!((l.address, l.prefix_len, l.router, l.server), (ADDR, 24, Some(SERVER), SERVER));
    assert_eq!(l.dns_servers(), &[Ipv4Addr([10, 0, 2, 3]), Ipv4Addr([8, 8, 8, 8])]);
    assert_eq!((l.lease_secs, l.t1_secs, l.t2_secs), (3600, 1800, 3150));
    assert_eq!(r.c.lease(), Some(&l));
}

#[test]
fn discover_retransmits_4_8_16_32_then_stays_at_32() {
    let mut r = Rig::new();
    let mut last = {
        r.tick_to_deadline();
        r.now
    };
    for base in [4000u64, 8000, 16000, 32000, 32000, 32000] {
        let out = r.tick_to_deadline();
        assert_eq!(r.sent(&out[0]).kind, MessageType::Discover);
        let d = r.now - last;
        assert!((base - 1000..=base + 1000).contains(&d), "{d} for {base}");
        last = r.now;
    }
}

#[test]
fn renew_at_t1_unicast_then_rebind_at_t2_then_expire() {
    let mut r = Rig::new();
    let (xid, l) = r.bind();
    let t0 = r.now; // the lease runs from the first REQUEST
    let out = r.tick_to_deadline();
    assert!(r.now - t0 <= 1_800_000 + 1_000);
    let Output::Transmit(tx) = out[0] else { panic!("{out:?}") };
    assert_eq!((tx.src_ip, tx.dst_ip), (ADDR, SERVER));
    let q = r.sent(&out[0]);
    assert_eq!((q.kind, q.ciaddr, q.broadcast), (MessageType::Request, ADDR, false));
    assert_ne!(q.xid, 0);
    let _ = xid;

    // The server answers a renew: the lease is extended, address unchanged.
    r.give(&Reply::new(ACK, q.xid).with(51, &7200u32.to_be_bytes())).unwrap();
    let out = r.run();
    let Output::Renewed(l2) = out[0] else { panic!("{out:?}") };
    assert_eq!((l2.address, l2.lease_secs), (l.address, 7200));

    // Now nobody answers: renew retries at least 60 s apart, then rebinds
    // (broadcast) at T2, and at the end the lease is lost.
    let mut saw_rebind = false;
    let mut lost = false;
    for _ in 0..200 {
        let out = r.tick_to_deadline();
        for o in &out {
            match o {
                Output::Transmit(tx) if tx.dst_ip == Ipv4Addr::BROADCAST && tx.src_ip == ADDR => saw_rebind = true,
                Output::Transmit(tx) if tx.src_ip == ADDR => assert_eq!(tx.dst_ip, SERVER),
                Output::Lost => lost = true,
                _ => {}
            }
        }
        if lost {
            break;
        }
    }
    assert!(saw_rebind && lost);
    // And it starts over from DISCOVER.
    let out = r.tick_to_deadline();
    assert_eq!(r.sent(&out[0]).kind, MessageType::Discover);
    assert!(r.c.lease().is_none());
}

#[test]
fn nak_while_renewing_loses_the_lease_and_restarts() {
    let mut r = Rig::new();
    r.bind();
    let out = r.tick_to_deadline();
    let q = r.sent(&out[0]);
    r.give(&Reply::new(NAK, q.xid).without(51)).unwrap();
    let out = r.run();
    assert_eq!(out[0], Output::Lost);
    assert!(r.c.lease().is_none());
    let out = r.tick_to_deadline();
    let d = r.sent(&out[0]);
    assert_eq!(d.kind, MessageType::Discover);
    assert_ne!(d.xid, q.xid.wrapping_add(1000)); // a fresh exchange
}

#[test]
fn nak_to_request_restarts_without_a_lease() {
    let mut r = Rig::new();
    let xid = r.xid();
    r.give(&Reply::new(OFFER, xid)).unwrap();
    r.run();
    r.give(&Reply::new(NAK, xid).without(51)).unwrap();
    assert_eq!(r.run(), vec![]);
    let out = r.tick_to_deadline();
    assert_eq!(r.sent(&out[0]).kind, MessageType::Discover);
}

#[test]
fn nak_from_another_server_is_ignored() {
    let mut r = Rig::new();
    let xid = r.xid();
    r.give(&Reply::new(OFFER, xid)).unwrap();
    r.run();
    let nak = Reply::new(NAK, xid).with(54, &[10, 0, 2, 66]);
    assert_eq!(r.give(&nak), Err(Dropped::WrongServer));
    assert_eq!(r.give(&Reply::new(ACK, xid)), Ok(()));
}

#[test]
fn request_retries_then_starts_over() {
    let mut r = Rig::new();
    let xid = r.xid();
    r.give(&Reply::new(OFFER, xid)).unwrap();
    let mut requests = 0;
    let mut outs = r.run();
    for _ in 0..20 {
        for o in outs {
            match r.sent(&o).kind {
                MessageType::Request => requests += 1,
                MessageType::Discover => {
                    assert_eq!(requests, 5);
                    return;
                }
                k => panic!("{k:?}"),
            }
        }
        outs = r.tick_to_deadline();
    }
    panic!("never started over");
}

// ---- hostile input ----

fn selecting() -> (Rig, u32) {
    let mut r = Rig::new();
    let x = r.xid();
    (r, x)
}

#[test]
fn hostile_replies_change_nothing() {
    let (mut r, xid) = selecting();
    let good = Reply::new(OFFER, xid);
    let mut wrong_op = good.bytes();
    wrong_op[0] = 1;
    let mut bad_htype = good.bytes();
    bad_htype[1] = 6;
    let mut bad_hlen = good.bytes();
    bad_hlen[2] = 8;
    let cases: Vec<(&str, Vec<u8>, Dropped)> = vec![
        ("xid", Reply::new(OFFER, xid ^ 1).bytes(), Dropped::NotForUs),
        ("chaddr", Reply { chaddr: Mac([2, 0, 0, 0, 0, 9]), ..Reply::new(OFFER, xid) }.bytes(), Dropped::NotForUs),
        ("cookie", Reply { cookie: [1, 2, 3, 4], ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadMessage),
        ("a request, not a reply", wrong_op, Dropped::NotForUs),
        ("htype", bad_htype, Dropped::BadMessage),
        ("hlen", bad_hlen, Dropped::BadMessage),
        ("no server id", Reply::new(OFFER, xid).without(54).bytes(), Dropped::BadMessage),
        ("truncated", good.bytes()[..100].to_vec(), Dropped::BadMessage),
        ("empty", vec![], Dropped::BadMessage),
        ("option runs off the end", { let mut b = good.bytes(); b.truncate(b.len() - 1); b.extend_from_slice(&[6, 200, 1]); b }, Dropped::BadMessage),
        ("unknown message type", Reply::new(99, xid).bytes(), Dropped::BadMessage),
        ("an ACK while selecting", Reply::new(ACK, xid).bytes(), Dropped::WrongState),
        ("a NAK while selecting", Reply::new(NAK, xid).bytes(), Dropped::WrongState),
        ("yiaddr 0", Reply { yiaddr: Ipv4Addr::UNSPECIFIED, ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("yiaddr broadcast", Reply { yiaddr: Ipv4Addr::BROADCAST, ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("yiaddr loopback", Reply { yiaddr: Ipv4Addr([127, 0, 0, 1]), ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("yiaddr multicast", Reply { yiaddr: Ipv4Addr([224, 0, 0, 5]), ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("yiaddr is the network address", Reply { yiaddr: Ipv4Addr([10, 0, 2, 0]), ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("yiaddr is the broadcast address", Reply { yiaddr: Ipv4Addr([10, 0, 2, 255]), ..Reply::new(OFFER, xid) }.bytes(), Dropped::BadOffer),
        ("no mask", Reply::new(OFFER, xid).without(1).bytes(), Dropped::BadOffer),
        ("mask not contiguous", Reply::new(OFFER, xid).with(1, &[255, 0, 255, 0]).bytes(), Dropped::BadOffer),
        ("mask /32", Reply::new(OFFER, xid).with(1, &[255, 255, 255, 255]).bytes(), Dropped::BadOffer),
        ("mask /0", Reply::new(OFFER, xid).with(1, &[0, 0, 0, 0]).bytes(), Dropped::BadOffer),
        ("mask wrong length", Reply::new(OFFER, xid).with(1, &[255, 255, 255]).bytes(), Dropped::BadOffer),
        ("no lease time", Reply::new(OFFER, xid).without(51).bytes(), Dropped::BadOffer),
    ];
    for (name, bytes, want) in cases {
        assert_eq!(r.c.receive(r.now, RAND, 67, &bytes), Err(want), "{name}");
        assert_eq!(r.run(), vec![], "{name}");
    }
    // Wrong source port.
    assert_eq!(r.c.receive(r.now, RAND, 6667, &good.bytes()), Err(Dropped::NotForUs));
    assert_eq!(r.c.receive(r.now, RAND, 0, &good.bytes()), Err(Dropped::NotForUs));
    // After all of that the good one still works.
    assert_eq!(r.give(&good), Ok(()));
}

#[test]
fn lease_times_are_clamped_and_made_consistent() {
    let table: [(u32, Option<u32>, Option<u32>, (u32, u32, u32)); 7] = [
        (0, None, None, (60, 30, 52)),
        (5, None, None, (60, 30, 52)),
        (u32::MAX, None, None, (7 * 24 * 3600, 7 * 12 * 3600, 7 * 21 * 3600)),
        (1000, Some(900), Some(500), (1000, 499, 500)), // T1 above T2: T1 falls back
        (1000, Some(0), Some(0), (1000, 500, 875)),
        (1000, Some(100), Some(2000), (1000, 100, 875)),
        (1000, Some(100), Some(200), (1000, 100, 200)),
    ];
    for (lease, t1, t2, want) in table {
        let (mut r, xid) = selecting();
        let mut offer = Reply::new(OFFER, xid).with(51, &lease.to_be_bytes());
        if let Some(t) = t1 {
            offer = offer.with(58, &t.to_be_bytes());
        }
        if let Some(t) = t2 {
            offer = offer.with(59, &t.to_be_bytes());
        }
        r.give(&offer).unwrap();
        r.run();
        let mut ack = Reply::new(ACK, xid).with(51, &lease.to_be_bytes());
        if let Some(t) = t1 {
            ack = ack.with(58, &t.to_be_bytes());
        }
        if let Some(t) = t2 {
            ack = ack.with(59, &t.to_be_bytes());
        }
        r.give(&ack).unwrap();
        let Output::Bound(l) = r.run()[0] else { panic!() };
        assert_eq!((l.lease_secs, l.t1_secs, l.t2_secs), want, "{lease} {t1:?} {t2:?}");
        assert!(l.t1_secs < l.t2_secs && l.t2_secs < l.lease_secs);
    }
}

#[test]
fn bad_router_and_dns_are_dropped_not_fatal() {
    let (mut r, xid) = selecting();
    let offer = Reply::new(OFFER, xid)
        .with(3, &[192, 168, 9, 9]) // outside the subnet
        .with(6, &[0, 0, 0, 0, 127, 0, 0, 1, 10, 0, 2, 3, 10, 0, 2, 3, 1, 1, 1, 1]);
    r.give(&offer).unwrap();
    r.run();
    r.give(&Reply::new(ACK, xid).with(3, &[192, 168, 9, 9]).with(6, &[0, 0, 0, 0, 127, 0, 0, 1, 10, 0, 2, 3, 10, 0, 2, 3, 1, 1, 1, 1])).unwrap();
    let Output::Bound(l) = r.run()[0] else { panic!() };
    assert_eq!(l.router, None);
    assert_eq!(l.dns_servers(), &[Ipv4Addr([10, 0, 2, 3])]);
}

#[test]
fn many_dns_servers_keep_three_at_most() {
    let (mut r, xid) = selecting();
    let dns: Vec<u8> = (1..=60u8).flat_map(|i| [10, 0, 2, i]).take(60).collect();
    r.give(&Reply::new(OFFER, xid).with(6, &dns)).unwrap();
    r.run();
    r.give(&Reply::new(ACK, xid).with(6, &dns)).unwrap();
    let Output::Bound(l) = r.run()[0] else { panic!() };
    assert_eq!(l.dns_servers().len(), 3);
}

#[test]
fn ack_must_match_the_offer() {
    let (mut r, xid) = selecting();
    r.give(&Reply::new(OFFER, xid)).unwrap();
    r.run();
    assert_eq!(r.give(&Reply::new(ACK, xid).with(54, &[10, 0, 2, 66])), Err(Dropped::WrongServer));
    let other = Reply { yiaddr: Ipv4Addr([10, 0, 2, 16]), ..Reply::new(ACK, xid) };
    assert_eq!(r.give(&other), Err(Dropped::WrongServer));
    assert_eq!(r.give(&Reply::new(OFFER, xid)), Err(Dropped::WrongState)); // a second OFFER
    assert!(r.c.lease().is_none());
    assert_eq!(r.give(&Reply::new(ACK, xid)), Ok(()));
}

#[test]
fn renewing_ack_for_another_address_is_refused() {
    let mut r = Rig::new();
    r.bind();
    let out = r.tick_to_deadline();
    let q = r.sent(&out[0]);
    let moved = Reply { yiaddr: Ipv4Addr([10, 0, 2, 99]), ..Reply::new(ACK, q.xid) };
    assert_eq!(r.give(&moved), Err(Dropped::WrongServer));
    assert_eq!(r.give(&Reply::new(ACK, q.xid).with(54, &[10, 0, 2, 66])), Err(Dropped::WrongServer));
}

#[test]
fn replies_replayed_after_binding_do_nothing() {
    let mut r = Rig::new();
    let (xid, _) = r.bind();
    assert_eq!(r.give(&Reply::new(ACK, xid)), Err(Dropped::WrongState));
    assert_eq!(r.give(&Reply::new(NAK, xid)), Err(Dropped::WrongState));
    assert!(r.c.lease().is_some());
}

#[test]
fn options_hidden_in_the_overload_fields_are_read() {
    let (mut r, xid) = selecting();
    let mut b = Reply::new(OFFER, xid).without(1).bytes();
    // 'file' (offset 108..236) carries the subnet mask; option 52 says so.
    b[108..114].copy_from_slice(&[1, 4, 255, 255, 255, 0]);
    b[114] = 255;
    let end = b.len() - 1;
    b.truncate(end);
    b.extend_from_slice(&[52, 1, 1, 255]);
    r.give_bytes(&b).unwrap();
    assert!(matches!(r.run()[0], Output::Transmit(_)));
}

impl Rig {
    fn give_bytes(&mut self, b: &[u8]) -> Result<(), Dropped> {
        self.c.receive(self.now, RAND, 67, b)
    }
}

#[test]
fn parse_edges() {
    let b = Reply::new(OFFER, 5).bytes();
    assert!(dhcp::parse(&b).is_ok());
    // No END option is tolerated; pad bytes are skipped.
    let mut c = b.clone();
    c.pop();
    assert!(dhcp::parse(&c).is_ok());
    // First copy of an option wins.
    let d = Reply::new(OFFER, 5).with(51, &[0, 0, 0, 60]);
    let mut e = d.bytes();
    let end = e.len() - 1;
    e.truncate(end);
    e.extend_from_slice(&[51, 4, 0, 0, 1, 0, 255]);
    assert_eq!(dhcp::parse(&e).unwrap().lease_secs, Some(60));
    // A huge option list is bounded by the message cap, not by us looping.
    let mut big = b.clone();
    big.extend(std::iter::repeat(0u8).take(100_000));
    assert!(dhcp::parse(&big).is_ok());
    assert_eq!(dhcp::parse(&b[..239]), Err(Error::Truncated));
}

#[test]
fn emit_then_parse_round_trips() {
    let m = Message {
        reply: false,
        xid: 0xdeadbeef,
        broadcast: true,
        ciaddr: ADDR,
        yiaddr: Ipv4Addr::UNSPECIFIED,
        chaddr: MAC,
        kind: MessageType::Request,
        server_id: Some(SERVER),
        lease_secs: None,
        t1_secs: None,
        t2_secs: None,
        subnet_mask: None,
        router: None,
        dns: [Ipv4Addr::UNSPECIFIED; 3],
        dns_count: 0,
        requested_ip: Some(ADDR),
    };
    let mut buf = [0u8; 400];
    let n = dhcp::emit_request(&mut buf, &m).unwrap();
    assert_eq!(n, dhcp::MIN_MESSAGE);
    assert_eq!(dhcp::parse(&buf[..n]).unwrap(), m);
    assert_eq!(dhcp::emit_request(&mut buf[..100], &m), Err(Error::BufferTooSmall));
}

proptest! {
    #[test]
    fn parse_never_panics(data in proptest::collection::vec(any::<u8>(), 0..700)) {
        let _ = dhcp::parse(&data);
    }

    /// Anything a client is fed, in any state, never panics, and a lease it
    /// reports always satisfies the sanity limits.
    #[test]
    fn client_survives_garbage(
        msgs in proptest::collection::vec((proptest::collection::vec(any::<u8>(), 0..400), any::<bool>(), 0u64..4_000_000), 0..40),
        mutate in proptest::collection::vec(any::<(u16, u8)>(), 0..8),
    ) {
        let mut r = Rig::new();
        let xid = r.xid();
        let mut base = Reply::new(OFFER, xid).bytes();
        for (at, v) in mutate {
            let n = base.len();
            base[usize::from(at) % n] = v;
        }
        let mut all = vec![(base, true, 0)];
        all.extend(msgs);
        for (m, port67, dt) in all {
            r.now += dt;
            let _ = r.c.receive(r.now, RAND ^ dt, if port67 { 67 } else { 68 }, &m);
            for o in r.run() {
                if let Output::Bound(l) | Output::Renewed(l) = o {
                    prop_assert!((60..=7 * 24 * 3600).contains(&l.lease_secs));
                    prop_assert!(l.t1_secs < l.t2_secs && l.t2_secs < l.lease_secs);
                    prop_assert!((8..=30).contains(&l.prefix_len));
                    prop_assert!(l.dns_servers().len() <= 3);
                }
            }
        }
    }
}
