//! The ARP cache and request logic (docs/design-network.md 5.3, sans-I/O).
//!
//! Time is a caller-supplied monotonic tick in milliseconds. The cache holds
//! 64 entries, each for 60 s. What it believes:
//!
//! * a **reply** is accepted only for an address we have an unresolved entry
//!   for, and only if it is addressed to our own MAC and IP;
//! * a **request** that asks about our address teaches us its sender, but
//!   only into an empty or expired slot: it never evicts a live entry, so a
//!   flood of requests from many addresses cannot push out what we use;
//! * a live entry is never overwritten with a different MAC, by anything.
//!   (A host that really changes its MAC is not reachable until its entry
//!   ages out, at most 60 s. That is the price of spoof resistance.)
//! * gratuitous ARP (sender and target address equal) changes nothing;
//! * a sender that is not a unicast address, or whose MAC is not a unicast
//!   MAC, is ignored. A packet claiming our own IP from another MAC is
//!   reported as a conflict and otherwise ignored.
//!
//! An unresolved address is asked for up to 3 times, 1 s apart, and at most
//! 16 requests a second leave in all; then it is held as unreachable for 5 s
//! so a caller that keeps trying costs no traffic. Replies to requests are
//! limited to 16 a second. One caller token (for the frame waiting for the
//! address) is held per unresolved address.

use crate::arp::{Operation, Packet};
use crate::{Ipv4Addr, Mac};

pub const CAPACITY: usize = 64;
pub const LIFE_MS: u64 = 60_000;
pub const REQUEST_INTERVAL_MS: u64 = 1_000;
pub const MAX_REQUESTS: u8 = 3;
pub const UNREACHABLE_MS: u64 = 5_000;
/// Requests sent, and replies sent, per second.
pub const RATE_PER_SEC: u32 = 16;

/// Who we are on this link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Local {
    pub mac: Mac,
    pub ip: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Empty,
    Resolved { ip: Ipv4Addr, mac: Mac, expires: u64 },
    Pending { ip: Ipv4Addr, sent: u8, next: u64, held: Option<u32> },
    Failed { ip: Ipv4Addr, until: u64 },
}

