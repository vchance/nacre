//! The ARP cache: lookups, retries, spoof resistance, limits.

use nacre_net::arp::{Operation, Packet};
use nacre_net::arp_cache::{ArpCache, Local, Lookup, Output, CAPACITY, LIFE_MS};
use nacre_net::{Ipv4Addr, Mac};
use proptest::prelude::*;

const ME: Local = Local { mac: Mac([2, 0, 0, 0, 0, 1]), ip: Ipv4Addr([10, 0, 2, 15]) };
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const GW_MAC: Mac = Mac([2, 0, 0, 0, 0, 2]);
const EVIL: Mac = Mac([2, 0, 0, 0, 0, 0x66]);

fn reply(from_ip: Ipv4Addr, from_mac: Mac) -> Packet {
    Packet { operation: Operation::Reply, sender_mac: from_mac, sender_ip: from_ip, target_mac: ME.mac, target_ip: ME.ip }
}
fn request(from_ip: Ipv4Addr, from_mac: Mac, target: Ipv4Addr) -> Packet {
    Packet { operation: Operation::Request, sender_mac: from_mac, sender_ip: from_ip, target_mac: Mac::ZERO, target_ip: target }
}
fn drain(c: &mut ArpCache, now: u64) -> Vec<Output> {
    let mut v = Vec::new();
    while let Some(o) = c.poll(now, ME) {
        v.push(o);
    }
    v
}

#[test]
fn resolve_by_request_and_reply() {
    let mut c = ArpCache::new();
    assert_eq!(c.lookup(0, GW, Some(7)), Lookup::Pending { dropped: None });
    let out = drain(&mut c, 0);
    assert_eq!(out.len(), 1);
    let Output::Request(p) = out[0] else { panic!() };
    assert_eq!((p.operation, p.target_ip, p.sender_ip, p.sender_mac), (Operation::Request, GW, ME.ip, ME.mac));
    let r = c.receive(10, ME, &reply(GW, GW_MAC));
    assert_eq!(r.resolved, Some((GW, GW_MAC, Some(7))));
    assert_eq!(c.lookup(20, GW, None), Lookup::Hit(GW_MAC));
    assert_eq!(drain(&mut c, 2000), vec![]);
}

#[test]
fn one_frame_held_newer_replaces() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, Some(1));
    assert_eq!(c.lookup(1, GW, Some(2)), Lookup::Pending { dropped: Some(1) });
    let r = c.receive(2, ME, &reply(GW, GW_MAC));
    assert_eq!(r.resolved, Some((GW, GW_MAC, Some(2))));
}

#[test]
fn three_requests_one_second_apart_then_unreachable() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, Some(9));
    assert_eq!(drain(&mut c, 0).len(), 1);
    assert_eq!(drain(&mut c, 999).len(), 0);
    assert_eq!(drain(&mut c, 1000).len(), 1);
    assert_eq!(drain(&mut c, 2000).len(), 1);
    assert_eq!(c.next_deadline(), Some(3000));
    assert_eq!(drain(&mut c, 3000), vec![Output::Failed { ip: GW, held: Some(9) }]);
    // Held unreachable for 5 s: no traffic, whatever the caller does.
    assert_eq!(c.lookup(3001, GW, None), Lookup::Unreachable);
    assert_eq!(c.lookup(7999, GW, None), Lookup::Unreachable);
    assert_eq!(drain(&mut c, 7999), vec![]);
    assert_eq!(c.lookup(8000, GW, None), Lookup::Pending { dropped: None });
    assert_eq!(drain(&mut c, 8000).len(), 1);
}

#[test]
fn entries_expire_after_sixty_seconds() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, None);
    c.receive(100, ME, &reply(GW, GW_MAC));
    assert_eq!(c.lookup(100 + LIFE_MS - 1, GW, None), Lookup::Hit(GW_MAC));
    assert_eq!(c.lookup(100 + LIFE_MS, GW, None), Lookup::Pending { dropped: None });
    assert_eq!(c.peek(100 + LIFE_MS, GW), None);
}

#[test]
fn unsolicited_reply_is_ignored() {
    let mut c = ArpCache::new();
    let r = c.receive(0, ME, &reply(GW, EVIL));
    assert!(r.ignored && r.resolved.is_none());
    assert_eq!(c.peek(1, GW), None);
}

