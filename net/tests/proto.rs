//! The client protocol's decoder: every shape it accepts and every kind of
//! nonsense it must refuse (docs/design-network.md 6.3, 8.2).

use nacre_net::proto::{self, decode, op, peer_from, peer_word, Op, Raw, Status, HANDLES, MAX_PAYLOAD, MAX_RECV};
use nacre_net::Ipv4Addr;
use proptest::prelude::*;

const HOST: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);

fn udp() -> Raw {
    Raw { opcode: op::UDP, tag: 9, inline: [0x1_0000_0001, 4000, 0, 0], ..Raw::default() }
}
fn sendto() -> Raw {
    Raw { opcode: op::SENDTO, tag: 1, length: 100, offset: 64, inline: [3, peer_word(HOST, 53), 0, 0], ..Raw::default() }
}
fn recv() -> Raw {
    Raw { opcode: op::RECV, tag: 2, length: 1500, offset: 4096, inline: [1, 0, 0, 0], ..Raw::default() }
}

#[test]
fn good_requests_decode() {
    assert_eq!(decode(&udp()), Ok(Op::Udp { grant: 0x1_0000_0001, local_port: 4000, peer: None }));
    let connected = Raw { inline: [0x1_0000_0001, 0, peer_word(HOST, 53), 0], ..udp() };
    assert_eq!(decode(&connected), Ok(Op::Udp { grant: 0x1_0000_0001, local_port: 0, peer: Some((HOST, 53)) }));
    assert_eq!(decode(&sendto()), Ok(Op::SendTo { handle: 3, to: Some((HOST, 53)), offset: 64, length: 100 }));
    let on_connected = Raw { inline: [3, 0, 0, 0], ..sendto() };
    assert_eq!(decode(&on_connected), Ok(Op::SendTo { handle: 3, to: None, offset: 64, length: 100 }));
    assert_eq!(decode(&recv()), Ok(Op::Recv { handle: 1, offset: 4096, length: 1500 }));
    assert_eq!(decode(&Raw { opcode: op::CLOSE, inline: [7, 0, 0, 0], ..Raw::default() }), Ok(Op::Close { handle: 7 }));
    let ping = Raw {
        opcode: op::PING,
        length: 32,
        offset: 0,
        inline: [0x1_0000_0001, u64::from(u32::from_be_bytes(HOST.0)), 5, 0],
        ..Raw::default()
    };
    assert_eq!(decode(&ping), Ok(Op::Ping { grant: 0x1_0000_0001, dst: HOST, seq: 5, offset: 0, length: 32 }));
}

#[test]
fn the_limits_are_exact() {
    let at = |length| Raw { length, ..sendto() };
    assert!(decode(&at(0)).is_ok(), "an empty datagram is a datagram");
    assert!(decode(&at(MAX_PAYLOAD as u32)).is_ok());
    assert_eq!(decode(&at(MAX_PAYLOAD as u32 + 1)), Err(Status::Invalid));
    let r = |length| Raw { length, ..recv() };
    assert!(decode(&r(1)).is_ok() && decode(&r(MAX_RECV)).is_ok());
    assert_eq!(decode(&r(0)), Err(Status::Invalid));
    assert_eq!(decode(&r(MAX_RECV + 1)), Err(Status::Invalid));
    let h = |handle: u64| Raw { inline: [handle, 0, 0, 0], ..Raw { opcode: op::CLOSE, ..Raw::default() } };
    assert!(decode(&h(HANDLES as u64 - 1)).is_ok());
    assert_eq!(decode(&h(HANDLES as u64)), Err(Status::Invalid));
    assert_eq!(decode(&h(1 << 32)), Err(Status::Invalid), "a handle that only fits after truncation");
}

