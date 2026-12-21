//! Our TCP against smoltcp's, over the same seeded lossy link, both ways
//! round (docs/design-network.md 5.1, 8.2). smoltcp is a host-only
//! dev-dependency; it is never part of the stack. A difference in delivered
//! bytes is a bug in one of the two.

mod tcp_common;
use nacre_net::tcp::{self, Config, Listener, Socket, State, SynSlot, Verdict};
use nacre_net::{Ipv4Addr, ipv4};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp as stcp;
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::VecDeque;
use tcp_common::{Link, LinkCfg, Rng, pattern};

struct Dev {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}

impl Device for Dev {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1500;
        c
    }

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        let b = self.rx.pop_front()?;
        Some((Rx(b), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }
}

const CLIENT: Ipv4Addr = Ipv4Addr([10, 0, 0, 1]);
const SERVER: Ipv4Addr = Ipv4Addr([10, 0, 0, 2]);
const CPORT: u16 = 49_152;
const SPORT: u16 = 80;

fn wrap(src: Ipv4Addr, dst: Ipv4Addr, id: &mut u16, tcp_seg: &[u8]) -> Vec<u8> {
    *id = id.wrapping_add(1);
    let repr = ipv4::Repr { tos: 0, id: *id, dont_fragment: true, ttl: 64, protocol: ipv4::PROTO_TCP, src, dst };
    let mut b = vec![0u8; tcp_seg.len() + 20];
    let n = ipv4::emit(&mut b, &repr, tcp_seg).unwrap();
    b.truncate(n);
    b
}

#[derive(Clone, Copy, Debug)]
struct Case {
    seed: u64,
    ours_is_client: bool,
    to_server: usize,
    to_client: usize,
    link: LinkCfg,
    ours_rx: usize,
    ours_tx: usize,
    theirs_rx: usize,
    theirs_tx: usize,
}

/// Returns what each side delivered: (bytes our side got, bytes smoltcp got).
fn describe(dir: &str, now: u64, pkt: &[u8]) -> String {
    match ipv4::parse(pkt) {
        Ok(ip) => match tcp::header::parse(ip.payload, ip.repr.src, ip.repr.dst) {
            Ok(s) => format!("{now:>7} {dir} fl={:02x} seq={} ack={} win={} len={}", s.header.flags, s.header.seq, s.header.ack, s.header.window, s.payload.len()),
            Err(e) => format!("{now:>7} {dir} bad tcp {e}"),
        },
        Err(e) => format!("{now:>7} {dir} bad ip {e}"),
    }
}

fn run(c: &Case) -> Result<(usize, usize), String> {
    let mut log: Vec<String> = Vec::new();
    run_logged(c, &mut log).inspect_err(|_| {
        if std::env::var_os("NACRE_TCP_TRACE").is_some() {
            for l in log.iter().rev().take(40).rev() {
                eprintln!("{l}");
            }
        }
    })
}