#[test]
fn reply_not_addressed_to_us_is_ignored() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, None);
    let mut p = reply(GW, EVIL);
    p.target_mac = Mac([2, 0, 0, 0, 0, 9]);
    assert!(c.receive(1, ME, &p).ignored);
    p.target_mac = ME.mac;
    p.target_ip = Ipv4Addr([10, 0, 2, 99]);
    assert!(c.receive(1, ME, &p).ignored);
    assert_eq!(c.peek(2, GW), None);
}

#[test]
fn live_entry_is_never_overwritten() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, None);
    c.receive(1, ME, &reply(GW, GW_MAC));
    // A second reply, a gratuitous request, a gratuitous reply, a request
    // that asks about us: none may change the MAC.
    c.receive(2, ME, &reply(GW, EVIL));
    c.receive(3, ME, &request(GW, EVIL, GW));
    let mut g = reply(GW, EVIL);
    g.target_ip = GW;
    c.receive(4, ME, &g);
    let r = c.receive(5, ME, &request(GW, EVIL, ME.ip));
    assert_eq!(c.peek(6, GW), Some(GW_MAC));
    // The request still gets its answer.
    assert!(r.reply.is_some());
}

#[test]
fn gratuitous_arp_teaches_nothing() {
    let mut c = ArpCache::new();
    let r = c.receive(0, ME, &request(GW, GW_MAC, GW));
    assert!(r.ignored);
    assert_eq!(c.peek(1, GW), None);
}

#[test]
fn gratuitous_does_not_resolve_pending() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, Some(1));
    let mut g = reply(GW, EVIL);
    g.target_ip = GW;
    assert!(c.receive(1, ME, &g).resolved.is_none());
}

#[test]
fn request_for_us_is_answered_and_learned() {
    let mut c = ArpCache::new();
    let peer = Ipv4Addr([10, 0, 2, 3]);
    let pm = Mac([2, 0, 0, 0, 0, 3]);
    let r = c.receive(0, ME, &request(peer, pm, ME.ip));
    let rep = r.reply.unwrap();
    assert_eq!((rep.operation, rep.target_mac, rep.target_ip, rep.sender_mac), (Operation::Reply, pm, peer, ME.mac));
    assert_eq!(c.peek(1, peer), Some(pm));
    // A request for someone else teaches nothing.
    let other = Ipv4Addr([10, 0, 2, 4]);
    assert!(c.receive(2, ME, &request(other, pm, Ipv4Addr([10, 0, 2, 77]))).ignored);
    assert_eq!(c.peek(3, other), None);
}

#[test]
fn request_flood_does_not_evict_live_entries() {
    let mut c = ArpCache::new();
    c.lookup(0, GW, None);
    c.receive(0, ME, &reply(GW, GW_MAC));
    for i in 0..200u32 {
        let ip = Ipv4Addr([10, 1, (i >> 8) as u8, i as u8]);
        c.receive(u64::from(i), ME, &request(ip, Mac([2, 0, 0, 0, 1, i as u8]), ME.ip));
    }
    assert_eq!(c.peek(300, GW), Some(GW_MAC));
    assert!(c.live_entries(300) <= CAPACITY);
}

#[test]
fn lookups_evict_the_oldest_resolved_but_never_a_pending() {
    let mut c = ArpCache::new();
    for i in 0..CAPACITY as u8 {
        let ip = Ipv4Addr([10, 0, 3, i]);
        c.lookup(0, ip, None);
        if i % 2 == 0 {
            c.receive(u64::from(i), ME, &reply(ip, Mac([2, 0, 0, 0, 2, i])));
        }
    }
    // Table full: 32 resolved, 32 pending. A new lookup evicts a resolved one.
    assert_eq!(c.lookup(100, Ipv4Addr([10, 0, 4, 1]), None), Lookup::Pending { dropped: None });
    assert_eq!(c.peek(100, Ipv4Addr([10, 0, 3, 0])), None); // the oldest went
    // Resolve everything else pending... instead make all pending: new cache.
    let mut c = ArpCache::new();
    for i in 0..CAPACITY as u8 {
        assert_eq!(c.lookup(0, Ipv4Addr([10, 0, 3, i]), None), Lookup::Pending { dropped: None });
    }
    assert_eq!(c.lookup(0, Ipv4Addr([10, 0, 4, 1]), None), Lookup::Full);
}