#[test]
fn nonsense_is_refused() {
    let bad = |what: &str, raw: Raw| assert_eq!(decode(&raw), Err(Status::Invalid), "{what}");
    bad("unknown opcode", Raw { opcode: 99, ..udp() });
    bad("a completion opcode as a request", Raw { opcode: op::UDP | proto::DONE, ..udp() });
    bad("opcode 0", Raw { opcode: 0, ..udp() });
    bad("flags", Raw { flags: 1, ..sendto() });
    bad("a pool that is not 0", Raw { pool: 1, ..sendto() });
    bad("an offset that wraps", Raw { offset: u64::MAX - 10, ..sendto() });
    bad("a recv offset that wraps", Raw { offset: u64::MAX, ..recv() });
    bad("a local port past 16 bits", Raw { inline: [1, 0x1_0000, 0, 0], ..udp() });
    bad("a reserved inline word on UDP", Raw { inline: [1, 80, 0, 1], ..udp() });
    bad("a reserved inline word on SENDTO", Raw { inline: [3, peer_word(HOST, 53), 1, 0], ..sendto() });
    bad("a peer with port 0", Raw { inline: [3, peer_word(HOST, 0), 0, 0], ..sendto() });
    bad("a peer at 0.0.0.0", Raw { inline: [3, peer_word(Ipv4Addr([0; 4]), 53), 0, 0], ..sendto() });
    bad("a peer at 255.255.255.255", Raw { inline: [3, peer_word(Ipv4Addr([255; 4]), 53), 0, 0], ..sendto() });
    bad("a peer word with bits above 49", Raw { inline: [3, peer_word(HOST, 53) | 1 << 50, 0, 0], ..sendto() });
    bad("a peer word without the flag", Raw { inline: [3, 53 << 32 | 0x0a00_0202, 0, 0], ..sendto() });
    bad("a ping to 0.0.0.0", Raw { opcode: op::PING, inline: [1, 0, 1, 0], ..Raw::default() });
    bad("a ping seq past 16 bits", Raw { opcode: op::PING, inline: [1, 0x0a00_0202, 0x1_0000, 0], ..Raw::default() });
    bad("a ping addr past 32 bits", Raw { opcode: op::PING, inline: [1, 1 << 32 | 0x0a00_0202, 1, 0], ..Raw::default() });
    bad("a ping too long", Raw { opcode: op::PING, length: proto::MAX_PING as u32 + 1, inline: [1, 0x0a00_0202, 1, 0], ..Raw::default() });
    bad("close with a length", Raw { opcode: op::CLOSE, length: 1, inline: [1, 0, 0, 0], ..Raw::default() });
    bad("udp with a pool length", Raw { length: 5, ..udp() });
}

#[test]
fn tcp_requests_decode_and_hostile_ones_are_invalid() {
    let ok = |raw: Raw| decode(&raw);
    let none = Raw::default();
    assert_eq!(
        ok(Raw { opcode: op::CONNECT, inline: [1, peer_word(HOST, 80), 0, 0], ..none }),
        Ok(Op::Connect { grant: 1, peer: (HOST, 80) })
    );
    assert_eq!(
        ok(Raw { opcode: op::LISTEN, inline: [1, 8080, 0, 0], ..none }),
        Ok(Op::Listen { grant: 1, port: 8080, backlog: 0 })
    );
    assert_eq!(ok(Raw { opcode: op::ACCEPT, inline: [2, 0, 0, 0], ..none }), Ok(Op::Accept { handle: 2 }));
    assert_eq!(
        ok(Raw { opcode: op::SEND, length: 100, offset: 8, inline: [3, 0, 0, 0], ..none }),
        Ok(Op::Send { handle: 3, offset: 8, length: 100 })
    );
    assert_eq!(ok(Raw { opcode: op::SHUTDOWN, inline: [3, 1, 0, 0], ..none }), Ok(Op::Shutdown { handle: 3 }));
    let bad = |what: &str, raw: Raw| assert_eq!(decode(&raw), Err(Status::Invalid), "{what}");
    bad("connect without a peer", Raw { opcode: op::CONNECT, inline: [1, 0, 0, 0], ..none });
    bad("connect to port 0", Raw { opcode: op::CONNECT, inline: [1, peer_word(HOST, 0), 0, 0], ..none });
    bad("connect to 0.0.0.0", Raw { opcode: op::CONNECT, inline: [1, peer_word(Ipv4Addr([0; 4]), 80), 0, 0], ..none });
    bad("connect with a buffer", Raw { opcode: op::CONNECT, length: 4, inline: [1, peer_word(HOST, 80), 0, 0], ..none });
    bad("connect with a reserved word", Raw { opcode: op::CONNECT, inline: [1, peer_word(HOST, 80), 1, 0], ..none });
    bad("listen on port 0", Raw { opcode: op::LISTEN, inline: [1, 0, 0, 0], ..none });
    bad("listen on a port past 16 bits", Raw { opcode: op::LISTEN, inline: [1, 0x1_0050, 0, 0], ..none });
    bad("a backlog past the cap", Raw { opcode: op::LISTEN, inline: [1, 80, 129, 0], ..none });
    bad("listen with a reserved word", Raw { opcode: op::LISTEN, inline: [1, 80, 0, 1], ..none });
    bad("accept on a handle past the table", Raw { opcode: op::ACCEPT, inline: [HANDLES as u64, 0, 0, 0], ..none });
    bad("accept with a reserved word", Raw { opcode: op::ACCEPT, inline: [0, 1, 0, 0], ..none });
    bad("send of nothing", Raw { opcode: op::SEND, length: 0, inline: [0, 0, 0, 0], ..none });
    bad("send past the stream limit", Raw { opcode: op::SEND, length: proto::MAX_STREAM + 1, inline: [0, 0, 0, 0], ..none });
    bad("send with an offset that wraps", Raw { opcode: op::SEND, length: 10, offset: u64::MAX, inline: [0, 0, 0, 0], ..none });
    bad("send with a reserved word", Raw { opcode: op::SEND, length: 10, inline: [0, 0, 1, 0], ..none });
    bad("shutdown of the read side", Raw { opcode: op::SHUTDOWN, inline: [0, 0, 0, 0], ..none });
    bad("shutdown of both", Raw { opcode: op::SHUTDOWN, inline: [0, 2, 0, 0], ..none });
    bad("shutdown with a buffer", Raw { opcode: op::SHUTDOWN, length: 1, inline: [0, 1, 0, 0], ..none });
    bad("opcode 13", Raw { opcode: 13, ..none });
}

