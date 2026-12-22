//! One test per transition or rule of the TCP state machine, driven with
//! hand-made segments (RFC 9293 3.10, RFC 5681, 5961, 6298, 6582).

mod tcp_common;
use nacre_net::tcp::header::{self, ACK, FIN, Header, PSH, RST, SYN};
use nacre_net::tcp::{self, Config, ConnectionError, Endpoint, IsnKey, Listener, Socket, State, SynSlot, Verdict};
use nacre_net::Ipv4Addr;
use tcp_common::*;

const PEER_ISS: u32 = 5000;

fn bytes(h: &Header, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 80 + payload.len()];
    let n = header::emit(&mut b, B_ADDR, A_ADDR, h, payload).unwrap();
    b.truncate(n);
    b
}

fn hdr(seq: u32, ack: u32, flags: u8, window: u16) -> Header {
    Header { src_port: B_PORT, dst_port: A_PORT, seq, ack, flags, window, ..Header::default() }
}

/// Everything the socket will send now.
fn drain(s: &mut Socket<'_>, now: u64) -> Vec<(Header, Vec<u8>)> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1500];
    while let Some(n) = s.poll_transmit(now, &mut buf) {
        let seg = header::parse(&buf[..n], A_ADDR, B_ADDR).expect("own segment parses");
        out.push((seg.header, seg.payload.to_vec()));
        assert!(out.len() < 1000, "poll_transmit does not end");
    }
    out
}

fn feed(s: &mut Socket<'_>, now: u64, h: &Header, payload: &[u8]) -> Verdict {
    s.process(now, B_ADDR, A_ADDR, &bytes(h, payload))
}

/// The peer's side of a connection a test drives by hand.
struct Peer {
    seq: u32,
    /// What the peer acknowledges: the socket's next sequence number.
    ack: u32,
    window: u16,
}

impl Peer {
    fn h(&self, flags: u8) -> Header {
        hdr(self.seq, self.ack, flags | ACK, self.window)
    }
    fn data(&mut self, s: &mut Socket<'_>, now: u64, payload: &[u8]) -> Verdict {
        let h = self.h(PSH);
        self.seq = self.seq.wrapping_add(payload.len() as u32);
        feed(s, now, &h, payload)
    }
    fn ack_to(&mut self, s: &mut Socket<'_>, now: u64, ack: u32) -> Verdict {
        self.ack = ack;
        feed(s, now, &self.h(0), &[])
    }
}

/// Opens a connection actively and completes it: peer MSS 1000, scale 2,
/// window 8000 (so 32000 once scaled).
fn open<'a>(rx: &'a mut [u8], tx: &'a mut [u8], cfg: Config) -> (Socket<'a>, Peer, u32) {
    let mut s = Socket::new(rx, tx, cfg);
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let syn = drain(&mut s, 0);
    assert_eq!(syn.len(), 1);
    let iss = syn[0].0.seq;
    let mut synack = hdr(PEER_ISS, iss.wrapping_add(1), SYN | ACK, 20_000);
    synack.mss = Some(1000);
    synack.window_scale = Some(2);
    assert_eq!(feed(&mut s, 10, &synack, &[]), Verdict::Handled);
    assert_eq!(s.state(), State::Established);
    let acks = drain(&mut s, 10);
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].0.flags, ACK);
    assert_eq!(acks[0].0.ack, PEER_ISS + 1);
    (s, Peer { seq: PEER_ISS + 1, ack: iss.wrapping_add(1), window: 8000 }, iss)
}

fn bufs() -> (Vec<u8>, Vec<u8>) {
    (vec![0u8; 20_000], vec![0u8; 20_000])
}

// ---- opening ----

#[test]
fn active_open_sends_syn_with_options_and_isn_from_key() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    assert_eq!(s.state(), State::Closed);
    s.connect(1234, ep_a(), ep_b(), &KEY).unwrap();
    assert_eq!(s.state(), State::SynSent);
    let out = drain(&mut s, 1234);
    let h = out[0].0;
    assert_eq!(h.flags, SYN);
    assert_eq!(h.mss, Some(1460));
    assert_eq!(h.window_scale, Some(0)); // 20 000 bytes need no shift
    assert_eq!(h.window, 20_000);
    assert_eq!(h.seq, tcp::isn(&KEY, ep_a(), ep_b(), 1234).0);
    assert_eq!(s.connect(0, ep_a(), ep_b(), &KEY), Err(tcp::Error::InvalidState));
}

#[test]
fn connect_refuses_port_zero_and_empty_buffers() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    assert_eq!(s.connect(0, Endpoint { addr: A_ADDR, port: 0 }, ep_b(), &KEY), Err(tcp::Error::InvalidArgument));
    let mut s = Socket::new(&mut [], &mut [], Config::default());
    assert_eq!(s.connect(0, ep_a(), ep_b(), &KEY), Err(tcp::Error::InvalidArgument));
}

#[test]
fn isn_depends_on_key_tuple_and_clock() {
    let a = tcp::isn(&KEY, ep_a(), ep_b(), 0);
    assert_eq!(a, tcp::isn(&KEY, ep_a(), ep_b(), 0));
    assert_ne!(a, tcp::isn(&IsnKey([8; 16]), ep_a(), ep_b(), 0));
    assert_ne!(a, tcp::isn(&KEY, ep_b(), ep_a(), 0));
    assert_ne!(a, tcp::isn(&KEY, ep_a(), Endpoint { addr: B_ADDR, port: 81 }, 0));
    // 250 ticks of 4 us in a millisecond.
    assert_eq!(tcp::isn(&KEY, ep_a(), ep_b(), 10).0.wrapping_sub(a.0), 2500);
}

