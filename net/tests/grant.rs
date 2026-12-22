//! The grant tree and `permits` (docs/design-network.md 6.1, 8.2): prefix and
//! port edges, `derive` never widens, `revoke` closes the subtree, stale
//! generations are refused.

use nacre_net::grant::{self, permits, role, Error, Flow, Local, Prefix, Range, Spec, Tree, NODES};
use nacre_net::Ipv4Addr;
use proptest::prelude::*;

fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
    Ipv4Addr([a, b, c, d])
}

fn narrow() -> Spec {
    Spec {
        roles: role::UDP | role::PING,
        remote: Prefix { addr: ip(10, 0, 2, 2), len: 32 },
        remote_ports: Range { lo: 53, hi: 53 },
        local_ports: Range { lo: 4000, hi: 4009 },
        sockets: 4,
        backlog: 0,
    }
}

fn udp(remote: Ipv4Addr, port: u16, local: Local) -> Flow {
    Flow { role: role::UDP, remote: Some(remote), remote_port: Some(port), local: Some(local) }
}

#[test]
fn prefix_edges_for_every_length() {
    let base = ip(10, 1, 2, 3);
    for len in 0..=32u8 {
        let p = Prefix { addr: base, len };
        assert!(p.contains(base), "/{len} contains its own address");
        // Flipping the last bit inside the prefix leaves it; the first bit
        // outside the prefix... flip bit `len - 1` (counting from the top).
        if len > 0 {
            let mut flipped = u32::from_be_bytes(base.0);
            flipped ^= 1 << (32 - u32::from(len));
            assert!(!p.contains(Ipv4Addr(flipped.to_be_bytes())), "/{len} refuses a flip of its last prefix bit");
        }
        if len < 32 {
            let mut flipped = u32::from_be_bytes(base.0);
            flipped ^= 1 << (31 - u32::from(len));
            assert!(p.contains(Ipv4Addr(flipped.to_be_bytes())), "/{len} allows a flip below it");
        }
    }
    assert!(!Prefix { addr: base, len: 33 }.contains(base), "a prefix over 32 contains nothing");
    assert!(Prefix::ANY.contains(ip(255, 255, 255, 255)));
    assert!(Prefix { addr: ip(10, 0, 2, 2), len: 32 }.within(&Prefix { addr: ip(10, 0, 2, 0), len: 24 }));
    assert!(!Prefix { addr: ip(10, 0, 0, 0), len: 16 }.within(&Prefix { addr: ip(10, 0, 2, 0), len: 24 }));
    assert!(Prefix { addr: ip(10, 0, 2, 0), len: 24 }.within(&Prefix::ANY));
    assert!(!Prefix::ANY.within(&Prefix { addr: ip(10, 0, 2, 0), len: 24 }));
}

#[test]
fn port_edges() {
    let r = Range { lo: 1, hi: 65535 };
    for port in [1, 2, 65534, 65535] {
        assert!(r.contains(port));
    }
    assert!(!r.contains(0));
    let one = Range { lo: 80, hi: 80 };
    assert!(one.contains(80) && !one.contains(79) && !one.contains(81));
    assert!(one.within(&r) && !r.within(&one));
    assert!(!Range { lo: 5, hi: 4 }.contains(5), "an empty range holds nothing");
}

#[test]
fn permits_checks_each_field_and_role() {
    let spec = narrow();
    let ok = udp(ip(10, 0, 2, 2), 53, Local::Port(4005));
    assert!(permits(&spec, &ok));
    assert!(!permits(&spec, &Flow { remote: Some(ip(10, 0, 2, 3)), ..ok }), "another host");
    assert!(!permits(&spec, &Flow { remote_port: Some(54), ..ok }), "another remote port");
    assert!(!permits(&spec, &Flow { remote_port: Some(52), ..ok }));
    assert!(!permits(&spec, &Flow { local: Some(Local::Port(4010)), ..ok }), "past the local range");
    assert!(!permits(&spec, &Flow { local: Some(Local::Port(3999)), ..ok }));
    assert!(permits(&spec, &Flow { local: Some(Local::Ephemeral), ..ok }), "ephemeral is always allowed");
    assert!(!permits(&spec, &Flow { role: role::CONNECT, ..ok }), "a role the grant lacks");
    assert!(!permits(&spec, &Flow { role: role::UDP | role::PING, ..ok }), "two roles at once");
    assert!(!permits(&spec, &Flow { role: 0, ..ok }), "no role");
    assert!(!permits(&spec, &Flow { role: 32, ..ok }), "an undefined role");
    // Not decided yet: an unconnected UDP socket.
    assert!(permits(&spec, &Flow { remote: None, remote_port: None, ..ok }));
    // A ping has no port.
    let ping = Flow { role: role::PING, remote: Some(ip(10, 0, 2, 2)), remote_port: None, local: None };
    assert!(permits(&spec, &ping));
    assert!(!permits(&spec, &Flow { remote: Some(ip(10, 0, 2, 3)), ..ping }));
}

