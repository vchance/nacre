//! The test client of the `net` service (`docs/design-network.md` 8.3, stage
//! N3). It holds the root grant and nothing else, and checks, through the
//! service, what the grants promise: a derived grant is narrower and can
//! never be widened, a socket under it talks to one host and port, anything
//! else is refused, revoking the grant closes its sockets, and two sessions
//! can talk over the stack's own address. What leaves the machine is checked
//! from outside, in the packet capture (`scripts/test-matrix.py`).
#![no_std]
#![no_main]

use nacre_net::grant::{role, Prefix, Range, Spec};
use nacre_net::proto::Status;
use nacre_net::Ipv4Addr;
use user::link::net::GRANT;
use user::net::{Error, Grant};
use user::{clock, println, slots, wait_until, create_notification, BUDGET};

user::program!(main);

const US: Ipv4Addr = Ipv4Addr([10, 0, 2, 15]);
const HOST: Ipv4Addr = Ipv4Addr([10, 0, 2, 2]);
const OTHER: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
/// The host's UDP responder (`scripts/test-matrix.py`, `NET_PORT`).
const HOST_PORT: u16 = 40815;
const OUR_PORT: u16 = 40816;
const PAYLOAD: &[u8] = b"nacre net N3";

fn main(_: usize) {
    slots::reserve(GRANT);
    match run() {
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

    // A grant with no sockets can open one session and no more (it must not
    // take the session table), and is a node that costs quota.
    let none = root
        .derive(&Spec { roles: role::PING, sockets: 0, backlog: 0, ..narrow })
        .map_err(|_| "DERIVE of a grant with no sockets")?;
    let only = none.grant.open(16).map_err(|_| "the one session of a grant with no sockets")?;
    refused("a second session under a grant with no sockets", none.grant.open(16), Status::Quota)?;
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
