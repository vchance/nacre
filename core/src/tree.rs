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
//! number of the removed node's children, and `leaf_below`, in the depth.
#![forbid(unsafe_code)]

/// No node, or no location.
const NIL: u16 = u16::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Node {
    /// Where the capability is; `NIL` while the node is free.
    at: u16,
    parent: u16,
    /// The first of its children.
    child: u16,
    /// Its siblings; `NIL` for a node without a parent, which has none. A free
    /// node's `next` is the next free one.
    next: u16,
    prev: u16,
}

pub struct Tree<const N: usize> {
    nodes: [Node; N],
    /// Per location: its node, or `NIL`.
    of: [u16; N],
    free: u16,
}

impl<const N: usize> Default for Tree<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Tree<N> {
    pub const fn new() -> Self {
        assert!(N < NIL as usize, "nodes are named by sixteen bits");
        let empty = Node {
            at: NIL,
            parent: NIL,
            child: NIL,
            next: NIL,
            prev: NIL,
        };
        let mut tree = Tree {
            nodes: [empty; N],
            of: [NIL; N],
            free: NIL,
        };
        tree.clear();
        tree
    }

    /// Forgets every node, in place.
    pub const fn clear(&mut self) {
        let mut i = N;
        self.free = NIL;
        while i > 0 {
            i -= 1;
            self.of[i] = NIL;
            self.nodes[i] = Node {
                at: NIL,
                parent: NIL,
                child: NIL,
                next: self.free,
                prev: NIL,
            };
            self.free = i as u16;
        }
    }

    /// The node of the capability at `at`, if there is one.
    pub fn node(&self, at: usize) -> Option<u16> {
        some(self.of[at])
    }

    /// Where node `n`'s capability is, if the node is in use.
    pub fn at(&self, n: u16) -> Option<usize> {
        some(self.nodes[usize::from(n)].at).map(usize::from)
    }

    pub fn parent(&self, n: u16) -> Option<u16> {
        some(self.nodes[usize::from(n)].parent)
    }

    pub fn first_child(&self, n: u16) -> Option<u16> {
        some(self.nodes[usize::from(n)].child)
    }

    /// A node with no children at or below `n`, found by first children.
    pub fn leaf_below(&self, mut n: u16) -> u16 {
        while let Some(child) = self.first_child(n) {
            n = child;
        }
        n
    }

    /// Puts a node at `at`, which has none, as the first child of the one at
    /// `parent`, which has one; with no `parent`, a node on its own.
    pub fn insert(&mut self, at: usize, parent: Option<usize>) {
        assert!(self.of[at] == NIL, "a location has one capability");
        let parent = parent.map_or(NIL, |p| self.node(p).expect("a parent has a node"));
        let n = self.free;
        assert!(n != NIL, "there is a node for each location");
        self.free = self.nodes[usize::from(n)].next;
        self.of[at] = n;
        self.nodes[usize::from(n)] = Node {
            at: at as u16,
            parent: NIL,
            child: NIL,
            next: NIL,
            prev: NIL,
        };
        self.link(n, parent);
    }

    /// The capability at `from` is now at `to`, which has none (or is `from`):
    /// its place in the tree is unchanged.
    pub fn relocate(&mut self, from: usize, to: usize) {
        let n = self.of[from];
        assert!(n != NIL, "a capability moves");
        self.of[from] = NIL;
        assert!(self.of[to] == NIL, "a location has one capability");
        self.of[to] = n;
        self.nodes[usize::from(n)].at = to as u16;
    }

    /// Takes the node at `at` out. Its children become its parent's.
    pub fn remove(&mut self, at: usize) {
        let n = self.of[at];
        assert!(n != NIL, "a capability is removed");
        let parent = self.nodes[usize::from(n)].parent;
        self.unlink(n);
        let mut child = self.nodes[usize::from(n)].child;
        while child != NIL {
            let next = self.nodes[usize::from(child)].next;
            self.link(child, parent);
            child = next;
        }
        self.of[at] = NIL;
        self.nodes[usize::from(n)] = Node {
            at: NIL,
            parent: NIL,
            child: NIL,
            next: self.free,
            prev: NIL,
        };
        self.free = n;
    }

    /// Makes `n` the first child of `parent`, if there is one. `n`'s own
    /// children stay.
    fn link(&mut self, n: u16, parent: u16) {
        let mut next = NIL;
        if parent != NIL {
            next = self.nodes[usize::from(parent)].child;
            self.nodes[usize::from(parent)].child = n;
            if next != NIL {
                self.nodes[usize::from(next)].prev = n;
            }
        }
        let node = &mut self.nodes[usize::from(n)];
        node.parent = parent;
        node.next = next;
        node.prev = NIL;
    }

    /// Takes `n` out of its parent's children.
    fn unlink(&mut self, n: u16) {
        let Node {
            parent, next, prev, ..
        } = self.nodes[usize::from(n)];
        if prev != NIL {
            self.nodes[usize::from(prev)].next = next;
        } else if parent != NIL {
            self.nodes[usize::from(parent)].child = next;
        }
        if next != NIL {
            self.nodes[usize::from(next)].prev = prev;
        }
    }

    /// Panics unless the links agree: each location and its node name each
    /// other, a node's children name it and each other both ways, a node
    /// without a parent has no siblings, every parent chain ends, and every
    /// node not in use is on the free list once. For tests.
    pub fn check(&self) {
        let mut used = 0;
        for (at, &n) in self.of.iter().enumerate() {
            if n != NIL {
                used += 1;
                assert_eq!(self.at(n), Some(at), "node {n} and its location disagree");
            }
        }
        let (mut live, mut listed) = (0, 0);
        for (i, node) in self.nodes.iter().enumerate() {
            let n = i as u16;
            if node.at == NIL {
                continue;
            }
            live += 1;
            assert_eq!(self.of[usize::from(node.at)], n);
            if node.parent == NIL {
                assert!(node.next == NIL && node.prev == NIL, "a root has no siblings");
            } else {
                assert!(self.at(node.parent).is_some(), "node {n}'s parent is free");
                if node.prev == NIL {
                    assert_eq!(self.nodes[usize::from(node.parent)].child, n);
                }
                listed += 1;
            }
            if node.prev != NIL {
                let prev = self.nodes[usize::from(node.prev)];
                assert_eq!((prev.next, prev.parent), (n, node.parent));
            }
            if node.next != NIL {
                let next = self.nodes[usize::from(node.next)];
                assert_eq!((next.prev, next.parent), (n, node.parent));
            }
            let mut up = node.parent;
            for _ in 0..N {
                if up == NIL {
                    break;
                }
                up = self.nodes[usize::from(up)].parent;
            }
            assert_eq!(up, NIL, "node {n} is in a cycle");
        }
        assert_eq!(used, live, "a node without a location");
        // Each child list, walked, holds as many as name a parent.
        let mut walked = 0;
        for node in self.nodes.iter().filter(|node| node.at != NIL) {
            let mut child = node.child;
            while child != NIL {
                walked += 1;
                assert!(walked <= N, "a list of children is a cycle");
                child = self.nodes[usize::from(child)].next;
            }
        }
        assert_eq!(walked, listed, "a child is missing from its parent's list");
        let mut free = self.free;
        for _ in 0..N - live {
            assert!(free != NIL && self.nodes[usize::from(free)].at == NIL);
            free = self.nodes[usize::from(free)].next;
        }
        assert_eq!(free, NIL, "the free list is too long");
    }
}

fn some(n: u16) -> Option<u16> {
    (n != NIL).then_some(n)
}