#[test]
fn pack_round_trips_and_unpack_refuses_nonsense() {
    for spec in [narrow(), Spec::everything(80), Spec { backlog: 128, roles: role::LISTEN, ..narrow() }] {
        assert_eq!(Spec::unpack(spec.pack()), Ok(spec));
    }
    let good = narrow().pack();
    let mut w = good;
    w[0] |= 1 << 5; // an undefined role
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
    let mut w = good;
    w[0] = (w[0] & !(0xff << 8)) | (33 << 8); // prefix length 33
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
    let mut w = good;
    w[2] = 9 | 8 << 16; // remote range backwards
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
    let mut w = good;
    w[1] |= 1 << 40; // bits above the address
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
    let mut w = good;
    w[3] = 1; // reserved word
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
    let mut w = good;
    w[0] = (w[0] & 0xffff_ffff) | (u64::from(u32::MAX) << 32); // enormous quota is only a number
    assert!(Spec::unpack(w).is_ok());
    // A backlog past the cap.
    let mut w = Spec { roles: role::LISTEN, backlog: 128, ..narrow() }.pack();
    w[0] = (w[0] & !(0xffff << 16)) | (129 << 16);
    assert_eq!(Spec::unpack(w), Err(Error::Invalid));
}

#[test]
fn derive_never_widens() {
    let mut t = Tree::new(Spec::everything(40));
    let (a, _) = t.derive(0, narrow()).expect("a narrower child");
    let spec = *t.spec(a).unwrap();
    let widen = |f: fn(&mut Spec)| {
        let mut s = spec;
        f(&mut s);
        s
    };
    for (what, wider) in [
        ("a role", widen(|s| s.roles |= role::LISTEN)),
        ("the prefix", widen(|s| s.remote = Prefix { addr: ip(10, 0, 2, 0), len: 24 })),
        ("the prefix to anywhere", widen(|s| s.remote = Prefix::ANY)),
        ("the remote ports", widen(|s| s.remote_ports = Range { lo: 53, hi: 54 })),
        ("the local ports", widen(|s| s.local_ports = Range { lo: 3999, hi: 4009 })),
        ("the backlog", widen(|s| s.backlog = 1)),
    ] {
        assert_eq!(t.derive(a, wider), Err(Error::Widens), "{what}");
    }
    assert_eq!(t.derive(a, Spec { sockets: 5, ..spec }), Err(Error::Quota), "more quota than the parent has");
    // Equal is allowed, and narrower than equal.
    let (b, _) = t.derive(a, Spec { sockets: 2, remote_ports: Range { lo: 53, hi: 53 }, ..spec }).unwrap();
    assert_eq!(t.usage(a), Some((0, 2)));
    assert_eq!(t.usage(0), Some((0, 4)));
    assert!(t.spec(b).is_some());
}

#[test]
fn quota_counts_open_and_lent() {
    let mut t = Tree::new(Spec::everything(4));
    t.take_socket(0).unwrap();
    t.take_socket(0).unwrap();
    let (c, _) = t.derive(0, Spec { sockets: 2, ..Spec::everything(0) }).unwrap();
    assert_eq!(t.take_socket(0), Err(Error::Quota), "2 open + 2 lent fills 4");
    t.take_socket(c).unwrap();
    t.take_socket(c).unwrap();
    assert_eq!(t.take_socket(c), Err(Error::Quota));
    t.give_socket(c);
    t.take_socket(c).unwrap();
    assert_eq!(t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }), Err(Error::Quota));
}

