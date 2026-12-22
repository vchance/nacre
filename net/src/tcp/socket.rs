//! One TCP connection: the state machine of RFC 9293 3.10, with the
//! congestion control, timers and security checks of the module's list.

use super::buffer::{Assembler, Ring};
use super::header::{self, ACK, FIN, Header, MAX_SHIFT, PSH, RST, SYN};
use super::listener::Accepted;
use super::rtt::Rtt;
use super::seq::Seq;
use super::siphash::{IsnKey, isn};
use super::{Endpoint, Error};
use crate::Ipv4Addr;

/// The default MSS sent: 1 500 less the IPv4 and TCP headers.
pub const DEFAULT_MSS: u16 = 1460;
/// The MSS assumed of a peer that sends none (RFC 9293 3.7.1).
const DEFAULT_PEER_MSS: u16 = 536;
/// The smallest MSS honoured; a smaller one is raised to it.
const MIN_PEER_MSS: u16 = 64;
/// Challenge ACKs a socket sends in a second (RFC 5961 7).
const CHALLENGE_PER_SECOND: u16 = 100;

/// RFC 9293's states, less LISTEN (a [`super::Listener`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Closed,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

/// Why a connection ended other than by an orderly close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionError {
    /// A reset arrived in a synchronized state, or the application aborted.
    Reset,
    /// A reset answered the SYN.
    Refused,
    /// Retransmissions or keep-alives went unanswered.
    TimedOut,
}

/// What `process` did with a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The segment was for this connection and was used (or answered).
    Handled,
    /// It was refused and nothing needs sending beyond what `poll_transmit`
    /// will say: a bad checksum, another connection's, out of window.
    Dropped,
    /// The socket is closed: the caller answers with [`super::reply_reset`].
    NoSuchConnection,
    /// The socket was in TIME-WAIT and the segment is a new SYN, acceptable
    /// by RFC 6191; the socket is now closed. Offer the segment to a listener.
    TimeWaitReuse,
    /// A listener's segment for a connection it has completed but the caller
    /// has not yet accepted, and the segment carries data or a FIN: take the
    /// connection with [`super::Listener::accept_from`] and
    /// [`Socket::accept`], then offer this same segment to the socket.
    AcceptFirst,
}

/// Keep-alive (RFC 9293 3.8.4): off by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keepalive {
    /// Silence before the first probe, ms.
    pub idle_ms: u64,
    /// Between probes, ms.
    pub interval_ms: u64,
    /// Unanswered probes before the connection is dropped.
    pub count: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// The MSS we announce and the most we send in a segment.
    pub mss: u16,
    /// Send small segments at once (no Nagle).
    pub nodelay: bool,
    pub keepalive: Option<Keepalive>,
    /// Delay of an ACK that is not sent at once, ms (40).
    pub delayed_ack_ms: u32,
    /// TIME-WAIT, ms (60 000: twice an MSL of 30 s).
    pub time_wait_ms: u32,
    /// Retransmissions of data before the connection is dropped (12).
    pub max_retries: u8,
    /// Retransmissions of a SYN before the connect fails (6).
    pub syn_retries: u8,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            mss: DEFAULT_MSS,
            nodelay: false,
            keepalive: None,
            delayed_ack_ms: 40,
            time_wait_ms: 60_000,
            max_retries: 12,
            syn_retries: 6,
        }
    }
}

/// The smallest window-scale shift that lets `capacity` bytes be announced
/// in 16 bits.
pub(super) fn shift_for(capacity: usize) -> u8 {
    let mut shift = 0u8;
    while shift < MAX_SHIFT && (capacity >> shift) > 0xffff {
        shift += 1;
    }
    shift
}

/// Times above this are taken to be this, so that a timer set `rto` after
/// `now` is always after `now` (saturating addition at `u64::MAX` would make
/// it fire for ever).
pub(super) const MAX_NOW: u64 = 1 << 62;

/// The most window a socket will ever announce: its receive ring is capped
/// here (1 GiB).
const MAX_WINDOW: usize = 1 << 30;

#[derive(Debug)]
pub struct Socket<'a> {
    state: State,
    cfg: Config,
    local: Endpoint,
    remote: Endpoint,
    rx: Ring<'a>,
    tx: Ring<'a>,
    asm: Assembler,

    // Send side (RFC 9293 3.3.1).
    iss: Seq,
    snd_una: Seq,
    snd_nxt: Seq,
    /// The highest sequence number sent, plus one: `snd_nxt` goes back to
    /// `snd_una` after a timeout, but acknowledgements up to here are valid.
    snd_max: Seq,
    snd_wnd: u32,
    snd_wl1: Seq,
    snd_wl2: Seq,
    max_snd_wnd: u32,
    /// The sequence number of the first byte in `tx`.
    tx_head: Seq,
    /// The application has closed its side; the FIN follows the data.
    fin_queued: bool,
    peer_mss: u16,
    snd_shift: u8,

    // Receive side.
    irs: Seq,
    rcv_nxt: Seq,
    /// The highest right edge of the window ever announced. Only grows, so
    /// the window never shrinks (RFC 9293 3.8.6.2.1).
    rcv_adv: Seq,
    rcv_shift: u8,
    /// The shift we want, announced in our SYN.
    want_shift: u8,
    /// Both sides sent window scale.
    ws_ok: bool,
    /// The window sent in our SYN, unscaled.
    syn_window: u16,
    rx_unacked: usize,
    /// Where the peer's FIN falls, when it arrived ahead of data still missing.
    ooo_fin: Option<Seq>,

    // Congestion control (RFC 5681, 6582).
    cwnd: u32,
    ssthresh: u32,
    ca_acc: u32,
    dup_acks: u8,
    recover: Seq,
    in_recovery: bool,

    // Timers, all as absolute times.
    rtt: Rtt,
    backoff: u8,
    retries: u8,
    rexmit_at: Option<u64>,
    persist_at: Option<u64>,
    delack_at: Option<u64>,
    timewait_at: Option<u64>,
    keepalive_at: Option<u64>,
    keepalive_sent: u8,
    /// A segment being timed: its end sequence and when it left.
    rtt_probe: Option<(Seq, u64)>,
    /// The sequence number of the FIN, once chosen.
    fin_seq: Option<Seq>,

    // Things to send.
    ack_now: bool,
    rexmit_now: bool,
    /// A reset to send: its sequence number, and whether the socket closes
    /// after it (an abort) or stays (an answer to a segment).
    pending_rst: Option<(Seq, bool)>,
    keepalive_probe: bool,

    challenge_window_start: u64,
    challenge_count: u16,
    /// Challenge ACKs sent in all, and refused for the caller's gate.
    challenges_sent: u32,
    challenges_gated: u32,
    /// The caller's gate on challenge ACKs (a stack-wide backstop).
    challenge_gate: bool,
    oow_window_start: u64,
    oow_count: u16,

    error: Option<ConnectionError>,
}

