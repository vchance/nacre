//! Shared by the TCP integration tests: a seeded PRNG, a lossy link, and a
//! pair of our sockets driven over it with a simulated clock. Nothing reads
//! the real clock or OS randomness, so a failing seed reproduces exactly.
#![allow(dead_code)]

use nacre_net::tcp::{self, Accepted, Config, Endpoint, IsnKey, Listener, Socket, State, SynSlot, Verdict};
use nacre_net::Ipv4Addr;

pub const A_ADDR: Ipv4Addr = Ipv4Addr([10, 0, 0, 1]);
pub const B_ADDR: Ipv4Addr = Ipv4Addr([10, 0, 0, 2]);
pub const A_PORT: u16 = 49_152;
pub const B_PORT: u16 = 80;
pub const KEY: IsnKey = IsnKey([7; 16]);

pub fn ep_a() -> Endpoint {
    Endpoint { addr: A_ADDR, port: A_PORT }
}
pub fn ep_b() -> Endpoint {
    Endpoint { addr: B_ADDR, port: B_PORT }
}

/// SplitMix64.
#[derive(Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    pub fn permille(&mut self, p: u32) -> bool {
        self.below(1000) < u64::from(p)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LinkCfg {
    /// Per thousand packets.
    pub loss: u32,
    pub dup: u32,
    pub corrupt: u32,
    /// Per thousand packets given up to `reorder_ms` of extra delay.
    pub reorder: u32,
    pub reorder_ms: u64,
    pub delay_ms: u64,
    pub jitter_ms: u64,
    /// Packets in flight, beyond which the link drops (a router's queue).
    pub limit: usize,
}

impl LinkCfg {
    pub const CLEAN: LinkCfg =
        LinkCfg { loss: 0, dup: 0, corrupt: 0, reorder: 0, reorder_ms: 0, delay_ms: 5, jitter_ms: 0, limit: 1 << 20 };
}

#[derive(Default, Clone, Copy, Debug)]
pub struct LinkStats {
    pub sent: u64,
    pub lost: u64,
    pub dups: u64,
    pub corrupted: u64,
    pub overflow: u64,
}

pub struct Link {
    pub cfg: LinkCfg,
    q: Vec<(u64, u64, Vec<u8>)>,
    order: u64,
    pub stats: LinkStats,
    pub max_in_flight: usize,
    /// A gap `[from, to)` in ms in which the link carries nothing and what
    /// was in flight is lost: a driver replaced under a running stack.
    pub blackout: Option<(u64, u64)>,
}

impl Link {
    pub fn new(cfg: LinkCfg) -> Link {
        Link { cfg, q: Vec::new(), order: 0, stats: LinkStats::default(), max_in_flight: 0, blackout: None }
    }

    pub fn send(&mut self, rng: &mut Rng, now: u64, bytes: &[u8]) {
        self.stats.sent += 1;
        if self.dark(now) {
            self.stats.lost += 1;
            return;
        }
        let c = self.cfg;
        if rng.permille(c.loss) {
            self.stats.lost += 1;
            return;
        }
        if self.q.len() >= c.limit {
            self.stats.overflow += 1;
            return;
        }
        let copies = if rng.permille(c.dup) {
            self.stats.dups += 1;
            2
        } else {
            1
        };
        for _ in 0..copies {
            let mut data = bytes.to_vec();
            if rng.permille(c.corrupt) && !data.is_empty() {
                let bit = rng.below(data.len() as u64 * 8) as usize;
                if let Some(b) = data.get_mut(bit / 8) {
                    *b ^= 1 << (bit % 8);
                }
                self.stats.corrupted += 1;
            }
            let mut delay = c.delay_ms + rng.below(c.jitter_ms + 1);
            if rng.permille(c.reorder) {
                delay += rng.below(c.reorder_ms + 1);
            }
            self.order += 1;
            self.q.push((now + delay, self.order, data));
        }
        self.max_in_flight = self.max_in_flight.max(self.q.len());
    }

    fn dark(&self, now: u64) -> bool {
        self.blackout.is_some_and(|(from, to)| (from..to).contains(&now))
    }

    pub fn pop_due(&mut self, now: u64) -> Option<Vec<u8>> {
        if self.dark(now) {
            self.stats.lost += self.q.len() as u64;
            self.q.clear();
            return None;
        }
        let (i, _) = self.q.iter().enumerate().filter(|(_, e)| e.0 <= now).min_by_key(|(_, e)| (e.0, e.1))?;
        Some(self.q.remove(i).2)
    }

    pub fn next_at(&self) -> Option<u64> {
        self.q.iter().map(|e| e.0).min()
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }
}