#[test]
fn syn_sent_to_established_honours_peer_options() {
    let (mut rx, mut tx) = bufs();
    let (mut s, _, _) = open(&mut rx, &mut tx, Config::default());
    // Peer MSS 1000: a 5000 byte write goes out in 1000 byte segments.
    assert_eq!(s.send_slice(&[1u8; 5000]), 5000);
    let out = drain(&mut s, 20);
    assert_eq!(out.len(), 5);
    assert!(out.iter().all(|(_, p)| p.len() == 1000));
}

#[test]
fn syn_sent_bad_ack_is_answered_with_rst_and_ignored() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let iss = drain(&mut s, 0)[0].0.seq;
    let bad = hdr(PEER_ISS, iss.wrapping_add(7), SYN | ACK, 1000);
    assert_eq!(feed(&mut s, 1, &bad, &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::SynSent);
    let out = drain(&mut s, 1);
    assert_eq!(out[0].0.flags, RST);
    assert_eq!(out[0].0.seq, iss.wrapping_add(7));
}

#[test]
fn syn_sent_rst_with_good_ack_refuses_without_good_ack_is_ignored() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let iss = drain(&mut s, 0)[0].0.seq;
    assert_eq!(feed(&mut s, 1, &hdr(0, 0, RST, 0), &[]), Verdict::Dropped);
    assert_eq!(feed(&mut s, 1, &hdr(0, iss.wrapping_add(9), RST | ACK, 0), &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::SynSent);
    assert_eq!(feed(&mut s, 1, &hdr(0, iss.wrapping_add(1), RST | ACK, 0), &[]), Verdict::Handled);
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), Some(ConnectionError::Refused));
}

#[test]
fn syn_retransmits_with_backoff_then_times_out() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config { syn_retries: 3, ..Config::default() });
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let mut times = vec![];
    let mut now = 0;
    while s.state() == State::SynSent {
        if !drain(&mut s, now).is_empty() {
            times.push(now);
        }
        match s.poll_at() {
            Some(t) => now = t,
            None => break,
        }
    }
    // 1 s initial RTO, doubling.
    assert_eq!(times, vec![0, 1000, 3000, 7000]);
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), Some(ConnectionError::TimedOut));
}

#[test]
fn simultaneous_open() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let iss = drain(&mut s, 0)[0].0.seq;
    // The peer's own SYN crosses ours.
    let mut syn = hdr(PEER_ISS, 0, SYN, 8000);
    syn.mss = Some(1200);
    assert_eq!(feed(&mut s, 5, &syn, &[]), Verdict::Handled);
    assert_eq!(s.state(), State::SynReceived);
    let out = drain(&mut s, 5);
    assert_eq!(out[0].0.flags, SYN | ACK);
    assert_eq!(out[0].0.seq, iss);
    assert_eq!(out[0].0.ack, PEER_ISS + 1);
    // Their SYN-ACK to our SYN arrives.
    let mut synack = hdr(PEER_ISS, iss.wrapping_add(1), SYN | ACK, 8000);
    synack.mss = Some(1200);
    assert_eq!(feed(&mut s, 9, &synack, &[]), Verdict::Handled);
    assert_eq!(s.state(), State::Established);
}

#[test]
fn simultaneous_open_completed_by_plain_ack() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let iss = drain(&mut s, 0)[0].0.seq;
    assert_eq!(feed(&mut s, 5, &hdr(PEER_ISS, 0, SYN, 8000), &[]), Verdict::Handled);
    drain(&mut s, 5);
    assert_eq!(feed(&mut s, 9, &hdr(PEER_ISS + 1, iss.wrapping_add(1), ACK, 8000), &[]), Verdict::Handled);
    assert_eq!(s.state(), State::Established);
}

#[test]
fn syn_received_with_bad_ack_gets_rst_and_stays() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let iss = drain(&mut s, 0)[0].0.seq;
    feed(&mut s, 5, &hdr(PEER_ISS, 0, SYN, 8000), &[]);
    drain(&mut s, 5);
    assert_eq!(feed(&mut s, 6, &hdr(PEER_ISS + 1, iss.wrapping_add(50), ACK, 8000), &[]), Verdict::Dropped);
    let out = drain(&mut s, 6);
    assert_eq!(out[0].0.flags, RST);
    assert_eq!(s.state(), State::SynReceived);
}

// ---- the listener ----

fn lh(seq: u32, ack: u32, flags: u8) -> Header {
    Header { src_port: A_PORT, dst_port: B_PORT, seq, ack, flags, window: 4000, ..Header::default() }
}

fn lbytes(h: &Header) -> Vec<u8> {
    let mut b = vec![0u8; 80];
    let n = header::emit(&mut b, A_ADDR, B_ADDR, h, &[]).unwrap();
    b.truncate(n);
    b
}

fn lfeed(l: &mut Listener<'_>, now: u64, h: &Header) -> Verdict {
    l.process(now, A_ADDR, B_ADDR, &lbytes(h))
}

fn syn_from(port: u16) -> Header {
    Header { src_port: port, mss: Some(900), window_scale: Some(3), ..lh(100, 0, SYN) }
}

