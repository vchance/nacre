//! Regressions from the independent review of the TCP (PR #20): each test
//! failed before its fix. Driven with hand-made segments, as in tcp_states.

mod tcp_common;
use nacre_net::tcp::header::{self, ACK, FIN, Header, PSH, SYN};
use nacre_net::tcp::{self, Config, ConnectionError, Listener, Socket, State, SynSlot, Verdict};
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

// ---- R1: zero window, silent peer ----

/// A peer that advertised a zero window and then went silent must not hold the
/// connection open for ever: unanswered probes count against `max_retries`
/// (RFC 9293 3.8.6.1 forbids closing only while the peer keeps ACKing).
#[test]
fn r1_zero_window_then_silence_times_out() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 100]);
    drain(&mut s, 20);
    peer.window = 0;
    peer.ack_to(&mut s, 30, iss.wrapping_add(101));
    s.send_slice(&[2u8; 100]);
    let mut t = 30u64;
    while t < 24 * 3600 * 1000 && s.state() == State::Established {
        drain(&mut s, t);
        t = s.poll_at().unwrap_or(t + 1000).max(t + 1);
    }
    assert_ne!(s.state(), State::Established, "peer silent for {t} ms, still established");
    assert_eq!(s.error(), Some(ConnectionError::TimedOut));
}

/// A peer that keeps answering the probes (window still zero) is alive: the
/// connection stays open however long it does so.
#[test]
fn r1_zero_window_peer_that_acks_probes_stays_open() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 100]);
    drain(&mut s, 20);
    peer.window = 0;
    peer.ack_to(&mut s, 30, iss.wrapping_add(101));
    s.send_slice(&[2u8; 100]);
    let mut t = 30u64;
    while t < 3 * 3600 * 1000 {
        if !drain(&mut s, t).is_empty() {
            peer.ack_to(&mut s, t, iss.wrapping_add(101));
        }
        t = s.poll_at().unwrap_or(t + 1000).max(t + 1);
    }
    assert_eq!(s.state(), State::Established);
}

// ---- R2: TIME-WAIT ----

/// Brings a socket to TIME-WAIT at 40 ms (it will leave at 60 040).
fn time_wait<'a>(rx: &'a mut [u8], tx: &'a mut [u8]) -> (Socket<'a>, Peer, u32) {
    let (mut s, mut peer, iss) = open(rx, tx, Config::default());
    s.close();
    drain(&mut s, 20);
    let fin_end = iss.wrapping_add(2);
    peer.ack_to(&mut s, 30, fin_end);
    peer.ack = fin_end;
    feed(&mut s, 40, &peer.h(FIN), &[]);
    assert_eq!(s.state(), State::TimeWait);
    drain(&mut s, 40);
    (s, peer, iss)
}

/// A FIN with arbitrary numbers, from anywhere, must not restart TIME-WAIT.
#[test]
fn r2_blind_fin_does_not_extend_time_wait() {
    let (mut rx, mut tx) = bufs();
    let (mut s, _peer, _iss) = time_wait(&mut rx, &mut tx);
    let blind = hdr(0x8000_0000, 0x1234_5678, FIN | ACK, 0);
    feed(&mut s, 59_000, &blind, &[]);
    drain(&mut s, 59_000);
    drain(&mut s, 60_100);
    assert_eq!(s.state(), State::Closed, "TIME-WAIT pinned by a blind FIN");
}

/// The peer's own retransmitted FIN (right numbers) is answered and does
/// restart the wait (RFC 9293 3.10.7.4).
#[test]
fn r2_real_fin_retransmission_restarts_time_wait() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _iss) = time_wait(&mut rx, &mut tx);
    // Its FIN was at PEER_ISS + 1; ours is acknowledged.
    let mut again = peer.h(FIN);
    again.seq = PEER_ISS + 1;
    feed(&mut s, 59_000, &again, &[]);
    let acks = drain(&mut s, 59_000);
    assert_eq!(acks.len(), 1, "the FIN is acknowledged again");
    assert_eq!(acks[0].0.ack, PEER_ISS + 2);
    drain(&mut s, 60_100);
    assert_eq!(s.state(), State::TimeWait, "restarted");
    drain(&mut s, 119_100);
    assert_eq!(s.state(), State::Closed);
}

// ---- R3: SYN flood ----

/// 16 spoofed SYNs fill the backlog; a real client's SYN must still get in
/// (the oldest half-open slot is evicted).
#[test]
fn r3_syn_flood_does_not_lock_out_a_new_client() {
    let mut slots = [SynSlot::EMPTY; 16];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    for p in 0..16u16 {
        lfeed(&mut l, 0, &syn_from(1000 + p));
    }
    assert_eq!(l.in_use(), 16);
    lfeed(&mut l, 1000, &syn_from(A_PORT));
    assert_eq!(l.in_use(), 16);
    let mut buf = [0u8; 100];
    let mut to_new = 0;
    while let Some((to, _)) = l.poll_transmit(1000, &mut buf) {
        if to.port == A_PORT {
            to_new += 1;
        }
    }
    assert_eq!(to_new, 1, "the new client got its SYN-ACK");
    assert_eq!(l.syn_evicted(), 1);
}

