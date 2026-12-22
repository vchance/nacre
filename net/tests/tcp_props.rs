//! Properties of TCP (docs/design-network.md 8.2): nothing panics on any
//! input; the stream that arrives is a faithful prefix of the one sent;
//! blind attackers change nothing; the buffers agree with simple models.

mod tcp_common;
use nacre_net::tcp::buffer::{Assembler, Ring};
use nacre_net::tcp::header::{self, ACK, FIN, Header, RST, SYN};
use nacre_net::tcp::{Config, Listener, Socket, State, SynSlot, Verdict};
use proptest::prelude::*;
use std::collections::VecDeque;
use tcp_common::*;

fn arb_header() -> impl Strategy<Value = Header> {
    (
        any::<u16>(),
        any::<u16>(),
        any::<u32>(),
        any::<u32>(),
        0u8..64,
        any::<u16>(),
        any::<u16>(),
        proptest::option::of(any::<u16>()),
        proptest::option::of(any::<u8>()),
    )
        .prop_map(|(src_port, dst_port, seq, ack, flags, window, urgent, mss, window_scale)| Header {
            src_port,
            dst_port,
            seq,
            ack,
            flags,
            window,
            urgent,
            mss,
            window_scale,
        })
}

fn encode(src: nacre_net::Ipv4Addr, dst: nacre_net::Ipv4Addr, h: &Header, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 100 + payload.len()];
    let n = header::emit(&mut b, src, dst, h, payload).unwrap();
    b.truncate(n);
    b
}

