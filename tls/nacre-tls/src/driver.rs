//! The driving loop over rustls' unbuffered interface: handshake, one request, the answer
//! until the server says it is done, with every bound of [`Limits`].
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::UnbufferedClientConnection;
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

    let start = io.now_ms();
    let mut incoming = vec![0u8; INCOMING_BYTES];
    let mut filled = 0usize;
    let mut outgoing: Vec<u8> = vec![0u8; 4096];
    let mut used = 0usize;
    let mut sent = false;
    let mut established = false;
    let mut received = 0usize;
    let mut content = 0u64;
    let mut idle = 0u32;

    loop {
        // The clock, whatever the peer does.
        let elapsed = io.now_ms().saturating_sub(start);
        if elapsed >= limits.total_ms {
            return Err(Refusal::Timeout(Phase::Total));
        }
        if !established && elapsed >= limits.handshake_ms {
            return Err(Refusal::Timeout(Phase::Handshake));
        }

        let UnbufferedStatus { discard, state } = conn.process_tls_records(incoming.get_mut(..filled).unwrap_or_default());
        let mut want_read = false;
        let mut progressed = discard > 0;
        match state.map_err(map)? {
            ConnectionState::ReadTraffic(mut st) => {
                established = true;
                while let Some(record) = st.next_record() {
                    let record = record.map_err(map)?;
                    content += record.payload.len() as u64;
                    if content > limits.content_bytes {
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
                match st.encode(outgoing.get_mut(used..).unwrap_or_default()) {
                    Ok(n) => {
                        used += n;
                        progressed = true;
                        break;
                    }
                    Err(EncodeError::InsufficientSize(e)) => grow(&mut outgoing, used + e.required_size)?,
                    Err(EncodeError::AlreadyEncoded) => return Err(Refusal::Protocol("encoded twice".into())),
                }
            },
            ConnectionState::TransmitTlsData(st) => {
                send(io, &outgoing, &mut used, start, established, limits)?;
                st.done();
                progressed = true;
            }
            ConnectionState::BlockedHandshake => want_read = true,
            ConnectionState::WriteTraffic(mut st) => {
                established = true;
                if sent {
                    want_read = true;
                } else {
                    loop {
                        match st.encrypt(request, outgoing.get_mut(used..).unwrap_or_default()) {
                            Ok(n) => {
                                used += n;
                                break;
                            }
                            Err(EncryptError::InsufficientSize(e)) => grow(&mut outgoing, used + e.required_size)?,
                            Err(EncryptError::EncryptExhausted) => return Err(Refusal::Protocol("keys exhausted".into())),
                        }
                    }
                    send(io, &outgoing, &mut used, start, established, limits)?;
                    sent = true;
                    progressed = true;
                }
            }
            ConnectionState::PeerClosed | ConnectionState::Closed => return Ok(Outcome { bytes: content }),
            _ => return Err(Refusal::Protocol("a state we do not use".into())),
        }

        if discard > 0 {
            incoming.copy_within(discard..filled, 0);
            filled -= discard;
        }

        if want_read {
            if filled >= incoming.len() {
                return Err(Refusal::TooLarge(Size::Record));
            }
            let (wait, phase) = wait_for(io.now_ms().saturating_sub(start), established, limits);
            let buf = incoming.get_mut(filled..).unwrap_or_default();
            match io.read(buf, wait) {
                Ok(0) => return Err(if sent { Refusal::Truncated } else { Refusal::Closed }),
                Ok(n) => {
                    let n = n.min(buf_len(&incoming, filled));
                    filled += n;
                    if !established {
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

        // A loop that neither reads, writes nor consumes anything has nothing to wait for.
        idle = if progressed { 0 } else { idle + 1 };
        if idle > 8 {
            return Err(Refusal::Protocol("no progress".into()));
        }
    }
}

fn buf_len(incoming: &[u8], filled: usize) -> usize {
    incoming.len() - filled
}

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

fn send(
    io: &mut impl Io,
    outgoing: &[u8],
    used: &mut usize,
    start: u64,
    established: bool,
    limits: &Limits,
) -> Result<(), Refusal> {
    let (wait, phase) = wait_for(io.now_ms().saturating_sub(start), established, limits);
    let data = outgoing.get(..*used).unwrap_or_default();
    let r = io.write_all(data, wait);
    *used = 0;
    match r {
        Ok(()) => Ok(()),
        Err(IoError::Timeout) => Err(Refusal::Timeout(phase)),
        Err(IoError::Failed) => Err(Refusal::Io),
    }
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
