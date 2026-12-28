//! The test client of the `net` service (`docs/design-network.md` 8.3, stages
//! N3 to N5). With the argument 2 (the `net-tcp` kernel) it also runs the TCP
//! checks of [`run_tcp`] after the others: an echo with a TCP server on the
//! host (through QEMU's gateway), two sessions over the stack's own address,
//! the refusals the grants promise and the end of a socket's life with its
//! grant. With the argument 1 the service got its address from DHCP:
//! the client first waits for the lease, checks it is what QEMU's user
//! network documents, resolves names through the resolver the lease named,
//! and refuses what a grant without `resolve` may not do; then it runs the
//! checks below on the leased address, as it does on a static one.
//!
//! It holds the root grant and nothing else, and checks, through the
//! service, what the grants promise: a derived grant is narrower and can
//! never be widened, a socket under it talks to one host and port, anything
//! else is refused, revoking the grant closes its sockets, and two sessions
//! can talk over the stack's own address. What leaves the machine is checked
//! from outside, in the packet capture (`scripts/test-matrix.py`).
#![no_std]
#![no_main]

use user::mapping::Spot;
use nacre_net::grant::{role, Prefix, Range, Spec};
use nacre_net::proto::Status;
use nacre_net::Ipv4Addr;
use nacre_supervise::netkill::{self, Target};
use user::link::net::{COMPLETE, GRANT, KILL, MAX_POOL_PAGES, MIN_POOL_PAGES, OPEN, REATTACH, RING_PAGES, SUBMIT};
use user::rights::{READ, SIGNAL, WRITE};
use user::net::{Child, Error, Grant, Session};
use user::{
    allocate, call, clock, create_notification, delete, derive, map, println, signal, slots, wait_until, Message, BUDGET,
};

user::program!(main);

const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const HOST: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
/// QEMU's user network's resolver (and, with DHCP, what its lease names).
const DNS: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
const OTHER: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
/// The host's UDP responder (`scripts/test-matrix.py`, `NET_PORT`).
const HOST_PORT: u16 = 40815;
const OUR_PORT: u16 = 40816;
const PAYLOAD: &[u8] = b"nacre net N3";
/// The host's TCP echo server (`scripts/test-matrix.py`, `NET_TCP_PORT`).
const HOST_TCP_PORT: u16 = 40817;

fn main(argument: usize) {
    slots::reserve(GRANT);
    if let Some((kills, seed, target)) = netkill::split_client_argument(argument as u64) {
        slots::reserve(KILL);
        let result = if argument as u64 & netkill::REWIRE_BIT != 0 { run_rewire(kills, seed) } else { run_restart(kills, seed, target) };
        match result {
            Ok(()) => println!("netcheck: done"),
            Err(what) => println!("netcheck: WRONG, {what}"),
        }
        return;
    }
    let result = match argument {
        1 => run_dhcp().and_then(|()| run()),
        2 => run().and_then(|()| run_tcp()),
        _ => run(),
    };
    match result {
        Ok(()) => println!("netcheck: done"),
        Err(what) => println!("netcheck: WRONG, {what}"),
    }
}

fn refused(what: &str, got: Result<impl Sized, Error>, want: Status) -> Result<(), &'static str> {
    match got {
        Err(Error::Refused(status)) if status == want => Ok(()),
        Err(Error::Refused(status)) => {
            println!("netcheck: WRONG, {what}: refused as {status:?}, wanted {want:?}");
            Err("a refusal of the wrong kind")
        }
        Err(other) => {
            println!("netcheck: WRONG, {what}: {other:?}");
            Err("a failure that is not a refusal")
        }
        Ok(_) => {
            println!("netcheck: WRONG, {what}: allowed");
            Err("something that must be refused was allowed")
        }
    }
}

/// A call through a capability the kernel has revoked fails there: the
/// service is not even asked.
fn dead(what: &str, got: Result<impl Sized, Error>) -> Result<(), &'static str> {
    match got {
        Err(Error::Call(_)) => Ok(()),
        Err(other) => {
            println!("netcheck: WRONG, {what}: {other:?}, wanted the kernel's refusal");
            Err("a stale endpoint answered")
        }
        Ok(_) => {
            println!("netcheck: WRONG, {what}: allowed");
            Err("a stale endpoint was usable")
        }
    }
}

fn pause(ms: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, clock().saturating_add(ms * 1_000_000));
        let _ = user::delete(never);
    }
}

/// The names asked of the resolver: one every resolver answers for itself,
/// and one that needs the network.
const NAMES: [&str; 2] = ["localhost", "example.com"];

fn show(ip: Ipv4Addr) -> [u8; 4] {
    ip.0
}