#[test]
fn passive_open_via_listener_then_accept() {
    let mut slots = [SynSlot::EMPTY; 4];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    assert_eq!(lfeed(&mut l, 0, &syn_from(A_PORT)), Verdict::Handled);
    let mut buf = [0u8; 100];
    let (to, n) = l.poll_transmit(0, &mut buf).unwrap();
    assert_eq!(to, ep_a());
    let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    assert_eq!(sa.flags, SYN | ACK);
    assert_eq!(sa.ack, 101);
    assert_eq!(sa.seq, tcp::isn(&KEY, ep_b(), ep_a(), 0).0);
    assert_eq!(sa.mss, Some(1460));
    assert!(sa.window_scale.is_some());
    assert!(l.poll_transmit(0, &mut buf).is_none());
    assert!(l.accept().is_none());
    assert_eq!(lfeed(&mut l, 5, &lh(101, sa.seq.wrapping_add(1), ACK)), Verdict::Handled);
    let acc = l.accept().unwrap();
    assert_eq!(l.in_use(), 0);
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.accept(5, ep_b(), &acc).unwrap();
    assert_eq!(s.state(), State::Established);
    assert_eq!(s.remote(), ep_a());
    // The peer's MSS 900 governs what we send.
    s.send_slice(&[0u8; 3000]);
    let mut out = vec![0u8; 1500];
    let n = s.poll_transmit(6, &mut out).unwrap();
    assert_eq!(header::parse(&out[..n], B_ADDR, A_ADDR).unwrap().payload.len(), 900);
}

#[test]
fn listener_without_window_scale_from_peer_sends_none() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 1 << 20);
    let mut syn = syn_from(A_PORT);
    syn.window_scale = None;
    lfeed(&mut l, 0, &syn);
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    assert_eq!(sa.window_scale, None);
    assert_eq!(sa.window, 65535);
}

#[test]
fn listener_backlog_is_bounded_and_unsolicited_segments_leave_no_state() {
    let mut slots = [SynSlot::EMPTY; 2];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    assert_eq!(lfeed(&mut l, 0, &syn_from(1001)), Verdict::Handled);
    assert_eq!(lfeed(&mut l, 0, &syn_from(1002)), Verdict::Handled);
    // A full backlog gives up its oldest half-open slot to a new SYN.
    assert_eq!(lfeed(&mut l, 0, &syn_from(1003)), Verdict::Handled);
    assert_eq!((l.in_use(), l.syn_dropped(), l.syn_evicted()), (2, 0, 1));
    // Strays: ACKs, FINs, data, RSTs for nobody.
    for port in 2000..2100 {
        let h = Header { src_port: port, ..lh(1, 1, ACK) };
        assert_eq!(lfeed(&mut l, 1, &h), Verdict::NoSuchConnection);
        let h = Header { src_port: port, ..lh(1, 1, FIN | ACK) };
        assert_eq!(lfeed(&mut l, 1, &h), Verdict::NoSuchConnection);
        let h = Header { src_port: port, ..lh(1, 0, RST) };
        assert_eq!(lfeed(&mut l, 1, &h), Verdict::Dropped);
    }
    assert_eq!(l.in_use(), 2);
    // Another port or address is not ours.
    let other = Header { dst_port: 81, ..syn_from(1004) };
    assert_eq!(lfeed(&mut l, 1, &other), Verdict::Dropped);
}

#[test]
fn listener_retransmits_synack_then_gives_up() {
    let mut slots = [SynSlot::EMPTY; 4];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let mut times = vec![];
    let mut now = 0;
    loop {
        while l.poll_transmit(now, &mut buf).is_some() {
            times.push(now);
        }
        match l.poll_at() {
            Some(t) => now = t,
            None => break,
        }
        assert!(now < 1_000_000);
    }
    assert_eq!(times, vec![0, 1000, 3000, 7000, 15_000, 31_000]);
    assert_eq!(l.in_use(), 0);
}

#[test]
fn listener_retransmitted_syn_gets_the_same_synack_and_wrong_acks_are_reset() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let first = buf[..n].to_vec();
    assert_eq!(lfeed(&mut l, 300, &syn_from(A_PORT)), Verdict::Handled);
    let (_, n) = l.poll_transmit(300, &mut buf).unwrap();
    assert_eq!(&buf[..n], &first[..]);
    // A different ISN from the same peer is not a retransmission.
    let mut other = syn_from(A_PORT);
    other.seq = 999;
    assert_eq!(lfeed(&mut l, 301, &other), Verdict::Dropped);
    // A wrong ack gets a reset; the slot is kept.
    assert_eq!(lfeed(&mut l, 302, &lh(101, 12345, ACK)), Verdict::NoSuchConnection);
    assert_eq!(l.in_use(), 1);
}

#[test]
fn listener_rst_must_be_at_the_next_sequence_number() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    lfeed(&mut l, 0, &lh(150, 0, RST));
    assert_eq!(l.in_use(), 1);
    lfeed(&mut l, 0, &lh(101, 0, RST));
    assert_eq!(l.in_use(), 0);
}

#[test]
fn listener_completed_connection_not_accepted_expires() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let iss = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header.seq;
    lfeed(&mut l, 5, &lh(101, iss.wrapping_add(1), ACK));
    assert_eq!(l.in_use(), 1);
    // Data meanwhile is not an error (the peer will retransmit it).
    assert_eq!(lfeed(&mut l, 6, &lh(101, iss.wrapping_add(1), ACK)), Verdict::Dropped);
    assert!(l.poll_transmit(70_000, &mut buf).is_none());
    assert_eq!(l.in_use(), 0);
}