/// Over half full, a half-open slot is given up after few SYN-ACKs, not 63 s.
#[test]
fn r3_syn_flood_hold_time_is_short_when_over_half_full() {
    let mut slots = [SynSlot::EMPTY; 16];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    for p in 0..16u16 {
        lfeed(&mut l, 0, &syn_from(1000 + p));
    }
    let mut buf = [0u8; 100];
    let (mut t, mut synacks) = (0u64, 0);
    while l.in_use() > 0 && t < 70_000 {
        while l.poll_transmit(t, &mut buf).is_some() {
            synacks += 1;
        }
        t += 100;
    }
    assert_eq!(l.in_use(), 0);
    assert!(t <= 10_000, "backlog held {t} ms");
    assert!(synacks <= 16 * 3, "{synacks} SYN-ACKs");
}

/// A quiet listener keeps the full schedule (1, 2, 4, 8, 16 s).
#[test]
fn r3_quiet_listener_keeps_full_retries() {
    let mut slots = [SynSlot::EMPTY; 16];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(1000));
    let mut buf = [0u8; 100];
    let (mut t, mut synacks) = (0u64, 0);
    while l.in_use() > 0 && t < 70_000 {
        while l.poll_transmit(t, &mut buf).is_some() {
            synacks += 1;
        }
        t += 100;
    }
    assert_eq!(synacks, 6);
}

/// Completed handshakes waiting for accept are never evicted for a SYN.
#[test]
fn r3_ready_slots_are_not_evicted() {
    let mut slots = [SynSlot::EMPTY; 2];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    let mut buf = [0u8; 100];
    for p in 0..2u16 {
        lfeed(&mut l, 0, &syn_from(1000 + p));
        let (to, n) = l.poll_transmit(0, &mut buf).unwrap();
        let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
        let mut ack = lh(101, sa.seq.wrapping_add(1), ACK);
        ack.src_port = to.port;
        assert_eq!(lfeed(&mut l, 1, &ack), Verdict::Handled);
    }
    lfeed(&mut l, 2, &syn_from(A_PORT));
    assert_eq!(l.syn_evicted(), 0);
    assert_eq!(l.syn_dropped(), 1);
    assert!(l.accept().is_some() && l.accept().is_some());
}

// ---- R4: window scale ----

/// Hands back the SYN-ACK and the accepted connection of a listener that
/// announces for `listen_rx` bytes.
fn listener_handshake(listen_rx: usize) -> (Header, tcp::Accepted) {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, listen_rx);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    lfeed(&mut l, 5, &lh(101, sa.seq.wrapping_add(1), ACK));
    (sa, l.accept().unwrap())
}

/// The shift the listener announced is the one the socket uses, whatever the
/// ring: the peer must never be told it may send more than the ring holds.
#[test]
fn r4_socket_uses_the_shift_the_listener_announced() {
    let (sa, acc) = listener_handshake(1 << 20);
    assert_eq!(sa.window_scale, Some(5));
    let mut rx = vec![0u8; 70_000];
    let mut tx = vec![0u8; 1000];
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.accept(5, ep_b(), &acc).unwrap();
    s.send_slice(b"x");
    let mut out = vec![0u8; 1500];
    let n = s.poll_transmit(6, &mut out).unwrap();
    let h = header::parse(&out[..n], B_ADDR, A_ADDR).unwrap().header;
    let peer_sees = u32::from(h.window) << 5;
    assert!(peer_sees <= 70_000, "peer thinks it may send {peer_sees} into a 70 000 byte ring");
    assert!(peer_sees >= 65_535, "and the window announced in the SYN-ACK is kept");
}

/// A ring smaller than the window already announced is refused.
#[test]
fn r4_accept_refuses_a_ring_smaller_than_the_announced_window() {
    let (_, acc) = listener_handshake(1 << 20);
    let mut rx = vec![0u8; 20_000];
    let mut tx = vec![0u8; 1000];
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    assert_eq!(s.accept(5, ep_b(), &acc), Err(tcp::Error::InvalidArgument));
    assert_eq!(s.state(), State::Closed);
}

// ---- R5: data ahead of accept ----

fn data_seg(seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 80 + payload.len()];
    let n = header::emit(&mut b, A_ADDR, B_ADDR, &lh(seq, ack, ACK | PSH), payload).unwrap();
    b.truncate(n);
    b
}