/// The service's address from DHCP, and names through its resolver.
fn run_dhcp() -> Result<(), &'static str> {
    let root = Grant::new(GRANT);
    let info = root.info().map_err(|_| "INFO on the root grant")?;
    let mut session = root.open(16).map_err(|_| "OPEN under the root")?;
    // Wait for the lease: DISCOVER, OFFER, REQUEST, ACK.
    let mut waited = 0;
    let lease = loop {
        match session.lease(info.badge) {
            Ok(lease) => break lease,
            Err(Error::Refused(Status::NoLease | Status::Down)) if waited < 300 => {
                pause(100);
                waited += 1;
            }
            Err(Error::Refused(Status::NoLease | Status::Down)) => return Err("no lease after 30 s"),
            Err(_) => return Err("LEASE failed"),
        }
    };
    let [a, b, c, d] = show(lease.address);
    let [r0, r1, r2, r3] = show(lease.router.unwrap_or(Ipv4Addr::UNSPECIFIED));
    let [n0, n1, n2, n3] = show(lease.dns[0]);
    println!(
        "netcheck: lease {a}.{b}.{c}.{d}/{} router {r0}.{r1}.{r2}.{r3} dns {n0}.{n1}.{n2}.{n3}, {} s left",
        lease.prefix, lease.remaining_secs
    );
    if lease.address != US || lease.prefix != 24 || lease.router != Some(HOST) || lease.dns[0] != DNS {
        return Err("the lease is not the one QEMU's user network documents");
    }
    if lease.remaining_secs == 0 || lease.remaining_secs == u32::MAX {
        return Err("the lease has no sensible time left");
    }
    println!("netcheck: the lease is the documented one");

    // What a grant may ask: no role, no answer about the address; no
    // `resolve`, no name; a name that is no name.
    let spec = |roles| Spec { roles, remote: Prefix { addr: HOST, len: 32 }, sockets: 1, backlog: 0, ..Spec::everything(0) };
    let none = root.derive(&spec(0)).map_err(|_| "DERIVE of a grant with no roles")?;
    let udp_only = root.derive(&spec(role::UDP)).map_err(|_| "DERIVE of a UDP grant")?;
    let resolver = root.derive(&spec(role::RESOLVE)).map_err(|_| "DERIVE of a resolve grant")?;
    for g in [&none, &udp_only, &resolver] {
        session.add_grant(&g.grant).map_err(|_| "ADD_GRANT")?;
    }
    refused("an address query under a grant of no roles", session.lease(none.badge), Status::Denied)?;
    session.lease(udp_only.badge).map_err(|_| "an address query under a UDP grant")?;
    refused("a name under a grant without resolve", session.resolve(udp_only.badge, "example.com"), Status::Denied)?;
    refused("a name under a grant the session does not hold", session.resolve(0x7777, "example.com"), Status::Revoked)?;
    refused("a name with an empty label", session.resolve(resolver.badge, "a..b"), Status::Invalid)?;
    refused("a name with a space", session.resolve(resolver.badge, "a b.test"), Status::Invalid)?;
    match session.resolve(resolver.badge, "") {
        Err(Error::TooLarge) => {}
        _ => return Err("an empty name was not refused by the client"),
    }
    println!("netcheck: 5 requests outside the grant or not names were refused");

    // Names. A narrow `remote` does not matter to `resolve`: the answer does
    // not widen the grant (6.1). Whatever the host's resolver says is fine;
    // that it says nothing (an offline host) is reported, not failed.
    let (mut with_address, mut answered) = (0, 0);
    for name in NAMES {
        match session.resolve(resolver.badge, name) {
            Ok(r) => {
                with_address += 1;
                answered += 1;
                let [a, b, c, d] = show(*r.addresses().first().ok_or("an answer with no address")?);
                println!("netcheck: {name} is {a}.{b}.{c}.{d} ({} addresses, ttl {} s)", r.addresses().len(), r.ttl_secs);
                // The second asking is the session's cache's: no new query
                // (the capture checks that no second id left for the name).
                let again = session.resolve(resolver.badge, name).map_err(|_| "the cached answer")?;
                if again.addresses() != r.addresses() {
                    return Err("the cached answer differs");
                }
            }
            Err(Error::Refused(Status::NoName)) => {
                answered += 1;
                println!("netcheck: {name} has no address (the resolver said so)");
            }
            Err(Error::Refused(Status::DnsFailed)) => {
                answered += 1;
                println!("netcheck: {name}: the resolver failed it");
            }
            Err(Error::Refused(Status::Timeout)) => println!("netcheck: {name}: no answer (no resolver reachable from the host?)"),
            Err(_) => return Err("RESOLVE failed"),
        }
    }
    println!(
        "netcheck: the resolver was asked ({answered} of {} names answered, {with_address} have an address)",
        NAMES.len()
    );

    // Revoking the grants: a name under a revoked grant is refused, and the
    // session itself stays until it is closed.
    root.revoke(&none).map_err(|_| "REVOKE")?;
    root.revoke(&udp_only).map_err(|_| "REVOKE")?;
    root.revoke(&resolver).map_err(|_| "REVOKE")?;
    refused("a name under a revoked grant", session.resolve(resolver.badge, "example.com"), Status::Revoked)?;
    session.close(&root).map_err(|_| "CLOSE the DHCP session")?;
    Ok(())
}

/// Where the oversized memory is mapped.
const OVERSIZED: Spot = user::spot!(0xd000_0000, 256 << 20);

/// The service takes a session's memory up to the largest a session can be
/// (ring and pool), and refuses a page more, whatever pool is claimed of it,
/// leaving its place as it was.
fn session_memory(root: &Grant) -> Result<(), &'static str> {
    const PAGE: usize = 4096;
    root.open(MAX_POOL_PAGES).and_then(|s| s.close(root)).map_err(|_| "a session of the largest pool")?;
    let memory = allocate(RING_PAGES + MAX_POOL_PAGES + 1).map_err(|_| "no memory for an oversized session")?;
    map(memory, OVERSIZED.at((RING_PAGES + MAX_POOL_PAGES + 1) * PAGE)).map_err(|_| "could not map the oversized memory")?;
    // A good ring, so that only the size is wrong.
    // SAFETY: the pages just mapped writable at `AT`.
    let region = unsafe { ring::Region::new(OVERSIZED.here() as *mut u8, RING_PAGES * PAGE) }.map_err(|_| "no ring region")?;
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| "the ring could not be laid out")?;
    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let wake = derive(note, SIGNAL, 1).map_err(|_| "no signal")?;
    let lent = derive(memory, READ | WRITE, 0).map_err(|_| "could not derive")?;
    let request = Message::new(OPEN, [MIN_POOL_PAGES as u64, 0, 0, 0]).with_capabilities(&[lent as u16, wake as u16], false);
    let answer = call(root.endpoint(), &request, 1, clock().saturating_add(10_000_000_000)).map_err(|_| "OPEN failed")?;
    if answer.label != Status::Invalid.code() {
        return Err("an oversized session memory was not refused");
    }
    for slot in [lent, wake, note, memory] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    root.open(16).and_then(|s| s.close(root)).map_err(|_| "no session after a refused one")?;
    println!("netcheck: a session of the largest pool was opened; memory larger than that was refused");
    Ok(())
}