// ---- data ----

#[test]
fn in_order_data_is_acked_after_two_segments_or_the_delay() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, _) = open(&mut rx, &mut tx, Config::default());
    peer.data(&mut s, 100, &[1u8; 100]);
    assert!(drain(&mut s, 100).is_empty(), "one small segment is acked late");
    assert_eq!(s.poll_at(), Some(140));
    assert!(drain(&mut s, 139).is_empty());
    let out = drain(&mut s, 140);
    assert_eq!(out[0].0.ack, PEER_ISS + 1 + 100);
    // Two segments of the MSS (1000: the smaller of ours and theirs) at once.
    peer.data(&mut s, 200, &[2u8; 1000]);
    assert!(drain(&mut s, 200).is_empty());
    peer.data(&mut s, 201, &[3u8; 1000]);
    let out = drain(&mut s, 201);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.ack, PEER_ISS + 1 + 2100);
    let mut got = [0u8; 4000];
    assert_eq!(s.recv_slice(&mut got), 2100);
    assert_eq!(&got[..100], &[1u8; 100][..]);
}

#[test]
fn out_of_order_data_is_held_acked_at_once_and_delivered_in_order() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    let base = peer.seq;
    // Segments 2 and 3 first.
    let seg = |s: &mut Socket<'_>, k: u32| {
        let h = hdr(base + k * 100, peer.ack, ACK, 8000);
        feed(s, 50, &h, &[k as u8; 100])
    };
    seg(&mut s, 2);
    let out = drain(&mut s, 50);
    assert_eq!(out.len(), 1, "an immediate duplicate ACK");
    assert_eq!(out[0].0.ack, base);
    seg(&mut s, 4);
    seg(&mut s, 3);
    assert_eq!(s.ooo_blocks(), 1, "3 joins 2 and 4");
    drain(&mut s, 50);
    assert_eq!(s.recv_queued(), 0);
    seg(&mut s, 0);
    seg(&mut s, 1);
    let out = drain(&mut s, 50);
    assert_eq!(out.last().unwrap().0.ack, base + 500, "the hole fill acks everything");
    assert_eq!(s.ooo_blocks(), 0);
    let mut got = [0u8; 600];
    assert_eq!(s.recv_slice(&mut got), 500);
    for k in 0..5usize {
        assert!(got[k * 100..k * 100 + 100].iter().all(|&b| b == k as u8));
    }
}

#[test]
fn at_most_four_out_of_order_blocks() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    let base = peer.seq;
    for k in 0..8u32 {
        let h = hdr(base + 100 + k * 200, peer.ack, ACK, 8000);
        feed(&mut s, 5, &h, &[9u8; 100]);
        assert!(s.ooo_blocks() <= 4);
    }
    assert_eq!(s.ooo_blocks(), 4);
}

#[test]
fn old_and_duplicate_data_is_acked_and_not_delivered_twice() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, _) = open(&mut rx, &mut tx, Config::default());
    let at = peer.seq;
    peer.data(&mut s, 5, b"hello");
    drain(&mut s, 100);
    let h = hdr(at, peer.ack, ACK, 8000);
    feed(&mut s, 200, &h, b"hello");
    let out = drain(&mut s, 200);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.ack, at + 5);
    // Overlapping: 3 old bytes and 4 new.
    feed(&mut s, 300, &hdr(at + 2, peer.ack, ACK, 8000), b"lloXY!!");
    let mut got = [0u8; 20];
    let n = s.recv_slice(&mut got);
    assert_eq!(&got[..n], b"helloXY!!");
}

#[test]
fn data_beyond_the_window_is_cut() {
    let mut rx = vec![0u8; 100];
    let mut tx = vec![0u8; 1000];
    let (mut s, mut peer, _) = open(&mut rx, &mut tx, Config { mss: 1400, ..Config::default() });
    // The window announced in the handshake ACK was 100.
    peer.data(&mut s, 5, &[7u8; 300]);
    assert_eq!(s.recv_queued(), 100);
    let out = drain(&mut s, 5);
    assert_eq!(out.last().unwrap().0.window, 0);
    // Zero window: more data is refused and acked again.
    assert_eq!(peer.data(&mut s, 6, &[7u8; 10]), Verdict::Dropped);
    assert_eq!(s.recv_queued(), 100);
}

#[test]
fn reading_reopens_the_window_with_an_update() {
    let mut rx = vec![0u8; 4000];
    let mut tx = vec![0u8; 1000];
    let (mut s, mut peer, _) = open(&mut rx, &mut tx, Config::default());
    peer.data(&mut s, 5, &[1u8; 1000]);
    peer.data(&mut s, 5, &[1u8; 1000]);
    let out = drain(&mut s, 5);
    assert_eq!(out.last().unwrap().0.window, 2000);
    let mut sink = [0u8; 2000];
    s.recv_slice(&mut sink);
    let out = drain(&mut s, 6);
    assert_eq!(out.len(), 1, "a window update");
    assert_eq!(out[0].0.window, 4000);
}

// ---- closing ----

