//! Grants: what a program may do with the network (docs/design-network.md
//! section 6.1), as a tree the stack keeps.
//!
//! A grant is a node. Its [`Spec`] says which roles a socket under it may
//! play, which remote addresses and ports it may talk to, which local ports
//! it may bind and how many sockets it may have open (TIME-WAIT included,
//! later). A child is made by [`Tree::derive`] and can only narrow: roles a
//! subset, remote prefix inside, ranges inside, a socket quota taken from the
//! parent's unallocated share. [`Tree::revoke`] removes a child and
//! everything under it and gives its quota back.
//!
//! A holder presents a grant as a badge: the node's index in the top
//! [`INDEX_BITS`] bits (32 nodes), its generation in the low [`GEN_BITS`]
//! (never 0). A node that is revoked and reused has a higher generation, so
//! a stale badge is [`Error::Revoked`]. The generation cannot wrap: a node
//! whose generation would pass [`Tree::limit`] (the instance's share of
//! [`MAX_GENERATION`]) is retired and never made again (a stale badge can then never name a new grant), and the service
//! also revokes, in the kernel, the endpoints it handed out for a grant.
//!
//! Every node costs its parent at least one unit of quota (a grant with no
//! sockets still takes a grant node), and a grant may have as many sessions
//! open as it has sockets, and one at least (so a grant for pings only can
//! be used at all). A client with a grant therefore cannot take the tree or
//! the session table for others, only what its own quota covers.
//!
//! [`permits`] is the one function that decides whether a flow is allowed.
//! The stack calls it when a socket is made and again whenever it sends.

use crate::Ipv4Addr;

/// Roles a grant may allow (6.1).
pub mod role {
    pub const CONNECT: u8 = 1;
    pub const LISTEN: u8 = 2;
    pub const UDP: u8 = 4;
    pub const PING: u8 = 8;
    pub const RESOLVE: u8 = 16;
    pub const ALL: u8 = 31;
}

/// Grants in the tree, the root included.
pub const NODES: usize = 32;
/// The badge of the one capability that may stop the service (S8). It names
/// no grant: node 0 (the root) never has generation 2, and [`Tree::find`]
/// refuses it outright.
pub const STOP_BADGE: u64 = 2;
/// The badge of the one capability that may tell the service its driver was
/// replaced (`REATTACH`, `docs/restart-w1.md`). As [`STOP_BADGE`]: node 0
/// never has generation 3 (the root keeps generation 1 for good, and any
/// other node's badge has a nonzero index), so no grant is this badge, and
/// every grant call through it answers `Revoked`.
pub const REATTACH_BADGE: u64 = 3;
/// Bits of a badge that say which node: `NODES` is `1 << INDEX_BITS`.
pub const INDEX_BITS: u32 = 5;
/// Bits of a badge that say which generation of the node.
pub const GEN_BITS: u32 = 64 - INDEX_BITS;
/// The last generation a node has; a node revoked at it is retired.
pub const MAX_GENERATION: u64 = (1 << GEN_BITS) - 1;
const _: () = assert!(NODES == 1 << INDEX_BITS);
/// Bits of a generation that count within one instance of the service
/// (`docs/design-restart.md` 6.2): instance *n* makes generations from
/// `n << INSTANCE_SHIFT` up to the next instance's.
pub const INSTANCE_SHIFT: u32 = 40;
/// The largest instance number: its generations still fit [`GEN_BITS`].
pub const MAX_INSTANCE: u32 = (1 << (GEN_BITS - INSTANCE_SHIFT)) - 1;
/// Where the instance number starts in the service's start argument.
pub const ARGUMENT_INSTANCE_SHIFT: u32 = 40;
/// The start argument of the service: `ip` (0.0.0.0 asks for DHCP), the
/// gateway's last octet, and the instance, from the low bit up (32, 8, 24).
pub const fn pack_argument(ip: [u8; 4], gateway_host: u8, instance: u32) -> u64 {
    u32::from_be_bytes(ip) as u64 | (gateway_host as u64) << 32 | (instance as u64) << ARGUMENT_INSTANCE_SHIFT
}
/// The address, the gateway (on the address's /24) and the instance of an argument.
pub const fn unpack_argument(argument: u64) -> ([u8; 4], [u8; 4], u32) {
    let ip = (argument as u32).to_be_bytes();
    (ip, [ip[0], ip[1], ip[2], (argument >> 32) as u8], (argument >> ARGUMENT_INSTANCE_SHIFT) as u32)
}
/// Most sockets (and so quota) the root grant starts with.
pub const MAX_BACKLOG: u16 = 128;

/// An IPv4 prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prefix {
    pub addr: Ipv4Addr,
    pub len: u8,
}

