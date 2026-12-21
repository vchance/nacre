//! A passive open: a listening port and its bounded queue of half-open and
//! just-completed connections (RFC 9293 3.10.7.2).
//!
//! The listener keeps one [`SynSlot`] per connection in progress, in a slice
//! the caller lends it: that is the backlog and the only state an
//! unsolicited segment can create. Its initial sequence number is derived
//! from the key, so a retransmitted SYN gets the same SYN-ACK. A SYN that
//! finds no free slot is dropped. A completed handshake waits in its slot for
//! [`Listener::accept`]; if the caller does not take it within
//! [`READY_LIFE_MS`] the slot is freed, and the peer's next segment is met
//! with a reset.

use super::Endpoint;
use super::header::{self, ACK, Header, RST, SYN};
use super::seq::Seq;
use super::siphash::{IsnKey, isn};
use super::socket::{DEFAULT_MSS, MAX_NOW, Verdict, shift_for};
use crate::Ipv4Addr;

/// How long a completed connection waits to be accepted.
pub const READY_LIFE_MS: u64 = 60_000;
/// SYN-ACKs sent after the first (at 1, 2, 4, 8 and 16 s).
const SYNACK_RETRIES: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    /// SYN received, SYN-ACK sent or due.
    Syn,
    /// The handshake's ACK arrived.
    Ready,
}

/// One connection in progress. Create the slice with `[SynSlot::EMPTY; N]`.
#[derive(Clone, Copy, Debug)]
pub struct SynSlot {
    used: bool,
    state: SlotState,
    remote: Endpoint,
    iss: Seq,
    irs: Seq,
    mss: u16,
    window_scale: Option<u8>,
    window: u16,
    tries: u8,
    due: u64,
    /// A retransmitted SYN asks for the SYN-ACK again now. It does not count
    /// against the timer's tries, so a peer cannot keep a slot alive by it.
    resend: bool,
}

impl SynSlot {
    pub const EMPTY: SynSlot = SynSlot {
        used: false,
        state: SlotState::Syn,
        remote: Endpoint { addr: Ipv4Addr::UNSPECIFIED, port: 0 },
        iss: Seq(0),
        irs: Seq(0),
        mss: 0,
        window_scale: None,
        window: 0,
        tries: 0,
        due: 0,
        resend: false,
    };
}

/// A completed handshake, for [`super::Socket::accept`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub remote: Endpoint,
    pub(super) iss: Seq,
    pub(super) irs: Seq,
    pub(super) mss: u16,
    pub(super) window_scale: Option<u8>,
    pub(super) window: u16,
}

pub struct Listener<'a> {
    local: Endpoint,
    key: IsnKey,
    slots: &'a mut [SynSlot],
    mss: u16,
    /// The window every SYN-ACK announces; the socket that accepts must have
    /// a receive ring at least this large.
    window: usize,
    shift: u8,
    syn_dropped: u32,
}

