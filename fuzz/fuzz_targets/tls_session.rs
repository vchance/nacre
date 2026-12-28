//! A server that gets through the handshake, against the whole client (`nacre_tls::get`): the fuzzer's bytes
//! reach what `tls_records` cannot get to, because there the certificate is refused: Finished, the tickets,
//! KeyUpdate, alerts and the application data of an established session. The server is made up here: the
//! seed chain of `tls_chain` with signatures that are accepted whatever they are, records with no encryption
//! and an HMAC of zeros (so that Finished is 32 zero bytes). That provider is in this fuzz build only
//! (`tls_support.rs`, `test-provider`: `scripts/check-tls.py` keeps it out of the program).
//!
//! Input: a flag byte (bit 0: change one byte of the handshake the server sends; bit 1: send the end
//! certificate alone, which the client must refuse), the chunk size the transport gives, the server's key share,
//! the change (3 bytes, if bit 0), then the rest of the session as records: a kind, two bytes of length, the payload.
//!
//! Checks: nothing panics; the sink never gets more than the application data the script sent; the loop's
//! "no progress" safety net is never what ends a connection; and an unchanged handshake with no more records
//! gets to the request and ends as `Truncated` (so the target does reach the established state).
//!
//! Run with `cargo +nightly fuzz run tls_session` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_tls::{Limits, Refusal};

#[path = "../tls_support.rs"]
mod support;
use support::{Script, client_hello, seed_certs, server_hello, session_config};

/// One record of the server's, with `inner` as the inner content type (no encryption in this build).
fn record(out: &mut Vec<u8>, inner: u8, payload: &[u8]) {
    let n = (payload.len() + 1).min(0xffff);
    out.extend_from_slice(&[0x17, 3, 3, (n >> 8) as u8, n as u8]);
    out.extend_from_slice(&payload[..n - 1]);
    out.push(inner);
}

fn handshake(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![kind, (body.len() >> 16) as u8, (body.len() >> 8) as u8, body.len() as u8];
    m.extend_from_slice(body);
    m
}

fuzz_target!(|data: &[u8]| {
    let hello = client_hello();
    if data.len() < 2 + 32 {
        return;
    }
    let (flags, rest) = data.split_first().unwrap();
    let (chunk, rest) = rest.split_first().unwrap();
    let (key, mut rest) = rest.split_at(32);
    let certs = seed_certs(); // root, intermediate, leaf
    let Some(mut stream) = server_hello(hello, [9; 32], key.try_into().unwrap()) else { return };

    // The handshake the client takes: EncryptedExtensions, Certificate, CertificateVerify, Finished.
    let mut list = Vec::new();
    let chain: &[&Vec<u8>] = if flags & 2 == 0 { &[&certs[2], &certs[1]] } else { &[&certs[2]] };
    for c in chain {
        list.extend_from_slice(&[(c.len() >> 16) as u8, (c.len() >> 8) as u8, c.len() as u8]);
        list.extend_from_slice(c);
        list.extend_from_slice(&[0, 0]);
    }
    let mut cert_body = vec![0, (list.len() >> 16) as u8, (list.len() >> 8) as u8, list.len() as u8];
    cert_body.extend_from_slice(&list);
    let mut verify_body = vec![0x04, 0x03, 0, 71];
    verify_body.extend_from_slice(&[0x30; 71]);
    let mut messages = vec![
        handshake(8, &[0, 0]),
        handshake(11, &cert_body),
        handshake(15, &verify_body),
        handshake(20, &[0u8; 32]),
    ];
    if flags & 1 != 0 && rest.len() >= 3 {
        let (e, r) = rest.split_at(3);
        rest = r;
        let m = &mut messages[usize::from(e[0]) % 4];
        let at = (usize::from(e[1]) << 8 | usize::from(e[2])) % m.len();
        m[at] ^= e[0] | 1;
    }
    for m in &messages {
        record(&mut stream, 22, m);
    }

    // The established session, as the script says.
    let tail_empty = rest.is_empty();
    let mut app_bytes = 0usize;
    while rest.len() >= 3 {
        let n = ((usize::from(rest[1]) << 8 | usize::from(rest[2])) % 1500).min(rest.len() - 3);
        let payload = &rest[3..3 + n];
        match rest[0] % 8 {
            0 => {
                app_bytes += payload.len();
                record(&mut stream, 23, payload);
            }
            1 => record(&mut stream, 22, &handshake(4, payload)),
            2 => record(&mut stream, 22, &handshake(24, &[payload.first().copied().unwrap_or(0) % 3])),
            3 => record(&mut stream, 21, payload),
            4 => record(&mut stream, 22, &handshake(payload.first().copied().unwrap_or(0), payload.get(1..).unwrap_or(&[]))),
            5 => {
                // Any inner type: one that happens to be 23 is application data too.
                let kind = payload.first().copied().unwrap_or(0);
                let body = payload.get(1..).unwrap_or(&[]);
                if kind == 23 {
                    app_bytes += body.len();
                }
                record(&mut stream, kind, body);
            }
            6 => record(&mut stream, 21, &[1, 0]),
            _ => {
                let (a, b) = payload.split_at(payload.len() / 2);
                app_bytes += payload.len();
                record(&mut stream, 23, a);
                record(&mut stream, 23, b);
            }
        }
        rest = &rest[3 + n..];
    }

    let mut io = Script { data: stream, at: 0, clock: 0, chunk: 1 + usize::from(*chunk) * 7, writes: 0, sizes: Vec::new() };
    let mut got = 0usize;
    let r = nacre_tls::get(session_config(), "good.test", &mut io, b"GET / HTTP/1.1\r\n\r\n", &Limits::DEFAULT, &mut |b| {
        got += b.len();
        true
    });
    assert!(got <= app_bytes, "the client gave out {got} bytes, the server sent {app_bytes}");
    assert!(r != Err(Refusal::Protocol("no progress".into())), "the safety net of the loop ended a connection");
    if flags & 3 == 0 && tail_empty {
        // A good handshake and nothing after it: the request goes out, and the end of the data is a truncation.
        let key_refused = matches!(&r, Err(Refusal::Protocol(m)) if m.contains("KeyShare"));
        assert!(r == Err(Refusal::Truncated) || key_refused, "an unchanged handshake did not get through: {r:?}");
        if !key_refused {
            assert!(io.writes >= 3, "no request was sent: {} writes", io.writes);
        }
    }
});