impl Prefix {
    /// Anywhere: `0.0.0.0/0`.
    pub const ANY: Prefix = Prefix { addr: Ipv4Addr([0; 4]), len: 0 };

    fn mask(len: u8) -> u32 {
        if len == 0 { 0 } else { u32::MAX << (32 - u32::from(len.min(32))) }
    }

    /// Whether `ip` is inside. A prefix longer than 32 contains nothing.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        if self.len > 32 {
            return false;
        }
        let mask = Self::mask(self.len);
        u32::from_be_bytes(self.addr.0) & mask == u32::from_be_bytes(ip.0) & mask
    }

    /// Whether every address of `self` is inside `outer`.
    pub fn within(&self, outer: &Prefix) -> bool {
        self.len <= 32 && self.len >= outer.len && outer.contains(self.addr)
    }
}

/// An inclusive range of ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub lo: u16,
    pub hi: u16,
}

impl Range {
    pub const ALL: Range = Range { lo: 0, hi: u16::MAX };

    pub fn contains(&self, port: u16) -> bool {
        self.lo <= port && port <= self.hi
    }

    /// An empty range (`lo > hi`) is inside anything.
    pub fn within(&self, outer: &Range) -> bool {
        self.lo > self.hi || (outer.lo <= self.lo && self.hi <= outer.hi)
    }
}

/// What a grant states (6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub roles: u8,
    pub remote: Prefix,
    pub remote_ports: Range,
    pub local_ports: Range,
    pub sockets: u32,
    pub backlog: u16,
}

impl Spec {
    /// Everything, with `sockets` of quota.
    pub const fn everything(sockets: u32) -> Spec {
        Spec {
            roles: role::ALL,
            remote: Prefix::ANY,
            remote_ports: Range::ALL,
            local_ports: Range { lo: 1, hi: u16::MAX },
            sockets,
            backlog: MAX_BACKLOG,
        }
    }

    /// The four words a `DERIVE` call carries. `unpack(pack(x)) == Ok(x)`.
    pub fn pack(&self) -> [u64; 4] {
        [
            u64::from(self.roles) | u64::from(self.remote.len) << 8 | u64::from(self.backlog) << 16 | u64::from(self.sockets) << 32,
            u64::from(u32::from_be_bytes(self.remote.addr.0)),
            u64::from(self.remote_ports.lo)
                | u64::from(self.remote_ports.hi) << 16
                | u64::from(self.local_ports.lo) << 32
                | u64::from(self.local_ports.hi) << 48,
            0,
        ]
    }

    /// Reads four words from a caller. Anything a [`Spec`] cannot be is
    /// [`Error::Invalid`]: unknown roles, a prefix over 32, a backwards
    /// range, bits set where none are defined.
    pub fn unpack(words: [u64; 4]) -> Result<Spec, Error> {
        let [w0, w1, w2, w3] = words;
        let roles = (w0 & 0xff) as u8;
        let len = (w0 >> 8 & 0xff) as u8;
        let backlog = (w0 >> 16 & 0xffff) as u16;
        let remote_ports = Range { lo: w2 as u16, hi: (w2 >> 16) as u16 };
        let local_ports = Range { lo: (w2 >> 32) as u16, hi: (w2 >> 48) as u16 };
        if roles & !role::ALL != 0
            || len > 32
            || backlog > MAX_BACKLOG
            || w1 >> 32 != 0
            || w3 != 0
            || remote_ports.lo > remote_ports.hi
            || local_ports.lo > local_ports.hi
        {
            return Err(Error::Invalid);
        }
        Ok(Spec {
            roles,
            remote: Prefix { addr: Ipv4Addr((w1 as u32).to_be_bytes()), len },
            remote_ports,
            local_ports,
            sockets: (w0 >> 32) as u32,
            backlog,
        })
    }

    /// Whether `self` asks for no more than `parent` allows, quota aside.
    pub fn narrows(&self, parent: &Spec) -> bool {
        self.roles & !parent.roles == 0
            && self.remote.within(&parent.remote)
            && self.remote_ports.within(&parent.remote_ports)
            && self.local_ports.within(&parent.local_ports)
            && self.backlog <= parent.backlog
    }
}

/// Where a socket's local port comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    /// The stack picks one (always allowed: 5.4, RFC 6056).
    Ephemeral,
    /// The caller names it: it must be in the grant's `local_ports`.
    Port(u16),
}

/// What a socket is about to do, for [`permits`]. A field that is `None` is
/// not decided yet (an unconnected UDP socket has no remote).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flow {
    pub role: u8,
    pub remote: Option<Ipv4Addr>,
    pub remote_port: Option<u16>,
    pub local: Option<Local>,
}

