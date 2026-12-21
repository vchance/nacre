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
//! A holder presents a grant as a badge: index in the high 32 bits, the
//! node's generation in the low 32 (never 0). A node that is revoked and
//! reused has a higher generation, so a stale badge is [`Error::Revoked`].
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
        let _ = ip;
        todo!()
    }

    /// Whether every address of `self` is inside `outer`.
    pub fn within(&self, outer: &Prefix) -> bool {
        let _ = outer;
        todo!()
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
        let _ = port;
        todo!()
    }

    pub fn within(&self, outer: &Range) -> bool {
        let _ = outer;
        todo!()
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
        todo!()
    }

    /// Reads four words from a caller. Anything a [`Spec`] cannot be is
    /// [`Error::Invalid`]: unknown roles, a prefix over 32, a backwards
    /// range, bits set where none are defined.
    pub fn unpack(words: [u64; 4]) -> Result<Spec, Error> {
        let _ = words;
        todo!()
    }

    /// Whether `self` asks for no more than `parent` allows, quota aside.
    pub fn narrows(&self, parent: &Spec) -> bool {
        let _ = parent;
        todo!()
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
    let _ = (spec, flow);
    todo!()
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

/// A badge for node `index` at `generation`.
pub fn badge(index: u32, generation: u32) -> u64 {
    u64::from(index) << 32 | u64::from(generation)
}

/// The node and generation a badge names.
pub fn split(badge: u64) -> (u32, u32) {
    ((badge >> 32) as u32, badge as u32)
}

#[derive(Clone, Copy, Debug)]
struct Node {
    live: bool,
    generation: u32,
    parent: u8,
    spec: Spec,
    /// Sockets open directly under this node.
    open: u32,
    /// Quota handed to children.
    lent: u32,
}

/// The grant tree.
#[derive(Clone, Debug)]
pub struct Tree {
    nodes: [Node; NODES],
}

impl Tree {
    /// A tree with one node, the root, at index 0, generation 1.
    pub fn new(root: Spec) -> Tree {
        let _ = root;
        todo!()
    }

    pub fn root_badge(&self) -> u64 {
        badge(0, 1)
    }

    /// The node a badge names, if it is live and current.
    pub fn find(&self, badge: u64) -> Result<usize, Error> {
        let _ = badge;
        todo!()
    }

    pub fn spec(&self, index: usize) -> Option<&Spec> {
        let _ = index;
        todo!()
    }

    pub fn generation(&self, index: usize) -> u32 {
        let _ = index;
        todo!()
    }

    /// Whether node `index` is live at `generation`.
    pub fn is_live(&self, index: usize, generation: u32) -> bool {
        let _ = (index, generation);
        todo!()
    }

    /// Sockets open directly under the node, and quota lent to children.
    pub fn usage(&self, index: usize) -> Option<(u32, u32)> {
        let _ = index;
        todo!()
    }

    /// Makes a child of `parent`. Its quota comes out of the parent's share
    /// that is neither open nor lent. Returns its index and badge.
    pub fn derive(&mut self, parent: usize, spec: Spec) -> Result<(usize, u64), Error> {
        let _ = (parent, spec);
        todo!()
    }

    /// Removes `child`, a direct child of `caller`, and every node under it.
    /// The quota goes back to `caller`. Returns a bit per node removed.
    pub fn revoke(&mut self, caller: usize, child: usize) -> Result<u32, Error> {
        let _ = (caller, child);
        todo!()
    }

    /// One more socket open under `index`, against its quota.
    pub fn take_socket(&mut self, index: usize) -> Result<(), Error> {
        let _ = index;
        todo!()
    }

    pub fn give_socket(&mut self, index: usize) {
        let _ = index;
        todo!()
    }
}