#[test]
fn peer_words() {
    assert_eq!(peer_from(0), Ok(None));
    assert_eq!(peer_from(peer_word(HOST, 53)), Ok(Some((HOST, 53))));
    assert_eq!(peer_from(peer_word(HOST, 65535)), Ok(Some((HOST, 65535))));
    assert_eq!(peer_from(1), Err(Status::Invalid));
}

#[test]
fn completions_carry_the_tag_and_status() {
    let c = proto::complete(op::RECV, 77, Status::Ok, 2, 40, 5, 6);
    assert_eq!((c.opcode, c.tag, c.length), (op::RECV | proto::DONE, 77, 40));
    assert_eq!(c.inline, [0, 2, 5, 6]);
    for code in 0..=17 {
        assert_eq!(Status::from_code(code).map(Status::code), Some(code));
    }
    assert_eq!(Status::from_code(18), None);
}

proptest! {
    // Whatever the bytes, decode answers, and what it accepts is in range.
    #[test]
    fn decode_is_total(opcode in 0u32..14, flags in 0u32..2, tag: u64, pool in 0u32..2, length: u32, offset: u64, inline: [u64; 4]) {
        let raw = Raw { opcode, flags, tag, pool, length, offset, inline };
        match decode(&raw) {
            Ok(Op::SendTo { handle, length, offset, .. }) => {
                prop_assert!(usize::from(handle) < HANDLES && length as usize <= MAX_PAYLOAD);
                prop_assert!(offset.checked_add(u64::from(length)).is_some());
            }
            Ok(Op::Recv { handle, length, offset }) => {
                prop_assert!(usize::from(handle) < HANDLES && (1..=MAX_RECV).contains(&length));
                prop_assert!(offset.checked_add(u64::from(length)).is_some());
            }
            Ok(Op::Close { handle }) => prop_assert!(usize::from(handle) < HANDLES),
            Ok(Op::Udp { peer: Some((ip, port)), .. }) => prop_assert!(port != 0 && ip != Ipv4Addr([0; 4])),
            Ok(Op::Ping { length, dst, .. }) => prop_assert!(length as usize <= proto::MAX_PING && dst != Ipv4Addr([0; 4])),
            Ok(Op::Send { handle, length, offset }) => {
                prop_assert!(usize::from(handle) < HANDLES && (1..=proto::MAX_STREAM).contains(&length));
                prop_assert!(offset.checked_add(u64::from(length)).is_some());
            }
            Ok(Op::Connect { peer: (ip, port), .. }) => prop_assert!(port != 0 && ip != Ipv4Addr([0; 4])),
            Ok(Op::Listen { port, backlog, .. }) => prop_assert!(port != 0 && backlog <= proto::MAX_LISTEN_BACKLOG),
            Ok(Op::Accept { handle } | Op::Shutdown { handle }) => prop_assert!(usize::from(handle) < HANDLES),
            Ok(Op::Resolve { length, offset, .. }) => {
                prop_assert!((1..=proto::MAX_NAME as u32).contains(&length));
                prop_assert!(offset.checked_add(u64::from(length)).is_some());
            }
            Ok(_) | Err(Status::Invalid) => {}
            Err(other) => prop_assert!(false, "decode answered {other:?}"),
        }
    }
}