#[test]
fn revoke_closes_the_subtree_and_returns_quota() {
    let mut t = Tree::new(Spec::everything(20));
    let (a, a_badge) = t.derive(0, Spec { sockets: 10, ..narrow() }).unwrap();
    let (b, b_badge) = t.derive(a, Spec { sockets: 4, ..narrow() }).unwrap();
    let (c, c_badge) = t.derive(b, Spec { sockets: 1, ..narrow() }).unwrap();
    let (d, d_badge) = t.derive(0, Spec { sockets: 5, ..narrow() }).unwrap();
    assert_eq!(t.usage(0), Some((0, 15)));
    // Not the caller's child.
    assert_eq!(t.revoke(0, c), Err(Error::NotChild));
    assert_eq!(t.revoke(a, d), Err(Error::NotChild));
    assert_eq!(t.revoke(a, a), Err(Error::NotChild), "no revoking oneself");
    assert_eq!(t.revoke(0, 0), Err(Error::NotChild), "the root stays");
    let mask = t.revoke(0, a).unwrap();
    assert_eq!(mask, 1 << a | 1 << b | 1 << c);
    assert_eq!(t.usage(0), Some((0, 5)), "its quota is back");
    for badge in [a_badge, b_badge, c_badge] {
        assert_eq!(t.find(badge), Err(Error::Revoked), "stale generation");
    }
    assert_eq!(t.find(d_badge), Ok(d));
    assert!(!t.is_live(a, 1));
    // The slot is reused with a higher generation: the old badge still fails.
    let (again, new_badge) = t.derive(0, Spec { sockets: 1, ..narrow() }).unwrap();
    assert!(again == a || again == b || again == c || again > d);
    assert_ne!(new_badge, a_badge);
    assert_eq!(t.find(a_badge), Err(Error::Revoked));
    assert_eq!(t.find(new_badge), Ok(again));
}

#[test]
fn badges() {
    let t = Tree::new(Spec::everything(1));
    assert_eq!(t.find(t.root_badge()), Ok(0));
    assert_ne!(t.root_badge(), 0, "never 0");
    assert_eq!(grant::split(grant::badge(7, 9)), (7, 9));
    assert_eq!(t.find(0), Err(Error::Unknown), "a badge of 0 is no grant");
    assert_eq!(t.find(grant::badge(NODES as u32, 1)), Err(Error::Unknown));
    assert_eq!(t.find(grant::badge(u32::MAX, 1)), Err(Error::Unknown));
    assert_eq!(t.find(grant::badge(0, 2)), Err(Error::Unknown), "the STOP badge is no grant");
    assert_eq!(t.find(grant::badge(0, 3)), Err(Error::Revoked));
    assert_eq!(t.find(grant::badge(5, 1)), Err(Error::Unknown), "never made");
}

#[test]
fn the_tree_fills() {
    let mut t = Tree::new(Spec::everything(100));
    for _ in 1..NODES {
        t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }).unwrap();
    }
    assert_eq!(t.derive(0, Spec { sockets: 1, ..Spec::everything(0) }), Err(Error::Full));
}

fn arb_spec() -> impl Strategy<Value = Spec> {
    (0u8..32, any::<u32>(), 0u8..=32, any::<(u16, u16)>(), any::<(u16, u16)>(), 0u32..8, 0u16..=128).prop_map(
        |(roles, addr, len, rp, lp, sockets, backlog)| Spec {
            roles,
            remote: Prefix { addr: Ipv4Addr(addr.to_be_bytes()), len },
            remote_ports: Range { lo: rp.0.min(rp.1), hi: rp.0.max(rp.1) },
            local_ports: Range { lo: lp.0.min(lp.1), hi: lp.0.max(lp.1) },
            sockets,
            backlog,
        },
    )
}

proptest! {
    // No flow a child permits is one its parent refuses.
    #[test]
    fn a_child_never_permits_more_than_its_parent(
        parent in arb_spec(), child in arb_spec(),
        role_bit in 0u32..5, remote in any::<u32>(), rport in any::<u16>(), lport in any::<u16>(), eph in any::<bool>(),
    ) {
        let mut t = Tree::new(Spec { sockets: 100, ..parent });
        let Ok((c, _)) = t.derive(0, Spec { sockets: child.sockets.min(100), ..child }) else { return Ok(()); };
        let flow = Flow {
            role: 1 << role_bit,
            remote: Some(Ipv4Addr(remote.to_be_bytes())),
            remote_port: Some(rport),
            local: Some(if eph { Local::Ephemeral } else { Local::Port(lport) }),
        };
        if permits(t.spec(c).unwrap(), &flow) {
            prop_assert!(permits(t.spec(0).unwrap(), &flow));
        }
    }

    #[test]
    fn unpack_never_panics_and_round_trips(words in any::<[u64; 4]>()) {
        if let Ok(spec) = Spec::unpack(words) {
            prop_assert_eq!(Spec::unpack(spec.pack()), Ok(spec));
        }
    }
}