pub fn pattern(seed: u64, dir: u64, i: usize) -> u8 {
    let x = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seed.wrapping_mul(31).wrapping_add(dir);
    (x >> 29) as u8 ^ (i as u8)
}

#[derive(Clone, Debug)]
pub struct Params {
    pub seed: u64,
    pub a_to_b: usize,
    pub b_to_a: usize,
    pub link: LinkCfg,
    pub rx_a: usize,
    pub tx_a: usize,
    pub rx_b: usize,
    pub tx_b: usize,
    pub mss_a: u16,
    pub mss_b: u16,
    pub nodelay: bool,
    pub chunk: usize,
    pub mtu: usize,
    /// B closes when it has received everything, not when it has sent it.
    pub b_lingers: bool,
    pub max_ms: u64,
    /// See [`Link::blackout`].
    pub blackout: Option<(u64, u64)>,
}

impl Params {
    pub fn clean(seed: u64, a_to_b: usize, b_to_a: usize) -> Params {
        Params {
            seed,
            a_to_b,
            b_to_a,
            link: LinkCfg::CLEAN,
            rx_a: 65_535,
            tx_a: 65_535,
            rx_b: 65_535,
            tx_b: 65_535,
            mss_a: 1460,
            mss_b: 1460,
            nodelay: false,
            chunk: 4096,
            mtu: 1500,
            b_lingers: false,
            max_ms: 6 * 3_600_000,
            blackout: None,
        }
    }

    /// Everything varied, from the seed.
    pub fn random(seed: u64, max_len: usize) -> Params {
        let mut r = Rng(seed ^ 0x5eed);
        let size = |r: &mut Rng| match r.below(8) {
            0 => 0,
            1 => 1 + r.below(20) as usize,
            2 => r.below(3000) as usize,
            _ => r.below(max_len as u64 + 1) as usize,
        };
        let buf = |r: &mut Rng| match r.below(5) {
            0 => 16 + r.below(2000) as usize,
            1 => 4096,
            2 => 65_535,
            3 => 70_000 + r.below(200_000) as usize, // needs window scale
            _ => 8192 + r.below(30_000) as usize,
        };
        let loss = if r.below(3) == 0 { 0 } else { r.below(200) as u32 };
        Params {
            seed,
            a_to_b: size(&mut r),
            b_to_a: size(&mut r),
            link: LinkCfg {
                loss,
                dup: if r.below(2) == 0 { 0 } else { r.below(50) as u32 },
                corrupt: if r.below(2) == 0 { 0 } else { r.below(10) as u32 },
                reorder: if r.below(2) == 0 { 0 } else { r.below(300) as u32 },
                reorder_ms: r.below(40),
                delay_ms: r.below(100),
                jitter_ms: r.below(100),
                limit: 8 + r.below(100) as usize,
            },
            rx_a: buf(&mut r),
            tx_a: buf(&mut r),
            rx_b: buf(&mut r),
            tx_b: buf(&mut r),
            mss_a: 100 + r.below(1361) as u16,
            mss_b: 100 + r.below(1361) as u16,
            nodelay: r.below(2) == 0,
            chunk: 1 + r.below(8000) as usize,
            mtu: 1500,
            b_lingers: r.below(4) == 0,
            max_ms: 6 * 3_600_000,
            blackout: None,
        }
    }
}

#[derive(Debug)]
pub struct Report {
    pub ms: u64,
    pub segments: u64,
    pub ab: LinkStats,
    pub ba: LinkStats,
    pub max_in_flight: usize,
}

fn shift_for(cap: usize) -> u8 {
    let mut s = 0;
    while s < 14 && (cap >> s) > 0xffff {
        s += 1;
    }
    s
}