impl<'a> Listener<'a> {
    /// Listens on `local`. `slots` is the backlog. `rx_capacity` is the size
    /// of the receive ring of the sockets that will accept (it fixes the
    /// window announced).
    pub fn new(local: Endpoint, key: IsnKey, slots: &'a mut [SynSlot], rx_capacity: usize) -> Listener<'a> {
        for s in slots.iter_mut() {
            *s = SynSlot::EMPTY;
        }
        Listener { local, key, slots, mss: DEFAULT_MSS, window: rx_capacity, shift: shift_for(rx_capacity.min(1 << 30)), syn_dropped: 0 }
    }

    pub fn local(&self) -> Endpoint {
        self.local
    }

    /// The MSS announced (default 1 460).
    pub fn set_mss(&mut self, mss: u16) {
        self.mss = mss.max(64);
    }

    /// Slots in use (half-open and waiting for accept).
    pub fn in_use(&self) -> usize {
        self.slots.iter().filter(|s| s.used).count()
    }

    /// SYNs dropped for want of a slot.
    pub fn syn_dropped(&self) -> u32 {
        self.syn_dropped
    }

    fn find(&self, remote: Endpoint) -> Option<usize> {
        self.slots.iter().position(|s| s.used && s.remote == remote)
    }

    /// Feeds a segment addressed to the listening port.
    pub fn process(&mut self, now: u64, src: Ipv4Addr, dst: Ipv4Addr, data: &[u8]) -> Verdict {
        let now = now.min(MAX_NOW);
        let Ok(seg) = header::parse(data, src, dst) else { return Verdict::Dropped };
        let h = seg.header;
        if dst != self.local.addr || h.dst_port != self.local.port {
            return Verdict::Dropped;
        }
        let remote = Endpoint { addr: src, port: h.src_port };
        let found = self.find(remote);

        if h.has(RST) {
            // Only a reset at exactly the next expected number ends a
            // half-open connection (RFC 5961 3.2).
            if let Some(i) = found
                && let Some(slot) = self.slots.get_mut(i)
                    && Seq(h.seq) == slot.irs.plus(1) {
                        slot.used = false;
                    }
            return Verdict::Dropped;
        }
        if h.has(ACK) && !h.has(SYN) {
            let window = self.window;
            let Some(slot) = found.and_then(|i| self.slots.get_mut(i)) else { return Verdict::NoSuchConnection };
            if slot.state == SlotState::Syn && Seq(h.ack) != slot.iss.plus(1) {
                return Verdict::NoSuchConnection; // an unacceptable acknowledgement: reset it
            }
            let in_window = Seq(h.seq).within(slot.irs.plus(1), (window.min(1 << 30) as u32).max(1));
            if slot.state == SlotState::Syn && in_window {
                slot.state = SlotState::Ready;
                slot.window = h.window;
                slot.due = now.saturating_add(READY_LIFE_MS);
                return Verdict::Handled;
            }
            // Out of window, or data for a connection not yet accepted: the
            // peer retransmits.
            return Verdict::Dropped;
        }
        if h.has(SYN) && !h.has(ACK) {
            if let Some(slot) = found.and_then(|i| self.slots.get_mut(i)) {
                if slot.state == SlotState::Syn && Seq(h.seq) == slot.irs {
                    slot.resend = true; // a retransmitted SYN: answer at once
                    return Verdict::Handled;
                }
                return Verdict::Dropped;
            }
            let local = self.local;
            let key = self.key;
            let mss = h.mss.unwrap_or(536);
            let Some(slot) = self.slots.iter_mut().find(|s| !s.used) else {
                self.syn_dropped = self.syn_dropped.saturating_add(1);
                return Verdict::Dropped;
            };
            *slot = SynSlot {
                used: true,
                state: SlotState::Syn,
                remote,
                iss: isn(&key, local, remote, now),
                irs: Seq(h.seq),
                mss,
                window_scale: h.window_scale,
                window: h.window,
                tries: 0,
                due: now,
                resend: false,
            };
            return Verdict::Handled;
        }
        Verdict::NoSuchConnection
    }

    /// The next time `poll_transmit` has a retransmission or an expiry.
    pub fn poll_at(&self) -> Option<u64> {
        self.slots.iter().filter(|s| s.used).map(|s| if s.resend { 0 } else { s.due }).min()
    }

    /// Writes the next SYN-ACK due into `buf`. Returns its length and the
    /// peer to send it to. Call until `None`.
    pub fn poll_transmit(&mut self, now: u64, buf: &mut [u8]) -> Option<(Endpoint, usize)> {
        let now = now.min(MAX_NOW);
        let (local, mss, window, shift) = (self.local, self.mss, self.window, self.shift);
        for slot in self.slots.iter_mut() {
            if !slot.used {
                continue;
            }
            let timed = now >= slot.due;
            if !(slot.resend && slot.state == SlotState::Syn) && !timed {
                continue;
            }
            if !(slot.resend && slot.state == SlotState::Syn) && (slot.state == SlotState::Ready || slot.tries > SYNACK_RETRIES) {
                slot.used = false; // expired
                continue;
            }
            let h = Header {
                src_port: local.port,
                dst_port: slot.remote.port,
                seq: slot.iss.0,
                ack: slot.irs.plus(1).0,
                flags: SYN | ACK,
                window: window.min(0xffff) as u16,
                urgent: 0,
                mss: Some(mss),
                window_scale: slot.window_scale.map(|_| shift),
            };
            let n = header::emit(buf, local.addr, slot.remote.addr, &h, &[]).ok()?;
            if slot.resend {
                slot.resend = false;
            } else {
                slot.due = now.saturating_add(1000u64 << slot.tries.min(8));
                slot.tries += 1;
            }
            return Some((slot.remote, n));
        }
        None
    }

    /// Takes a completed connection, if there is one.
    pub fn accept(&mut self) -> Option<Accepted> {
        let slot = self.slots.iter_mut().find(|s| s.used && s.state == SlotState::Ready)?;
        slot.used = false;
        Some(Accepted {
            remote: slot.remote,
            iss: slot.iss,
            irs: slot.irs,
            mss: slot.mss,
            window_scale: slot.window_scale,
            window: slot.window,
        })
    }
}