/// Restart (`docs/design-restart.md` 6.2): instance *n* makes generations from
/// its own range, so no badge of one instance is a match in another.
#[test]
fn instances_never_make_the_same_badge_and_refuse_each_others() {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut stale = Vec::new();
    let mut trees: Vec<Tree> = [0u32, 1, 2, 1000, grant::MAX_INSTANCE]
        .into_iter()
        .map(|n| Tree::with_instance(Spec::everything(40), n).unwrap())
        .collect();
    for t in &mut trees {
        // Several rounds of make and revoke reuse the same nodes.
        for _ in 0..3 {
            let (a, badge) = t.derive(0, narrow()).unwrap();
            assert!(seen.insert(badge), "badge {badge:#x} made twice");
            t.revoke(0, a).unwrap();
            stale.push(badge);
        }
        let (_, live) = t.derive(0, narrow()).unwrap();
        assert!(seen.insert(live));
        stale.push(live);
    }
    // Every badge made by another instance (live or revoked) is refused:
    // never `Ok`.
    for (n, t) in trees.iter().enumerate() {
        for (k, badge) in stale.iter().enumerate() {
            if k / 4 != n {
                assert!(matches!(t.find(*badge), Err(Error::Revoked | Error::Unknown)), "instance {n} took badge {k}");
            }
        }
    }
    // The root grant is the same in every instance: it outlives them.
    assert!(trees.iter().all(|t| t.root_badge() == 1 && t.find(1) == Ok(0)));
    assert!(Tree::with_instance(Spec::everything(1), grant::MAX_INSTANCE + 1).is_none());
}

#[test]
fn a_node_retires_at_the_end_of_its_instance_not_into_the_next() {
    let mut a = Tree::with_instance(Spec::everything(10), 3).unwrap();
    let (n, _) = a.derive(0, narrow()).unwrap();
    a.age(n, a.limit());
    assert_eq!(a.limit(), (4u64 << grant::INSTANCE_SHIFT) - 1);
    a.revoke(0, n).unwrap();
    assert!(a.retired(n), "instance 3 does not run into instance 4's range");
    let next = Tree::with_instance(Spec::everything(10), 4).unwrap();
    assert!(a.limit() < next.limit());
}

#[test]
fn the_start_argument_round_trips_for_dhcp_and_static() {
    // DHCP (no address) with an instance that is not 0 is not the argument 0.
    let a = grant::pack_argument([0; 4], 0, 5);
    assert_ne!(a, 0);
    assert_eq!(grant::unpack_argument(a), ([0; 4], [0; 4], 5));
    assert_eq!(grant::unpack_argument(grant::pack_argument([0; 4], 0, 0)).0, [0; 4]);
    let a = grant::pack_argument([10, 0, 2, 15], 2, grant::MAX_INSTANCE);
    assert_eq!(grant::unpack_argument(a), ([10, 0, 2, 15], [10, 0, 2, 2], grant::MAX_INSTANCE));
}

#[test]
fn the_reattach_badge_names_no_grant() {
    use nacre_net::grant::{Error, Tree, REATTACH_BADGE, STOP_BADGE};
    use nacre_net::grant;
    let tree = Tree::new(Spec::everything(0));
    assert_ne!(REATTACH_BADGE, STOP_BADGE);
    assert!(tree.find(REATTACH_BADGE).is_err(), "no grant answers to it");
    assert_eq!(tree.find(STOP_BADGE), Err(Error::Unknown));
    // A grant made and revoked many times never reaches it: only node 0 has
    // an index of 0, and its generation stays 1.
    assert_eq!(grant::split(REATTACH_BADGE), (0, 3));
    assert_eq!(tree.generation(0), 1);
}