fn run_logged(c: &Case, log: &mut Vec<String>) -> Result<(usize, usize), String> {
    let mut rng = Rng(c.seed ^ 0xd1ff);
    let mut to_ours = Link::new(c.link);
    let mut to_theirs = Link::new(c.link);
    let (our_addr, their_addr) = if c.ours_is_client { (CLIENT, SERVER) } else { (SERVER, CLIENT) };
    let (our_port, their_port) = if c.ours_is_client { (CPORT, SPORT) } else { (SPORT, CPORT) };
    let (our_dir, their_dir, our_send, their_send) =
        if c.ours_is_client { (0u64, 1u64, c.to_server, c.to_client) } else { (1, 0, c.to_client, c.to_server) };

    let (mut rx, mut tx) = (vec![0u8; c.ours_rx], vec![0u8; c.ours_tx]);
    let key = tcp::IsnKey([3; 16]);
    let mut ours = Socket::new(&mut rx, &mut tx, Config::default());
    let mut slots = [SynSlot::EMPTY; 2];
    let mut listener = Listener::new(tcp::Endpoint { addr: our_addr, port: our_port }, key, &mut slots, c.ours_rx);

    let mut dev = Dev { rx: VecDeque::new(), tx: Vec::new() };
    let mut cfg = IfaceConfig::new(HardwareAddress::Ip);
    cfg.random_seed = c.seed;
    let mut iface = Interface::new(cfg, &mut dev, Instant::from_millis(0));
    iface.update_ip_addrs(|a| {
        let _ = a.push(IpCidr::new(IpAddress::v4(their_addr.0[0], their_addr.0[1], their_addr.0[2], their_addr.0[3]), 24));
    });
    let mut sockets = SocketSet::new(vec![]);
    let handle = sockets.add(stcp::Socket::new(stcp::SocketBuffer::new(vec![0u8; c.theirs_rx]), stcp::SocketBuffer::new(vec![0u8; c.theirs_tx])));

    let mut now = 0u64;
    if c.ours_is_client {
        sockets.get_mut::<stcp::Socket>(handle).listen(their_port).unwrap();
    } else {
        let s = sockets.get_mut::<stcp::Socket>(handle);
        s.connect(iface.context(), (IpAddress::v4(our_addr.0[0], our_addr.0[1], our_addr.0[2], our_addr.0[3]), our_port), their_port)
            .map_err(|e| format!("smoltcp connect: {e:?}"))?;
    }
    if c.ours_is_client {
        ours.connect(0, tcp::Endpoint { addr: our_addr, port: our_port }, tcp::Endpoint { addr: their_addr, port: their_port }, &key)
            .map_err(|e| e.to_string())?;
    }

    let (mut our_sent, mut our_got, mut their_sent, mut their_got) = (0usize, 0usize, 0usize, 0usize);
    let mut our_open = c.ours_is_client;
    let mut ids = 0u16;
    let mut buf = vec![0u8; 1500];
    let mut scratch = vec![0u8; 2000];
    let mut steps = 0u64;
    let mut ours_closed = false;
    let mut theirs_closed = false;

    loop {
        steps += 1;
        if steps > 5_000_000 {
            return Err("no end".into());
        }
        let mut progress = false;

        // The link, into each side.
        while let Some(pkt) = to_ours.pop_due(now) {
            progress = true;
            let Ok(ip) = ipv4::parse(&pkt) else { continue };
            if ip.repr.protocol != ipv4::PROTO_TCP {
                continue;
            }
            let dispatch_to_socket = ours.is_active() && ip.payload.len() >= 4 && u16::from_be_bytes([ip.payload[0], ip.payload[1]]) == their_port;
            let mut v = if dispatch_to_socket {
                ours.process(now, ip.repr.src, ip.repr.dst, ip.payload)
            } else if c.ours_is_client {
                Verdict::NoSuchConnection
            } else {
                listener.process(now, ip.repr.src, ip.repr.dst, ip.payload)
            };
            if v == Verdict::AcceptFirst
                && let Some(acc) = listener.accept_from(tcp::Endpoint { addr: ip.repr.src, port: their_port }) {
                    ours.accept(now, tcp::Endpoint { addr: our_addr, port: our_port }, &acc).map_err(|e| e.to_string())?;
                    our_open = true;
                    v = ours.process(now, ip.repr.src, ip.repr.dst, ip.payload);
                }
            if v == Verdict::NoSuchConnection
                && let Some(n) = tcp::reply_reset(ip.repr.src, ip.repr.dst, ip.payload, &mut buf) {
                    let p = wrap(ip.repr.dst, ip.repr.src, &mut ids, &buf[..n]);
                    log.push(describe("RST>", now, &p));
                    to_theirs.send(&mut rng, now, &p);
                }
        }
        if !c.ours_is_client && !ours.is_active()
            && let Some(acc) = listener.accept() {
                ours.accept(now, tcp::Endpoint { addr: our_addr, port: our_port }, &acc).map_err(|e| e.to_string())?;
                our_open = true;
                progress = true;
            }
        while let Some(pkt) = to_theirs.pop_due(now) {
            progress = true;
            dev.rx.push_back(pkt);
        }

        // smoltcp's turn.
        let ts = Instant::from_millis(now as i64);
        if iface.poll(ts, &mut dev, &mut sockets) == smoltcp::iface::PollResult::SocketStateChanged {
            progress = true;
        }
        for pkt in dev.tx.drain(..) {
            progress = true;
            log.push(describe("theirs>", now, &pkt));
            to_ours.send(&mut rng, now, &pkt);
        }
        {
            let s = sockets.get_mut::<stcp::Socket>(handle);
            if their_sent < their_send && s.may_send() {
                let n = scratch.len().min(their_send - their_sent);
                for (i, b) in scratch.iter_mut().take(n).enumerate() {
                    *b = pattern(c.seed, their_dir, their_sent + i);
                }
                if let Ok(took) = s.send_slice(&scratch[..n]) {
                    their_sent += took;
                    progress |= took > 0;
                }
            }
            if let Ok(n) = s.recv_slice(&mut scratch) {
                for (i, b) in scratch.iter().take(n).enumerate() {
                    if *b != pattern(c.seed, our_dir, their_got + i) {
                        return Err(format!("smoltcp got a wrong byte at {}", their_got + i));
                    }
                }
                their_got += n;
                progress |= n > 0;
            }
            if their_sent == their_send && !theirs_closed && matches!(s.state(), stcp::State::Established | stcp::State::CloseWait) {
                s.close();
                theirs_closed = true;
                progress = true;
            }
        }

        // Ours.
        if our_open {
            if our_sent < our_send && ours.may_send() {
                let n = scratch.len().min(our_send - our_sent);
                for (i, b) in scratch.iter_mut().take(n).enumerate() {
                    *b = pattern(c.seed, our_dir, our_sent + i);
                }
                let took = ours.send_slice(&scratch[..n]);
                our_sent += took;
                progress |= took > 0;
            }
            let n = ours.recv_slice(&mut scratch);
            for (i, b) in scratch.iter().take(n).enumerate() {
                if *b != pattern(c.seed, their_dir, our_got + i) {
                    return Err(format!("we got a wrong byte at {}", our_got + i));
                }
            }
            our_got += n;
            progress |= n > 0;
            if our_sent == our_send && !ours_closed && matches!(ours.state(), State::Established | State::CloseWait) {
                ours.close();
                ours_closed = true;
                progress = true;
            }
        }
        while let Some(n) = ours.poll_transmit(now, &mut buf) {
            progress = true;
            let p = wrap(our_addr, their_addr, &mut ids, &buf[..n]);
            log.push(describe("ours>", now, &p));
            to_theirs.send(&mut rng, now, &p);
        }
        if !c.ours_is_client {
            let mut lb = [0u8; 100];
            while let Some((_, n)) = listener.poll_transmit(now, &mut lb) {
                progress = true;
                let p = wrap(our_addr, their_addr, &mut ids, &lb[..n]);
                to_theirs.send(&mut rng, now, &p);
            }
        }

        let theirs_state = sockets.get::<stcp::Socket>(handle).state();
        if our_open && ours.state() == State::Closed && theirs_state == stcp::State::Closed && our_got == their_send && their_got == our_send {
            break;
        }
        if ours.error().is_some() {
            return Err(format!("ours failed: {:?} (sent {our_sent}/{their_sent}, got {our_got}/{their_got})", ours.error()));
        }
        if progress {
            continue;
        }
        let smol_at = iface.poll_at(ts, &sockets).map(|t| t.total_millis().max(0) as u64);
        let next = [to_ours.next_at(), to_theirs.next_at(), ours.poll_at(), listener.poll_at(), smol_at].into_iter().flatten().min();
        match next {
            Some(t) => now = if t > now { t } else { now + 1 },
            None => {
                return Err(format!(
                    "stuck at {now} ms: ours {:?}, smoltcp {theirs_state:?} (sent {our_sent}/{their_sent}, got {our_got}/{their_got})",
                    ours.state()
                ));
            }
        }
        if now > 4 * 3_600_000 {
            return Err(format!("too slow: ours {:?}, smoltcp {theirs_state:?} (sent {our_sent}/{their_sent}, got {our_got}/{their_got})", ours.state()));
        }
    }
    Ok((our_got, their_got))
}

