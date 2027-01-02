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
//! common (`docs/locking.md` 6.2). The fields are atomics, relaxed, for that:
//! what orders them is the lock that lets the caller at the location.
#![forbid(unsafe_code)]

use core::sync::atomic::AtomicU16;
use core::sync::atomic::Ordering::Relaxed;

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
}

impl Node {
    const fn empty() -> Node {
        Node {
            at: AtomicU16::new(NIL),
            parent: AtomicU16::new(NIL),
            child: AtomicU16::new(NIL),
            next: AtomicU16::new(NIL),
            prev: AtomicU16::new(NIL),
        }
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
        }
        self.used.clear();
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
    /// whether any are left.
    pub fn shed_children(&mut self, at: usize, most: usize) -> (usize, bool) {
        let n = get(&self.of[at]);
        assert!(n != NIL, "a capability sheds its children");
        let parent = get(&self.nodes[usize::from(n)].parent);
        let mut moved = 0;
        while moved < most {
            let child = get(&self.nodes[usize::from(n)].child);
            if child == NIL {
                break;
            }
            self.unlink(child);
            self.link(child, parent);
            moved += 1;
        }
        (moved, get(&self.nodes[usize::from(n)].child) != NIL)
    }

    /// Takes the node at `at` out. Its children become its parent's.
    pub fn remove(&mut self, at: usize) {
        let n = get(&self.of[at]);
        assert!(n != NIL, "a capability is removed");
        let parent = get(&self.nodes[usize::from(n)].parent);
        self.unlink(n);
        let mut child = get(&self.nodes[usize::from(n)].child);
        while child != NIL {
            let next = get(&self.nodes[usize::from(child)].next);
            self.link(child, parent);
            child = next;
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