fn run() -> Result<(), &'static str> {
    let root = Grant::new(GRANT);
    let info = root.info().map_err(|_| "INFO on the root grant")?;
    println!("netcheck: the root grant allows roles {:#x}, {} sockets", info.spec.roles, info.spec.sockets);

    // A grant for one host and one port.
    let narrow = Spec {
        roles: role::UDP | role::PING,
        remote: Prefix { addr: HOST, len: 32 },
        remote_ports: Range { lo: HOST_PORT, hi: HOST_PORT },
        local_ports: Range { lo: OUR_PORT, hi: OUR_PORT + 1 },
        sockets: 2,
        backlog: 0,
    };
    let child = root.derive(&narrow).map_err(|_| "DERIVE of a narrower grant")?;
    println!("netcheck: derived a grant for 10.0.2.2 port {HOST_PORT}");
    // It can never be widened: more roles, a wider prefix, wider ports, more sockets.
    let mut refusals = 0;
    for wider in [
        Spec { roles: narrow.roles | role::LISTEN, ..narrow },
        Spec { remote: Prefix { addr: HOST, len: 24 }, ..narrow },
        Spec { remote_ports: Range { lo: HOST_PORT, hi: HOST_PORT + 1 }, ..narrow },
        Spec { local_ports: Range { lo: 1, hi: OUR_PORT + 1 }, ..narrow },
    ] {
        refused("a wider grant", child.grant.derive(&wider), Status::Denied)?;
        refusals += 1;
    }
    refused("more quota than the parent has", child.grant.derive(&Spec { sockets: 3, ..narrow }), Status::Quota)?;
    refusals += 1;
    println!("netcheck: {refusals} attempts to widen the grant were refused");

    // A session under it.
    let mut session = child.grant.open(16).map_err(|_| "OPEN under the derived grant")?;
    let badge = child.badge;
    match session.ping(badge, HOST, 1, b"nacre ping") {
        Ok(rtt) => println!("netcheck: ICMP echo to 10.0.2.2 answered in {rtt} ms"),
        Err(Error::Refused(Status::Timeout)) | Err(Error::Refused(Status::Unreachable)) => {
            println!("netcheck: ICMP echo to 10.0.2.2 was not answered")
        }
        Err(_) => return Err("PING failed"),
    }
    let socket = session.udp(badge, OUR_PORT, Some((HOST, HOST_PORT))).map_err(|_| "UDP socket")?;
    let mut answer = [0u8; 128];
    let mut heard = None;
    session.post_recv(socket).map_err(|_| "post RECV")?;
    for _ in 0..5 {
        session.send_to(socket, None, PAYLOAD).map_err(|_| "SENDTO to the host")?;
        if let Some(d) = session.recv(socket, &mut answer, 1_000).map_err(|_| "RECV")? {
            heard = Some(d);
            break;
        }
    }
    let d = heard.ok_or("the host never answered the UDP datagram")?;
    let text = core::str::from_utf8(answer.get(..d.length).unwrap_or(&[])).unwrap_or("?");
    println!("netcheck: the host answered the UDP datagram: \"{text}\"");
    if d.from != (HOST, HOST_PORT) {
        return Err("the answer came from somewhere else");
    }

    // What the grant does not allow.
    let other = session.udp(badge, OUR_PORT + 1, None).map_err(|_| "a second UDP socket")?;
    let mut denied = 0;
    refused("a socket connected to another host", session.udp(badge, 0, Some((OTHER, 53))), Status::Denied)?;
    denied += 1;
    refused("a socket connected to another port", session.udp(badge, 0, Some((HOST, HOST_PORT + 1))), Status::Denied)?;
    denied += 1;
    refused("a local port outside the grant", session.udp(badge, 50_000, None), Status::Denied)?;
    denied += 1;
    refused("a send to another host", session.send_to(other, Some((OTHER, HOST_PORT)), b"x"), Status::Denied)?;
    denied += 1;
    refused("a send to another port", session.send_to(other, Some((HOST, 53)), b"x"), Status::Denied)?;
    denied += 1;
    refused("a ping to another host", session.ping(badge, OTHER, 2, b""), Status::Denied)?;
    denied += 1;
    // The third socket of a quota of two.
    refused("a third socket", session.udp(badge, 0, None), Status::Quota)?;
    denied += 1;
    // A grant this session does not hold, even a real one: the root's badge.
    refused("a grant the session does not hold", session.udp(info.badge, 50_000, None), Status::Denied)?;
    denied += 1;
    println!("netcheck: {denied} requests outside the grant were refused");
    session_memory(&root)?;

    // A grant with no sockets can open one session and no more (it must not
    // take the session table), and is a node that costs quota.
    let none = root
        .derive(&Spec { roles: role::PING, sockets: 0, backlog: 0, ..narrow })
        .map_err(|_| "DERIVE of a grant with no sockets")?;
    let only = none.grant.open(16).map_err(|_| "the one session of a grant with no sockets")?;
    refused("a second session under a grant with no sockets", none.grant.open(16), Status::Quota)?;
    // Neither a session nor a refusal keeps a capability slot: more of each
    // than this program has slots.
    let free = user::slots::free();
    for _ in 0..abi::SLOTS + 1 {
        refused("a session of a grant whose one is open", none.grant.open(16), Status::Quota)?;
        root.open(16).and_then(|s| s.close(&root)).map_err(|_| "OPEN and CLOSE again and again")?;
    }
    if user::slots::free() != free {
        return Err("a session or a refusal kept a capability slot");
    }
    let held = root.info().map_err(|_| "INFO for the lent quota")?;
    if held.lent == 0 {
        return Err("a grant with no sockets cost no quota");
    }
    println!("netcheck: a grant with no sockets has one session and costs quota");
    only.close(&root).map_err(|_| "CLOSE the only session")?;
    root.revoke(&none).map_err(|_| "REVOKE the grant with no sockets")?;

    // Two sessions talk over the stack's own address.
    let lo = Spec {
        roles: role::UDP | role::PING,
        remote: Prefix { addr: US, len: 32 },
        remote_ports: Range::ALL,
        local_ports: Range { lo: 7000, hi: 7001 },
        sockets: 4,
        backlog: 0,
    };
    let local = root.derive(&lo).map_err(|_| "DERIVE for loopback")?;
    let mut a = local.grant.open(16).map_err(|_| "OPEN a")?;
    let mut b = local.grant.open(16).map_err(|_| "OPEN b")?;
    let ha = a.udp(local.badge, 7000, None).map_err(|_| "UDP a")?;
    let hb = b.udp(local.badge, 7001, None).map_err(|_| "UDP b")?;
    b.post_recv(hb).map_err(|_| "post RECV b")?;
    a.post_recv(ha).map_err(|_| "post RECV a")?;
    a.send_to(ha, Some((US, 7001)), b"over the loop").map_err(|_| "SENDTO a")?;
    let mut buf = [0u8; 64];
    let got = b.recv(hb, &mut buf, 1_000).map_err(|_| "RECV b")?.ok_or("b heard nothing")?;
    if got.from != (US, 7000) || buf.get(..got.length) != Some(&b"over the loop"[..]) {
        return Err("b heard the wrong thing");
    }
    b.send_to(hb, Some((US, 7000)), b"and back").map_err(|_| "SENDTO b")?;
    let got = a.recv(ha, &mut buf, 1_000).map_err(|_| "RECV a")?.ok_or("a heard nothing")?;
    if got.from != (US, 7001) || buf.get(..got.length) != Some(&b"and back"[..]) {
        return Err("a heard the wrong thing");
    }
    println!("netcheck: two sessions exchanged datagrams over 10.0.2.15");
    // Two receives of one session wait at once: each socket gets its own.
    b.close_socket(hb).map_err(|_| "close b's socket")?;
    let second = a.udp(local.badge, 7001, None).map_err(|_| "UDP a, a second socket")?;
    a.post_recv(ha).map_err(|_| "post RECV on the first socket")?;
    a.post_recv(second).map_err(|_| "post RECV on the second socket")?;
    a.send_to(ha, Some((US, 7001)), b"for the second").map_err(|_| "SENDTO the second socket")?;
    a.send_to(second, Some((US, 7000)), b"for the first!").map_err(|_| "SENDTO the first socket")?;
    for (socket, want) in [(ha, b"for the first!"), (second, b"for the second")] {
        let got = a.recv(socket, &mut buf, 1_000).map_err(|_| "RECV of two waiting")?.ok_or("one of two sockets heard nothing")?;
        if buf.get(..got.length) != Some(&want[..]) {
            return Err("a socket was handed another's datagram");
        }
    }
    println!("netcheck: two sockets of one session each got their own datagram");
    // A session cannot use the other's grant; each names its own.
    refused("a grant the other session holds", a.udp(badge, 7001, None), Status::Denied)?;
    a.close(&root).map_err(|_| "CLOSE a")?;
    b.close(&root).map_err(|_| "CLOSE b")?;
    root.revoke(&local).map_err(|_| "REVOKE the loopback grant")?;

    // A session of the root's that has also been given the child grant: its
    // socket under the child is closed by REVOKE, the session stays.
    session.close_socket(other).map_err(|_| "CLOSE the second socket")?;
    let mut holder = root.open(16).map_err(|_| "OPEN under the root")?;
    holder.add_grant(&child.grant).map_err(|_| "ADD_GRANT")?;
    let under = holder.udp(badge, OUR_PORT + 1, None).map_err(|_| "a socket under the child")?;

    // Revoking the grant closes what is under it: its sockets, the sessions
    // opened under it, and (in the kernel) every endpoint made for it.
    root.revoke(&child).map_err(|_| "REVOKE")?;
    refused("a send on a revoked grant's socket", holder.send_to(under, None, PAYLOAD), Status::NoHandle)?;
    refused("a ping on a revoked grant", holder.ping(badge, HOST, 3, b""), Status::Revoked)?;
    dead("INFO through a revoked grant's endpoint", child.grant.info())?;
    dead("a derive through a revoked grant's endpoint", child.grant.derive(&narrow))?;
    refused("CLOSE of a session opened under the revoked grant", session.close(&root), Status::Denied)?;
    holder.close(&root).map_err(|_| "CLOSE the holder")?;
    println!("netcheck: after REVOKE the grant's sockets, sessions, endpoints and the grant are gone");
    // Nothing the stack was asked for has left a socket behind.
    let after = root.info().map_err(|_| "INFO after")?;
    if after.open != 0 || after.lent != 0 {
        println!("netcheck: WRONG, {} sockets open and {} lent after everything closed", after.open, after.lent);
        return Err("quota not returned");
    }
    println!("netcheck: the quota is back");
    pause(100);
    Ok(())
}

