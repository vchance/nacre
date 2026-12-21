//! TCP, sans I/O (docs/design-network.md 5.4, stage N5 host part).
//!
//! Nothing here reads a clock, a random source or a device. The caller:
//!
//! * hands in every received TCP segment (an IPv4 payload, with the IPv4
//!   source and destination, which the checksum covers) with
//!   [`Socket::process`] or [`Listener::process`], and the current time;
//! * drains segments to send with [`Socket::poll_transmit`] until it returns
//!   `None`, wrapping each in an IPv4 header (`ipv4::emit_header`,
//!   protocol [`crate::ipv4::PROTO_TCP`]); the buffer's length is the largest
//!   segment (header and data) it will take, so it carries the path MTU;
//! * calls [`Socket::poll_at`] for the next time something is due, and calls
//!   `poll_transmit` (or `process`) again then.
//!
//! Time is a monotonic millisecond tick, `u64`, from any origin (a value
//! above 2^62 is taken as 2^62). The initial
//! sequence numbers are RFC 6528's: a SipHash-2-4 of the four-tuple under an
//! [`IsnKey`] the caller supplies (from its entropy source; this crate has
//! none) plus a clock that ticks every 4 microseconds.
//!
//! # Memory
//!
//! A [`Socket`] holds two byte rings, one to send and one to receive, over
//! slices the caller lends it, a table of 4 out-of-order blocks, and a few
//! dozen integers. The receive window is the free space of the receive ring.
//! A [`Listener`] holds a table of half-open connections over a slice the
//! caller lends it (the backlog). Nothing else is kept: a segment for no
//! connection, or one the SYN queue cannot take, leaves no state behind, and
//! [`reply_reset`] answers it from the segment alone. Nothing allocates.
//!
//! # Dispatch
//!
//! The caller owns the table of sockets. For a received segment it finds the
//! socket whose four-tuple matches, else the listener for the destination
//! address and port, else answers with [`reply_reset`] (the caller rate
//! limits those). A [`Verdict::NoSuchConnection`] from `process` asks for
//! the same. A [`Verdict::TimeWaitReuse`] says a socket in TIME-WAIT closed
//! for a new SYN (RFC 6191); offer the segment to the listener.
//! A connection a [`Listener`] has completed is turned into a [`Socket`] with
//! [`Socket::accept`]. A [`Verdict::AcceptFirst`] from `Listener::process`
//! says the segment carries data for a completed connection not yet accepted:
//! `Listener::accept_from` it, `Socket::accept`, and offer the same segment to
//! the socket (nothing is buffered in the listener).
//!
//! # What is and is not here
//!
//! RFC 9293's states, including simultaneous open and close; MSS and window
//! scale; NewReno (RFC 5681, 6582) with an initial window of RFC 6928; RTO
//! per RFC 6298 (minimum 200 ms, maximum 60 s, Karn's rule, back-off);
//! delayed ACK (every second full segment, or 40 ms); Nagle with a `nodelay`
//! flag; zero-window probing; optional keep-alive; RFC 5961 (challenge ACKs,
//! exact-match RST, ACK acceptability), challenge ACKs limited to 100 a
//! second **per socket** (the note says 100/s; a stack-wide limit is the
//! caller's to add); URG is data (RFC 6093); a RST in TIME-WAIT is ignored
//! (RFC 1337). No SACK, no timestamps, no PAWS, no SYN cookies, no ECN, no
//! restart of the window after idle, no path-MTU discovery. Options other
//! than MSS and window scale are skipped.
//!
//! # Known limits and choices
//!
//! * **SYN floods.** The backlog evicts its oldest half-open slot for a new
//!   SYN and gives up half-open slots faster when over half full, but without
//!   SYN cookies a sustained flood still crowds real clients out.
//! * **Rate limits are per socket.** Challenge ACKs and the ACKs that answer
//!   unacceptable segments are each limited to 100 a second per socket. A
//!   stack-wide challenge-ACK limit, if the stack adds one, must be randomised
//!   or stay per socket: a shared, predictable counter is a side channel that
//!   lets an off-path attacker infer sequence numbers (CVE-2016-5696 class).
//!   The ISN key (`IsnKey`) must be fresh from the entropy source at every
//!   boot, never persisted or fixed (RFC 6528).
//! * **TIME-WAIT.** A SYN with a sequence number above `rcv_nxt` closes a
//!   socket in TIME-WAIT at once and is offered to the listener (RFC 1122
//!   4.2.2.13 and RFC 6191 without timestamps). A spoofed SYN with a high
//!   number can therefore end TIME-WAIT early (the same off-path power as
//!   guessing a segment in the window; the old connection's delayed segments
//!   are then no longer protected). A blind FIN does not extend it.
//! * Zero-window probes count against `max_retries` unless the peer answers
//!   them (any acceptable ACK while its window is closed resets the count).
//! * Each ring is capped at 1 GiB (the rest of a longer slice is unused).
//! * Duplicate-ACK window inflation in fast recovery is capped at the data in
//!   flight. Data after an out-of-order FIN is cut at the FIN.

pub mod buffer;
pub mod header;
mod listener;
pub mod rtt;
pub mod seq;
pub mod siphash;
mod socket;

pub use listener::{Accepted, Listener, SynSlot};
pub use siphash::{IsnKey, isn};
pub use socket::{Config, ConnectionError, Keepalive, Socket, State, Verdict};

use crate::Ipv4Addr;
use header::{ACK, Header, RST};

/// An address and a port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Endpoint {
    pub addr: Ipv4Addr,
    pub port: u16,
}

/// A call that the socket's state does not allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The operation does not apply in the socket's state.
    InvalidState,
    /// A port of 0, or buffers too small to run a connection.
    InvalidArgument,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::InvalidState => "invalid state",
            Error::InvalidArgument => "invalid argument",
        })
    }
}

/// The reset that answers a segment for which there is no connection (RFC
/// 9293 3.10.7.1), written to `out`. `src` and `dst` are the segment's IPv4
/// addresses; the reply goes from `dst` to `src`. Returns `None` for a
/// segment that is itself a reset, that does not parse, or when `out` is too
/// small. Keeps no state; the caller limits how many it sends.
pub fn reply_reset(src: Ipv4Addr, dst: Ipv4Addr, segment: &[u8], out: &mut [u8]) -> Option<usize> {
    let seg = header::parse(segment, src, dst).ok()?;
    let h = seg.header;
    if h.has(RST) {
        return None;
    }
    let reply = if h.has(ACK) {
        Header { src_port: h.dst_port, dst_port: h.src_port, seq: h.ack, flags: RST, ..Header::default() }
    } else {
        Header {
            src_port: h.dst_port,
            dst_port: h.src_port,
            ack: h.seq.wrapping_add(seg.seq_len()),
            flags: RST | ACK,
            ..Header::default()
        }
    };
    header::emit(out, dst, src, &reply, &[]).ok()
}