/// A socket put in each state by a short script, so arbitrary input reaches
/// every handler. Returns the sockets' backing stores' owner closure result.
fn in_state<'a>(rx: &'a mut [u8], tx: &'a mut [u8], which: u8, now: u64) -> (Socket<'a>, u32, u32) {
    let mut s = Socket::new(rx, tx, Config::default());
    let mut peer_seq = 7000u32;
    let mut iss = 0u32;
    let mut buf = [0u8; 1500];
    if which == 0 {
        return (s, peer_seq, iss);
    }
    s.connect(now, ep_a(), ep_b(), &KEY).unwrap();
    iss = s.poll_transmit(now, &mut buf).map(|n| header::parse(&buf[..n], A_ADDR, B_ADDR).unwrap().header.seq).unwrap();
    if which == 1 {
        return (s, peer_seq, iss);
    }
    let mut sa = Header { src_port: B_PORT, dst_port: A_PORT, seq: peer_seq, ack: iss.wrapping_add(1), flags: SYN | ACK, window: 5000, mss: Some(500), window_scale: Some(1), urgent: 0 };
    if which == 2 {
        sa.flags = SYN;
        sa.ack = 0;
    }
    s.process(now, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &sa, &[]));
    peer_seq = peer_seq.wrapping_add(1);
    while s.poll_transmit(now, &mut buf).is_some() {}
    if which >= 4 {
        s.send_slice(&[1u8; 2000]);
        while s.poll_transmit(now, &mut buf).is_some() {}
    }
    let peer_ack = iss.wrapping_add(1);
    let seg = |flags, seq: u32, ack: u32| Header { src_port: B_PORT, dst_port: A_PORT, seq, ack, flags, window: 5000, ..Header::default() };
    match which {
        5 => {
            s.close();
            while s.poll_transmit(now, &mut buf).is_some() {}
        }
        6 => {
            s.process(now, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &seg(FIN | ACK, peer_seq, peer_ack), &[]));
            peer_seq = peer_seq.wrapping_add(1);
        }
        7 => {
            s.close();
            while s.poll_transmit(now, &mut buf).is_some() {}
            s.process(now, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &seg(FIN | ACK, peer_seq, peer_ack.wrapping_add(2001)), &[]));
        }
        _ => {}
    }
    (s, peer_seq, iss)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Raw bytes, structured segments with good checksums, in every state,
    /// at any time: no panic, and every segment the socket then emits parses.
    #[test]
    fn socket_never_panics(
        which in 0u8..9,
        times in proptest::collection::vec(any::<u64>(), 1..4),
        raw in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..80), 0..6),
        segs in proptest::collection::vec((arb_header(), proptest::collection::vec(any::<u8>(), 0..300), any::<bool>()), 0..12),
        reads in proptest::collection::vec(0usize..500, 0..4),
        rx_size in 0usize..2000,
        tx_size in 0usize..2000,
    ) {
        let rx_len = rx_size.max(100);
        let mut rx = vec![0u8; rx_len];
        let mut tx = vec![0u8; tx_size.max(100)];
        let (mut s, peer_seq, _) = in_state(&mut rx, &mut tx, which, 100);
        let mut buf = [0u8; 1500];
        let mut small = [0u8; 21];
        for r in &raw {
            let _ = s.process(100, B_ADDR, A_ADDR, r);
        }
        for (i, (h, payload, aim)) in segs.iter().enumerate() {
            let mut h = *h;
            if *aim {
                h.src_port = B_PORT;
                h.dst_port = A_PORT;
                h.seq = peer_seq.wrapping_add(h.seq % 64).wrapping_sub(h.seq % 7);
            }
            let now = times[i % times.len()];
            let _ = s.process(now, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &h, payload));
            while let Some(n) = s.poll_transmit(now, &mut buf) {
                prop_assert!(header::parse(&buf[..n], A_ADDR, B_ADDR).is_ok());
            }
            let _ = s.poll_transmit(now, &mut small);
            let _ = s.poll_at();
            if let Some(r) = reads.get(i) {
                let mut out = vec![0u8; *r];
                let _ = s.recv_slice(&mut out);
                let _ = s.send_slice(&out);
            }
            prop_assert!(s.ooo_blocks() <= 4);
            prop_assert!(s.recv_queued() <= rx_len);
        }
        for &t in &times {
            while s.poll_transmit(t, &mut buf).is_some() {}
        }
        s.close();
        s.abort();
        while s.poll_transmit(u64::MAX, &mut buf).is_some() {}
    }

    #[test]
    fn listener_never_panics(
        raw in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..80), 0..6),
        segs in proptest::collection::vec((arb_header(), proptest::collection::vec(any::<u8>(), 0..100), any::<u64>()), 0..40),
        slots in 0usize..6,
    ) {
        let mut store = vec![SynSlot::EMPTY; slots];
        let mut l = Listener::new(ep_b(), KEY, &mut store, 5000);
        let mut buf = [0u8; 100];
        for r in &raw {
            let _ = l.process(5, A_ADDR, B_ADDR, r);
        }
        for (mut h, payload, now) in segs {
            h.dst_port = B_PORT;
            h.src_port %= 4;
            let _ = l.process(now, A_ADDR, B_ADDR, &encode(A_ADDR, B_ADDR, &h, &payload));
            prop_assert!(l.in_use() <= slots);
            while l.poll_transmit(now, &mut buf).is_some() {}
            let _ = l.accept();
            let _ = l.poll_at();
        }
    }

    #[test]
    fn parse_and_reply_reset_never_panic(data in proptest::collection::vec(any::<u8>(), 0..200), cut in 0usize..200) {
        let _ = header::parse(&data, A_ADDR, B_ADDR);
        let mut out = vec![0u8; cut];
        let _ = nacre_net::tcp::reply_reset(A_ADDR, B_ADDR, &data, &mut out);
    }

    #[test]
    fn header_round_trips(h in arb_header(), payload in proptest::collection::vec(any::<u8>(), 0..200)) {
        let mut h = h;
        h.flags &= 0x3f;
        h.window_scale = h.window_scale.map(|s| s.min(14));
        let b = encode(A_ADDR, B_ADDR, &h, &payload);
        let seg = header::parse(&b, A_ADDR, B_ADDR).unwrap();
        prop_assert_eq!(seg.header, h);
        prop_assert_eq!(seg.payload, &payload[..]);
        // Any single bit flip is caught.
        let mut bad = b.clone();
        let bit = (h.seq as usize) % (bad.len() * 8);
        bad[bit / 8] ^= 1 << (bit % 8);
        prop_assert!(header::parse(&bad, A_ADDR, B_ADDR).map(|s| s != seg).unwrap_or(true));
    }

    /// Whatever the link does, what arrives is a prefix of what was sent, in
    /// order, and no buffer overflows. The connection may fail (the link may
    /// be hopeless); it may not lie.
    #[test]
    fn delivered_stream_is_a_faithful_prefix(
        seed in any::<u64>(),
        a_to_b in 0usize..20_000,
        b_to_a in 0usize..20_000,
        loss in 0u32..250,
        dup in 0u32..100,
        corrupt in 0u32..30,
        reorder in 0u32..500,
        delay in 1u64..200,
        limit in 4usize..64,
        bufs in (16usize..70_000, 16usize..70_000, 16usize..70_000, 16usize..70_000),
        mss in (60u16..1461, 60u16..1461),
        nodelay in any::<bool>(),
        chunk in 1usize..5000,
    ) {
        let mut p = Params::clean(seed, a_to_b, b_to_a);
        p.link = LinkCfg { loss, dup, corrupt, reorder, reorder_ms: 60, delay_ms: delay, jitter_ms: delay / 2, limit };
        (p.rx_a, p.tx_a, p.rx_b, p.tx_b) = bufs;
        (p.mss_a, p.mss_b) = mss;
        p.nodelay = nodelay;
        p.chunk = chunk;
        p.max_ms = 3_600_000;
        match run(&p) {
            Ok(_) => {}
            Err(e) => prop_assert!(
                e.starts_with("connection failed") || e.starts_with("too slow"),
                "{e}"
            ),
        }
    }

    /// An attacker who cannot see the connection: random segments from the
    /// peer's address and ports. None outside the receive window delivers
    /// data, and none ends the connection unless it is a reset at exactly
    /// the next expected number.
    #[test]
    fn blind_injection_changes_nothing(
        h in arb_header(),
        payload in proptest::collection::vec(any::<u8>(), 0..400),
        offset in prop_oneof![(-(1i64 << 31)..-1000), (21_000i64..(1 << 31))],
    ) {
        let mut rx = vec![0u8; 20_000];
        let mut tx = vec![0u8; 20_000];
        let (mut s, peer_seq, _) = in_state(&mut rx, &mut tx, 3, 50);
        let mut h = h;
        h.src_port = B_PORT;
        h.dst_port = A_PORT;
        h.seq = peer_seq.wrapping_add(offset as u32);
        let before = (s.state(), s.recv_queued(), s.ooo_blocks());
        let _ = s.process(60, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &h, &payload));
        prop_assert_eq!((s.state(), s.recv_queued(), s.ooo_blocks()), before);
        prop_assert!(s.error().is_none());
    }

    /// In the window but not exact, a RST or SYN costs the connection nothing.
    #[test]
    fn in_window_rst_and_syn_never_close(delta in 1u32..20_000, syn in any::<bool>()) {
        let mut rx = vec![0u8; 20_000];
        let mut tx = vec![0u8; 20_000];
        let (mut s, peer_seq, iss) = in_state(&mut rx, &mut tx, 3, 50);
        let h = Header {
            src_port: B_PORT,
            dst_port: A_PORT,
            seq: peer_seq.wrapping_add(delta),
            ack: iss.wrapping_add(1),
            flags: if syn { SYN } else { RST },
            ..Header::default()
        };
        let _ = s.process(60, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &h, &[]));
        prop_assert_eq!(s.state(), State::Established);
        let mut buf = [0u8; 100];
        let n = s.poll_transmit(60, &mut buf).expect("a challenge ACK");
        let a = header::parse(&buf[..n], A_ADDR, B_ADDR).unwrap().header;
        prop_assert_eq!((a.flags, a.ack), (ACK, peer_seq));
    }

    #[test]
    fn exact_rst_closes(ack in any::<u32>(), window in any::<u16>()) {
        let mut rx = vec![0u8; 20_000];
        let mut tx = vec![0u8; 20_000];
        let (mut s, peer_seq, _) = in_state(&mut rx, &mut tx, 3, 50);
        let h = Header { src_port: B_PORT, dst_port: A_PORT, seq: peer_seq, ack, flags: RST, window, ..Header::default() };
        prop_assert_eq!(s.process(60, B_ADDR, A_ADDR, &encode(B_ADDR, A_ADDR, &h, &[])), Verdict::Handled);
        prop_assert_eq!(s.state(), State::Closed);
    }

    #[test]
    fn ring_matches_a_queue(ops in proptest::collection::vec((0u8..4, proptest::collection::vec(any::<u8>(), 0..40), 0usize..40), 0..60), cap in 0usize..64) {
        let mut store = vec![0u8; cap];
        let mut r = Ring::new(&mut store);
        let mut model: VecDeque<u8> = VecDeque::new();
        for (op, data, n) in ops {
            match op {
                0 => {
                    let took = r.enqueue(&data);
                    prop_assert_eq!(took, data.len().min(cap - model.len()));
                    model.extend(&data[..took]);
                }
                1 => {
                    let mut out = vec![0u8; n];
                    let got = r.dequeue(&mut out);
                    prop_assert_eq!(got, n.min(model.len()));
                    for b in &out[..got] {
                        prop_assert_eq!(Some(*b), model.pop_front());
                    }
                }
                2 => {
                    let mut out = vec![0u8; n];
                    let at = data.len();
                    let got = r.peek_at(at, &mut out);
                    prop_assert_eq!(got, if at >= model.len() { 0 } else { n.min(model.len() - at) });
                    for (i, b) in out[..got].iter().enumerate() {
                        prop_assert_eq!(Some(b), model.get(at + i));
                    }
                }
                _ => {
                    r.discard(n);
                    for _ in 0..n.min(model.len()) {
                        model.pop_front();
                    }
                }
            }
            prop_assert_eq!(r.len(), model.len());
            prop_assert_eq!(r.free(), cap - model.len());
        }
    }

    /// Out-of-order writes through the ring and the assembler reassemble to
    /// the stream, whatever the order, with the holes limit respected.
    #[test]
    fn assembler_reassembles(order in proptest::collection::vec(0usize..16, 1..80), cap in 64usize..300) {
        let stream: Vec<u8> = (0..cap).map(|i| (i * 7) as u8).collect();
        let piece = cap / 16;
        let mut store = vec![0u8; cap];
        let mut r = Ring::new(&mut store);
        let mut a = Assembler::new();
        let mut next = 0usize; // bytes in order
        let mut seen = [false; 16];
        for k in order {
            let (s, e) = (k * piece, (k + 1) * piece);
            if e <= next { continue; }
            let off = s.saturating_sub(next);
            let from = s.max(next);
            if s <= next {
                let n = r.enqueue(&stream[from..e]);
                next += n;
                next += { let m = a.advance(n); r.extend(m); m };
            } else if a.add(off, e - next) {
                r.write_at(r.len() + off, &stream[from..e]);
            }
            prop_assert!(a.count() <= 4);
            seen[k] = true;
        }
        let mut got = vec![0u8; next];
        prop_assert_eq!(r.peek_at(0, &mut got), next);
        prop_assert_eq!(&got[..], &stream[..next]);
    }
}

#[test]
fn syn_flood_leaves_only_the_bounded_queue() {
    let mut store = [SynSlot::EMPTY; 8];
    let mut l = Listener::new(ep_b(), KEY, &mut store, 5000);
    let mut buf = [0u8; 100];
    for i in 0..5000u32 {
        let h = Header { src_port: (i % 60000 + 1) as u16, dst_port: B_PORT, seq: i, flags: SYN, window: 100, ..Header::default() };
        let v = l.process(u64::from(i), nacre_net::Ipv4Addr([i as u8, 1, 2, 3]), B_ADDR, &encode(nacre_net::Ipv4Addr([i as u8, 1, 2, 3]), B_ADDR, &h, &[]));
        assert!(matches!(v, Verdict::Handled | Verdict::Dropped));
        assert!(l.in_use() <= 8);
        while l.poll_transmit(u64::from(i), &mut buf).is_some() {}
    }
    // A full backlog of half-open slots gives up its oldest to each new SYN.
    assert!(l.syn_dropped() + l.syn_evicted() > 4000);
    let _ = FIN;
}
