//! Feeds the network stack's TCP arbitrary segments, in every connection
//! state, at arbitrary times (docs/design-network.md 5.4, 8.2): nothing may
//! panic, the buffers stay inside what was lent, at most four out-of-order
//! blocks are held, the listener's queue stays inside its slice, and every
//! segment the stack emits parses and fits the buffer it was given.
//!
//! The input is a script: a state, buffer sizes, then records. A record is
//! either raw bytes handed to the socket as a segment, or a structured one
//! (header fields aimed at the connection's own sequence numbers, with a good
//! checksum, so the handlers behind the checksum are reached) followed by
//! application calls.
//!
//! Run with `cargo +nightly fuzz run net_tcp` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_net::tcp::header::{self, ACK, Header, SYN};
use nacre_net::tcp::{Config, Endpoint, IsnKey, Listener, Socket, SynSlot};
use nacre_net::Ipv4Addr;

const A: Ipv4Addr = Ipv4Addr([10, 0, 0, 1]);
const B: Ipv4Addr = Ipv4Addr([10, 0, 0, 2]);
const KEY: IsnKey = IsnKey([9; 16]);

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn u8(&mut self) -> u8 {
        match self.0.split_first() {
            Some((&b, rest)) => {
                self.0 = rest;
                b
            }
            None => 0,
        }
    }
    fn u16(&mut self) -> u16 {
        u16::from_be_bytes([self.u8(), self.u8()])
    }
    fn u32(&mut self) -> u32 {
        u32::from_be_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    fn bytes(&mut self, n: usize) -> &[u8] {
        let n = n.min(self.0.len());
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

fn encode(src: Ipv4Addr, dst: Ipv4Addr, h: &Header, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 80 + payload.len()];
    let n = header::emit(&mut b, src, dst, h, payload).unwrap();
    b.truncate(n);
    b
}

fn drain(s: &mut Socket<'_>, now: u64, out: &mut Vec<u8>, mtu: usize) {
    out.resize(mtu, 0);
    let mut guard = 0;
    while let Some(n) = s.poll_transmit(now, out) {
        assert!(n <= mtu);
        assert!(header::parse(&out[..n], A, B).is_ok());
        guard += 1;
        assert!(guard < 5000, "poll_transmit does not end");
    }
}

fuzz_target!(|data: &[u8]| {
    let mut c = Cursor(data);
    let which = c.u8() % 8;
    let rx_len = 64 + usize::from(c.u8()) * 64;
    let tx_len = 64 + usize::from(c.u8()) * 64;
    let mtu = 60 + usize::from(c.u8()) * 6;
    let mut rx = vec![0u8; rx_len];
    let mut tx = vec![0u8; tx_len];
    let n_slots = usize::from(c.u8() % 5);
    let mut slots = vec![SynSlot::EMPTY; n_slots];
    let mut listener = Listener::new(Endpoint { addr: B, port: 80 }, KEY, &mut slots, rx_len);
    let cfg = Config { nodelay: c.u8() & 1 == 0, mss: 100 + u16::from(c.u8()) * 5, ..Config::default() };
    let mut s = Socket::new(&mut rx, &mut tx, cfg);
    let mut out = Vec::new();
    let mut now = 1000u64;

    let (mut peer_seq, mut our_iss) = (4000u32, 0u32);
    if which > 0 {
        let _ = s.connect(now, Endpoint { addr: A, port: 5000 }, Endpoint { addr: B, port: 80 }, &KEY);
        let mut buf = vec![0u8; 100];
        if let Some(n) = s.poll_transmit(now, &mut buf) {
            our_iss = header::parse(&buf[..n], A, B).unwrap().header.seq;
        }
        if which > 1 {
            let h = Header {
                src_port: 80,
                dst_port: 5000,
                seq: peer_seq,
                ack: our_iss.wrapping_add(1),
                flags: if which == 2 { SYN } else { SYN | ACK },
                window: 4000,
                mss: Some(400),
                window_scale: if which % 2 == 0 { Some(1) } else { None },
                urgent: 0,
            };
            let _ = s.process(now, B, A, &encode(B, A, &h, &[]));
            peer_seq = peer_seq.wrapping_add(1);
            drain(&mut s, now, &mut out, mtu);
        }
        if which > 4 {
            s.send_slice(&[1u8; 1500]);
            drain(&mut s, now, &mut out, mtu);
        }
        if which == 6 {
            s.close();
        }
    }

    let mut iterations = 0;
    while !c.done() && iterations < 400 {
        iterations += 1;
        let mode = c.u8();
        now = match mode & 0x30 {
            0x10 => now.wrapping_add(u64::from(c.u16())),
            0x20 => now.wrapping_add(u64::from(c.u32()) * 64),
            0x30 => c.u32() as u64 | (u64::from(c.u32()) << 32),
            _ => now.wrapping_add(1),
        };
        if mode & 0x80 == 0 {
            // Raw bytes, to the socket and to the listener.
            let n = usize::from(c.u8());
            let raw = c.bytes(n).to_vec();
            let _ = s.process(now, B, A, &raw);
            let _ = listener.process(now, A, B, &raw);
        } else {
            let seq_mode = c.u8();
            let seq = match seq_mode & 3 {
                0 => peer_seq.wrapping_add(u32::from(c.u8())),
                1 => peer_seq.wrapping_sub(u32::from(c.u8())),
                2 => peer_seq.wrapping_add(c.u32()),
                _ => c.u32(),
            };
            let ack = match (seq_mode >> 2) & 3 {
                0 => our_iss.wrapping_add(1).wrapping_add(u32::from(c.u8())),
                1 => our_iss.wrapping_add(1).wrapping_sub(u32::from(c.u8())),
                2 => our_iss.wrapping_add(c.u32()),
                _ => c.u32(),
            };
            let h = Header {
                src_port: if mode & 1 == 0 { 80 } else { c.u16() },
                dst_port: if mode & 2 == 0 { 5000 } else { c.u16() },
                seq,
                ack,
                flags: c.u8() & 0x3f,
                window: c.u16(),
                urgent: c.u16(),
                mss: if mode & 4 != 0 { Some(c.u16()) } else { None },
                window_scale: if mode & 8 != 0 { Some(c.u8()) } else { None },
            };
            let plen = usize::from(c.u8());
            let payload = c.bytes(plen).to_vec();
            if h.flags & ACK == 0 {
                // Also to the listener, from the peer's address.
                let mut lh = h;
                lh.dst_port = 80;
                lh.src_port = 5000 + (h.seq % 5) as u16;
                let _ = listener.process(now, A, B, &encode(A, B, &lh, &payload));
            }
            let _ = s.process(now, B, A, &encode(B, A, &h, &payload));
            peer_seq = peer_seq.wrapping_add(plen as u32);
            // Application calls.
            match c.u8() % 6 {
                0 => {
                    let mut buf = vec![0u8; usize::from(c.u16()) % 3000];
                    let _ = s.recv_slice(&mut buf);
                }
                1 => {
                    let n = usize::from(c.u16()) % 3000;
                    let _ = s.send_slice(&vec![7u8; n]);
                }
                2 => s.close(),
                3 => s.abort(),
                _ => {}
            }
        }
        drain(&mut s, now, &mut out, mtu);
        let mut lb = vec![0u8; mtu];
        while listener.poll_transmit(now, &mut lb).is_some() {}
        let _ = listener.accept();
        let _ = s.poll_at();
        let _ = listener.poll_at();

        assert!(s.ooo_blocks() <= 4);
        assert!(s.recv_queued() <= rx_len);
        assert!(s.send_queued() <= tx_len);
        assert!(listener.in_use() <= n_slots);
    }
    s.abort();
    drain(&mut s, now, &mut out, mtu);
});