/// Bytes that differ with `seed` and position, so that a stream that is
/// reordered, repeated or cut shows.
fn pattern(n: usize, seed: u32) -> [u8; 2048] {
    let mut b = [0u8; 2048];
    for (k, x) in b.iter_mut().enumerate().take(n.min(2048)) {
        *x = (k as u32).wrapping_mul(2_654_435_761).wrapping_add(seed).wrapping_shr(11) as u8;
    }
    b
}

/// TCP (stage N5): the host's echo server, two sessions over our own
/// address, what the grants refuse, TIME-WAIT making room, and REVOKE.
fn run_tcp() -> Result<(), &'static str> {
    let root = Grant::new(GRANT);
    let info = root.info().map_err(|_| "INFO on the root grant")?;
    let mut refusals = 0;

    // ---- the host's echo server, through the gateway ----
    let to_host = Spec {
        roles: role::CONNECT,
        remote: Prefix { addr: HOST, len: 32 },
        remote_ports: Range { lo: HOST_TCP_PORT, hi: HOST_TCP_PORT },
        local_ports: Range { lo: 1, hi: 1 },
        sockets: 2,
        backlog: 0,
    };
    let host_grant = root.derive(&to_host).map_err(|_| "DERIVE for the host's TCP port")?;
    let mut s = host_grant.grant.open(32).map_err(|_| "OPEN under the host grant")?;
    refused("a connect to another port", s.connect(host_grant.badge, (HOST, HOST_TCP_PORT + 1)), Status::Denied)?;
    refused("a connect to another host", s.connect(host_grant.badge, (OTHER, HOST_TCP_PORT)), Status::Denied)?;
    refused("a listener without the role", s.listen(host_grant.badge, 9000, 0), Status::Denied)?;
    refusals += 3;
    let (conn, port) = s.connect(host_grant.badge, (HOST, HOST_TCP_PORT)).map_err(|_| "CONNECT to the host's echo server")?;
    if port < 49_152 {
        return Err("the local port is not ephemeral");
    }
    // Lock step, so that neither side's window is all there is: 2 KiB out,
    // 2 KiB back, 24 times. Then a burst of 16 KiB out before reading it back.
    let mut echoed = 0usize;
    let mut back = [0u8; 2048];
    for round in 0..24u32 {
        let data = pattern(2048, round);
        s.send(conn, &data, 10_000).map_err(|_| "SEND to the host")?;
        s.read_exact(conn, &mut back, 10_000).map_err(|_| "reading the echo")?;
        if back != data {
            return Err("the echo differs from what was sent");
        }
        echoed += 2048;
    }
    for round in 0..8u32 {
        s.send(conn, &pattern(2048, 1000 + round), 10_000).map_err(|_| "SEND a burst")?;
    }
    for round in 0..8u32 {
        s.read_exact(conn, &mut back, 10_000).map_err(|_| "reading the burst back")?;
        if back != pattern(2048, 1000 + round) {
            return Err("the burst came back different");
        }
        echoed += 2048;
    }
    println!("netcheck: TCP echo with the host over 10.0.2.2:{HOST_TCP_PORT}: {echoed} bytes each way");
    s.shutdown(conn).map_err(|_| "SHUTDOWN")?;
    let mut tail = [0u8; 16];
    match s.read(conn, &mut tail, 10_000).map_err(|_| "reading the end of the stream")? {
        Some(0) => println!("netcheck: the host saw the end of our stream and closed its side"),
        _ => return Err("no end of stream from the host"),
    }
    s.close_socket(conn).map_err(|_| "CLOSE the host socket")?;
    s.close(&root).map_err(|_| "CLOSE the host session")?;
    root.revoke(&host_grant).map_err(|_| "REVOKE the host grant")?;

    // ---- two sessions over our own address ----
    let lo = Spec {
        roles: role::CONNECT | role::LISTEN,
        remote: Prefix { addr: US, len: 32 },
        remote_ports: Range::ALL,
        local_ports: Range { lo: 7100, hi: 7100 },
        sockets: 12,
        backlog: 8,
    };
    let local = root.derive(&lo).map_err(|_| "DERIVE for the TCP loopback")?;
    let mut a = local.grant.open(32).map_err(|_| "OPEN a")?;
    let mut b = local.grant.open(32).map_err(|_| "OPEN b")?;
    let listener = a.listen(local.badge, 7100, 0).map_err(|_| "LISTEN")?;
    refused("a second listener on the port", b.listen(local.badge, 7100, 0), Status::InUse)?;
    refused("a listener outside the grant's ports", b.listen(local.badge, 7101, 0), Status::Denied)?;
    refused("a backlog above the grant's", b.listen(local.badge, 7100, 9), Status::Denied)?;
    refused("a connect to the host", b.connect(local.badge, (HOST, 7100)), Status::Denied)?;
    // Allowed by the grant, but nobody listens there: the stack's own RST.
    refused("a connect that nobody listens for", b.connect(local.badge, (US, 7099)), Status::Refused)?;
    refusals += 5;
    let (cb, _) = b.connect(local.badge, (US, 7100)).map_err(|_| "CONNECT over the loopback")?;
    let accepted = a.accept(listener, 5_000).map_err(|_| "ACCEPT")?.ok_or("nobody was accepted")?;
    if accepted.peer.0 != US || accepted.local_port != 7100 {
        return Err("the accepted peer or port is wrong");
    }
    let ha = accepted.handle;
    let mut total = 0usize;
    let mut buf = [0u8; 2048];
    // 8 pieces of 2 KiB each way: both buffers (16 KiB each) hold them.
    for round in 0..8u32 {
        b.send(cb, &pattern(2048, round), 5_000).map_err(|_| "SEND b")?;
    }
    for round in 0..8u32 {
        a.read_exact(ha, &mut buf, 5_000).map_err(|_| "read a")?;
        if buf != pattern(2048, round) {
            return Err("a read the wrong bytes");
        }
        total += 2048;
    }
    for round in 0..8u32 {
        a.send(ha, &pattern(2048, 50 + round), 5_000).map_err(|_| "SEND a")?;
    }
    for round in 0..8u32 {
        b.read_exact(cb, &mut buf, 5_000).map_err(|_| "read b")?;
        if buf != pattern(2048, 50 + round) {
            return Err("b read the wrong bytes");
        }
    }
    b.shutdown(cb).map_err(|_| "SHUTDOWN b")?;
    match a.read(ha, &mut tail, 5_000).map_err(|_| "reading the end")? {
        Some(0) => {}
        _ => return Err("a saw no end of stream"),
    }
    println!("netcheck: TCP between two sessions over 10.0.2.15: {total} bytes each way, then the end of the stream");
    a.close_socket(ha).map_err(|_| "CLOSE a's socket")?;
    b.close_socket(cb).map_err(|_| "CLOSE b's socket")?;

    // ---- connections in a loop: TIME-WAIT makes room, nothing live is hurt ----
    let mut rounds = 0;
    for _ in 0..6 {
        let (c, _) = b.connect(local.badge, (US, 7100)).map_err(|_| "CONNECT in a loop")?;
        let got = a.accept(listener, 5_000).map_err(|_| "ACCEPT in a loop")?.ok_or("no accept in the loop")?;
        b.send(c, b"x", 5_000).map_err(|_| "SEND in a loop")?;
        a.read_exact(got.handle, &mut buf[..1], 5_000).map_err(|_| "read in a loop")?;
        b.close_socket(c).map_err(|_| "CLOSE c")?;
        a.close_socket(got.handle).map_err(|_| "CLOSE got")?;
        rounds += 1;
    }
    println!("netcheck: {rounds} connections in a row from one session (TIME-WAIT made room)");

    // ---- REVOKE ends the sockets of a grant and returns its quota ----
    let mut holder = root.open(32).map_err(|_| "OPEN the holder")?;
    holder.add_grant(&local.grant).map_err(|_| "ADD_GRANT")?;
    let mut server = root.open(32).map_err(|_| "OPEN the server")?;
    server.add_grant(&local.grant).map_err(|_| "ADD_GRANT server")?;
    a.close_socket(listener).map_err(|_| "CLOSE the first listener")?;
    let l2 = server.listen(local.badge, 7100, 0).map_err(|_| "LISTEN again")?;
    let (hc, _) = holder.connect(local.badge, (US, 7100)).map_err(|_| "CONNECT for REVOKE")?;
    let sc = server.accept(l2, 5_000).map_err(|_| "ACCEPT for REVOKE")?.ok_or("no accept for REVOKE")?;
    holder.send(hc, b"before", 5_000).map_err(|_| "SEND before REVOKE")?;
    server.read_exact(sc.handle, &mut buf[..6], 5_000).map_err(|_| "read before REVOKE")?;
    a.close(&root).map_err(|_| "CLOSE a")?;
    b.close(&root).map_err(|_| "CLOSE b")?;
    root.revoke(&local).map_err(|_| "REVOKE the TCP grant")?;
    refused("a send on a revoked grant's socket", holder.send(hc, b"x", 1_000), Status::NoHandle)?;
    refused("a read on a revoked grant's socket", server.read(sc.handle, &mut buf, 1_000), Status::NoHandle)?;
    refused("a connect under the revoked grant", holder.connect(local.badge, (US, 7100)), Status::Revoked)?;
    refused("a listen under the revoked grant", server.listen(local.badge, 7100, 0), Status::Revoked)?;
    refusals += 4;
    holder.close(&root).map_err(|_| "CLOSE the holder")?;
    server.close(&root).map_err(|_| "CLOSE the server")?;
    println!("netcheck: {refusals} TCP requests outside the grants were refused");
    println!("netcheck: after REVOKE the TCP sockets are gone");
    pause(100);
    let after = root.info().map_err(|_| "INFO after TCP")?;
    let _ = info;
    if after.open != 0 || after.lent != 0 {
        println!("netcheck: WRONG, {} sockets open and {} lent after the TCP checks", after.open, after.lent);
        return Err("TCP quota not returned");
    }
    println!("netcheck: the TCP quota is back");
    Ok(())
}

