//! The derivation tree of capabilities, linked (`docs/revocation.md`).
//!
//! A capability is at a *location*: a slot of a domain's table, or one of the
//! places the kernel holds one for a program. The tree does not link locations:
//! it links *nodes* from a fixed pool, one for each location, and each node
//! records where its capability is now. So moving a capability changes where
//! one node points and nothing that points at the node, and finding a parent or
//! child follows a link instead of searching for an id.
//!
//! Nothing here knows what a capability is, and nothing is allocated: there are
//! `N` nodes for `N` locations, so there is always one for a location that has
//! none. Every operation is constant time but `remove`, which takes time in the
//! number of the removed node's children, `shed_children`, in the number it
//! moves, `leaf_below`, in the depth, and
//! `insert_root`'s and `insert`'s search for a free node, in the words of the
//! pool.
//!
//! # Who may call what
//!
//! Everything that changes links takes `&mut self`: the caller has the whole
//! tree, which in the kernel is the world lock held exclusively. The one
//! exception is `insert_root`, a node on its own at a location the caller owns
//! (its table's lock), which shared sections do at once: it links to nothing,
//! and claims its node in an atomic bitmap, so two of them write no node in
//! common (`docs/locking.md` 6.2). The same section then starts the list of
//! holders of the object it has just made (`join`). The fields are atomics, relaxed, for that:
//! what orders them is the lock that lets the caller at the location.
#![forbid(unsafe_code)]

mod closing;

#[cfg(any(test, feature = "fake"))]
use std::vec::Vec;

use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicU16, AtomicU64};

pub use closing::Steps;
use closing::Closer;

use crate::scheduler::MAX_THREADS;
use crate::slots::Slots;
use crate::tally;

/// No node, or no location.
const NIL: u16 = u16::MAX;

struct Node {
    /// Where the capability is; `NIL` while the node is free.
    at: AtomicU16,
    parent: AtomicU16,
    /// The first of its children.
    child: AtomicU16,
    /// Its siblings; `NIL` for a node without a parent, which has none.
    next: AtomicU16,
    prev: AtomicU16,
    /// The next and the previous holder of what its capability names
    /// (`join`); `NIL` at the ends and for a node that is on no list.
    holders: [AtomicU16; 2],
    /// The thread slot of a `REVOKE` that has this node as its root, or `NIL`;
    /// good only while that one goes on (`closing`).
    rooted: AtomicU16,
    /// The `REVOKE` that has closed it, or 0 (`closing`).
    mark: AtomicU64,
    /// How often the node has been claimed: tells two uses of it apart.
    born: AtomicU64,
}

impl Node {
    const fn empty() -> Node {
        Node {
            at: AtomicU16::new(NIL),
            parent: AtomicU16::new(NIL),
            child: AtomicU16::new(NIL),
            next: AtomicU16::new(NIL),
            prev: AtomicU16::new(NIL),
            holders: [const { AtomicU16::new(NIL) }; 2],
            rooted: AtomicU16::new(NIL),
            mark: AtomicU64::new(0),
            born: AtomicU64::new(0),
        }
    }
}

/// The first of a list of holders (`Tree::join`): whoever keeps the list, an
/// object, has one.
pub struct Holders(AtomicU16);

impl Holders {
    pub const fn new() -> Holders {
        Holders(AtomicU16::new(NIL))
    }

    /// Forgets the list: for an object new in its place.
    pub fn clear(&self) {
        set(&self.0, NIL);
    }
}

