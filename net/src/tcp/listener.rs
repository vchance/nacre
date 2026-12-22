//! A passive open: a listening port and its bounded queue of half-open and
//! just-completed connections (RFC 9293 3.10.7.2).
//!
//! The listener keeps one [`SynSlot`] per connection in progress, in a slice
//! the caller lends it: that is the backlog and the only state an
//! unsolicited segment can create. Its initial sequence number is derived
//! from the key, so a retransmitted SYN gets the same SYN-ACK. A SYN that
//! finds no free slot evicts the oldest half-open one (never a completed
//! handshake: with none to evict it is dropped), and while the backlog is more
//! than half full a half-open slot gets 3 SYN-ACKs, not 6. That bounds how
//! long spoofed SYNs hold slots, but it is not a defence: a flood of more than
//! about `slots / 7` SYNs a second still crowds real clients out. **SYN
//! cookies are a gap** (the design defers them). A completed handshake waits
//! in its slot for [`Listener::accept`] or [`Listener::accept_from`]; if the
//! caller does not take it within [`READY_LIFE_MS`] the slot is freed, and the
//! peer's next segment is met with a reset. A data segment (or the handshake's
//! own ACK with data) that arrives before the caller has accepted is not
//! kept: `process` returns [`Verdict::AcceptFirst`], and the caller accepts
//! that connection and offers the same segment to the new socket.

use super::Endpoint;
use super::header::{self, ACK, FIN, Header, RST, SYN};
use super::seq::Seq;
use super::siphash::{IsnKey, isn};
use super::socket::{DEFAULT_MSS, MAX_NOW, Verdict, shift_for};
use crate::Ipv4Addr;

/// How long a completed connection waits to be accepted.
pub const READY_LIFE_MS: u64 = 60_000;
/// SYN-ACKs sent after the first (at 1, 2, 4, 8 and 16 s).
const SYNACK_RETRIES: u8 = 5;
/// The same while the backlog is more than half full (1, 2 and 4 s).
const SYNACK_RETRIES_BUSY: u8 = 2;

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
    /// When the SYN arrived: the oldest half-open slot is the one evicted.
    born: u64,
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
        born: 0,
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
    /// The shift the listener announced in its SYN-ACK (0 if the peer sent
    /// none): the socket must use it.
    pub(super) rcv_shift: u8,
    /// The window field of that SYN-ACK: the receive ring must hold it.
    pub(super) rcv_window: u16,
}

impl Accepted {
    /// The sequence number of a RST the peer will accept for this connection
    /// (our next, after the SYN-ACK): for a caller that cannot take it.
    pub fn reset_seq(&self) -> u32 {
        self.iss.plus(1).0
    }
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
    syn_evicted: u32,
}

impl<'a> Listener<'a> {
    /// Listens on `local`. `slots` is the backlog. `rx_capacity` is the size
    /// of the receive ring of the sockets that will accept (it fixes the
    /// window announced).
    pub fn new(local: Endpoint, key: IsnKey, slots: &'a mut [SynSlot], rx_capacity: usize) -> Listener<'a> {
        for s in slots.iter_mut() {
            *s = SynSlot::EMPTY;
        }
        Listener { local, key, slots, mss: DEFAULT_MSS, window: rx_capacity, shift: shift_for(rx_capacity.min(1 << 30)), syn_dropped: 0, syn_evicted: 0 }
    }

    pub fn local(&self) -> Endpoint {
        self.local
    }

    /// The MSS announced (default 1 460).
    pub fn set_mss(&mut self, mss: u16) {
        self.mss = mss.max(64);
    }

    /// Completed handshakes waiting for `accept`.
    pub fn ready(&self) -> usize {
        self.slots.iter().filter(|s| s.used && s.state == SlotState::Ready).count()
    }

    /// Ends the listener and gives back the backlog slice it was lent.
    pub fn into_slots(self) -> &'a mut [SynSlot] {
        self.slots
    }

    /// Slots in use (half-open and waiting for accept).
    pub fn in_use(&self) -> usize {
        self.slots.iter().filter(|s| s.used).count()
    }

    /// SYNs dropped for want of a slot (the backlog held only completed
    /// handshakes waiting for accept).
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
            let carries = !seg.payload.is_empty() || h.has(FIN);
            if slot.state == SlotState::Syn && in_window {
                slot.state = SlotState::Ready;
                slot.window = h.window;
                slot.due = now.saturating_add(READY_LIFE_MS);
                // The ACK that carries the request: the socket must see it.
                return if carries { Verdict::AcceptFirst } else { Verdict::Handled };
            }
            if slot.state == SlotState::Ready && in_window && carries {
                return Verdict::AcceptFirst; // the caller has not accepted yet
            }
            // Out of window, or a bare ACK again: nothing to do.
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
            // A full backlog gives up its oldest half-open slot to the new SYN,
            // so a flood of spoofed SYNs cannot keep real clients out; slots
            // whose handshake is complete are never evicted.
            let free = self.slots.iter().position(|s| !s.used).or_else(|| {
                self.slots.iter().enumerate().filter(|(_, s)| s.state == SlotState::Syn).min_by_key(|(_, s)| s.born).map(|(i, _)| i)
            });
            let evicting = free.and_then(|i| self.slots.get(i)).is_some_and(|s| s.used);
            let Some(slot) = free.and_then(|i| self.slots.get_mut(i)) else {
                self.syn_dropped = self.syn_dropped.saturating_add(1);
                return Verdict::Dropped;
            };
            if evicting {
                self.syn_evicted = self.syn_evicted.saturating_add(1);
            }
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
                born: now,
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
        // Over half full the backlog is likely under attack: a half-open slot
        // is held for 3 SYN-ACKs (7 s), not 6 (63 s).
        let limit = if self.slots.iter().filter(|s| s.used).count() * 2 > self.slots.len() { SYNACK_RETRIES_BUSY } else { SYNACK_RETRIES };
        for slot in self.slots.iter_mut() {
            if !slot.used {
                continue;
            }
            let timed = now >= slot.due;
            if !(slot.resend && slot.state == SlotState::Syn) && !timed {
                continue;
            }
            if !(slot.resend && slot.state == SlotState::Syn) && (slot.state == SlotState::Ready || slot.tries > limit) {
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

    /// Half-open slots given up for a newer SYN when the backlog was full.
    pub fn syn_evicted(&self) -> u32 {
        self.syn_evicted
    }

    /// Takes the completed connection from `remote`, if it is ready.
    pub fn accept_from(&mut self, remote: Endpoint) -> Option<Accepted> {
        let i = self.slots.iter().position(|s| s.used && s.state == SlotState::Ready && s.remote == remote)?;
        self.take(i)
    }

    /// Takes a completed connection, if there is one.
    pub fn accept(&mut self) -> Option<Accepted> {
        let i = self.slots.iter().position(|s| s.used && s.state == SlotState::Ready)?;
        self.take(i)
    }

    fn take(&mut self, i: usize) -> Option<Accepted> {
        let (shift, window) = (self.shift, self.window);
        let slot = self.slots.get_mut(i)?;
        slot.used = false;
        Some(Accepted {
            remote: slot.remote,
            iss: slot.iss,
            irs: slot.irs,
            mss: slot.mss,
            window_scale: slot.window_scale,
            window: slot.window,
            rcv_shift: if slot.window_scale.is_some() { shift } else { 0 },
            rcv_window: window.min(0xffff) as u16,
        })
    }
}