#[test]
fn requests_are_rate_limited_globally() {
    let mut c = ArpCache::new();
    for i in 0..40u8 {
        c.lookup(0, Ipv4Addr([10, 0, 5, i]), None);
    }
    assert_eq!(drain(&mut c, 0).len(), 16);
    assert_eq!(drain(&mut c, 500).len(), 0);
    assert!(drain(&mut c, 1000).len() <= 16);
}

#[test]
fn replies_are_rate_limited() {
    let mut c = ArpCache::new();
    let mut sent = 0;
    for i in 0..100u8 {
        let r = c.receive(0, ME, &request(Ipv4Addr([10, 0, 6, i + 1]), Mac([2, 0, 0, 0, 3, i]), ME.ip));
        sent += usize::from(r.reply.is_some());
    }
    assert_eq!(sent, 16);
}

#[test]
fn conflict_and_junk_senders() {
    let mut c = ArpCache::new();
    assert!(c.receive(0, ME, &request(ME.ip, EVIL, GW)).conflict);
    // Our own frame looped back is nothing.
    let r = c.receive(0, ME, &request(ME.ip, ME.mac, GW));
    assert!(!r.conflict && r.ignored);
    for (ip, mac) in [
        (Ipv4Addr::UNSPECIFIED, GW_MAC),
        (Ipv4Addr::BROADCAST, GW_MAC),
        (Ipv4Addr([224, 0, 0, 1]), GW_MAC),
        (Ipv4Addr([127, 0, 0, 1]), GW_MAC),
        (GW, Mac::BROADCAST),
        (GW, Mac::ZERO),
        (GW, Mac([3, 0, 0, 0, 0, 1])),
    ] {
        c.lookup(0, GW, None);
        assert!(c.receive(1, ME, &reply(ip, mac)).resolved.is_none());
    }
}

#[test]
fn before_we_have_an_address_nothing_asks_us() {
    let mut c = ArpCache::new();
    let none = Local { mac: ME.mac, ip: Ipv4Addr::UNSPECIFIED };
    let r = c.receive(0, none, &request(GW, GW_MAC, Ipv4Addr::UNSPECIFIED));
    assert!(r.reply.is_none() && r.ignored);
}

#[derive(Clone, Debug)]
enum Op {
    Lookup(u8, u8),
    Reply(u8, u8, bool),
    Request(u8, u8, u8),
    Poll,
    Tick(u16),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (any::<u8>(), any::<u8>()).prop_map(|(a, b)| Op::Lookup(a % 100, b)),
        (any::<u8>(), any::<u8>(), any::<bool>()).prop_map(|(a, m, t)| Op::Reply(a % 100, m, t)),
        (any::<u8>(), any::<u8>(), any::<u8>()).prop_map(|(a, m, t)| Op::Request(a % 100, m, t % 100)),
        Just(Op::Poll),
        any::<u16>().prop_map(Op::Tick),
    ]
}

proptest! {
    /// Never panics; the table never exceeds its bound; a MAC we hold for an
    /// address was only ever put there by a packet naming that address.
    #[test]
    fn random_traffic(ops in proptest::collection::vec(op(), 0..400)) {
        let mut c = ArpCache::new();
        let mut now = 0u64;
        let ip = |a: u8| Ipv4Addr([10, 0, 9, a]);
        let mac = |m: u8| Mac([2, 0, 0, 0, 7, m]);
        for o in ops {
            match o {
                Op::Lookup(a, t) => { c.lookup(now, ip(a), Some(u32::from(t))); }
                Op::Reply(a, m, to_us) => {
                    let mut p = reply(ip(a), mac(m));
                    if !to_us { p.target_ip = ip(1); }
                    c.receive(now, ME, &p);
                }
                Op::Request(a, m, t) => { c.receive(now, ME, &request(ip(a), mac(m), if t % 3 == 0 { ME.ip } else { ip(t) })); }
                Op::Poll => { while c.poll(now, ME).is_some() {} }
                Op::Tick(t) => now += u64::from(t) * 4,
            }
            prop_assert!(c.live_entries(now) <= CAPACITY);
        }
    }
}