impl Default for Holders {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn get(word: &AtomicU16) -> u16 {
    word.load(Relaxed)
}

#[inline]
fn set(word: &AtomicU16, value: u16) {
    word.store(value, Relaxed);
}

/// `N` nodes for `N` locations; `W` is `N.div_ceil(64)`.
pub struct Tree<const N: usize, const W: usize> {
    nodes: [Node; N],
    /// Per location: its node, or `NIL`.
    of: [AtomicU16; N],
    /// The nodes in use.
    used: Slots<N, W>,
    /// Per thread slot: the `REVOKE` it is in, if that closes (`closing`).
    closers: [Closer; MAX_THREADS],
    /// The number of the last that did.
    last_number: u64,
}

impl<const N: usize, const W: usize> Default for Tree<N, W> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize, const W: usize> Tree<N, W> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        assert!(N < NIL as usize, "nodes are named by sixteen bits");
        Tree {
            nodes: [const { Node::empty() }; N],
            of: [const { AtomicU16::new(NIL) }; N],
            used: Slots::new(),
            closers: [Closer::NONE; MAX_THREADS],
            last_number: 0,
        }
    }

    /// Not constant: the bitmap is loom's, built at run time.
    #[cfg(loom)]
    pub fn new() -> Self {
        assert!(N < NIL as usize, "nodes are named by sixteen bits");
        Tree {
            nodes: core::array::from_fn(|_| Node::empty()),
            of: core::array::from_fn(|_| AtomicU16::new(NIL)),
            used: Slots::new(),
            closers: [Closer::NONE; MAX_THREADS],
            last_number: 0,
        }
    }

    /// Forgets every node, in place.
    pub fn clear(&mut self) {
        for (of, node) in self.of.iter().zip(&self.nodes) {
            set(of, NIL);
            set(&node.at, NIL);
            set(&node.parent, NIL);
            set(&node.child, NIL);
            set(&node.next, NIL);
            set(&node.prev, NIL);
            set(&node.holders[0], NIL);
            set(&node.holders[1], NIL);
        }
        self.used.clear();
        // The numbers go on, so that no old mark counts again.
        self.closers.fill(Closer::NONE);
    }

    /// The node of the capability at `at`, if there is one.
    pub fn node(&self, at: usize) -> Option<u16> {
        tally::links(1);
        some(get(&self.of[at]))
    }

    /// Where node `n`'s capability is, if the node is in use.
    pub fn at(&self, n: u16) -> Option<usize> {
        some(get(&self.nodes[usize::from(n)].at)).map(usize::from)
    }

    pub fn parent(&self, n: u16) -> Option<u16> {
        tally::links(1);
        some(get(&self.nodes[usize::from(n)].parent))
    }

    pub fn first_child(&self, n: u16) -> Option<u16> {
        tally::links(1);
        some(get(&self.nodes[usize::from(n)].child))
    }

    /// The one after `n` among its parent's children.
    pub fn next_sibling(&self, n: u16) -> Option<u16> {
        tally::links(1);
        some(get(&self.nodes[usize::from(n)].next))
    }

    /// A node with no children at or below `n`, found by first children.
    pub fn leaf_below(&self, mut n: u16) -> u16 {
        while let Some(child) = self.first_child(n) {
            n = child;
        }
        n
    }

    /// Puts a node on its own at `at`, which has none. The caller owns the
    /// location; others may do the same at other locations at once.
    pub fn insert_root(&self, at: usize) {
        self.claim(at);
    }

    /// Puts a node at `at`, which has none, as the first child of the one at
    /// `parent`, which has one; with no `parent`, a node on its own.
    pub fn insert(&mut self, at: usize, parent: Option<usize>) {
        let parent = parent.map_or(NIL, |p| self.node(p).expect("a parent has a node"));
        let n = self.claim(at);
        self.link(n, parent);
        if parent != NIL {
            self.nodes[usize::from(n)].mark.store(self.birth_mark(parent), Relaxed);
        }
    }

    /// A node on its own for `at`, claimed.
    fn claim(&self, at: usize) -> u16 {
        assert!(get(&self.of[at]) == NIL, "a location has one capability");
        // There is a free one: there are as many nodes as locations, and this
        // one has none. Looked for from the location's word, so that the
        // domains of different cores mostly claim in different words.
        let n = self.used.take_from(at / 64).expect("there is a node for each location");
        let node = &self.nodes[n];
        set(&node.at, at as u16);
        set(&node.parent, NIL);
        set(&node.child, NIL);
        set(&node.next, NIL);
        set(&node.prev, NIL);
        // Nothing of whoever had the node before.
        set(&node.rooted, NIL);
        node.mark.store(0, Relaxed);
        // Its claimer alone writes it: no other can have the node now.
        node.born.store(node.born.load(Relaxed) + 1, Relaxed);
        set(&self.of[at], n as u16);
        n as u16
    }

    /// The capability at `from` is now at `to`, which has none (or is `from`):
    /// its place in the tree is unchanged.
    pub fn relocate(&mut self, from: usize, to: usize) {
        let n = get(&self.of[from]);
        assert!(n != NIL, "a capability moves");
        set(&self.of[from], NIL);
        assert!(get(&self.of[to]) == NIL, "a location has one capability");
        set(&self.of[to], n);
        set(&self.nodes[usize::from(n)].at, to as u16);
    }

    /// Makes up to `most` of the children of the node at `at`, which stays,
    /// its parent's, as `remove` would all of them: how many moved, and
    /// whether any are left. They go directly before the node, in the order
    /// they were in, so that a first pass that has not come to the node has not
    /// passed them (`closing`).
    pub fn shed_children(&mut self, at: usize, most: usize) -> (usize, bool) {
        let n = get(&self.of[at]);
        assert!(n != NIL, "a capability sheds its children");
        let node = &self.nodes[usize::from(n)];
        let (parent, before) = (get(&node.parent), get(&node.prev));
        let stands = self.stands_on(n);
        let mut moved = 0;
        while moved < most {
            let child = get(&self.nodes[usize::from(n)].child);
            if child == NIL {
                break;
            }
            self.unlink(child);
            if parent == NIL {
                self.link(child, NIL);
            } else {
                tally::links(1);
                let prev = get(&self.nodes[usize::from(n)].prev);
                set(&self.nodes[usize::from(child)].parent, parent);
                self.follow(parent, prev, child);
                self.follow(parent, child, n);
            }
            moved += 1;
        }
        if let Some((t, false)) = stands
            && moved > 0
        {
            self.stand_after(t, parent, before);
        }
        (moved, get(&self.nodes[usize::from(n)].child) != NIL)
    }

    /// Takes the node at `at` out. Its children become its parent's, where it
    /// was among them, in the order they were in: what a first pass was before
    /// or past, it still is (`closing`).
    pub fn remove(&mut self, at: usize) {
        let n = get(&self.of[at]);
        assert!(n != NIL, "a capability is removed");
        tally::links(1);
        let stands = self.stands_on(n);
        let node = &self.nodes[usize::from(n)];
        let (parent, before, after) = (get(&node.parent), get(&node.prev), get(&node.next));
        let first = get(&node.child);
        let (mut child, mut last) = (first, before);
        while child != NIL {
            let next = get(&self.nodes[usize::from(child)].next);
            if parent == NIL {
                self.link(child, NIL);
            } else {
                tally::links(1);
                set(&self.nodes[usize::from(child)].parent, parent);
                last = child;
            }
            child = next;
        }
        if parent != NIL {
            if first != NIL {
                self.follow(parent, before, first);
            }
            self.follow(parent, last, after);
        }
        if let Some((t, done)) = stands {
            self.stand_after(t, parent, if done { last } else { before });
        }
        set(&self.of[at], NIL);
        let node = &self.nodes[usize::from(n)];
        set(&node.at, NIL);
        set(&node.parent, NIL);
        set(&node.child, NIL);
        set(&node.next, NIL);
        set(&node.prev, NIL);
        self.used.give_back(usize::from(n));
    }

    /// Puts the node of the capability at `at` first on `list`, the holders
    /// of what it names. It stays on it wherever the capability moves.
    ///
    /// `&self`, as `insert_root`: a shared section does this for the first
    /// capability to an object it has just made, whose list nobody else can
    /// reach, and so writes its own node and the list's head alone. Every
    /// other caller has the world lock exclusively.
    pub fn join(&self, list: &Holders, at: usize) {
        tally::links(1);
        let n = get(&self.of[at]);
        assert!(n != NIL, "a holder has a node");
        let first = get(&list.0);
        let node = &self.nodes[usize::from(n)];
        set(&node.holders[0], first);
        set(&node.holders[1], NIL);
        if first != NIL {
            set(&self.nodes[usize::from(first)].holders[1], n);
        }
        set(&list.0, n);
    }

    /// Takes the node of the capability at `at` off `list`, which it is on.
    pub fn leave(&mut self, list: &Holders, at: usize) {
        tally::links(1);
        let n = get(&self.of[at]);
        assert!(n != NIL, "a holder has a node");
        let node = &self.nodes[usize::from(n)];
        let (next, prev) = (get(&node.holders[0]), get(&node.holders[1]));
        set(&node.holders[0], NIL);
        set(&node.holders[1], NIL);
        if next != NIL {
            set(&self.nodes[usize::from(next)].holders[1], prev);
        }
        if prev != NIL {
            set(&self.nodes[usize::from(prev)].holders[0], next);
        } else {
            assert!(get(&list.0) == n, "on the list it says");
            set(&list.0, next);
        }
    }

    /// Where the first capability on `list` is.
    pub fn first_holder(&self, list: &Holders) -> Option<usize> {
        tally::links(1);
        self.at(some(get(&list.0))?)
    }

    /// Where each capability on `list` is. Panics if the links do not agree.
    /// For tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn holders(&self, list: &Holders) -> Vec<usize> {
        let (mut at, mut before, mut found) = (get(&list.0), NIL, Vec::new());
        while at != NIL {
            assert!(found.len() < N, "a list of holders is a cycle");
            let node = &self.nodes[usize::from(at)];
            assert_eq!(get(&node.holders[1]), before, "node {at}");
            found.push(self.at(at).expect("a free node is on a list"));
            (before, at) = (at, get(&node.holders[0]));
        }
        found
    }

    /// Makes `n` the first child of `parent`, if there is one. `n`'s own
    /// children stay.
    fn link(&mut self, n: u16, parent: u16) {
        tally::links(1);
        let mut next = NIL;
        if parent != NIL {
            next = get(&self.nodes[usize::from(parent)].child);
            set(&self.nodes[usize::from(parent)].child, n);
            if next != NIL {
                set(&self.nodes[usize::from(next)].prev, n);
            }
        }
        let node = &self.nodes[usize::from(n)];
        set(&node.parent, parent);
        set(&node.next, next);
        set(&node.prev, NIL);
    }

    /// Makes `next` the one after `prev` among the children of `parent`; `NIL`
    /// for `prev` is the start of them, for `next` the end.
    fn follow(&mut self, parent: u16, prev: u16, next: u16) {
        if prev != NIL {
            set(&self.nodes[usize::from(prev)].next, next);
        } else {
            set(&self.nodes[usize::from(parent)].child, next);
        }
        if next != NIL {
            set(&self.nodes[usize::from(next)].prev, prev);
        }
    }

    /// Takes `n` out of its parent's children.
    fn unlink(&mut self, n: u16) {
        tally::links(1);
        let node = &self.nodes[usize::from(n)];
        let (parent, next, prev) = (get(&node.parent), get(&node.next), get(&node.prev));
        if prev != NIL {
            set(&self.nodes[usize::from(prev)].next, next);
        } else if parent != NIL {
            set(&self.nodes[usize::from(parent)].child, next);
        }
        if next != NIL {
            set(&self.nodes[usize::from(next)].prev, prev);
        }
    }

    /// Panics unless the links agree: each location and its node name each
    /// other, a node's children name it and each other both ways, a node
    /// without a parent has no siblings, every parent chain ends, and exactly
    /// the nodes in use are claimed. For tests.
    pub fn check(&self) {
        let mut used = 0;
        for (at, of) in self.of.iter().enumerate() {
            let n = get(of);
            if n != NIL {
                used += 1;
                assert_eq!(self.at(n), Some(at), "node {n} and its location disagree");
            }
        }
        let (mut live, mut listed) = (0, 0);
        for (i, node) in self.nodes.iter().enumerate() {
            let n = i as u16;
            if get(&node.at) == NIL {
                continue;
            }
            live += 1;
            assert_eq!(get(&self.of[usize::from(get(&node.at))]), n);
            let (parent, next, prev) = (get(&node.parent), get(&node.next), get(&node.prev));
            if parent == NIL {
                assert!(next == NIL && prev == NIL, "a root has no siblings");
            } else {
                assert!(self.at(parent).is_some(), "node {n}'s parent is free");
                if prev == NIL {
                    assert_eq!(get(&self.nodes[usize::from(parent)].child), n);
                }
                listed += 1;
            }
            if prev != NIL {
                let prev = &self.nodes[usize::from(prev)];
                assert_eq!((get(&prev.next), get(&prev.parent)), (n, parent));
            }
            if next != NIL {
                let next = &self.nodes[usize::from(next)];
                assert_eq!((get(&next.prev), get(&next.parent)), (n, parent));
            }
            let mut up = parent;
            for _ in 0..N {
                if up == NIL {
                    break;
                }
                up = get(&self.nodes[usize::from(up)].parent);
            }
            assert_eq!(up, NIL, "node {n} is in a cycle");
        }
        assert_eq!(used, live, "a node without a location");
        // Each child list, walked, holds as many as name a parent.
        let mut walked = 0;
        for node in self.nodes.iter().filter(|node| get(&node.at) != NIL) {
            let mut child = get(&node.child);
            while child != NIL {
                walked += 1;
                assert!(walked <= N, "a list of children is a cycle");
                child = get(&self.nodes[usize::from(child)].next);
            }
        }
        assert_eq!(walked, listed, "a child is missing from its parent's list");
        // Exactly the nodes in use are claimed.
        for (n, node) in self.nodes.iter().enumerate() {
            assert_eq!(self.used.is_taken(n), get(&node.at) != NIL, "node {n}");
        }
    }
}

fn some(n: u16) -> Option<u16> {
    (n != NIL).then_some(n)
}
