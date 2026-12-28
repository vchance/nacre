//! What the client writes after it has refused, and when it says nothing: a hostile server made up with the fuzz
//! build's provider (records with no encryption, zero HMAC, accepted signatures: `fuzz/tls_support.rs`, shared here), so
//! that exact flights can be sent, and the writes of the client are listed and compared.
use nacre_tls::{Limits, Refusal, Size};

#[path = "../../../fuzz/tls_support.rs"]
mod support;
use nacre_tls::{Io, IoError};
use support::{client_hello, seed_certs, server_hello, session_config};

fn record(out: &mut Vec<u8>, inner: u8, payload: &[u8]) {
    let n = payload.len() + 1;
    out.extend_from_slice(&[0x17, 3, 3, (n >> 8) as u8, n as u8]);
    out.extend_from_slice(payload);
    out.push(inner);
}

fn handshake(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![kind, (body.len() >> 16) as u8, (body.len() >> 8) as u8, body.len() as u8];
    m.extend_from_slice(body);
    m
}

/// ServerHello, EncryptedExtensions, Certificate, CertificateVerify: the flight up to (not with) Finished.
fn flight() -> Vec<u8> {
    let certs = seed_certs();
    let mut stream = server_hello(client_hello(), [9; 32], [7; 32]).unwrap();
    let mut list = Vec::new();
    for c in [&certs[2], &certs[1]] {
        list.extend_from_slice(&[(c.len() >> 16) as u8, (c.len() >> 8) as u8, c.len() as u8]);
        list.extend_from_slice(c);
        list.extend_from_slice(&[0, 0]);
    }
    let mut cert = vec![0, (list.len() >> 16) as u8, (list.len() >> 8) as u8, list.len() as u8];
    cert.extend_from_slice(&list);
    let mut verify = vec![0x04, 0x03, 0, 71];
    verify.extend_from_slice(&[0x30; 71]);
    record(&mut stream, 22, &handshake(8, &[0, 0]));
    record(&mut stream, 22, &handshake(11, &cert));
    record(&mut stream, 22, &handshake(15, &verify));
    stream
}

/// A transport that gives the server's bytes in stages: the first at once, each later one when the client has written
/// one more time since (an answer comes after the request), and the end of the connection after the last.
struct Staged {
    stages: Vec<Vec<u8>>,
    next: usize,
    pending: Vec<u8>,
    clock: u64,
    sizes: Vec<usize>,
    sink_says: bool,
}

impl Io for Staged {
    fn now_ms(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn read(&mut self, buf: &mut [u8], _: u64) -> Result<usize, IoError> {
        if self.pending.is_empty() {
            // Stage 0 at once; stage n after the n-th write beyond the hello (the request is the third write).
            if self.next == 0 || self.sizes.len() >= self.next + 2 {
                if let Some(s) = self.stages.get(self.next) {
                    self.pending = s.clone();
                    self.next += 1;
                }
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
    fn write_all(&mut self, b: &[u8], _: u64) -> Result<(), IoError> {
        self.sizes.push(b.len());
        Ok(())
    }
}

fn run(stages: Vec<Vec<u8>>, limits: &Limits, keep: bool) -> (Result<nacre_tls::Outcome, Refusal>, Vec<usize>) {
    let mut io = Staged { stages, next: 0, pending: Vec::new(), clock: 0, sizes: Vec::new(), sink_says: keep };
    let says = io.sink_says;
    let r = nacre_tls::get(session_config(), "good.test", &mut io, b"GET / HTTP/1.1\r\n\r\n", limits, &mut |_| says);
    (r, io.sizes)
}

fn fetch(stream: Vec<u8>, limits: &Limits) -> (Result<nacre_tls::Outcome, Refusal>, Vec<usize>) {
    run(vec![stream], limits, true)
}

fn hello_len() -> usize {
    let (_, sizes) = run(vec![], &Limits::DEFAULT, true);
    sizes[0]
}

/// The size of an unencrypted record of the client's with `n` bytes inside, and an inner type: 5 + n + 1.
const FINISHED: usize = 5 + 36 + 1;
const ALERT: usize = 5 + 2 + 1;

#[test]
fn a_finished_and_a_bad_ticket_in_one_record_get_the_alert_after_our_finished() {
    // The server's Finished and, in the same record, a NewSessionTicket that is not one: our Finished is queued
    // before the error, so the alert is not the first thing queued. It used to be that the alert was never sent.
    let mut s = flight();
    record(&mut s, 22, &[handshake(20, &[0u8; 32]), handshake(4, &[0, 1, 2])].concat());
    let (r, writes) = fetch(s, &Limits::DEFAULT);
    assert!(matches!(r, Err(Refusal::Protocol(_))), "{r:?}");
    assert_eq!(writes, vec![hello_len(), FINISHED, ALERT], "the hello, our Finished, the alert: and no request");
}

#[test]
fn a_good_handshake_ends_with_the_request_and_the_close_notify() {
    // The control for the tests below: the same flight, finished, then an answer and a close_notify.
    let mut s = flight();
    record(&mut s, 22, &handshake(20, &[0u8; 32]));
    let mut answer = Vec::new();
    record(&mut answer, 23, b"HTTP/1.1 200 OK\r\n\r\n");
    record(&mut answer, 21, &[1, 0]);
    let (r, writes) = run(vec![s, answer], &Limits::DEFAULT, true);
    assert_eq!(r.map(|o| o.bytes), Ok(19));
    assert_eq!(writes.len(), 4, "{writes:?}");
    assert_eq!(&writes[..2], &[hello_len(), FINISHED + 6], "the hello, then a change_cipher_spec (6) and our Finished");
    assert_eq!(writes[3], ALERT, "the close_notify");
}

#[test]
fn a_refusal_by_the_driver_in_the_middle_of_the_handshake_says_nothing() {
    // The handshake's limit is 500 bytes and the flight is more: refused with the hello the only thing written. It used
    // to carry on with the handshake (the server saw a finished one and a clean close).
    let mut limits = Limits::DEFAULT;
    limits.handshake_bytes = 500;
    let (r, writes) = fetch(flight(), &limits);
    assert_eq!(r, Err(Refusal::TooLarge(Size::Handshake)));
    assert_eq!(writes, vec![hello_len()]);
}

#[test]
fn data_before_the_request_says_nothing_either() {
    // Finished and application data in the next record: the data is refused while our Finished is still waiting to go out.
    // It used to drop the Finished, write nothing, and send a close_notify the server could not read.
    let mut s = flight();
    record(&mut s, 22, &handshake(20, &[0u8; 32]));
    record(&mut s, 23, b"early");
    let (r, writes) = fetch(s, &Limits::DEFAULT);
    assert_eq!(r, Err(Refusal::Protocol("the server sent data before it was asked".into())));
    assert_eq!(writes, vec![hello_len()]);
}

#[test]
fn a_refusal_by_the_driver_after_the_request_ends_with_a_close_notify() {
    // The sink stops the answer: established, nothing waiting, so the goodbye is sent (and is the last write).
    let mut s = flight();
    record(&mut s, 22, &handshake(20, &[0u8; 32]));
    let mut answer = Vec::new();
    record(&mut answer, 23, b"HTTP/1.1 200 OK\r\n\r\n");
    let (r, sizes) = run(vec![s, answer], &Limits::DEFAULT, false);
    assert_eq!(r, Err(Refusal::Stopped));
    assert_eq!(sizes.last(), Some(&ALERT), "{sizes:?}");
    assert!(sizes.iter().all(|n| *n > 0), "no write of no bytes: {sizes:?}");
}