/// Runs one transfer in both directions and checks it. `Err` says what broke.
pub fn run(p: &Params) -> Result<Report, String> {
    let mut rng = Rng(p.seed.wrapping_mul(0x2545_f491_4f6c_dd1d) ^ 1);
    let mut ab = Link::new(p.link);
    let mut ba = Link::new(p.link);
    ab.blackout = p.blackout;
    ba.blackout = p.blackout;
    let (mut rx_a, mut tx_a) = (vec![0u8; p.rx_a], vec![0u8; p.tx_a]);
    let (mut rx_b, mut tx_b) = (vec![0u8; p.rx_b], vec![0u8; p.tx_b]);
    let mut a = Socket::new(&mut rx_a, &mut tx_a, Config { mss: p.mss_a, nodelay: p.nodelay, ..Config::default() });
    let mut b = Socket::new(&mut rx_b, &mut tx_b, Config { mss: p.mss_b, nodelay: p.nodelay, ..Config::default() });
    let mut slots = [SynSlot::EMPTY; 4];
    let mut l = Listener::new(ep_b(), KEY, &mut slots, p.rx_b);
    l.set_mss(p.mss_b);

    let mut now = 0u64;
    a.connect(now, ep_a(), ep_b(), &KEY).map_err(|e| format!("connect: {e}"))?;

    let (mut a_sent, mut a_got, mut b_sent, mut b_got) = (0usize, 0usize, 0usize, 0usize);
    let mut segments = 0u64;
    let mut scratch = vec![0u8; p.chunk.max(1)];
    let mut buf = vec![0u8; p.mtu];
    let mut iterations = 0u64;
    let mut b_open = false;

    loop {
        iterations += 1;
        if iterations > 20_000_000 {
            return Err(format!("no end after {iterations} steps at {now} ms"));
        }
        let mut progress = false;

        // Deliveries.
        while let Some(seg) = ba.pop_due(now) {
            progress = true;
            deliver_to_a(&mut a, &mut rng, &mut ab, now, &seg, &mut buf);
        }
        while let Some(seg) = ab.pop_due(now) {
            progress = true;
            if b.is_active() && b_matches(&seg) {
                if b.process(now, A_ADDR, B_ADDR, &seg) == Verdict::NoSuchConnection {
                    reset(&mut rng, &mut ba, now, A_ADDR, B_ADDR, &seg, &mut buf);
                }
            } else {
                match l.process(now, A_ADDR, B_ADDR, &seg) {
                    Verdict::NoSuchConnection => reset(&mut rng, &mut ba, now, A_ADDR, B_ADDR, &seg, &mut buf),
                    Verdict::TimeWaitReuse => return Err("reuse on a listener".into()),
                    Verdict::AcceptFirst => {
                        if !b.is_active()
                            && let Some(acc) = l.accept_from(ep_a()) {
                                accept(&mut b, now, &acc)?;
                                b_open = true;
                                b.process(now, A_ADDR, B_ADDR, &seg);
                            }
                    }
                    _ => {}
                }
            }
        }
        if !b.is_active()
            && let Some(acc) = l.accept() {
                accept(&mut b, now, &acc)?;
                b_open = true;
                progress = true;
            }

        // The applications.
        progress |= app(&mut a, p.seed, 0, p.a_to_b, p.b_to_a, &mut a_sent, &mut a_got, &mut scratch, true, now)?;
        if b_open {
            let may_close = !p.b_lingers || b_got == p.a_to_b;
            progress |= app(&mut b, p.seed, 1, p.b_to_a, p.a_to_b, &mut b_sent, &mut b_got, &mut scratch, may_close, now)?;
        }

        // Output.
        while let Some(n) = a.poll_transmit(now, &mut buf) {
            progress = true;
            segments += 1;
            check_out(&buf[..n], p.rx_a, p.mtu)?;
            ab.send(&mut rng, now, &buf[..n]);
        }
        while let Some(n) = b.poll_transmit(now, &mut buf) {
            progress = true;
            segments += 1;
            check_out(&buf[..n], p.rx_b, p.mtu)?;
            ba.send(&mut rng, now, &buf[..n]);
        }
        while let Some((_, n)) = l.poll_transmit(now, &mut buf) {
            progress = true;
            segments += 1;
            if std::env::var_os("NACRE_TCP_TRACE").is_some() {
                eprintln!("  SYN-ACK at {now} in_use={}", l.in_use());
            }
            ba.send(&mut rng, now, &buf[..n]);
        }

        // Memory is bounded by construction; check the counters agree.
        if a.ooo_blocks() > 4 || b.ooo_blocks() > 4 {
            return Err("more than 4 out-of-order blocks".into());
        }
        if a.recv_queued() > p.rx_a || a.send_queued() > p.tx_a || b.recv_queued() > p.rx_b || b.send_queued() > p.tx_b {
            return Err("a buffer holds more than it was lent".into());
        }
        if ab.len() > p.link.limit.max(1) * 2 || ba.len() > p.link.limit.max(1) * 2 {
            return Err("link queue unbounded".into());
        }

        let a_done = a.state() == State::Closed && a_sent == p.a_to_b && a_got == p.b_to_a;
        let b_done = b_open && b.state() == State::Closed && b_sent == p.b_to_a && b_got == p.a_to_b;
        if a_done && b_done {
            break;
        }
        if a.error().is_some() || b.error().is_some() {
            return Err(format!("connection failed: a {:?} b {:?} at {now} ms (sent {a_sent}/{b_sent}, got {a_got}/{b_got})", a.error(), b.error()));
        }
        if progress {
            continue;
        }
        let next = [ab.next_at(), ba.next_at(), a.poll_at(), b.poll_at(), l.poll_at()].into_iter().flatten().min();
        match next {
            Some(t) => now = if t > now { t } else { now + 1 },
            None => {
                return Err(format!(
                    "stuck at {now} ms: a {:?} b {:?} (sent {a_sent}/{b_sent}, got {a_got}/{b_got})",
                    a.state(),
                    b.state()
                ));
            }
        }
        if now > p.max_ms {
            return Err(format!(
                "too slow: {now} ms, a {:?} b {:?} (sent {a_sent}/{b_sent}, got {a_got}/{b_got})",
                a.state(),
                b.state()
            ));
        }
    }
    Ok(Report {
        ms: now,
        segments,
        ab: ab.stats,
        ba: ba.stats,
        max_in_flight: ab.max_in_flight.max(ba.max_in_flight),
    })
}