#[test]
fn active_close_through_fin_wait_and_time_wait() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(b"bye");
    s.close();
    assert_eq!(s.state(), State::FinWait1);
    assert_eq!(s.send_slice(b"more"), 0);
    let out = drain(&mut s, 20);
    assert_eq!(out[0].1, b"bye");
    assert_eq!(out[0].0.flags & FIN, FIN);
    let fin_end = iss.wrapping_add(1 + 3 + 1);
    peer.ack_to(&mut s, 30, fin_end);
    assert_eq!(s.state(), State::FinWait2);
    peer.ack = fin_end;
    let mut fin = peer.h(FIN);
    fin.seq = peer.seq;
    assert_eq!(feed(&mut s, 40, &fin, &[]), Verdict::Handled);
    assert_eq!(s.state(), State::TimeWait);
    let out = drain(&mut s, 40);
    assert_eq!(out[0].0.ack, peer.seq + 1);
    // A retransmitted FIN is acked again and restarts the wait.
    assert_eq!(feed(&mut s, 50_000, &fin, &[]), Verdict::Handled);
    assert_eq!(drain(&mut s, 50_000).len(), 1);
    assert_eq!(s.poll_at(), Some(110_000));
    drain(&mut s, 109_999);
    assert_eq!(s.state(), State::TimeWait);
    drain(&mut s, 110_000);
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), None);
}

#[test]
fn passive_close_through_close_wait_and_last_ack() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    let mut fin = peer.h(FIN);
    fin.seq = peer.seq;
    feed(&mut s, 5, &fin, &[]);
    assert_eq!(s.state(), State::CloseWait);
    assert!(s.recv_eof());
    assert_eq!(drain(&mut s, 5)[0].0.ack, peer.seq + 1);
    // We may still send.
    assert_eq!(s.send_slice(b"late"), 4);
    s.close();
    assert_eq!(s.state(), State::LastAck);
    let out = drain(&mut s, 6);
    assert_eq!(out[0].1, b"late");
    assert!(out[0].0.has(FIN));
    peer.seq += 1;
    peer.ack_to(&mut s, 7, iss.wrapping_add(1 + 4 + 1));
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), None);
}

#[test]
fn simultaneous_close() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.close();
    let out = drain(&mut s, 5);
    assert!(out[0].0.has(FIN));
    // Their FIN arrives before the ack of ours.
    let mut fin = peer.h(FIN);
    fin.seq = peer.seq;
    feed(&mut s, 6, &fin, &[]);
    assert_eq!(s.state(), State::Closing);
    peer.seq += 1;
    peer.ack_to(&mut s, 7, iss.wrapping_add(2));
    assert_eq!(s.state(), State::TimeWait);
}

#[test]
fn fin_and_ack_of_our_fin_together_go_straight_to_time_wait() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.close();
    drain(&mut s, 5);
    let fin = hdr(peer.seq, iss.wrapping_add(2), FIN | ACK, 8000);
    feed(&mut s, 6, &fin, &[]);
    assert_eq!(s.state(), State::TimeWait);
}

#[test]
fn fin_ahead_of_missing_data_waits_for_it() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    // FIN after 10 bytes that have not arrived.
    let fin = hdr(peer.seq + 10, peer.ack, FIN | ACK, 8000);
    feed(&mut s, 5, &fin, &[]);
    assert_eq!(s.state(), State::Established);
    // The FIN is remembered; the data that fills the hole brings it in.
    feed(&mut s, 6, &hdr(peer.seq, peer.ack, ACK, 8000), &[3u8; 10]);
    assert_eq!(s.state(), State::CloseWait);
    let out = drain(&mut s, 6);
    assert_eq!(out.last().unwrap().0.ack, peer.seq + 11);
    let mut got = [0u8; 20];
    assert_eq!(s.recv_slice(&mut got), 10);
    assert!(s.recv_eof());
}

#[test]
fn close_in_syn_sent_just_closes_and_abort_sends_a_reset() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    drain(&mut s, 0);
    s.close();
    assert_eq!(s.state(), State::Closed);

    let (mut s, peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(b"x");
    s.abort();
    let out = drain(&mut s, 5);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.flags & RST, RST);
    assert_eq!(out[0].0.seq, iss.wrapping_add(1));
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), Some(ConnectionError::Reset));
    let _ = peer;
}

// ---- RFC 5961 ----

#[test]
fn rst_at_the_exact_sequence_number_resets() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    assert_eq!(feed(&mut s, 5, &hdr(peer.seq, 0, RST, 0), &[]), Verdict::Handled);
    assert_eq!(s.state(), State::Closed);
    assert_eq!(s.error(), Some(ConnectionError::Reset));
}

#[test]
fn rst_in_window_but_not_exact_gets_a_challenge_ack_only() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    assert_eq!(feed(&mut s, 5, &hdr(peer.seq + 500, 0, RST, 0), &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::Established);
    let out = drain(&mut s, 5);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0.flags, ACK);
    assert_eq!(out[0].0.ack, peer.seq);
}

#[test]
fn rst_out_of_window_is_ignored_silently() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    assert_eq!(feed(&mut s, 5, &hdr(peer.seq.wrapping_add(1 << 30), 0, RST, 0), &[]), Verdict::Dropped);
    assert_eq!(feed(&mut s, 5, &hdr(peer.seq.wrapping_sub(5000), 0, RST, 0), &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::Established);
    assert!(drain(&mut s, 5).is_empty());
}

#[test]
fn syn_in_an_established_connection_gets_a_challenge_ack_not_a_reset() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    for seq in [peer.seq, peer.seq + 10, 77] {
        feed(&mut s, 5, &hdr(seq, 0, SYN, 100), &[]);
        assert_eq!(s.state(), State::Established);
    }
    let out = drain(&mut s, 5);
    assert!(out.iter().all(|(h, _)| h.flags == ACK));
    assert!(!out.is_empty());
}

