//! The driving loop over rustls' unbuffered interface: handshake, one request, the answer
//! until the server says it is done, with every bound of [`Limits`].
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::{ClientConnectionData, UnbufferedClientConnection};
use rustls::pki_types::ServerName;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};

use crate::config::Config;
use crate::limits::{INCOMING_BYTES, Limits};
use crate::refusal::{Phase, Refusal, Size};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// Nothing happened in the time asked for.
    Timeout,
    /// The transport failed (reset, no route, ...).
    Failed,
}

/// Bytes in and out of one TCP connection, and a clock that goes forward.
pub trait Io {
    /// Milliseconds on a clock that only goes forward (the monotonic clock). Not the wall clock.
    fn now_ms(&mut self) -> u64;
    /// Read at most `buf.len()` bytes, waiting at most `wait_ms`. `Ok(0)` is the end of the
    /// connection: the peer closed it.
    fn read(&mut self, buf: &mut [u8], wait_ms: u64) -> Result<usize, IoError>;
    /// Write all of `buf`, waiting at most `wait_ms` in all.
    fn write_all(&mut self, buf: &[u8], wait_ms: u64) -> Result<(), IoError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Bytes of plaintext given to the sink.
    pub bytes: u64,
}

/// The largest thing we ever hold to send: the ClientHello, or one record of the request.
const OUTGOING_MAX: usize = 2 * (5 + 16_384 + 256);

/// Handshake, send `request`, give the answer to `sink` until the server ends it with a
/// `close_notify`. `sink` says `false` to stop.
///
/// The end of the connection with no `close_notify` is [`Refusal::Truncated`]: what the sink
/// got may be a part. Nothing here panics on any input from the peer.
///
/// Data before the request, and a close_notify before it, are refused ([`Refusal::Protocol`], [`Refusal::Closed`]),
/// but only as far as this layer can see them: that is best effort. In the segment after the request TLS cannot
/// tell "the server answered nothing" from "the server closed early", and the HTTP layer above must refuse an
/// answer with no status line (docs/design-tls.md, T2).
pub fn get(
    config: &Config,
    host: &str,
    io: &mut impl Io,
    request: &[u8],
    limits: &Limits,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<Outcome, Refusal> {
    if request.len() > limits.request_bytes {
        return Err(Refusal::Usage("the request is too large"));
    }
    let name = ServerName::try_from(host).map_err(|_| Refusal::Usage("not a host name"))?.to_owned();
    config.check_clock()?;
    let map = |e: rustls::Error| Refusal::from_rustls(e, || config.reading());
    let mut conn = UnbufferedClientConnection::new(config.rustls.clone(), name).map_err(map)?;

    let mut d = Drive {
        config,
        limits,
        request,
        start: io.now_ms(),
        outgoing: vec![0u8; 4096],
        used: 0,
        sent: false,
        established: false,
        first_checked: false,
        content: 0,
        rustls_failed: core::cell::Cell::new(false),
    };
    let mut buf = Buffers { incoming: vec![0u8; INCOMING_BYTES], filled: 0 };
    let result = d.run(&mut conn, &mut buf, io, sink);
    // Tell the peer how it ended, if it can be done at once: the close_notify of a clean end, or the
    // alert rustls queued for what it refused. It never changes the result.
    if !matches!(result, Err(Refusal::Io | Refusal::Timeout(_) | Refusal::Usage(_))) {
        d.farewell(&mut conn, &mut buf, io);
    }
    result
}

/// The bytes read and not yet used up. rustls keeps positions in this buffer between calls, so the
/// same buffer, with the `discard` of every call applied, goes to every call, up to the goodbye.
struct Buffers {
    incoming: Vec<u8>,
    filled: usize,
}

impl Buffers {
    fn discard(&mut self, n: usize) {
        if n > 0 {
            self.incoming.copy_within(n..self.filled, 0);
            self.filled -= n;
        }
    }
}

/// What one state asks of the loop.
enum Step {
    /// More to do; whether a read is next, and whether anything moved.
    Go { want_read: bool, progressed: bool },
    /// The answer is complete.
    Done(Outcome),
}

/// Everything about one connection that is not rustls' own state or the transport.
struct Drive<'a> {
    config: &'a Config,
    limits: &'a Limits,
    request: &'a [u8],
    start: u64,
    outgoing: Vec<u8>,
    used: usize,
    sent: bool,
    established: bool,
    /// The first record of the server has been looked at ([`first_record_ok`]).
    first_checked: bool,
    content: u64,
    /// rustls said no (and queued the alert for it): then the goodbye is that one alert and nothing more.
    rustls_failed: core::cell::Cell<bool>,
}