// ---- the restart role (`net-restart-test`, docs/restart-n6.md) ----

/// A grant for the host (UDP, ping and TCP to its echo port), a session under
/// it and a UDP socket: what one instance of the service made for this client.
struct Round {
    child: Child,
    session: Session,
    udp: u16,
}

/// The one grant a round uses: the host, ports 40815 to 40817, from our UDP
/// port or an ephemeral one.
fn host_spec() -> Spec {
    Spec {
        roles: role::UDP | role::PING | role::CONNECT,
        remote: Prefix { addr: HOST, len: 32 },
        remote_ports: Range { lo: HOST_PORT, hi: HOST_TCP_PORT },
        local_ports: Range { lo: OUR_PORT, hi: OUR_PORT },
        sockets: 4,
        backlog: 0,
    }
}

fn open_round(root: &Grant) -> Result<Round, &'static str> {
    let child = root.derive(&host_spec()).map_err(|_| "DERIVE for the host")?;
    let mut session = child.grant.open(32).map_err(|_| "OPEN under the host grant")?;
    let udp = session.udp(child.badge, OUR_PORT, Some((HOST, HOST_PORT))).map_err(|_| "a UDP socket")?;
    Ok(Round { child, session, udp })
}

/// One datagram to the host and its answer.
fn udp_once(round: &mut Round) -> Result<(), Error> {
    let mut answer = [0u8; 128];
    for _ in 0..5 {
        round.session.send_to(round.udp, None, PAYLOAD)?;
        if let Some(d) = round.session.recv(round.udp, &mut answer, 1_000)? {
            return if d.from == (HOST, HOST_PORT) { Ok(()) } else { Err(Error::Ring) };
        }
    }
    Err(Error::TimedOut)
}