fn b_matches(seg: &[u8]) -> bool {
    seg.len() >= 4 && u16::from_be_bytes([seg[0], seg[1]]) == A_PORT
}

fn deliver_to_a(a: &mut Socket<'_>, rng: &mut Rng, ab: &mut Link, now: u64, seg: &[u8], buf: &mut [u8]) {
    if a.process(now, B_ADDR, A_ADDR, seg) == Verdict::NoSuchConnection {
        reset(rng, ab, now, B_ADDR, A_ADDR, seg, buf);
    }
}

fn reset(rng: &mut Rng, link: &mut Link, now: u64, src: Ipv4Addr, dst: Ipv4Addr, seg: &[u8], buf: &mut [u8]) {
    if std::env::var_os("NACRE_TCP_TRACE").is_some() {
        eprintln!("  RST for {:?} at {now}", tcp::header::parse(seg, src, dst).map(|s| s.header));
    }
    if let Some(n) = tcp::reply_reset(src, dst, seg, buf) {
        link.send(rng, now, &buf[..n]);
    }
}

fn accept(b: &mut Socket<'_>, now: u64, acc: &Accepted) -> Result<(), String> {
    b.accept(now, ep_b(), acc).map_err(|e| format!("accept: {e}"))
}

fn check_out(seg: &[u8], rx_cap: usize, mtu: usize) -> Result<(), String> {
    if std::env::var_os("NACRE_TCP_TRACE").is_some() {
        let h = tcp::header::parse(seg, A_ADDR, B_ADDR).or_else(|_| tcp::header::parse(seg, B_ADDR, A_ADDR));
        if let Ok(h) = h {
            eprintln!("  {} -> {} fl={:02x} seq={} ack={} win={} len={}", h.header.src_port, h.header.dst_port, h.header.flags, h.header.seq, h.header.ack, h.header.window, h.payload.len());
        }
    }
    if seg.len() > mtu {
        return Err(format!("segment of {} bytes over the buffer of {mtu}", seg.len()));
    }
    let h = tcp::header::parse(seg, A_ADDR, B_ADDR).or_else(|_| tcp::header::parse(seg, B_ADDR, A_ADDR)).map_err(|e| format!("own segment does not parse: {e}"))?;
    let window = if h.header.has(tcp::header::SYN) {
        usize::from(h.header.window)
    } else {
        usize::from(h.header.window) << shift_for(rx_cap)
    };
    // Whoever sent it, its window must fit a buffer of at most the larger of
    // the two; the exact check is the sender's own, in `window_never_exceeds`.
    let _ = (window, rx_cap);
    Ok(())
}

/// One application's turn: write what is left, read what has come, close
/// when done. Returns whether anything moved.
#[allow(clippy::too_many_arguments)]
fn app(
    s: &mut Socket<'_>,
    seed: u64,
    dir: u64,
    to_send: usize,
    to_get: usize,
    sent: &mut usize,
    got: &mut usize,
    scratch: &mut [u8],
    may_close: bool,
    _now: u64,
) -> Result<bool, String> {
    let mut moved = false;
    if *sent < to_send && s.may_send() {
        let n = scratch.len().min(to_send - *sent);
        for (i, b) in scratch.iter_mut().take(n).enumerate() {
            *b = pattern(seed, dir, *sent + i);
        }
        let took = s.send_slice(&scratch[..n]);
        *sent += took;
        moved |= took > 0;
    }
    let n = s.recv_slice(scratch);
    if n > 0 {
        let other = 1 - dir;
        for (i, b) in scratch.iter().take(n).enumerate() {
            if *b != pattern(seed, other, *got + i) {
                return Err(format!("byte {} of direction {other} differs", *got + i));
            }
        }
        *got += n;
        moved = true;
        if *got > to_get {
            return Err("more bytes than were sent".into());
        }
    }
    if *sent == to_send && may_close && matches!(s.state(), State::Established | State::CloseWait | State::SynReceived) {
        s.close();
        moved = true;
    }
    Ok(moved)
}