/// Whether `spec` allows `flow`. One role at a time: a flow naming two, or
/// none, is refused.
pub fn permits(spec: &Spec, flow: &Flow) -> bool {
    // Exactly one defined role, and the grant has it.
    if flow.role.count_ones() != 1 || flow.role & !role::ALL != 0 || spec.roles & flow.role == 0 {
        return false;
    }
    flow.remote.is_none_or(|ip| spec.remote.contains(ip))
        && flow.remote_port.is_none_or(|port| spec.remote_ports.contains(port))
        && match flow.local {
            None | Some(Local::Ephemeral) => true,
            Some(Local::Port(port)) => spec.local_ports.contains(port),
        }
}

/// Why a grant operation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The badge names no node.
    Unknown,
    /// The node was revoked: the badge's generation is old.
    Revoked,
    /// The child asks for more than its parent has.
    Widens,
    /// Not enough unallocated quota.
    Quota,
    /// No free node.
    Full,
    /// Bits or values a grant cannot hold.
    Invalid,
    /// Not the caller's child.
    NotChild,
}

/// A badge for node `index` at `generation`. An index no node has, or a
/// generation of 0 or past [`MAX_GENERATION`], makes 0, which names nothing.
pub fn badge(index: u32, generation: u64) -> u64 {
    if index as usize >= NODES || generation == 0 || generation > MAX_GENERATION {
        return 0;
    }
    u64::from(index) << GEN_BITS | generation
}

/// The node and generation a badge names.
pub fn split(badge: u64) -> (u32, u64) {
    ((badge >> GEN_BITS) as u32, badge & MAX_GENERATION)
}

#[derive(Clone, Copy, Debug)]
struct Node {
    live: bool,
    /// Never made again: its generation was used up.
    retired: bool,
    generation: u64,
    parent: u8,
    spec: Spec,
    /// What it costs its parent's quota: its sockets, and at least 1.
    charge: u32,
    /// Sessions open under it.
    sessions: u32,
    /// Sockets open directly under this node.
    open: u32,
    /// Quota handed to children.
    lent: u32,
}

/// The grant tree.
#[derive(Clone, Debug)]
pub struct Tree {
    nodes: [Node; NODES],
    /// The first generation of a node made in this instance.
    base: u64,
}

impl Tree {
    /// A tree with one node, the root, at index 0, generation 1.
    pub fn new(root: Spec) -> Tree {
        Tree::with_instance(root, 0).unwrap_or_else(|| unreachable!("instance 0 is in range"))
    }

    /// As [`Tree::new`], for instance `instance` of the service: every node
    /// made after the root has a generation of this instance's range, which
    /// no other instance's range overlaps, so a badge of an earlier
    /// instance is `Revoked` (or unknown), never a match. The root stays at
    /// generation 1: the supervisor's root grant outlives an instance. `None`
    /// past [`MAX_INSTANCE`].
    pub fn with_instance(root: Spec, instance: u32) -> Option<Tree> {
        if instance > MAX_INSTANCE {
            return None;
        }
        let empty = Node { live: false, retired: false, generation: 0, parent: 0, spec: root, charge: 0, sessions: 0, open: 0, lent: 0 };
        let mut nodes = [empty; NODES];
        nodes[0] = Node { live: true, generation: 1, ..empty };
        Some(Tree { nodes, base: u64::from(instance) << INSTANCE_SHIFT })
    }

    /// The last generation a node of this instance has; a node revoked at it
    /// is retired. The next instance's range starts above it.
    pub fn limit(&self) -> u64 {
        self.base + ((1 << INSTANCE_SHIFT) - 1)
    }

    pub fn root_badge(&self) -> u64 {
        badge(0, 1)
    }

    /// The node a badge names, if it is live and current.
    pub fn find(&self, badge: u64) -> Result<usize, Error> {
        if badge == 0 || badge == STOP_BADGE {
            return Err(Error::Unknown);
        }
        let (index, generation) = split(badge);
        let index = usize::try_from(index).map_err(|_| Error::Unknown)?;
        let node = self.nodes.get(index).ok_or(Error::Unknown)?;
        if node.generation == 0 {
            return Err(Error::Unknown);
        }
        if node.live && node.generation == generation { Ok(index) } else { Err(Error::Revoked) }
    }

    pub fn spec(&self, index: usize) -> Option<&Spec> {
        self.nodes.get(index).filter(|n| n.live).map(|n| &n.spec)
    }

    pub fn generation(&self, index: usize) -> u64 {
        self.nodes.get(index).map_or(0, |n| n.generation)
    }

    /// Whether node `index` is live at `generation`.
    pub fn is_live(&self, index: usize, generation: u64) -> bool {
        self.nodes.get(index).is_some_and(|n| n.live && n.generation == generation)
    }

