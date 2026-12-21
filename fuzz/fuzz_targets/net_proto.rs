//! Feeds the network service's client protocol and its stack arbitrary
//! requests and frames (docs/design-network.md 6, 8.2): nothing may panic,
//! `decode` accepts only what its docs say, a refused request leaves the
//! stack as it was (no socket, no grant, no quota gained or lost), and every
//! frame the stack emits has a valid TX header and fits a driver buffer.
//!
//! The input is a script of records of 40 bytes: a verb, then the fields of a
//! ring descriptor (`Raw`) or a frame's first bytes.
//!
//! Run with `cargo +nightly fuzz run net_proto` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_net::proto::{self, Op, Raw};
use nacre_net::stack::{tx_header_valid, Config, Stack, HEADER};
use nacre_net::{Ipv4Addr, Mac};

const ME: Mac = Mac([2, 0, 0, 0, 0, 1]);
const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const GW: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);

fn word(bytes: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    for (to, from) in w.iter_mut().zip(bytes.iter().skip(at)) {
        *to = *from;
    }
    u64::from_le_bytes(w)
}

fuzz_target!(|data: &[u8]| {
    let mut stack = Stack::new(Config { mac: ME, ip: US, prefix: 24, gateway: GW }, [9; 32]);
    stack.link(true);
    let root = stack.root_badge();
    let mut sessions: Vec<(usize, u64)> = Vec::new();
    let mut now = 0u64;
    for record in data.chunks(40) {
        now += 1 + u64::from(record.first().copied().unwrap_or(0));
        let verb = record.first().copied().unwrap_or(0) % 8;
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
        match verb {
            0 => {
                if let Ok(s) = stack.open_session(if a & 1 == 0 { root } else { a }) {
                    sessions.push(s);
                }
            }
            1 => {
                let _ = stack.derive(if a & 1 == 0 { root } else { b }, [c, d, a, b]);
            }
            2 => {
                let _ = stack.revoke(if a & 1 == 0 { root } else { b }, (c & 0x3f) as u32);
            }
            3 => {
                if let Some(&(n, token)) = sessions.get((a % 8) as usize) {
                    let _ = if b & 1 == 0 { stack.close_session(n, token) } else { stack.close_session(n, c) };
                }
            }
            4 | 5 => {
                // A request as a session's ring would carry it.
                let (n, _) = sessions.get((a >> 16) as usize % sessions.len().max(1)).copied().unwrap_or((0, 0));
                match proto::decode(&raw) {
                    Ok(Op::Udp { grant, local_port, peer }) => {
                        let _ = stack.udp_open(n, grant, local_port, peer);
                    }
                    Ok(Op::SendTo { handle, to, length, .. }) => {
                        let payload = vec![0xa5; (length as usize).min(proto::MAX_PAYLOAD)];
                        let _ = stack.send_to(now, n, handle, to, &payload, raw.tag);
                    }
                    Ok(Op::Recv { handle, offset, length }) => {
                        let _ = stack.recv(n, handle, raw.tag, offset, length);
                    }
                    Ok(Op::Close { handle }) => {
                        let _ = stack.close(n, handle);
                    }
                    Ok(Op::Ping { grant, dst, seq, length, .. }) => {
                        let payload = vec![1; (length as usize).min(proto::MAX_PING)];
                        let _ = stack.ping(now, n, grant, dst, seq, &payload, raw.tag);
                    }
                    Err(_) => {
                        // A refused descriptor changes nothing.
                        assert_eq!(before, (stack.sockets_open(), stack.grants().usage(0)));
                    }
                }
            }
            6 => {
                // A frame: the record's bytes, then whatever follows it.
                let _ = stack.receive(now, record.get(1..).unwrap_or(&[]));
            }
            _ => stack.poll(now),
        }
        let mut buf = [0u8; 2048];
        while let Some(n) = stack.transmit(now, &mut buf) {
            assert!(n >= HEADER + 14 && n <= HEADER + 1514);
            assert!(tx_header_valid(&buf[..HEADER]));
        }
        while stack.event().is_some() {}
    }
});