#[test]
fn ack_beyond_what_was_sent_or_far_behind_is_challenged() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 500]);
    drain(&mut s, 5);
    // Acknowledges data never sent: dropped, challenged, no state change.
    assert_eq!(peer.ack_to(&mut s, 6, iss.wrapping_add(1 + 600)), Verdict::Dropped);
    assert_eq!(s.send_queued(), 500);
    assert_eq!(drain(&mut s, 6).len(), 1);
    // Far behind snd.una - max.snd.wnd (32 000 here).
    assert_eq!(peer.ack_to(&mut s, 7, iss.wrapping_sub(100_000)), Verdict::Dropped);
    assert_eq!(drain(&mut s, 7).len(), 1);
    // Behind snd.una but within the window: tolerated, nothing changes.
    peer.ack_to(&mut s, 8, iss);
    assert_eq!(s.send_queued(), 500);
    // The real ack still works.
    peer.ack_to(&mut s, 9, iss.wrapping_add(501));
    assert_eq!(s.send_queued(), 0);
}

#[test]
fn challenge_acks_are_limited_to_100_a_second() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    let mut sent = 0;
    for i in 0..300u64 {
        feed(&mut s, 10_000 + i, &hdr(peer.seq + 1, 0, SYN, 0), &[]);
        sent += drain(&mut s, 10_000 + i).len();
    }
    assert_eq!(sent, 100);
    // A second later it opens again.
    feed(&mut s, 11_500, &hdr(peer.seq + 1, 0, SYN, 0), &[]);
    assert_eq!(drain(&mut s, 11_500).len(), 1);
}

#[test]
fn blind_data_injection_outside_the_window_is_refused() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    for seq in [peer.seq.wrapping_sub(100_000), peer.seq.wrapping_add(1 << 20), peer.seq.wrapping_add(1 << 31)] {
        assert_eq!(feed(&mut s, 5, &hdr(seq, peer.ack, ACK, 8000), &[0xee; 50]), Verdict::Dropped);
    }
    assert_eq!(s.recv_queued(), 0);
    assert_eq!(s.ooo_blocks(), 0);
}

#[test]
fn segments_for_another_connection_or_with_a_bad_checksum_are_dropped() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    let h = hdr(peer.seq, peer.ack, ACK, 8000);
    let good = bytes(&h, b"data");
    let mut bad = good.clone();
    bad[22] ^= 0x01;
    assert_eq!(s.process(5, B_ADDR, A_ADDR, &bad), Verdict::Dropped);
    assert_eq!(s.process(5, Ipv4Addr([9, 9, 9, 9]), A_ADDR, &good), Verdict::Dropped); // checksum covers the address
    assert_eq!(s.process(5, B_ADDR, A_ADDR, &good[..10]), Verdict::Dropped);
    assert_eq!(s.recv_queued(), 0);
    assert_eq!(s.process(5, B_ADDR, A_ADDR, &good), Verdict::Handled);
    assert_eq!(s.recv_queued(), 4);
}

#[test]
fn rst_in_time_wait_is_ignored_and_a_new_syn_reuses() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.close();
    drain(&mut s, 5);
    peer.ack_to(&mut s, 6, iss.wrapping_add(2));
    let mut fin = peer.h(FIN);
    fin.seq = peer.seq;
    feed(&mut s, 7, &fin, &[]);
    assert_eq!(s.state(), State::TimeWait);
    let rcv_nxt = peer.seq + 1;
    assert_eq!(feed(&mut s, 8, &hdr(rcv_nxt, 0, RST, 0), &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::TimeWait);
    // A SYN whose number is below the old connection's is not a new one.
    assert_eq!(feed(&mut s, 9, &hdr(rcv_nxt - 10, 0, SYN, 100), &[]), Verdict::Dropped);
    assert_eq!(s.state(), State::TimeWait);
    assert_eq!(feed(&mut s, 10, &hdr(rcv_nxt + 5000, 0, SYN, 100), &[]), Verdict::TimeWaitReuse);
    assert_eq!(s.state(), State::Closed);
}

#[test]
fn closed_socket_asks_for_a_reset_and_reply_reset_forms() {
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    let seg = bytes(&hdr(100, 0, SYN, 100), &[]);
    assert_eq!(s.process(0, B_ADDR, A_ADDR, &seg), Verdict::NoSuchConnection);
    let mut out = [0u8; 40];
    // A SYN (no ACK): RST|ACK with ack = seq + 1.
    let n = tcp::reply_reset(B_ADDR, A_ADDR, &seg, &mut out).unwrap();
    let r = header::parse(&out[..n], A_ADDR, B_ADDR).unwrap().header;
    assert_eq!((r.flags, r.seq, r.ack, r.src_port, r.dst_port), (RST | ACK, 0, 101, A_PORT, B_PORT));
    // A segment with ACK: RST with seq = its ack.
    let seg = bytes(&hdr(100, 777, ACK, 100), b"abc");
    let n = tcp::reply_reset(B_ADDR, A_ADDR, &seg, &mut out).unwrap();
    let r = header::parse(&out[..n], A_ADDR, B_ADDR).unwrap().header;
    assert_eq!((r.flags, r.seq, r.ack), (RST, 777, 0));
    // Never a reset to a reset, or to garbage, or into a small buffer.
    assert!(tcp::reply_reset(B_ADDR, A_ADDR, &bytes(&hdr(1, 1, RST, 0), &[]), &mut out).is_none());
    assert!(tcp::reply_reset(B_ADDR, A_ADDR, &[1, 2, 3], &mut out).is_none());
    assert!(tcp::reply_reset(B_ADDR, A_ADDR, &seg, &mut out[..5]).is_none());
}