    /// Sets a node's generation, to test what happens at the end of the
    /// counter. Nothing in the service calls it.
    #[doc(hidden)]
    pub fn age(&mut self, index: usize, generation: u64) {
        let limit = self.limit();
        if let Some(n) = self.nodes.get_mut(index) {
            n.generation = generation.clamp(1, limit);
        }
    }

    /// Whether the node is retired: its generations are used up.
    pub fn retired(&self, index: usize) -> bool {
        self.nodes.get(index).is_some_and(|n| n.retired)
    }

    /// Sockets open directly under the node, and quota lent to children.
    pub fn usage(&self, index: usize) -> Option<(u32, u32)> {
        self.nodes.get(index).filter(|n| n.live).map(|n| (n.open, n.lent))
    }

    /// Makes a child of `parent`. Its quota comes out of the parent's share
    /// that is neither open nor lent. Returns its index and badge.
    pub fn derive(&mut self, parent: usize, spec: Spec) -> Result<(usize, u64), Error> {
        let p = self.nodes.get(parent).filter(|n| n.live).ok_or(Error::Unknown)?;
        if !spec.narrows(&p.spec) {
            return Err(Error::Widens);
        }
        let free = p.spec.sockets.saturating_sub(p.open).saturating_sub(p.lent);
        let index = self.nodes.iter().position(|n| !n.live && !n.retired).ok_or(Error::Full)?;
        // A grant with no sockets is still a node: it costs one.
        let charge = spec.sockets.max(1);
        if charge > free {
            return Err(Error::Quota);
        }
        if let Some(p) = self.nodes.get_mut(parent) {
            p.lent += charge;
        }
        let base = self.base;
        let node = self.nodes.get_mut(index).ok_or(Error::Full)?;
        let generation = node.generation.max(base | 1);
        *node = Node { live: true, retired: false, generation, parent: parent as u8, spec, charge, sessions: 0, open: 0, lent: 0 };
        Ok((index, badge(index as u32, generation)))
    }

    /// Removes `child`, a direct child of `caller`, and every node under it.
    /// The quota goes back to `caller`. Returns a bit per node removed.
    pub fn revoke(&mut self, caller: usize, child: usize) -> Result<u32, Error> {
        let c = self.nodes.get(child).filter(|n| n.live).ok_or(Error::Unknown)?;
        if child == 0 || usize::from(c.parent) != caller || !self.nodes.get(caller).is_some_and(|n| n.live) {
            return Err(Error::NotChild);
        }
        let quota = c.charge;
        let mut mask = 1u32 << child;
        // Parents have lower indices only by accident of reuse, so repeat
        // until no node's parent is newly in the set.
        loop {
            let before = mask;
            for (i, n) in self.nodes.iter().enumerate() {
                if n.live && i != 0 && mask & (1 << n.parent) != 0 {
                    mask |= 1 << i;
                }
            }
            if mask == before {
                break;
            }
        }
        let limit = self.limit();
        for (i, n) in self.nodes.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                n.live = false;
                if n.generation >= limit {
                    n.retired = true;
                } else {
                    n.generation += 1;
                }
                n.open = 0;
                n.lent = 0;
                n.sessions = 0;
            }
        }
        if let Some(p) = self.nodes.get_mut(caller) {
            p.lent = p.lent.saturating_sub(quota);
        }
        Ok(mask)
    }

    /// One more socket open under `index`, against its quota.
    pub fn take_socket(&mut self, index: usize) -> Result<(), Error> {
        let n = self.nodes.get_mut(index).filter(|n| n.live).ok_or(Error::Unknown)?;
        if n.open.saturating_add(n.lent) >= n.spec.sockets {
            return Err(Error::Quota);
        }
        n.open += 1;
        Ok(())
    }

    /// One more session opened under `index`: at most as many as it has
    /// sockets, and one at least.
    pub fn take_session(&mut self, index: usize) -> Result<(), Error> {
        let n = self.nodes.get_mut(index).filter(|n| n.live).ok_or(Error::Unknown)?;
        if n.sessions >= n.spec.sockets.max(1) {
            return Err(Error::Quota);
        }
        n.sessions += 1;
        Ok(())
    }

    pub fn give_session(&mut self, index: usize) {
        if let Some(n) = self.nodes.get_mut(index).filter(|n| n.live) {
            n.sessions = n.sessions.saturating_sub(1);
        }
    }

    pub fn give_socket(&mut self, index: usize) {
        if let Some(n) = self.nodes.get_mut(index).filter(|n| n.live) {
            n.open = n.open.saturating_sub(1);
        }
    }
}