impl Slot {
    fn ip(&self) -> Option<Ipv4Addr> {
        match *self {
            Slot::Empty => None,
            Slot::Resolved { ip, .. } | Slot::Pending { ip, .. } | Slot::Failed { ip, .. } => Some(ip),
        }
    }
    /// Free for reuse without hurting anyone.
    fn is_dead(&self, now: u64) -> bool {
        match *self {
            Slot::Empty => true,
            Slot::Resolved { expires, .. } => now >= expires,
            Slot::Failed { until, .. } => now >= until,
            Slot::Pending { .. } => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Hit(Mac),
    /// A request will be sent (see [`ArpCache::poll`]). `dropped` is the
    /// token of the frame that was waiting and is replaced by the new one.
    Pending { dropped: Option<u32> },
    /// The address did not answer; asked again no sooner than 5 s after.
    Unreachable,
    /// Every slot holds an unresolved or live address we may not evict.
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send this request (broadcast).
    Request(Packet),
    /// Three requests got no answer. `held` is the waiting frame's token,
    /// to be dropped.
    Failed { ip: Ipv4Addr, held: Option<u32> },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reaction {
    /// Send this (unicast to its `target_mac`).
    pub reply: Option<Packet>,
    /// An unresolved address is now known: send the frame `held` names.
    pub resolved: Option<(Ipv4Addr, Mac, Option<u32>)>,
    /// Someone else claims our address.
    pub conflict: bool,
    /// The packet changed nothing and caused nothing.
    pub ignored: bool,
}

#[derive(Clone, Copy, Debug)]
struct Window {
    start: u64,
    count: u32,
}

impl Window {
    fn allow(&mut self, now: u64) -> bool {
        if now < self.start || now - self.start >= 1_000 {
            self.start = now;
            self.count = 0;
        }
        if self.count >= RATE_PER_SEC {
            return false;
        }
        self.count += 1;
        true
    }
}

#[derive(Clone, Debug)]
pub struct ArpCache {
    slots: [Slot; CAPACITY],
    requests: Window,
    replies: Window,
}

impl Default for ArpCache {
    fn default() -> Self {
        Self::new()
    }
}

fn unicast_ip(ip: Ipv4Addr) -> bool {
    let [a, ..] = ip.0;
    ip != Ipv4Addr::UNSPECIFIED && ip != Ipv4Addr::BROADCAST && a != 127 && a < 224
}

fn unicast_mac(mac: Mac) -> bool {
    mac != Mac::ZERO && mac.0.first().is_some_and(|b| b & 1 == 0)
}

impl ArpCache {
    pub fn new() -> Self {
        ArpCache { slots: [Slot::Empty; CAPACITY], requests: Window { start: 0, count: 0 }, replies: Window { start: 0, count: 0 } }
    }

    fn find(&self, ip: Ipv4Addr) -> Option<usize> {
        self.slots.iter().position(|s| s.ip() == Some(ip))
    }

    /// A slot for a new address: an empty or dead one; with `evict`, else the
    /// live resolved entry closest to expiry. Never an unresolved one.
    fn allocate(&mut self, now: u64, evict: bool) -> Option<usize> {
        if let Some(i) = self.slots.iter().position(|s| s.is_dead(now)) {
            return Some(i);
        }
        if let Some(i) = self.slots.iter().position(|s| matches!(s, Slot::Failed { .. })) {
            return Some(i);
        }
        if !evict {
            return None;
        }
        let mut best: Option<(usize, u64)> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if let Slot::Resolved { expires, .. } = *s
                && best.is_none_or(|(_, e)| expires < e)
            {
                best = Some((i, expires));
            }
        }
        best.map(|(i, _)| i)
    }

    fn put(&mut self, i: usize, slot: Slot) {
        if let Some(s) = self.slots.get_mut(i) {
            *s = slot;
        }
    }

    /// The address of the next hop, wanted now. `hold` is the caller's token
    /// for the frame that waits (one is kept per address; a newer one
    /// replaces it).
    pub fn lookup(&mut self, now: u64, ip: Ipv4Addr, hold: Option<u32>) -> Lookup {
        if let Some(i) = self.find(ip) {
            match self.slots.get(i).copied() {
                Some(Slot::Resolved { mac, expires, .. }) if now < expires => return Lookup::Hit(mac),
                Some(Slot::Pending { sent, next, held, .. }) => {
                    self.put(i, Slot::Pending { ip, sent, next, held: hold.or(held) });
                    return Lookup::Pending { dropped: if hold.is_some() { held } else { None } };
                }
                Some(Slot::Failed { until, .. }) if now < until => return Lookup::Unreachable,
                _ => {}
            }
            self.put(i, Slot::Pending { ip, sent: 0, next: now, held: hold });
            return Lookup::Pending { dropped: None };
        }
        match self.allocate(now, true) {
            Some(i) => {
                self.put(i, Slot::Pending { ip, sent: 0, next: now, held: hold });
                Lookup::Pending { dropped: None }
            }
            None => Lookup::Full,
        }
    }

    /// Time of the next thing `poll` may do, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        self.slots.iter().filter_map(|s| if let Slot::Pending { next, .. } = *s { Some(next) } else { None }).min()
    }

    /// Call until it returns `None`: requests that are due, and failures.
    pub fn poll(&mut self, now: u64, local: Local) -> Option<Output> {
        for i in 0..self.slots.len() {
            let Some(Slot::Pending { ip, sent, next, held }) = self.slots.get(i).copied() else { continue };
            if now < next {
                continue;
            }
            if sent >= MAX_REQUESTS {
                self.put(i, Slot::Failed { ip, until: now.saturating_add(UNREACHABLE_MS) });
                return Some(Output::Failed { ip, held });
            }
            if !self.requests.allow(now) {
                continue;
            }
            self.put(i, Slot::Pending { ip, sent: sent + 1, next: now.saturating_add(REQUEST_INTERVAL_MS), held });
            return Some(Output::Request(Packet {
                operation: Operation::Request,
                sender_mac: local.mac,
                sender_ip: local.ip,
                target_mac: Mac::ZERO,
                target_ip: ip,
            }));
        }
        None
    }

    /// A received ARP packet.
    pub fn receive(&mut self, now: u64, local: Local, pkt: &Packet) -> Reaction {
        let mut out = Reaction { ignored: true, ..Reaction::default() };
        if pkt.sender_mac == local.mac {
            return out; // our own, looped back
        }
        if local.ip != Ipv4Addr::UNSPECIFIED && pkt.sender_ip == local.ip {
            out.conflict = true;
            return out;
        }
        if !unicast_ip(pkt.sender_ip) || !unicast_mac(pkt.sender_mac) {
            return out; // includes probes (sender 0.0.0.0)
        }
        if pkt.sender_ip == pkt.target_ip {
            return out; // gratuitous: changes nothing
        }
        let asks_us = local.ip != Ipv4Addr::UNSPECIFIED && pkt.target_ip == local.ip;
        match pkt.operation {
            Operation::Request if asks_us => {
                out.ignored = !self.learn(now, pkt.sender_ip, pkt.sender_mac, &mut out, false);
                if self.replies.allow(now) {
                    out.reply = Some(Packet {
                        operation: Operation::Reply,
                        sender_mac: local.mac,
                        sender_ip: local.ip,
                        target_mac: pkt.sender_mac,
                        target_ip: pkt.sender_ip,
                    });
                    out.ignored = false;
                }
            }
            Operation::Reply if asks_us && pkt.target_mac == local.mac => {
                out.ignored = !self.learn(now, pkt.sender_ip, pkt.sender_mac, &mut out, true);
            }
            _ => {}
        }
        out
    }

    /// Records `ip -> mac` if policy allows. A reply (`solicited`) may only
    /// complete a pending entry; a request may also fill a dead slot.
    fn learn(&mut self, now: u64, ip: Ipv4Addr, mac: Mac, out: &mut Reaction, solicited: bool) -> bool {
        let expires = now.saturating_add(LIFE_MS);
        if let Some(i) = self.find(ip) {
            match self.slots.get(i).copied() {
                Some(Slot::Pending { held, .. }) => {
                    self.put(i, Slot::Resolved { ip, mac, expires });
                    out.resolved = Some((ip, mac, held));
                    return true;
                }
                Some(Slot::Resolved { mac: old, expires: e, .. }) if now < e => {
                    if old == mac && !solicited {
                        self.put(i, Slot::Resolved { ip, mac, expires });
                        return true;
                    }
                    return false;
                }
                _ if !solicited => {
                    self.put(i, Slot::Resolved { ip, mac, expires });
                    return true;
                }
                _ => return false,
            }
        }
        if solicited {
            return false;
        }
        match self.allocate(now, false) {
            Some(i) => {
                self.put(i, Slot::Resolved { ip, mac, expires });
                true
            }
            None => false,
        }
    }

    /// The entry for `ip` if resolved and live, without side effects.
    pub fn peek(&self, now: u64, ip: Ipv4Addr) -> Option<Mac> {
        match self.slots.get(self.find(ip)?) {
            Some(&Slot::Resolved { mac, expires, .. }) if now < expires => Some(mac),
            _ => None,
        }
    }

    pub fn live_entries(&self, now: u64) -> usize {
        self.slots.iter().filter(|s| !s.is_dead(now)).count()
    }
}