// ---- timers and congestion ----

#[test]
fn retransmission_timeout_backs_off_resets_cwnd_and_gives_up() {
    let (mut rx, mut tx) = bufs();
    let (mut s, _, _) = open(&mut rx, &mut tx, Config { max_retries: 4, ..Config::default() });
    s.send_slice(&[5u8; 3000]);
    let first = drain(&mut s, 100);
    assert_eq!(first.len(), 3);
    let mut times = vec![];
    let mut now;
    while s.state() == State::Established {
        match s.poll_at() {
            Some(t) => now = t,
            None => break,
        }
        let out = drain(&mut s, now);
        if let Some(o) = out.first() {
            times.push(now - 100);
            assert_eq!(o.0.seq, first[0].0.seq, "the oldest segment again");
            assert_eq!(out.len(), 1, "one segment after a timeout: the window is one MSS");
        }
    }
    // Initial RTO is 1 s (no sample yet: the handshake took 10 ms but its
    // SYN was timed, so the estimate is 10 ms + 4 * 5, floored at 200 ms).
    let rto = times[0];
    assert!((200..=1000).contains(&rto), "{rto}");
    for w in times.windows(2).enumerate() {
        let (i, w) = w;
        assert!(w[1] - w[0] >= (rto << (i + 1)).min(60_000) - 1, "doubling: {times:?}");
    }
    assert_eq!(s.error(), Some(ConnectionError::TimedOut));
}

#[test]
fn rto_follows_rfc_6298_and_ignores_retransmitted_samples() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 500]);
    drain(&mut s, 1000);
    peer.ack_to(&mut s, 1400, iss.wrapping_add(501));
    s.send_slice(&[1u8; 500]);
    drain(&mut s, 2000);
    // The handshake sample was 10 ms (srtt 10, rttvar 5); the 400 ms sample
    // gives rttvar 5 - 5/4 + 390/4 = 101 and srtt 10 - 10/8 + 400/8 = 59, so
    // the timeout is 59 + 4 * 101 = 463 ms.
    let at = s.poll_at().unwrap();
    assert_eq!(at, 2000 + 463);
}

#[test]
fn three_duplicate_acks_trigger_fast_retransmit_and_newreno_recovery() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[7u8; 10_000]);
    let sent = drain(&mut s, 100);
    assert_eq!(sent.len(), 10, "initial window of 10 segments");
    let una = iss.wrapping_add(1);
    // The first ack carries a new window, so it is not a duplicate.
    peer.ack_to(&mut s, 110, una);
    assert!(drain(&mut s, 110).is_empty());
    // Segment 0 and 4 lost; 1,2,3 arrive: three duplicate acks for una.
    for i in 0..3 {
        peer.ack_to(&mut s, 120 + i, una);
        let out = drain(&mut s, 120 + i);
        if i < 2 {
            assert!(out.is_empty(), "no retransmission before the third");
        } else {
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].0.seq, una, "the lost segment");
            assert_eq!(out[0].1.len(), 1000);
        }
    }
    // More duplicates inflate the window and (the data is all sent) send nothing.
    peer.ack_to(&mut s, 130, una);
    // Partial acknowledgement: segment 0 arrived, the next hole is segment 4.
    peer.ack_to(&mut s, 150, una.wrapping_add(4000));
    let out = drain(&mut s, 150);
    assert_eq!(out[0].0.seq, una.wrapping_add(4000), "NewReno retransmits the next hole");
    // Full acknowledgement ends recovery.
    peer.ack_to(&mut s, 170, una.wrapping_add(10_000));
    assert_eq!(s.send_queued(), 0);
    assert!(drain(&mut s, 170).is_empty());
    // After recovery cwnd = ssthresh = max(flight / 2, 2 MSS) = 5000.
    assert_eq!(s.cwnd(), 5000);
}

#[test]
fn slow_start_doubles_and_congestion_avoidance_adds_one_mss_per_window() {
    let (mut rx, mut tx) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    peer.window = 60_000;
    assert_eq!(s.cwnd(), 10_000);
    s.send_slice(&vec![0u8; 400_000]);
    let mut acked = iss.wrapping_add(1);
    let out = drain(&mut s, 100);
    assert_eq!(out.len(), 10);
    for (_, p) in &out {
        acked = acked.wrapping_add(p.len() as u32);
        peer.ack_to(&mut s, 150, acked);
    }
    assert_eq!(s.cwnd(), 20_000, "ten acks of one MSS each in slow start");
    // A timeout collapses the window to one segment.
    assert_eq!(drain(&mut s, 150).len(), 20);
    let at = s.poll_at().unwrap();
    drain(&mut s, at + 100_000);
    assert_eq!(s.cwnd(), 1000);
}

#[test]
fn nagle_holds_small_segments_while_data_is_unacked_and_nodelay_does_not() {
    for nodelay in [false, true] {
        let (mut rx, mut tx) = bufs();
        let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config { nodelay, ..Config::default() });
        s.send_slice(b"a");
        assert_eq!(drain(&mut s, 5).len(), 1);
        s.send_slice(b"b");
        let out = drain(&mut s, 6);
        assert_eq!(out.len(), usize::from(nodelay));
        peer.ack_to(&mut s, 7, iss.wrapping_add(2));
        let out = drain(&mut s, 7);
        assert_eq!(out.len(), usize::from(!nodelay), "the held byte goes when the ack arrives");
    }
}