fn case(seed: u64, ours_is_client: bool, to_server: usize, to_client: usize, link: LinkCfg) -> Case {
    Case { seed, ours_is_client, to_server, to_client, link, ours_rx: 65_535, ours_tx: 65_535, theirs_rx: 65_535, theirs_tx: 65_535 }
}

fn must(c: Case) {
    match run(&c) {
        Ok((ours, theirs)) => {
            let (to_ours, to_theirs) = if c.ours_is_client { (c.to_client, c.to_server) } else { (c.to_server, c.to_client) };
            assert_eq!((ours, theirs), (to_ours, to_theirs), "{c:?}");
        }
        Err(e) => panic!("{e}\n{c:?}"),
    }
}

#[test]
fn clean_link_both_roles_and_directions() {
    for &ours_is_client in &[true, false] {
        for &(up, down) in &[(0, 0), (1, 0), (0, 1), (1000, 1000), (100_000, 0), (0, 100_000), (300_000, 200_000)] {
            must(case(up as u64, ours_is_client, up, down, LinkCfg::CLEAN));
        }
    }
}

#[test]
fn lossy_link_against_smoltcp() {
    let n = std::env::var("NACRE_TCP_DIFF_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(24u64);
    for seed in 0..n {
        let mut r = Rng(seed + 77);
        let link = LinkCfg {
            loss: r.below(150) as u32,
            dup: r.below(40) as u32,
            corrupt: r.below(10) as u32,
            reorder: r.below(300) as u32,
            reorder_ms: 30,
            delay_ms: 5 + r.below(60),
            jitter_ms: r.below(30),
            limit: 10 + r.below(60) as usize,
        };
        let mut c = case(seed, seed % 2 == 0, r.below(120_000) as usize, r.below(120_000) as usize, link);
        c.ours_rx = 4096 + r.below(100_000) as usize;
        c.theirs_rx = 4096 + r.below(100_000) as usize;
        c.ours_tx = 4096 + r.below(100_000) as usize;
        c.theirs_tx = 4096 + r.below(100_000) as usize;
        must(c);
    }
}

#[test]
#[ignore]
fn lossy_link_against_smoltcp_long() {
    let n = std::env::var("NACRE_TCP_DIFF_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(2_000u64);
    for seed in 10_000..10_000 + n {
        let mut r = Rng(seed + 77);
        let link = LinkCfg {
            loss: r.below(200) as u32,
            dup: r.below(50) as u32,
            corrupt: r.below(15) as u32,
            reorder: r.below(400) as u32,
            reorder_ms: 40,
            delay_ms: 1 + r.below(100),
            jitter_ms: r.below(50),
            limit: 8 + r.below(80) as usize,
        };
        let mut c = case(seed, seed % 2 == 0, r.below(200_000) as usize, r.below(200_000) as usize, link);
        c.ours_rx = 2048 + r.below(200_000) as usize;
        c.theirs_rx = 2048 + r.below(200_000) as usize;
        c.ours_tx = 2048 + r.below(200_000) as usize;
        c.theirs_tx = 2048 + r.below(200_000) as usize;
        must(c);
    }
}