/// What a round has to show: an ICMP echo to the gateway, a UDP datagram
/// answered by the host, and a TCP echo with the host, closed in order.
fn full_exchange(round: &mut Round) -> Result<(), &'static str> {
    let badge = round.child.badge;
    match round.session.ping(badge, HOST, 1, b"nacre ping") {
        Ok(_) | Err(Error::Refused(Status::Timeout)) | Err(Error::Refused(Status::Unreachable)) => {}
        Err(_) => return Err("PING failed"),
    }
    udp_once(round).map_err(|_| "no UDP answer from the host")?;
    let s = &mut round.session;
    let (conn, _) = s.connect(badge, (HOST, HOST_TCP_PORT)).map_err(|_| "CONNECT to the host's echo server")?;
    let data = pattern(2048, 7);
    let mut back = [0u8; 2048];
    s.send(conn, &data, 10_000).map_err(|_| "SEND to the host")?;
    s.read_exact(conn, &mut back, 10_000).map_err(|_| "reading the echo")?;
    if back != data {
        return Err("the echo differs from what was sent");
    }
    s.shutdown(conn).map_err(|_| "SHUTDOWN")?;
    let mut tail = [0u8; 16];
    match s.read(conn, &mut tail, 10_000).map_err(|_| "reading the end of the stream")? {
        Some(0) => {}
        _ => return Err("no end of stream from the host"),
    }
    s.close_socket(conn).map_err(|_| "CLOSE the host socket")?;
    Ok(())
}