#[test]
fn zero_window_is_probed_and_the_probe_does_not_collapse_the_window() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 3000]);
    drain(&mut s, 100);
    // Everything acked, the window closes.
    peer.window = 0;
    peer.ack_to(&mut s, 150, iss.wrapping_add(3001));
    assert_eq!(s.send_queued(), 0);
    s.send_slice(&[2u8; 500]);
    assert!(drain(&mut s, 160).is_empty());
    let cwnd = s.cwnd();
    // The persist timer sends one byte.
    let mut probes = vec![];
    let mut now = 160;
    for _ in 0..4 {
        now = s.poll_at().unwrap();
        let out = drain(&mut s, now);
        assert_eq!(out.len(), 1, "at {now}");
        assert_eq!(out[0].1.len(), 1, "a one byte probe");
        probes.push(now);
    }
    assert!(probes.windows(2).all(|w| w[1] - w[0] > 0));
    assert_eq!(s.cwnd(), cwnd, "probes are not congestion");
    assert_eq!(s.state(), State::Established);
    // The window opens: the rest goes out.
    peer.window = 8000;
    peer.ack_to(&mut s, now + 1, iss.wrapping_add(3002));
    let out = drain(&mut s, now + 1);
    assert_eq!(out.iter().map(|o| o.1.len()).sum::<usize>(), 499);
}

#[test]
fn lost_window_update_with_a_small_window_does_not_deadlock() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config { nodelay: true, ..Config::default() });
    s.send_slice(&[1u8; 8000]);
    drain(&mut s, 100);
    peer.window = 8000;
    peer.ack_to(&mut s, 150, iss.wrapping_add(8001));
    s.send_slice(&[1u8; 2000]);
    // The peer's window is a sliver (4 bytes of scaled 1 unit): not worth a segment.
    peer.window = 1;
    peer.ack_to(&mut s, 160, iss.wrapping_add(8001));
    let out = drain(&mut s, 160);
    assert!(out.is_empty());
    let t = s.poll_at().expect("the persist timer runs");
    let out = drain(&mut s, t);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].1.len(), 4);
}

#[test]
fn keepalive_probes_then_drops() {
    let (mut rx, mut tx) = bufs();
    let cfg = Config { keepalive: Some(tcp::Keepalive { idle_ms: 1000, interval_ms: 100, count: 3 }), ..Config::default() };
    let (mut s, peer, iss) = open(&mut rx, &mut tx, cfg);
    assert_eq!(s.poll_at(), Some(1010));
    let mut probes = vec![];
    let mut now;
    while s.state() == State::Established {
        match s.poll_at() {
            Some(t) => now = t,
            None => break,
        }
        for (h, p) in drain(&mut s, now) {
            assert!(p.is_empty());
            assert_eq!(h.seq, iss, "one before the next byte, so the peer must answer");
            probes.push(now);
        }
    }
    assert_eq!(probes, vec![1010, 1110, 1210]);
    assert_eq!(s.error(), Some(ConnectionError::TimedOut));
    let _ = peer;
}

#[test]
fn keepalive_is_reset_by_traffic() {
    let (mut rx, mut tx) = bufs();
    let cfg = Config { keepalive: Some(tcp::Keepalive { idle_ms: 1000, interval_ms: 100, count: 3 }), ..Config::default() };
    let (mut s, mut peer, _) = open(&mut rx, &mut tx, cfg);
    peer.data(&mut s, 900, b"x");
    assert_eq!(s.poll_at(), Some(940), "the delayed ack comes first");
    drain(&mut s, 940);
    assert_eq!(s.poll_at(), Some(1900));
}

#[test]
fn window_scale_is_off_unless_both_sides_offer_it() {
    let (mut rx, mut tx) = (vec![0u8; 300_000], vec![0u8; 1000]);
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    let syn = drain(&mut s, 0);
    assert_eq!(syn[0].0.window_scale, Some(3));
    assert_eq!(syn[0].0.window, 65535);
    let synack = hdr(PEER_ISS, syn[0].0.seq.wrapping_add(1), SYN | ACK, 8000);
    feed(&mut s, 5, &synack, &[]);
    let ack = drain(&mut s, 5);
    assert_eq!(ack[0].0.window, 65535, "unscaled: capped at 16 bits");
}

#[test]
fn window_scale_is_clamped_to_14_and_mss_to_a_floor() {
    let mut buf = [0u8; 40];
    let h = Header { mss: Some(10), window_scale: Some(200), ..hdr(1, 1, SYN, 5) };
    let n = header::emit(&mut buf, B_ADDR, A_ADDR, &h, &[]).unwrap();
    let back = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    assert_eq!(back.window_scale, Some(14));
    assert_eq!(back.mss, Some(10));
}

#[test]
fn urgent_data_is_ordinary_data() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _) = open(&mut rx, &mut tx, Config::default());
    let h = Header { urgent: 3, flags: ACK | header::URG, ..hdr(peer.seq, peer.ack, ACK, 8000) };
    feed(&mut s, 5, &h, b"abcdef");
    let mut got = [0u8; 10];
    assert_eq!(s.recv_slice(&mut got), 6);
}