/// The request arrives after the handshake's ACK but before the caller has
/// accepted: the listener says so, and the segment, redelivered, is not lost.
#[test]
fn r5_data_before_accept_reaches_the_socket() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    let ack = sa.seq.wrapping_add(1);
    assert_eq!(lfeed(&mut l, 5, &lh(101, ack, ACK)), Verdict::Handled);
    let seg = data_seg(101, ack, b"GET / HTTP/1.0\r\n\r\n");
    let v = l.process(6, A_ADDR, B_ADDR, &seg);
    assert_eq!(v, Verdict::AcceptFirst);
    let acc = l.accept_from(ep_a()).expect("the slot is ready");
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.accept(6, ep_b(), &acc).unwrap();
    assert_eq!(s.process(6, A_ADDR, B_ADDR, &seg), Verdict::Handled);
    let mut out = [0u8; 64];
    let n = s.recv_slice(&mut out);
    assert_eq!(&out[..n], b"GET / HTTP/1.0\r\n\r\n");
}

/// The handshake's own ACK carrying the request is the same case.
#[test]
fn r5_ack_that_carries_data_reaches_the_socket() {
    let mut slots = [SynSlot::EMPTY; 1];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, 20_000);
    lfeed(&mut l, 0, &syn_from(A_PORT));
    let mut buf = [0u8; 100];
    let (_, n) = l.poll_transmit(0, &mut buf).unwrap();
    let sa = header::parse(&buf[..n], B_ADDR, A_ADDR).unwrap().header;
    let seg = data_seg(101, sa.seq.wrapping_add(1), b"hello");
    assert_eq!(l.process(5, A_ADDR, B_ADDR, &seg), Verdict::AcceptFirst);
    let acc = l.accept_from(ep_a()).unwrap();
    let (mut rx, mut tx) = bufs();
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.accept(5, ep_b(), &acc).unwrap();
    s.process(5, A_ADDR, B_ADDR, &seg);
    let mut out = [0u8; 16];
    let n = s.recv_slice(&mut out);
    assert_eq!(&out[..n], b"hello");
}

// ---- nits ----

/// ACKs in answer to unacceptable segments are limited per socket.
#[test]
fn n_acks_to_unacceptable_segments_are_rate_limited() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _iss) = open(&mut rx, &mut tx, Config::default());
    let mut acks = 0;
    for i in 0..500u32 {
        let h = hdr(peer.seq.wrapping_add(0x4000_0000).wrapping_add(i), peer.ack, ACK, 100);
        feed(&mut s, 100, &h, &[]);
        acks += drain(&mut s, 100).len();
    }
    assert!(acks <= 100, "{acks} ACKs in one second");
    assert!(acks > 0);
    // A second later the budget is back.
    feed(&mut s, 1200, &hdr(peer.seq.wrapping_add(0x4000_0000), peer.ack, ACK, 100), &[]);
    assert_eq!(drain(&mut s, 1200).len(), 1);
}

/// Data past an out-of-order FIN is not accepted, and the FIN is not lost.
#[test]
fn n_data_beyond_an_early_fin_is_cut_and_the_fin_counts() {
    let (mut rx, mut tx) = bufs();
    let (mut s, peer, _iss) = open(&mut rx, &mut tx, Config::default());
    let fin = hdr(peer.seq.wrapping_add(10), peer.ack, FIN | ACK, 8000);
    feed(&mut s, 50, &fin, &[]);
    assert_eq!(s.state(), State::Established);
    feed(&mut s, 51, &hdr(peer.seq, peer.ack, ACK | PSH, 8000), &[7u8; 20]);
    assert_eq!(s.state(), State::CloseWait, "the FIN was lost");
    assert_eq!(s.recv_queued(), 10);
    let acks = drain(&mut s, 51);
    assert_eq!(acks.last().unwrap().0.ack, peer.seq.wrapping_add(11));
}

/// The send ring is capped at 1 GiB like the receive ring.
#[test]
fn n_send_ring_is_capped_at_one_gib() {
    let mut rx = vec![0u8; 1000];
    let mut tx = vec![0u8; (1usize << 30) + 4096];
    let mut s = Socket::new(&mut rx, &mut tx, Config::default());
    s.connect(0, ep_a(), ep_b(), &KEY).unwrap();
    assert_eq!(s.send_capacity(), 1 << 30);
}

/// Duplicate ACKs in fast recovery inflate the window by what has left the
/// network, not without bound.
#[test]
fn n_dup_acks_do_not_inflate_cwnd_without_bound() {
    let (mut rx, mut tx) = bufs();
    let (mut s, mut peer, iss) = open(&mut rx, &mut tx, Config::default());
    s.send_slice(&[1u8; 10_000]);
    let sent: usize = drain(&mut s, 20).iter().map(|(_, p)| p.len()).sum();
    assert_eq!(sent, 10_000);
    for _ in 0..3 {
        peer.ack_to(&mut s, 30, iss.wrapping_add(1));
    }
    for _ in 0..300 {
        peer.ack_to(&mut s, 30, iss.wrapping_add(1));
    }
    assert!(s.cwnd() <= 5_000 + 10_000, "cwnd {} after 303 duplicate ACKs of 10 segments", s.cwnd());
}
