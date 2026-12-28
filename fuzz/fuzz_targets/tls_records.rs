//! A hostile server against the whole client (`nacre_tls::get`), with a provider whose records are not
//! encrypted (it is made here, and the library has it only when built with `test-provider`): so that
//! the fuzzer's bytes are what the handshake parser, the state machine and the driving loop read,
//! not a ciphertext they would reject. The ServerHello is made right (it echoes the ClientHello's
//! session id); the input is then cut into records: two bytes of length, a byte of inner type, the
//! payload. Nothing may panic, memory is bounded by the limits, and an answer the server did not give
//! must never be taken for one.
//!
//! Run with `cargo +nightly fuzz run tls_records` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_tls::Limits;

#[path = "../tls_support.rs"]
mod support;
use support::{Script, client_hello, config, server_hello};

fuzz_target!(|data: &[u8]| {
    let hello = client_hello();
    if data.len() < 66 {
        return;
    }
    let (random, rest) = data.split_at(32);
    let (key, rest) = rest.split_at(32);
    let (chunk, mut rest) = rest.split_first().unwrap();
    let Some(mut stream) = server_hello(hello, random.try_into().unwrap(), key.try_into().unwrap()) else { return };
    // The rest, as records of the inner kind and size the input says.
    while rest.len() >= 3 {
        let n = ((usize::from(rest[0]) << 8 | usize::from(rest[1])) % 1500).min(rest.len() - 3);
        let typ = rest[2];
        let payload = &rest[3..3 + n];
        stream.extend_from_slice(&[0x17, 3, 3, ((n + 1) >> 8) as u8, (n + 1) as u8]);
        stream.extend_from_slice(payload);
        stream.push(typ);
        rest = &rest[3 + n..];
    }
    let mut io = Script { data: stream, at: 0, clock: 0, chunk: 1 + usize::from(*chunk) * 7, writes: 0, sizes: Vec::new() };
    let mut got = 0usize;
    let r = nacre_tls::get(config(), "good.test", &mut io, b"GET / HTTP/1.1\r\n\r\n", &Limits::DEFAULT, &mut |b| {
        got += b.len();
        true
    });
    // Nobody signed anything: there is no certificate the roots (none) would take, so no answer.
    assert!(r.is_err() && got == 0, "an answer from nothing: {r:?} {got}");
});