impl Drive<'_> {
    fn map(&self, e: rustls::Error) -> Refusal {
        self.rustls_failed.set(true);
        Refusal::from_rustls(e, || self.config.reading())
    }

    /// The handshake, the request, the answer.
    fn run(
        &mut self,
        conn: &mut UnbufferedClientConnection,
        buf: &mut Buffers,
        io: &mut impl Io,
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<Outcome, Refusal> {
        let limits = self.limits;
        let mut received = 0usize;
        let mut idle = 0u32;

        loop {
            // The clock, whatever the peer does.
            let elapsed = io.now_ms().saturating_sub(self.start);
            if elapsed >= limits.total_ms {
                return Err(Refusal::Timeout(Phase::Total));
            }
            if !self.established && elapsed >= limits.handshake_ms {
                return Err(Refusal::Timeout(Phase::Handshake));
            }

            if !self.first_checked {
                self.first_checked = first_record_ok(buf.incoming.get(..buf.filled).unwrap_or_default())?;
            }
            let UnbufferedStatus { discard, state } = conn.process_tls_records(buf.incoming.get_mut(..buf.filled).unwrap_or_default());
            let step = match state {
                Ok(state) => self.step(state, io, sink),
                Err(e) => Err(self.map(e)),
            };
            // Applied whatever the step came to: the goodbye calls rustls once more with this buffer.
            buf.discard(discard);
            let (want_read, mut progressed) = match step? {
                Step::Done(o) => return Ok(o),
                Step::Go { want_read, progressed } => (want_read, progressed || discard > 0),
            };

            if want_read {
                if buf.filled >= buf.incoming.len() {
                    return Err(Refusal::TooLarge(Size::Record));
                }
                let (wait, phase) = wait_for(io.now_ms().saturating_sub(self.start), self.established, limits);
                let filled = buf.filled;
                let room = buf.incoming.get_mut(filled..).unwrap_or_default();
                match io.read(room, wait) {
                    Ok(0) => return Err(if self.sent { Refusal::Truncated } else { Refusal::Closed }),
                    Ok(n) => {
                        buf.filled += n.min(room.len());
                        if !self.established {
                            received += n;
                            if received > limits.handshake_bytes {
                                return Err(Refusal::TooLarge(Size::Handshake));
                            }
                        }
                        progressed = true;
                    }
                    Err(IoError::Timeout) => return Err(Refusal::Timeout(phase)),
                    Err(IoError::Failed) => return Err(Refusal::Io),
                }
            }

            // A loop that neither reads, writes nor consumes anything has nothing to wait for. This is a
            // safety net: with the rustls of this build every state above either does one of those things or
            // asks for a read (which does, or ends the loop), so no input reaches it. It stays because a
            // newer rustls that gained a state would otherwise make this a loop without end.
            idle = if progressed { 0 } else { idle + 1 };
            if idle > 8 {
                return Err(Refusal::Protocol("no progress".into()));
            }
        }
    }

    fn step(&mut self, state: ConnectionState<'_, '_, ClientConnectionData>, io: &mut impl Io, sink: &mut dyn FnMut(&[u8]) -> bool) -> Result<Step, Refusal> {
        let limits = self.limits;
        let mut want_read = false;
        let mut progressed = false;
        match state {
            ConnectionState::ReadTraffic(mut st) => {
                self.established = true;
                while let Some(record) = st.next_record() {
                    let record = record.map_err(|e| self.map(e))?;
                    if !self.sent && !record.payload.is_empty() {
                        // Data from a server nobody has asked anything (0.5-RTT data, which TLS allows): an
                        // answer to no request is not an answer.
                        return Err(Refusal::Protocol("the server sent data before it was asked".into()));
                    }
                    self.content += record.payload.len() as u64;
                    if self.content > limits.content_bytes {
                        return Err(Refusal::TooLarge(Size::Content));
                    }
                    if !record.payload.is_empty() {
                        progressed = true;
                        if !sink(record.payload) {
                            return Err(Refusal::Stopped);
                        }
                    }
                }
            }
            ConnectionState::EncodeTlsData(mut st) => loop {
                match st.encode(self.outgoing.get_mut(self.used..).unwrap_or_default()) {
                    Ok(n) => {
                        self.used += n;
                        progressed = true;
                        break;
                    }
                    Err(EncodeError::InsufficientSize(e)) => grow(&mut self.outgoing, self.used + e.required_size)?,
                    Err(EncodeError::AlreadyEncoded) => return Err(Refusal::Protocol("encoded twice".into())),
                }
            },
            ConnectionState::TransmitTlsData(st) => {
                self.send(io)?;
                st.done();
                progressed = true;
            }
            ConnectionState::BlockedHandshake => want_read = true,
            ConnectionState::WriteTraffic(mut st) => {
                self.established = true;
                if self.sent {
                    want_read = true;
                } else {
                    loop {
                        match st.encrypt(self.request, self.outgoing.get_mut(self.used..).unwrap_or_default()) {
                            Ok(n) => {
                                self.used += n;
                                break;
                            }
                            Err(EncryptError::InsufficientSize(e)) => grow(&mut self.outgoing, self.used + e.required_size)?,
                            Err(EncryptError::EncryptExhausted) => return Err(Refusal::Protocol("keys exhausted".into())),
                        }
                    }
                    self.send(io)?;
                    self.sent = true;
                    progressed = true;
                }
            }
            ConnectionState::PeerClosed | ConnectionState::Closed => {
                // A close_notify that comes before our request went out ends nothing we asked for.
                return if self.sent { Ok(Step::Done(Outcome { bytes: self.content })) } else { Err(Refusal::Closed) };
            }
            _ => return Err(Refusal::Protocol("a state we do not use".into())),
        }
        Ok(Step::Go { want_read, progressed })
    }

    fn send(&mut self, io: &mut impl Io) -> Result<(), Refusal> {
        let (wait, phase) = wait_for(io.now_ms().saturating_sub(self.start), self.established, self.limits);
        let data = self.outgoing.get(..self.used).unwrap_or_default();
        let r = io.write_all(data, wait);
        self.used = 0;
        match r {
            Ok(()) => Ok(()),
            Err(IoError::Timeout) => Err(Refusal::Timeout(phase)),
            Err(IoError::Failed) => Err(Refusal::Io),
        }
    }

    /// Best effort, after the result is known: after a refusal by rustls, what it queued (the alert, and what came
    /// before it in the queue); otherwise a close_notify, but only if the connection is established and nothing
    /// we encoded is still waiting to go out (a driver refusal in the middle of the handshake says nothing: the
    /// peer would take the goodbye for a part of the handshake). Errors, a slow peer and anything else are ignored: the
    /// result is already what it is. At most four steps, one second, and never past `total_ms` from the start.
    fn farewell(&mut self, conn: &mut UnbufferedClientConnection, buf: &mut Buffers, io: &mut impl Io) {
        let failed = self.rustls_failed.get();
        if !failed && !(self.established && self.used == 0 && !conn.wants_write()) {
            return;
        }
        let end = io.now_ms().saturating_add(FAREWELL_MS).min(self.start.saturating_add(self.limits.total_ms));
        // What was encoded and not sent is not wanted when rustls has said no: the alert goes instead.
        self.used = 0;
        let mut closed = false;
        for _ in 0..4 {
            let left = end.saturating_sub(io.now_ms());
            if left == 0 {
                return;
            }
            let UnbufferedStatus { discard, state } = conn.process_tls_records(buf.incoming.get_mut(..buf.filled).unwrap_or_default());
            let go = match state {
                // What rustls queued: encoded and written at once, because the next call would find the rest of the
                // peer's flight in the buffer and fail on it again, and a second fatal alert is something rustls asserts
                // against. So after a refusal by rustls the loop goes on only while it has more queued (`wants_write`):
                // the alert is not always the first thing there (a Finished may be before it).
                Ok(ConnectionState::EncodeTlsData(mut st)) => match st.encode(self.outgoing.get_mut(self.used..).unwrap_or_default()) {
                    Ok(n) => {
                        let sent = n == 0 || io.write_all(self.outgoing.get(..n).unwrap_or_default(), left).is_ok();
                        self.used = 0;
                        // Nothing more is queued after a refusal: the next call would deframe the peer's bytes again.
                        sent && !(failed && !conn.wants_write())
                    }
                    Err(_) => false,
                },
                Ok(ConnectionState::TransmitTlsData(st)) if !failed => {
                    st.done();
                    false
                }
                Ok(ConnectionState::WriteTraffic(mut st)) if !closed && !failed => {
                    closed = true;
                    match st.queue_close_notify(self.outgoing.get_mut(self.used..).unwrap_or_default()) {
                        // The bytes of the close_notify are ready in `outgoing`: they go as they are.
                        Ok(n) if n > 0 => {
                            let sent = io.write_all(self.outgoing.get(..n).unwrap_or_default(), left).is_ok();
                            self.used = 0;
                            sent
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            buf.discard(discard);
            if !go {
                return;
            }
        }
    }
}

/// How long the goodbye may take: a close_notify is a few bytes, and the answer is already ours.
const FAREWELL_MS: u64 = 1_000;

/// How long one read may wait, and which limit that is.
fn wait_for(elapsed: u64, established: bool, limits: &Limits) -> (u64, Phase) {
    let mut wait = limits.silence_ms;
    let mut phase = Phase::Silence;
    let total_left = limits.total_ms.saturating_sub(elapsed);
    if total_left < wait {
        wait = total_left;
        phase = Phase::Total;
    }
    if !established {
        let left = limits.handshake_ms.saturating_sub(elapsed);
        if left < wait {
            wait = left;
            phase = Phase::Handshake;
        }
    }
    (wait.max(1), phase)
}

fn grow(outgoing: &mut Vec<u8>, need: usize) -> Result<(), Refusal> {
    if need > OUTGOING_MAX {
        return Err(Refusal::TooLarge(Size::Record));
    }
    if outgoing.len() < need {
        outgoing.resize(need, 0);
    }
    Ok(())
}

/// The most bytes of a `ServerHello` (or a `HelloRetryRequest`, which is one) that is taken in the clear: the message with its four bytes of header.
/// A sound one is 90 to 130 bytes (the random, the session identifier we sent back, one key share of 32 to 65 bytes, the version); a retry
/// request carries a cookie that is a few hundred bytes at most. The limit is 2 KiB. See `docs/design-tls.md`, "T3 as built".
pub const SERVER_HELLO_MOST: usize = 2048;

/// What may come in the clear before the first key (docs/design-tls.md, the review of T3, S1): the first record of the server, if it is a
/// handshake record (type 22), starts with a `ServerHello` (type 2) of at most [`SERVER_HELLO_MOST`] bytes. Every later handshake message of
/// TLS 1.3 is in an encrypted record, so a message of another type here is a hostile server (or a TLS 1.2 one, which is refused anyway), and
/// rustls would allocate for each entry of a message of 65 535 bytes before anything is checked: 1.2 MiB for a `Certificate` of empty entries,
/// which anyone on the path can send. The message is not required to be whole in the record (TLS allows it to be cut), and a record that is not
/// a handshake record (an alert, say) is for rustls. `Ok(true)` when the record has been judged (the first nine bytes are in), `Ok(false)` when
/// more bytes are needed first.
fn first_record_ok(bytes: &[u8]) -> Result<bool, Refusal> {
    let Some(&[kind, _, _, hi, lo, hello, a, b, c]) = bytes.first_chunk::<9>() else {
        return Ok(false);
    };
    // Over the size of a record (16 384 and the room of an encrypted one): `Size::Record` is for rustls to say.
    if kind != 22 || usize::from(hi) << 8 | usize::from(lo) > 16_384 + 256 {
        return Ok(true);
    }
    if hello != 2 {
        return Err(Refusal::Protocol("a handshake message in the clear that is not a ServerHello".into()));
    }
    if (usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c)) + 4 > SERVER_HELLO_MOST {
        return Err(Refusal::TooLarge(Size::Message));
    }
    Ok(true)
}