impl<'a> Socket<'a> {
    /// A closed socket over `rx` and `tx`, which it owns for its life. The
    /// receive window is at most `rx.len()` and at most `tx.len()` bytes are
    /// held unacknowledged; each ring is capped at 1 GiB (the rest of a longer
    /// slice is not used).
    pub fn new(rx: &'a mut [u8], tx: &'a mut [u8], cfg: Config) -> Socket<'a> {
        // Sequence arithmetic is modulo 2^32: neither ring may exceed 1 GiB.
        let (rx, _) = rx.split_at_mut(rx.len().min(MAX_WINDOW));
        let (tx, _) = tx.split_at_mut(tx.len().min(MAX_WINDOW));
        let none = Endpoint { addr: Ipv4Addr::UNSPECIFIED, port: 0 };
        let mut s = Socket {
            state: State::Closed,
            cfg,
            local: none,
            remote: none,
            rx: Ring::new(rx),
            tx: Ring::new(tx),
            asm: Assembler::new(),
            iss: Seq(0),
            snd_una: Seq(0),
            snd_nxt: Seq(0),
            snd_max: Seq(0),
            snd_wnd: 0,
            snd_wl1: Seq(0),
            snd_wl2: Seq(0),
            max_snd_wnd: 0,
            tx_head: Seq(0),
            fin_queued: false,
            peer_mss: DEFAULT_PEER_MSS,
            snd_shift: 0,
            irs: Seq(0),
            rcv_nxt: Seq(0),
            rcv_adv: Seq(0),
            rcv_shift: 0,
            want_shift: 0,
            ws_ok: false,
            syn_window: 0,
            rx_unacked: 0,
            ooo_fin: None,
            cwnd: 0,
            ssthresh: u32::MAX,
            ca_acc: 0,
            dup_acks: 0,
            recover: Seq(0),
            in_recovery: false,
            rtt: Rtt::new(),
            backoff: 0,
            retries: 0,
            rexmit_at: None,
            persist_at: None,
            delack_at: None,
            timewait_at: None,
            keepalive_at: None,
            keepalive_sent: 0,
            rtt_probe: None,
            fin_seq: None,
            ack_now: false,
            rexmit_now: false,
            pending_rst: None,
            keepalive_probe: false,
            challenge_window_start: 0,
            challenge_count: 0,
            challenges_sent: 0,
            challenges_gated: 0,
            challenge_gate: true,
            oow_window_start: 0,
            oow_count: 0,
            error: None,
        };
        s.cfg.mss = s.cfg.mss.max(MIN_PEER_MSS);
        s.want_shift = shift_for(s.rx.capacity().min(MAX_WINDOW));
        s
    }

    /// Ends the socket and gives back the slices it was lent (receive, send).
    pub fn into_buffers(self) -> (&'a mut [u8], &'a mut [u8]) {
        (self.rx.into_inner(), self.tx.into_inner())
    }

    // ---- application side ----

    pub fn state(&self) -> State {
        self.state
    }

    pub fn local(&self) -> Endpoint {
        self.local
    }

    pub fn remote(&self) -> Endpoint {
        self.remote
    }

    /// Why the connection ended, if it did not end by an orderly close.
    pub fn error(&self) -> Option<ConnectionError> {
        self.error
    }

    /// True while the socket is in any state but CLOSED.
    pub fn is_active(&self) -> bool {
        self.state != State::Closed
    }

    /// True when `send_slice` may take data.
    pub fn may_send(&self) -> bool {
        matches!(self.state, State::SynSent | State::SynReceived | State::Established | State::CloseWait) && !self.fin_queued
    }

    /// True while data may still arrive.
    pub fn may_recv(&self) -> bool {
        matches!(self.state, State::SynSent | State::SynReceived | State::Established | State::FinWait1 | State::FinWait2)
    }

    /// Bytes `recv_slice` would return now.
    pub fn recv_queued(&self) -> usize {
        self.rx.len()
    }

    /// Bytes `send_slice` would take now.
    pub fn send_capacity(&self) -> usize {
        if self.may_send() { self.tx.free() } else { 0 }
    }

    /// Bytes held for sending or awaiting acknowledgement.
    pub fn send_queued(&self) -> usize {
        self.tx.len()
    }

    /// True once the peer has closed and every byte it sent has been read.
    pub fn recv_eof(&self) -> bool {
        self.rx.is_empty() && !self.may_recv()
    }

    /// Blocks of out-of-order data held (at most 4).
    pub fn ooo_blocks(&self) -> usize {
        self.asm.count()
    }

    /// The congestion window, bytes.
    pub fn cwnd(&self) -> u32 {
        self.cwnd
    }

    /// Opens actively: sends a SYN from `local` to `remote`.
    pub fn connect(&mut self, now: u64, local: Endpoint, remote: Endpoint, key: &IsnKey) -> Result<(), Error> {
        let now = now.min(MAX_NOW);
        if self.state != State::Closed {
            return Err(Error::InvalidState);
        }
        if local.port == 0 || remote.port == 0 || self.rx.capacity() == 0 || self.tx.capacity() == 0 {
            return Err(Error::InvalidArgument);
        }
        self.reset_connection();
        self.local = local;
        self.remote = remote;
        self.iss = isn(key, local, remote, now);
        self.snd_una = self.iss;
        self.snd_nxt = self.iss;
        self.snd_max = self.iss;
        self.tx_head = self.iss.plus(1);
        self.syn_window = self.free_window().min(0xffff) as u16;
        self.state = State::SynSent;
        Ok(())
    }

    /// Takes over a connection a listener completed. The socket must be
    /// closed, and its receive ring must hold at least the window the
    /// listener announced (else `InvalidArgument`). The window scale is the
    /// one the listener's SYN-ACK announced, whatever this socket's ring.
    pub fn accept(&mut self, now: u64, local: Endpoint, a: &Accepted) -> Result<(), Error> {
        let now = now.min(MAX_NOW);
        if self.state != State::Closed {
            return Err(Error::InvalidState);
        }
        if local.port == 0 || self.rx.capacity() == 0 || self.tx.capacity() == 0 {
            return Err(Error::InvalidArgument);
        }
        // The SYN-ACK already told the peer this much window.
        if self.rx.capacity().min(MAX_WINDOW) < usize::from(a.rcv_window) {
            return Err(Error::InvalidArgument);
        }
        self.reset_connection();
        self.local = local;
        self.remote = a.remote;
        self.iss = a.iss;
        self.irs = a.irs;
        self.snd_una = a.iss.plus(1);
        self.snd_nxt = self.snd_una;
        self.snd_max = self.snd_una;
        self.tx_head = self.snd_una;
        self.rcv_nxt = a.irs.plus(1);
        self.peer_mss = a.mss.max(MIN_PEER_MSS);
        self.syn_window = self.free_window().min(0xffff) as u16;
        self.rcv_adv = self.rcv_nxt.plus(u32::from(self.syn_window));
        match a.window_scale {
            Some(s) => {
                self.ws_ok = true;
                self.snd_shift = s;
                self.rcv_shift = a.rcv_shift; // what the SYN-ACK announced, not our ring's own
            }
            None => {
                self.snd_shift = 0;
                self.rcv_shift = 0;
            }
        }
        self.snd_wnd = u32::from(a.window) << self.snd_shift;
        self.max_snd_wnd = self.snd_wnd;
        self.snd_wl1 = a.irs.plus(1);
        self.snd_wl2 = self.snd_una;
        self.init_congestion();
        self.state = State::Established;
        self.touch(now);
        Ok(())
    }

    /// Queues data to send. Returns the bytes taken (0 if the buffer is full
    /// or the socket may not send).
    pub fn send_slice(&mut self, data: &[u8]) -> usize {
        if !self.may_send() {
            return 0;
        }
        self.tx.enqueue(data)
    }

    /// Moves received data into `out`. Returns the bytes moved. Reading
    /// frees window; an ACK that says so is sent when it is worth one.
    pub fn recv_slice(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek_slice(out);
        self.consume(n);
        n
    }

    /// Copies received data into `out` without taking it. Returns the bytes
    /// copied. Pair with [`Socket::consume`] once they are safe elsewhere.
    pub fn peek_slice(&self, out: &mut [u8]) -> usize {
        self.rx.peek_at(0, out)
    }

    /// Takes `n` bytes of received data off the front (what `peek_slice` showed).
    pub fn consume(&mut self, n: usize) {
        self.rx.discard(n);
        if n > 0 && self.synchronized() {
            let edge = self.rcv_nxt.plus(self.announced_window());
            let growth = edge.minus(self.rcv_adv);
            let threshold = usize::from(self.eff_mss()).min(self.rx.capacity() / 2).max(1);
            if growth > 0 && growth as usize >= threshold {
                self.ack_now = true;
            }
        }
    }

    /// Closes our side: a FIN follows the queued data. The peer may still
    /// send.
    pub fn close(&mut self) {
        match self.state {
            State::SynSent => self.close_now(),
            State::SynReceived | State::Established => {
                self.fin_queued = true;
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_queued = true;
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    /// Challenge ACKs this socket has queued, in all (wraps). A caller that
    /// keeps a stack-wide backstop reads it before and after `process`.
    pub fn challenges_sent(&self) -> u32 {
        self.challenges_sent
    }

    /// Challenge ACKs not queued because the gate was shut, in all (wraps).
    pub fn challenges_gated(&self) -> u32 {
        self.challenges_gated
    }

    /// Shuts or opens the caller's gate on challenge ACKs (default open).
    /// While shut, a segment that would be answered with a challenge ACK is
    /// dropped silently; the per-socket limit applies as before when open.
    pub fn set_challenge_gate(&mut self, open: bool) {
        self.challenge_gate = open;
    }

    /// Drops the connection at once and sends nothing: no reset, whatever the
    /// state. For a caller whose own state is gone (its address, its grant).
    pub fn kill(&mut self) {
        self.pending_rst = None;
        self.tx.clear();
        self.close_now();
    }

    /// Drops the connection: a reset is sent if the peer knows of it.
    pub fn abort(&mut self) {
        match self.state {
            State::Closed => {}
            State::SynSent | State::TimeWait => self.close_now(),
            _ => {
                self.pending_rst = Some((self.snd_max, true));
                self.error = Some(ConnectionError::Reset);
                self.tx.clear();
                self.clear_timers();
            }
        }
    }

    // ---- time ----

    /// The next time `poll_transmit` or `process` has something to do on its
    /// own (a timer), or `None`. Output that is due now is not reported here:
    /// the caller drains `poll_transmit` after every call that can create it.
    pub fn poll_at(&self) -> Option<u64> {
        [self.rexmit_at, self.persist_at, self.delack_at, self.timewait_at, self.keepalive_at].into_iter().flatten().min()
    }

    // ---- internals: small helpers ----

    fn synchronized(&self) -> bool {
        !matches!(self.state, State::Closed | State::SynSent | State::SynReceived)
    }

    fn eff_mss(&self) -> u16 {
        self.peer_mss.min(self.cfg.mss).max(1)
    }

    fn free_window(&self) -> usize {
        self.rx.free().min(MAX_WINDOW)
    }

    /// The window we would announce now, in bytes (a multiple of the scale).
    fn announced_window(&self) -> u32 {
        let units = (self.free_window() >> self.rcv_shift).min(0xffff);
        (units as u32) << self.rcv_shift
    }

    /// The receive window in force: from `rcv_nxt` to the highest edge ever
    /// announced.
    fn rcv_wnd(&self) -> u32 {
        self.rcv_adv.minus(self.rcv_nxt).max(0) as u32
    }

    fn flight(&self) -> u32 {
        self.snd_nxt.minus(self.snd_una).max(0) as u32
    }

    fn init_congestion(&mut self) {
        let mss = u32::from(self.eff_mss());
        self.cwnd = (10 * mss).min((2 * mss).max(14_600));
        self.ssthresh = u32::MAX;
        self.ca_acc = 0;
        self.dup_acks = 0;
        self.in_recovery = false;
        self.recover = self.iss;
    }

    fn reset_connection(&mut self) {
        self.rx.clear();
        self.tx.clear();
        self.asm.clear();
        self.fin_queued = false;
        self.fin_seq = None;
        self.peer_mss = DEFAULT_PEER_MSS;
        self.snd_shift = 0;
        self.rcv_shift = 0;
        self.ws_ok = false;
        self.rx_unacked = 0;
        self.ooo_fin = None;
        self.snd_wnd = 0;
        self.max_snd_wnd = 0;
        self.rtt = Rtt::new();
        self.clear_timers();
        self.ack_now = false;
        self.rexmit_now = false;
        self.pending_rst = None;
        self.keepalive_probe = false;
        self.error = None;
        self.cwnd = 0;
        self.ssthresh = u32::MAX;
        self.dup_acks = 0;
        self.in_recovery = false;
        self.irs = Seq(0);
        self.rcv_nxt = Seq(0);
        self.rcv_adv = Seq(0);
    }

    fn clear_timers(&mut self) {
        self.backoff = 0;
        self.retries = 0;
        self.rexmit_at = None;
        self.persist_at = None;
        self.delack_at = None;
        self.timewait_at = None;
        self.keepalive_at = None;
        self.keepalive_sent = 0;
        self.rtt_probe = None;
    }

    fn close_now(&mut self) {
        self.state = State::Closed;
        self.clear_timers();
        self.ack_now = false;
        self.rexmit_now = false;
        self.asm.clear();
    }

    fn fail(&mut self, e: ConnectionError) {
        self.error = Some(e);
        self.tx.clear();
        self.close_now();
    }

    fn touch(&mut self, now: u64) {
        self.keepalive_sent = 0;
        self.keepalive_at = match (self.cfg.keepalive, self.synchronized()) {
            (Some(k), true) => Some(now.saturating_add(k.idle_ms)),
            _ => None,
        };
    }

    fn challenge(&mut self, now: u64) {
        if !self.challenge_gate {
            self.challenges_gated = self.challenges_gated.wrapping_add(1);
            return;
        }
        if now.saturating_sub(self.challenge_window_start) >= 1000 {
            self.challenge_window_start = now;
            self.challenge_count = 0;
        }
        if self.challenge_count < CHALLENGE_PER_SECOND {
            self.challenge_count += 1;
            self.challenges_sent = self.challenges_sent.wrapping_add(1);
            self.ack_now = true;
        }
    }

    /// The ACK that answers an unacceptable segment (RFC 9293 3.10.7.4), at
    /// most 100 a second per socket, apart from the challenge ACKs' budget, so
    /// that spoofed segments cannot make us a source of traffic.
    fn limited_ack(&mut self, now: u64) {
        if now.saturating_sub(self.oow_window_start) >= 1000 {
            self.oow_window_start = now;
            self.oow_count = 0;
        }
        if self.oow_count < CHALLENGE_PER_SECOND {
            self.oow_count += 1;
            self.ack_now = true;
        }
    }

    fn enter_time_wait(&mut self, now: u64) {
        self.state = State::TimeWait;
        self.rexmit_at = None;
        self.persist_at = None;
        self.keepalive_at = None;
        self.rtt_probe = None;
        self.timewait_at = Some(now.saturating_add(u64::from(self.cfg.time_wait_ms)));
        self.ack_now = true;
    }

    fn arm_rexmit(&mut self, now: u64) {
        let rto = u64::from(self.rtt.backed_off(self.backoff));
        self.rexmit_at = Some(now.saturating_add(rto));
    }

    fn fin_acked(&self) -> bool {
        self.fin_seq.is_some_and(|f| self.snd_una.gt(f))
    }

    // ---- input ----

    /// Feeds a received TCP segment (the IPv4 payload) from `src` to `dst`.
    pub fn process(&mut self, now: u64, src: Ipv4Addr, dst: Ipv4Addr, data: &[u8]) -> Verdict {
        let now = now.min(MAX_NOW);
        let Ok(seg) = header::parse(data, src, dst) else { return Verdict::Dropped };
        if self.state == State::Closed {
            return Verdict::NoSuchConnection;
        }
        let h = seg.header;
        if src != self.remote.addr || dst != self.local.addr || h.src_port != self.remote.port || h.dst_port != self.local.port {
            return Verdict::Dropped;
        }
        let verdict = if self.state == State::SynSent { self.on_syn_sent(now, &seg) } else { self.on_synchronized(now, &seg) };
        if verdict == Verdict::Handled && self.state != State::Closed {
            self.touch(now);
        }
        verdict
    }

    fn take_peer_options(&mut self, h: &Header) {
        self.peer_mss = h.mss.unwrap_or(DEFAULT_PEER_MSS).max(MIN_PEER_MSS);
        match h.window_scale {
            Some(s) => {
                self.ws_ok = true;
                self.snd_shift = s;
                self.rcv_shift = self.want_shift;
            }
            None => {
                self.ws_ok = false;
                self.snd_shift = 0;
                self.rcv_shift = 0;
            }
        }
    }

    /// RFC 9293 3.10.7.3.
    fn on_syn_sent(&mut self, now: u64, seg: &header::Segment<'_>) -> Verdict {
        let h = &seg.header;
        let mut ack_ok = false;
        if h.has(ACK) {
            let a = Seq(h.ack);
            if a.le(self.iss) || a.gt(self.snd_max) {
                if !h.has(RST) {
                    self.pending_rst = Some((a, false));
                }
                return Verdict::Dropped;
            }
            ack_ok = true;
        }
        if h.has(RST) {
            if ack_ok {
                self.fail(ConnectionError::Refused);
                return Verdict::Handled;
            }
            return Verdict::Dropped;
        }
        if !h.has(SYN) {
            return Verdict::Dropped;
        }
        self.irs = Seq(h.seq);
        self.rcv_nxt = self.irs.plus(1);
        self.take_peer_options(h);
        self.rcv_adv = self.rcv_nxt.plus(u32::from(self.syn_window));
        self.snd_wnd = u32::from(h.window);
        self.max_snd_wnd = self.snd_wnd;
        self.snd_wl1 = Seq(h.seq);
        if ack_ok {
            self.snd_una = Seq(h.ack);
            if let Some((end, t)) = self.rtt_probe.take()
                && self.retries == 0 && self.snd_una.ge(end) {
                    self.rtt.sample(now.saturating_sub(t) as u32);
                }
            self.snd_wl2 = self.snd_una;
            self.rexmit_at = None;
            self.retries = 0;
            self.backoff = 0;
            self.init_congestion();
            self.state = State::Established;
            self.ack_now = true;
        } else {
            // Simultaneous open: answer with a SYN-ACK.
            self.state = State::SynReceived;
            self.snd_nxt = self.iss;
            self.rexmit_at = None;
            self.snd_wl2 = self.snd_una;
        }
        Verdict::Handled
    }

    /// RFC 9293 3.10.7.4, with RFC 5961.
    fn on_synchronized(&mut self, now: u64, seg: &header::Segment<'_>) -> Verdict {
        let h = &seg.header;
        let seq = Seq(h.seq);
        let seg_len = seg.seq_len();
        let rcv_wnd = self.rcv_wnd();

        if self.state == State::TimeWait && h.has(SYN) && !h.has(ACK) && !h.has(RST) && seq.gt(self.rcv_nxt) {
            self.close_now();
            return Verdict::TimeWaitReuse;
        }

        // 1. Is the sequence number acceptable?
        let acceptable = if seg_len == 0 {
            if rcv_wnd == 0 { seq == self.rcv_nxt } else { seq.within(self.rcv_nxt, rcv_wnd) }
        } else if rcv_wnd == 0 {
            false
        } else {
            seq.within(self.rcv_nxt, rcv_wnd) || seq.plus(seg_len - 1).within(self.rcv_nxt, rcv_wnd)
        };
        // A SYN retransmitted into SYN-RECEIVED is answered with the SYN-ACK again.
        if self.state == State::SynReceived && h.has(SYN) && !h.has(ACK) && seq == self.irs {
            self.snd_nxt = self.iss;
            return Verdict::Handled;
        }
        // The peer's SYN-ACK of a simultaneous open repeats the SYN we have.
        let syn_ack_of_open = self.state == State::SynReceived && h.has(SYN) && h.has(ACK) && seq == self.irs;
        if !acceptable && !syn_ack_of_open {
            // The peer's FIN again in TIME-WAIT (our ACK of it was lost): it
            // is the one segment that restarts the wait, and only with the
            // exact numbers, so a spoofed FIN cannot keep the socket alive
            // (RFC 9293 3.10.7.4).
            if self.state == State::TimeWait
                && h.has(FIN)
                && !h.has(RST)
                && !h.has(SYN)
                && h.has(ACK)
                && Seq(h.ack) == self.snd_max
                && seq.plus_len(seg.payload.len()).plus(1) == self.rcv_nxt
            {
                self.timewait_at = Some(now.saturating_add(u64::from(self.cfg.time_wait_ms)));
                self.limited_ack(now);
                return Verdict::Handled;
            }
            if !h.has(RST) {
                self.limited_ack(now);
            }
            return Verdict::Dropped;
        }

        // 2. RST (RFC 5961 3.2).
        if h.has(RST) {
            if self.state == State::TimeWait {
                return Verdict::Dropped; // RFC 1337
            }
            if seq == self.rcv_nxt {
                self.fail(ConnectionError::Reset);
                return Verdict::Handled;
            }
            self.challenge(now);
            return Verdict::Dropped;
        }

        // 4. SYN in a synchronized state (RFC 5961 4.2).
        if h.has(SYN) && !syn_ack_of_open {
            self.challenge(now);
            return Verdict::Dropped;
        }

        // 5. No ACK, no business.
        if !h.has(ACK) {
            return Verdict::Dropped;
        }
        let ack = Seq(h.ack);

        if self.state == State::SynReceived {
            if ack.gt(self.snd_una) && ack.le(self.snd_max) {
                self.snd_una = ack;
                self.state = State::Established;
                self.rexmit_at = None;
                self.retries = 0;
                self.backoff = 0;
                self.snd_wnd = u32::from(h.window) << self.snd_shift;
                self.max_snd_wnd = self.max_snd_wnd.max(self.snd_wnd);
                self.snd_wl1 = seq;
                self.snd_wl2 = ack;
                self.init_congestion();
            } else {
                self.pending_rst = Some((ack, false));
                return Verdict::Dropped;
            }
        } else {
            // ACK acceptability (RFC 5961 5.2).
            if ack.gt(self.snd_max) || ack.lt(self.snd_una.plus(self.max_snd_wnd.wrapping_neg())) {
                self.challenge(now);
                return Verdict::Dropped;
            }
            self.on_ack(now, h, seq, seg.payload.len());
            if self.state == State::Closed {
                return Verdict::Handled;
            }
        }

        // Trim the data to the window (RFC 9293 3.10.7.4 step 7).
        let mut payload = seg.payload;
        let mut fin = h.has(FIN);
        let mut seq = seq;
        let behind = self.rcv_nxt.minus(seq);
        if behind > 0 {
            let cut = behind as usize;
            if cut >= payload.len() {
                if seq.plus_len(payload.len()).lt(self.rcv_nxt) {
                    fin = false; // an old FIN
                }
                payload = &[];
            } else {
                payload = payload.get(cut..).unwrap_or(&[]);
            }
            seq = self.rcv_nxt;
        }
        let room = self.rcv_adv.minus(seq).max(0) as usize;
        if payload.len() >= room {
            // The FIN takes a sequence number too, and there is none to spare.
            payload = payload.get(..room).unwrap_or(&[]);
            fin = false;
        }

        if behind > 0 && seg_len > 0 {
            self.ack_now = true; // old data: say where we are
        }
        let takes_data = matches!(self.state, State::Established | State::FinWait1 | State::FinWait2);
        if takes_data {
            self.on_data(now, seq, payload, fin);
        } else if seg_len > 0 {
            // Data or a FIN where none should come (a retransmitted FIN in
            // TIME-WAIT, say): ACK it again.
            self.ack_now = true;
            if self.state == State::TimeWait {
                self.timewait_at = Some(now.saturating_add(u64::from(self.cfg.time_wait_ms)));
            }
        }
        Verdict::Handled
    }

    fn on_ack(&mut self, now: u64, h: &Header, seq: Seq, payload_len: usize) {
        let ack = Seq(h.ack);
        let mss = u32::from(self.eff_mss());
        let new_wnd = u32::from(h.window) << self.snd_shift;
        let old_wnd = self.snd_wnd;
        if old_wnd == 0 && new_wnd == 0 {
            // The peer answers while its window is closed: it is alive, so
            // the probes it has answered do not count towards giving up.
            self.retries = 0;
        }

        if ack.gt(self.snd_una) {
            let data_end = self.tx_head.plus_len(self.tx.len());
            let data_acked = ack.min_seq(data_end).minus(self.tx_head).max(0) as usize;
            let acked = ack.minus(self.snd_una) as u32;
            self.tx.discard(data_acked);
            self.tx_head = self.tx_head.plus_len(data_acked);
            self.snd_una = ack;
            if self.snd_nxt.lt(ack) {
                self.snd_nxt = ack;
            }
            self.retries = 0;
            self.backoff = 0;
            self.persist_at = None;

            if let Some((end, t)) = self.rtt_probe
                && ack.ge(end) {
                    self.rtt.sample(now.saturating_sub(t) as u32);
                    self.rtt_probe = None;
                }
            if self.snd_una == self.snd_max {
                self.rexmit_at = None;
            } else {
                self.arm_rexmit(now);
            }

            // Congestion window (RFC 5681 3.1, RFC 6582 3.2).
            if self.in_recovery {
                if ack.ge(self.recover) {
                    self.in_recovery = false;
                    self.cwnd = self.ssthresh.max(mss);
                    self.dup_acks = 0;
                } else {
                    // A partial acknowledgement: retransmit the next hole,
                    // deflate by what was acked, add one segment back.
                    self.rexmit_now = true;
                    self.cwnd = self.cwnd.saturating_sub(acked).saturating_add(if acked >= mss { mss } else { 0 }).max(mss);
                    self.arm_rexmit(now);
                }
            } else {
                self.dup_acks = 0;
                if self.cwnd < self.ssthresh {
                    self.cwnd = self.cwnd.saturating_add(acked.min(mss));
                } else {
                    self.ca_acc = self.ca_acc.saturating_add(acked);
                    if self.ca_acc >= self.cwnd {
                        self.ca_acc -= self.cwnd.max(1);
                        self.cwnd = self.cwnd.saturating_add(mss);
                    }
                }
            }

            // Our FIN acknowledged?
            if self.fin_acked() {
                match self.state {
                    State::FinWait1 => self.state = State::FinWait2,
                    State::Closing => self.enter_time_wait(now),
                    State::LastAck => {
                        self.close_now();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // The window update (RFC 9293 3.10.7.4 ACK processing).
        if self.snd_wl1.lt(seq) || (self.snd_wl1 == seq && self.snd_wl2.le(ack)) {
            self.snd_wnd = new_wnd;
            self.snd_wl1 = seq;
            self.snd_wl2 = ack;
            self.max_snd_wnd = self.max_snd_wnd.max(new_wnd);
        }

        // A duplicate acknowledgement (RFC 5681 2): it acknowledges nothing,
        // carries no data, changes no window, and data is outstanding.
        if ack == self.snd_una
            && payload_len == 0
            && !h.has(FIN)
            && self.snd_una != self.snd_max
            && self.snd_wnd == old_wnd
            && old_wnd != 0
        {
            self.dup_acks = self.dup_acks.saturating_add(1);
            if self.in_recovery {
                // Inflation stands for segments that left the network: no
                // more than what is in flight.
                let flight = self.snd_max.minus(self.snd_una).max(0) as u32;
                let cap = self.ssthresh.saturating_add(flight).max(self.cwnd);
                self.cwnd = self.cwnd.saturating_add(mss).min(cap);
            } else if self.dup_acks >= 3 && self.snd_una.gt(self.recover) {
                // Fast retransmit and fast recovery.
                let flight = self.snd_max.minus(self.snd_una).max(0) as u32;
                self.ssthresh = (flight / 2).max(2 * mss);
                self.recover = self.snd_max;
                self.in_recovery = true;
                self.cwnd = self.ssthresh.saturating_add(3 * mss);
                self.rexmit_now = true;
                self.rtt_probe = None;
                self.arm_rexmit(now);
            }
        } else if ack == self.snd_una && self.snd_wnd != old_wnd {
            self.dup_acks = 0;
        }
    }

    fn on_data(&mut self, now: u64, seq: Seq, payload: &[u8], fin: bool) {
        // Nothing after a FIN already seen (out of order) is data: cut it, so
        // that `rcv_nxt` meets the FIN's number exactly.
        let payload = match self.ooo_fin {
            Some(f) => {
                let room = f.minus(seq);
                if room <= 0 {
                    &[][..]
                } else {
                    payload.get(..(room as usize).min(payload.len())).unwrap_or(&[])
                }
            }
            None => payload,
        };
        let mut progressed = false;
        let mut out_of_order = false;
        if !payload.is_empty() {
            if seq == self.rcv_nxt {
                let n = self.rx.enqueue(payload);
                self.rcv_nxt = self.rcv_nxt.plus_len(n);
                self.rx_unacked += n;
                progressed = n > 0;
                let more = self.asm.advance(n);
                if more > 0 {
                    self.rx.extend(more);
                    self.rcv_nxt = self.rcv_nxt.plus_len(more);
                    self.rx_unacked += more;
                    self.ack_now = true; // a hole was filled
                }
                if n < payload.len() {
                    self.ack_now = true; // did not fit: the window was already full
                }
            } else {
                // Beyond the next expected byte.
                let offset = seq.minus(self.rcv_nxt).max(0) as usize;
                let start = self.rx.len().saturating_add(offset);
                if start < self.rx.capacity() && self.asm.add(offset, offset.saturating_add(payload.len())) {
                    self.rx.write_at(start, payload);
                }
                out_of_order = true;
            }
        } else if seq.lt(self.rcv_nxt) {
            self.ack_now = true;
        }
        if out_of_order {
            self.ack_now = true;
        } else if progressed {
            if !self.asm.is_empty() || self.rx_unacked >= 2 * usize::from(self.eff_mss()) || self.announced_window() == 0 {
                self.ack_now = true;
            } else if self.delack_at.is_none() {
                self.delack_at = Some(now.saturating_add(u64::from(self.cfg.delayed_ack_ms)));
            }
        }
        // The FIN counts when everything before it has arrived. One that came
        // ahead of missing data is remembered (a sequence number, no more).
        if fin {
            let at = seq.plus_len(payload.len());
            if at.gt(self.rcv_nxt) {
                self.ooo_fin = Some(at);
            }
        }
        if self.ooo_fin == Some(self.rcv_nxt) || (fin && seq.plus_len(payload.len()) == self.rcv_nxt) {
            self.ooo_fin = None;
            self.rcv_nxt = self.rcv_nxt.plus(1);
            self.ack_now = true;
            match self.state {
                State::Established => self.state = State::CloseWait,
                State::FinWait1 => {
                    if self.fin_acked() {
                        self.enter_time_wait(now);
                    } else {
                        self.state = State::Closing;
                    }
                }
                State::FinWait2 => self.enter_time_wait(now),
                _ => {}
            }
        }
    }

    // ---- output ----

    fn run_timers(&mut self, now: u64) {
        if self.timewait_at.is_some_and(|t| now >= t) {
            self.close_now();
            return;
        }
        if self.rexmit_at.is_some_and(|t| now >= t) {
            self.on_rto(now);
            if self.state == State::Closed {
                return;
            }
        }
        if self.delack_at.is_some_and(|t| now >= t) {
            self.delack_at = None;
            self.ack_now = true;
        }
        if let (Some(at), Some(k)) = (self.keepalive_at, self.cfg.keepalive)
            && now >= at {
                if self.keepalive_sent >= k.count {
                    self.fail(ConnectionError::TimedOut);
                } else {
                    self.keepalive_sent += 1;
                    self.keepalive_at = Some(now.saturating_add(k.interval_ms));
                    self.keepalive_probe = true;
                }
            }
    }

    /// The retransmission timer fired (RFC 6298 5, RFC 5681 3.1, RFC 6582).
    fn on_rto(&mut self, now: u64) {
        self.rexmit_at = None;
        if self.snd_una == self.snd_max {
            return;
        }
        let handshake = matches!(self.state, State::SynSent | State::SynReceived);
        let zero_window_probe = !handshake && self.snd_wnd == 0;
        if zero_window_probe {
            // The probe went unanswered, or was answered with a zero window:
            // the peer is alive or this is the persist timer's business; do
            // not collapse the window, send the probe again, later.
            // An unanswered probe counts against `max_retries` like any
            // retransmission; `retries` is reset only when an ACK arrives
            // (`on_ack`), so a silent peer cannot hold the connection open
            // (RFC 9293 3.8.6.1 forbids closing only while it keeps ACKing).
            self.retries = self.retries.saturating_add(1);
            if self.retries > self.cfg.max_retries {
                self.fail(ConnectionError::TimedOut);
                return;
            }
            self.backoff = self.backoff.saturating_add(1).min(16);
            self.rexmit_now = true;
            self.arm_rexmit(now);
            return;
        }
        let limit = if handshake { self.cfg.syn_retries } else { self.cfg.max_retries };
        self.retries = self.retries.saturating_add(1);
        if self.retries > limit {
            self.fail(ConnectionError::TimedOut);
            return;
        }
        self.backoff = self.backoff.saturating_add(1).min(16);
        self.rtt_probe = None;
        if handshake {
            self.snd_nxt = self.iss;
        } else {
            let mss = u32::from(self.eff_mss());
            let flight = self.snd_max.minus(self.snd_una).max(0) as u32;
            self.ssthresh = (flight / 2).max(2 * mss);
            self.cwnd = mss;
            self.ca_acc = 0;
            self.dup_acks = 0;
            self.in_recovery = false;
            self.recover = self.snd_max;
            self.snd_nxt = self.snd_una;
        }
        self.arm_rexmit(now);
    }

    /// Writes the next segment to send into `buf` (header and data; its
    /// length bounds the segment) and returns its length, or `None` when
    /// nothing is due. Call it until it returns `None`.
    pub fn poll_transmit(&mut self, now: u64, buf: &mut [u8]) -> Option<usize> {
        let now = now.min(MAX_NOW);
        self.run_timers(now);
        if let Some((seq, close)) = self.pending_rst.take() {
            let n = self.build_rst(buf, seq);
            if close {
                self.close_now();
            }
            return n;
        }
        match self.state {
            State::Closed => return None,
            State::SynSent | State::SynReceived => {
                if self.snd_nxt == self.iss {
                    return self.send_syn(now, buf);
                }
                return None;
            }
            State::TimeWait => {
                return if self.ack_now { self.send_ack(buf, self.snd_max) } else { None };
            }
            _ => {}
        }
        let mss = usize::from(self.eff_mss());
        let hdr = Header::default().wire_len();
        let max_payload = buf.len().saturating_sub(hdr).min(mss);

        // Fast retransmit, a partial acknowledgement, or a zero-window probe
        // again: the oldest unacknowledged data.
        if self.rexmit_now {
            self.rexmit_now = false;
            if self.snd_una != self.snd_max {
                let flight = self.snd_max.minus(self.snd_una).max(0) as usize;
                let off = self.snd_una.minus(self.tx_head).max(0) as usize;
                let len = max_payload.min(flight).min(self.tx.len().saturating_sub(off));
                let fin_in_flight = self.fin_seq.is_some_and(|f| self.snd_max.gt(f));
                let fin = fin_in_flight && off + len == self.tx.len() && self.fin_queued;
                return self.send_data(now, buf, self.snd_una, len, fin);
            }
        }

        // New data and the FIN, within the windows.
        if let Some(n) = self.try_send_new(now, buf, max_payload) {
            return Some(n);
        }

        if self.ack_now || self.keepalive_probe {
            // A pure ACK carries the highest sequence number sent, not `snd_nxt`,
            // which goes back after a timeout: to the peer that would look old.
            let seq = if self.keepalive_probe { self.snd_max.plus(u32::MAX) } else { self.snd_max };
            self.keepalive_probe = false;
            return self.send_ack(buf, seq);
        }
        None
    }

    fn try_send_new(&mut self, now: u64, buf: &mut [u8], max_payload: usize) -> Option<usize> {
        let off = self.snd_nxt.minus(self.tx_head).max(0) as usize;
        let queued = self.tx.len();
        if off > queued {
            return None; // the FIN has been sent, nothing is left
        }
        let avail = queued - off;
        let fin_wanted = self.fin_queued && self.fin_states();
        if avail == 0 && !fin_wanted {
            self.persist_at = None;
            return None;
        }
        let flight = self.flight();
        let limit = self.snd_wnd.min(self.cwnd);
        let room = limit.saturating_sub(flight) as usize;
        let take = avail.min(room).min(max_payload);

        let mss = usize::from(self.eff_mss());
        let all = take == avail;
        let fin_now = fin_wanted && all;
        let full = take >= mss;
        let half = self.max_snd_wnd > 0 && take > 0 && (take as u64) * 2 >= u64::from(self.max_snd_wnd);
        let small_ok = all && (self.cfg.nodelay || flight == 0 || fin_now);
        let send = if take > 0 { full || half || small_ok } else { fin_now && room > 0 };
        if send {
            self.persist_at = None;
            return self.send_data(now, buf, self.snd_nxt, take, fin_now);
        }
        if flight != 0 {
            return None; // an acknowledgement or the retransmission timer will move us
        }
        // Nothing is in flight and nothing may be sent: a zero window, or a
        // window too small to be worth filling whose update may have been
        // lost. The persist timer sends a probe, as small as the window
        // makes it, so the peer's answer tells us the window again.
        match self.persist_at {
            None => {
                self.arm_persist(now);
                None
            }
            Some(t) if now < t => None,
            Some(_) => {
                self.persist_at = None;
                self.backoff = self.backoff.saturating_add(1).min(16);
                let len = if room == 0 { avail.min(1) } else { take };
                let fin = fin_wanted && len == avail && (room > len || len == 0);
                self.send_data(now, buf, self.snd_nxt, len, fin)
            }
        }
    }

    /// States in which a FIN of ours is queued or in flight.
    fn fin_states(&self) -> bool {
        matches!(self.state, State::FinWait1 | State::LastAck | State::Closing)
    }

    fn arm_persist(&mut self, now: u64) {
        let rto = u64::from(self.rtt.backed_off(self.backoff));
        self.persist_at = Some(now.saturating_add(rto));
    }

    /// Builds the segment carrying `len` data bytes from `seq` (and the FIN
    /// if `fin`, which the caller has checked follows them), accounts for it,
    /// and writes it to `buf`.
    fn send_data(&mut self, now: u64, buf: &mut [u8], seq: Seq, len: usize, fin: bool) -> Option<usize> {
        let off = seq.minus(self.tx_head);
        if off < 0 {
            return None;
        }
        let off = off as usize;
        let queued = self.tx.len();
        let len = len.min(queued.saturating_sub(off));
        let reaches_end = off + len == queued;
        let mut flags = ACK;
        if reaches_end && len > 0 {
            flags |= PSH;
        }
        if fin {
            flags |= FIN;
        }
        let mut h = self.base_header(seq, flags);
        let hdr_len = h.wire_len();
        let payload = buf.get_mut(hdr_len..hdr_len.checked_add(len)?)?;
        let got = self.tx.peek_at(off, payload);
        if got != len {
            return None;
        }
        h.window = self.window_field();
        let n = header::emit_in_place(buf, self.local.addr, self.remote.addr, &h, len).ok()?;
        self.after_send(h.window);

        let end = seq.plus_len(len).plus(u32::from(fin));
        if fin {
            self.fin_seq = Some(seq.plus_len(len));
        }
        if end.gt(self.snd_nxt) {
            self.snd_nxt = end;
        }
        let new_data = end.gt(self.snd_max);
        if new_data {
            self.snd_max = end;
            if self.rtt_probe.is_none() {
                self.rtt_probe = Some((end, now));
            }
        } else {
            self.rtt_probe = None;
        }
        if self.rexmit_at.is_none() && self.snd_una != self.snd_max {
            self.arm_rexmit(now);
        }
        Some(n)
    }

    fn base_header(&self, seq: Seq, flags: u8) -> Header {
        Header {
            src_port: self.local.port,
            dst_port: self.remote.port,
            seq: seq.0,
            ack: self.rcv_nxt.0,
            flags,
            window: 0,
            urgent: 0,
            mss: None,
            window_scale: None,
        }
    }

    fn window_field(&self) -> u16 {
        (self.free_window() >> self.rcv_shift).min(0xffff) as u16
    }

    /// Bookkeeping after any segment that carries an acknowledgement.
    fn after_send(&mut self, window_field: u16) {
        let edge = self.rcv_nxt.plus(u32::from(window_field) << self.rcv_shift);
        self.rcv_adv = self.rcv_adv.max(edge);
        self.ack_now = false;
        self.delack_at = None;
        self.rx_unacked = 0;
    }

    fn send_ack(&mut self, buf: &mut [u8], seq: Seq) -> Option<usize> {
        let mut h = self.base_header(seq, ACK);
        h.window = self.window_field();
        let n = header::emit(buf, self.local.addr, self.remote.addr, &h, &[]).ok()?;
        self.after_send(h.window);
        Some(n)
    }

    fn send_syn(&mut self, now: u64, buf: &mut [u8]) -> Option<usize> {
        let passive = self.state == State::SynReceived;
        let mut h = self.base_header(self.iss, if passive { SYN | ACK } else { SYN });
        h.mss = Some(self.cfg.mss);
        if !passive || self.ws_ok {
            h.window_scale = Some(self.want_shift);
        }
        h.window = self.syn_window;
        let n = header::emit(buf, self.local.addr, self.remote.addr, &h, &[]).ok()?;
        if passive {
            self.after_send(h.window);
        }
        self.snd_nxt = self.iss.plus(1);
        if self.snd_nxt.gt(self.snd_max) {
            self.snd_max = self.snd_nxt;
        }
        if self.retries == 0 {
            self.rtt_probe = Some((self.snd_nxt, now));
        }
        self.arm_rexmit(now);
        Some(n)
    }

    fn build_rst(&mut self, buf: &mut [u8], seq: Seq) -> Option<usize> {
        let mut h = self.base_header(seq, RST);
        h.ack = 0;
        header::emit(buf, self.local.addr, self.remote.addr, &h, &[]).ok()
    }
}