/// The lease the service has (it asks again after every start), waiting for it.
fn wait_lease(root: &Grant) -> Result<(), &'static str> {
    let info = root.info().map_err(|_| "INFO on the root grant")?;
    let mut session = root.open(16).map_err(|_| "OPEN under the root")?;
    let mut waited = 0;
    let lease = loop {
        match session.lease(info.badge) {
            Ok(lease) => break lease,
            Err(Error::Refused(Status::NoLease | Status::Down)) if waited < 300 => {
                pause(100);
                waited += 1;
            }
            Err(Error::Refused(Status::NoLease | Status::Down)) => return Err("no lease after 30 s"),
            Err(_) => return Err("LEASE failed"),
        }
    };
    let [a, b, c, d] = show(lease.address);
    println!("netcheck: lease {a}.{b}.{c}.{d}/{} after {} ms of waiting", lease.prefix, waited * 100);
    if lease.address != US || lease.prefix != 24 || lease.router != Some(HOST) {
        return Err("the lease is not the one QEMU's user network documents");
    }
    session.close(root).map_err(|_| "CLOSE the lease session")
}

/// The instance number a grant's badge carries in its generation
/// (`docs/design-restart.md` 6.2: the generation is `instance << 40 | count`).
fn instance_of(badge: u64) -> u64 {
    (badge & ((1 << 59) - 1)) >> 40
}

/// Opens a session, shows the service works, asks for the service to be ended
/// (`kills` times) while it keeps asking, sees the grant answer `GONE`, opens
/// again through the root grant, gets the lease again and shows it works.
fn run_restart(kills: u32, seed: u64, target: Target) -> Result<(), &'static str> {
    let root = Grant::new(GRANT);
    let name = match target {
        Target::Net => "net",
        Target::Vnet => "vnet",
    };
    println!("netcheck: restart test: {kills} ends of {name}, seed {seed}");
    wait_lease(&root)?;
    let mut round = open_round(&root)?;
    full_exchange(&mut round)?;
    println!("netcheck: before the first end: ping, UDP and TCP echo work");
    let mut instance = instance_of(round.child.badge);
    let mut landed = 0u32;
    for k in 1..=kills {
        signal(KILL).map_err(|_| "could not ask for the end")?;
        // Keep asking until the grant is gone: where the end lands among the
        // requests differs from seed to seed.
        let began = clock();
        let (mut done, mut failed) = (0u32, None);
        loop {
            match udp_once(&mut round) {
                Ok(()) => done += 1,
                Err(e) if failed.is_none() => failed = Some(e),
                Err(_) => {}
            }
            match round.child.grant.probe(20) {
                Err(Error::Restarted) => break,
                Err(Error::TimedOut) | Ok(()) => {}
                Err(_) => return Err("the grant failed in a way that is not an end"),
            }
            if clock().saturating_sub(began) > 20_000_000_000 {
                return Err("the service was not ended");
            }
        }
        match failed {
            Some(_) => {
                landed += 1;
                println!("netcheck: restart {k}: the session was lost after {done} exchanges, one of them unanswered");
            }
            None => println!("netcheck: restart {k}: the session was lost after {done} exchanges, none unanswered"),
        }
        println!("netcheck: restart {k}: the grant answers GONE");
        // A call through what the dead instance made never works, whatever the next one is.
        dead("a derive through the old grant", round.child.grant.derive(&host_spec()))?;
        drop(round);
        // The root grant survives: the call waits for the next instance.
        match root.probe(60_000) {
            Ok(()) => {}
            // The supervisor closed the endpoint: it gave the service up.
            Err(Error::Restarted | Error::Call(user::Error::Gone)) => {
                println!("netcheck: restart {k}: the root grant answers GONE too: the service was given up");
                return Err("the service was given up on");
            }
            Err(e) => {
                println!("netcheck: WRONG, the root grant answered {e:?} after the end");
                return Err("the root grant did not answer after the end");
            }
        }
        wait_lease(&root)?;
        round = open_round(&root)?;
        let now = instance_of(round.child.badge);
        if now <= instance {
            println!("netcheck: WRONG, the new grant's generation carries instance {now}, the old one's was {instance}");
            return Err("a grant generation did not move to the new instance");
        }
        println!("netcheck: restart {k}: instance {now} (was {instance}); the lease is back");
        instance = now;
        full_exchange(&mut round)?;
        println!("netcheck: restart {k}: ping, UDP and TCP echo work again");
    }
    // The old session's memory, the new one's pool and the quota are all in order.
    let held = root.info().map_err(|_| "INFO for the lent quota")?;
    println!("netcheck: restart churn done: {kills} restarts, {landed} among a request, {} lent", held.lent);
    round.session.close(&round.child.grant).map_err(|_| "CLOSE the last session")?;
    root.revoke(&round.child).map_err(|_| "REVOKE the last grant")?;
    Ok(())
}

// ---- the rewire role (`net-rewire`, docs/restart-w1.md) ----

/// What `net` has to keep across an end of `vnet`: the session, the grants,
/// one TCP connection to the host's echo server (never closed until the
/// end), and the lease. After each end the connection must still echo, byte
/// for byte; the session must never be `Restarted`; the instance in the
/// grants must not move; the lease must be the same address.
fn run_rewire(kills: u32, seed: u64) -> Result<(), &'static str> {
    let root = Grant::new(GRANT);
    println!("netcheck: rewire test: {kills} ends of vnet, seed {seed}");
    wait_lease(&root)?;
    let mut round = open_round(&root)?;
    full_exchange(&mut round)?;
    println!("netcheck: before the first end: ping, UDP and TCP echo work");
    let instance = instance_of(round.child.badge);
    let badge = round.child.badge;
    // `REATTACH` is root's alone: through a grant, the root grant included, it is refused,
    // and nothing happens to the driver's ring.
    match user::call(GRANT, &user::Message::new(REATTACH, [0; 4]), 0, clock().saturating_add(5_000_000_000)) {
        Ok(a) if a.label == Status::Denied.code() => println!("netcheck: REATTACH through the root grant is refused"),
        _ => return Err("REATTACH through a grant was not refused"),
    }
    // Nor does a grant derived below it (a client's own capability) get it, or
    // the question root asks after a start.
    let derived = root.derive(&host_spec()).map_err(|_| "DERIVE for the REATTACH check")?;
    for label in [REATTACH, user::link::net::ATTACHED] {
        match user::call(derived.grant.endpoint(), &user::Message::new(label, [0; 4]), 0, clock().saturating_add(5_000_000_000)) {
            Ok(a) if a.label == Status::Denied.code() => {}
            _ => return Err("a derived grant was not refused REATTACH or ATTACHED"),
        }
    }
    root.revoke(&derived).map_err(|_| "REVOKE the derived grant")?;
    println!("netcheck: REATTACH and ATTACHED through a derived grant are refused");
    let (conn, _) = round.session.connect(badge, (HOST, HOST_TCP_PORT)).map_err(|_| "CONNECT of the kept connection")?;
    let mut sent = 0u32;
    let mut echo = |round: &mut Round, n: u32| -> Result<(), &'static str> {
        let data = pattern(2048, n);
        let mut back = [0u8; 2048];
        round.session.send(conn, &data, 20_000).map_err(|_| "SEND on the kept connection")?;
        round.session.read_exact(conn, &mut back, 20_000).map_err(|_| "reading the kept connection's echo")?;
        if back != data {
            return Err("the kept connection's echo differs from what was sent");
        }
        Ok(())
    };
    echo(&mut round, sent)?;
    sent += 1;
    let mut longest = 0u64;
    for k in 1..=kills {
        signal(KILL).map_err(|_| "could not ask for the end")?;
        // Echo on the one connection through the end and the restart.
        let began = clock();
        let (mut done, mut slowest) = (0u32, 0u64);
        while clock().saturating_sub(began) < 4_000_000_000 {
            let at = clock();
            echo(&mut round, sent)?;
            sent += 1;
            done += 1;
            slowest = slowest.max(clock().saturating_sub(at) / 1_000_000);
            pause(50);
        }
        longest = longest.max(slowest);
        // Nothing of the session was lost: the grant answers, the instance
        // is the one it was, and the lease is the same.
        match round.child.grant.probe(2_000) {
            Ok(()) => {}
            Err(e) => {
                println!("netcheck: WRONG, the grant answered {e:?} after the end");
                return Err("the grant did not survive the end of vnet");
            }
        }
        if instance_of(round.child.badge) != instance {
            return Err("the instance of the grant moved");
        }
        // The lease, asked at once from a new session (the stack must not be
        // asking DHCP again: there is an address, not "no lease").
        let info = root.info().map_err(|_| "INFO on the root grant after the end")?;
        let mut asker = root.open(16).map_err(|_| "OPEN under the root after the end")?;
        let lease = asker.lease(info.badge).map_err(|_| "LEASE after the end")?;
        if lease.address != US || lease.prefix != 24 || lease.router != Some(HOST) {
            return Err("the lease changed");
        }
        asker.close(&root).map_err(|_| "CLOSE the lease session")?;
        udp_once(&mut round).map_err(|_| "no UDP answer after the end")?;
        println!("netcheck: rewire {k}: the session and the TCP connection survived; {done} echoes, the slowest took {slowest} ms");
        println!("netcheck: rewire {k}: the grant answers, instance {instance}, the lease is the same, UDP works");
    }
    let s = &mut round.session;
    s.shutdown(conn).map_err(|_| "SHUTDOWN of the kept connection")?;
    let mut tail = [0u8; 16];
    match s.read(conn, &mut tail, 10_000).map_err(|_| "reading the end of the kept stream")? {
        Some(0) => {}
        _ => return Err("no end of stream on the kept connection"),
    }
    s.close_socket(conn).map_err(|_| "CLOSE the kept connection")?;
    println!("netcheck: rewire churn done: {kills} ends of vnet, {sent} echoes of 2048 bytes on one connection, longest {longest} ms");
    round.session.close(&round.child.grant).map_err(|_| "CLOSE the last session")?;
    root.revoke(&round.child).map_err(|_| "REVOKE the last grant")?;
    Ok(())
}

const _: () = assert!(user::mapping::apart(&[
    &[OVERSIZED],
    user::net::SPOTS,
]));
