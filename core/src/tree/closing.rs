//! Closing what a `REVOKE` is to take, before it takes it
//! (`docs/revocation.md` section 9).
//!
//! A `REVOKE` that needs more than one hold of the lock first walks down from
//! its root and *marks* each node below it. Nothing may be added to a marked
//! node, so what is left to take only shrinks. The mark names the thread and
//! the number of its `REVOKE`; it counts while the thread's number is that one,
//! so stopping (`stop`) voids every mark in one write.
//!
//! Between two holds the walk stands on a node, its *place*. The mark on a node
//! names the one walk that may stand there and be repaired when the node goes
//! or its children move (`stands_on`), in constant time. A place on a node
//! with the mark of another is not repaired: the walk looks whether anything
//! changed there, and if so begins again.
//!
//! Everything here needs the whole tree (`&mut self`, or a look at it by
//! someone who could have that): the world lock held exclusively.
#![forbid(unsafe_code)]

use super::{NIL, Tree, get, set, some};
use crate::scheduler::MAX_THREADS;
use crate::tally;
use core::sync::atomic::Ordering::Relaxed;

/// How many bits of a mark are the number; the thread slot is above them. At a
/// `REVOKE` a microsecond they last for nine years.
const NUMBER_BITS: u32 = 48;

/// Where a first pass is between two holds.
#[derive(Clone, Copy)]
struct Place {
    node: u16,
    /// Whether all below the node is closed; else its children are to come.
    done: bool,
    /// The node as it was seen: which use of it, its mark, and its first
    /// child, of which `NIL` is none.
    born: u64,
    mark: u64,
    first: (u16, u64),
}

/// The `REVOKE` of a thread slot.
#[derive(Clone, Copy)]
pub(super) struct Closer {
    /// 0 if there is none that closes.
    number: u64,
    root: u16,
    /// `None` when its first pass is over.
    place: Option<Place>,
}

impl Closer {
    pub(super) const NONE: Closer = Closer {
        number: 0,
        root: NIL,
        place: None,
    };
}

/// What one hold may do of a first pass.
pub struct Steps {
    marks: usize,
    links: usize,
}

impl Steps {
    /// For a kernel that runs `cores` cores: enough to gain on what the others
    /// can add between two holds, if each gets two calls in.
    pub fn new(cores: usize) -> Steps {
        // The models want calls between any two steps.
        let marks = if cfg!(loom) { 1 } else { 32 * cores + 64 };
        Steps { marks, links: 4 * marks }
    }

    /// So many that a small tree takes several holds.
    #[cfg(test)]
    pub fn of(marks: usize, links: usize) -> Steps {
        Steps { marks, links }
    }

    fn spent(&self) -> bool {
        self.marks == 0 || self.links == 0
    }

    fn link(&mut self) {
        self.links = self.links.saturating_sub(1);
    }
}

impl<const N: usize, const W: usize> Tree<N, W> {
    fn mark(&self, n: u16) -> u64 {
        self.nodes[usize::from(n)].mark.load(Relaxed)
    }

    fn born(&self, n: u16) -> u64 {
        self.nodes[usize::from(n)].born.load(Relaxed)
    }

    /// The mark thread slot `t` writes now.
    fn mark_of(&self, t: usize) -> u64 {
        (t as u64) << NUMBER_BITS | self.closers[t].number
    }

    /// The thread whose `REVOKE` has closed node `n`, if one has that still
    /// goes on.
    fn closer(&self, n: u16) -> Option<usize> {
        let mark = self.mark(n);
        if mark == 0 {
            return None;
        }
        let t = (mark >> NUMBER_BITS) as usize;
        (self.mark_of(t) == mark).then_some(t)
    }

    /// Whether nothing may be added to node `n`, nor it be passed on.
    pub fn is_closed(&self, n: u16) -> bool {
        self.closer(n).is_some()
    }

    /// Whether thread `t` is in a `REVOKE` that closes.
    pub fn closes(&self, t: usize) -> bool {
        self.closers[t].number != 0
    }

    /// Thread `t`'s `REVOKE` of the capability of node `root` closes from now
    /// on, from the start.
    pub fn begin_closing(&mut self, t: usize, root: u16) {
        self.last_number += 1;
        assert!(self.last_number >> NUMBER_BITS == 0, "no number is used twice");
        self.closers[t] = Closer {
            number: self.last_number,
            root,
            place: None,
        };
        self.close_again(t);
    }

    /// Thread `t`'s `REVOKE`, if it is in one, is over or broken off: what it
    /// closed and has not taken is open.
    pub fn stop_closing(&mut self, t: usize) {
        self.closers[t] = Closer::NONE;
    }

    /// The first pass of thread `t` begins at its root, for the first time or
    /// again.
    pub fn close_again(&mut self, t: usize) {
        let root = self.closers[t].root;
        self.stand(t, root, false);
    }

    /// For the start of each hold of thread `t`'s `REVOKE`, whose root is in
    /// the tree: what is made from the root is closed from birth (`birth_mark`),
    /// and a place where something changed unrepaired is given up.
    pub fn resume_closing(&mut self, t: usize) {
        let root = self.closers[t].root;
        // It may name another of the same root, which does as well, until
        // that one ends.
        if self.rooted_by(root).is_none() {
            set(&self.nodes[usize::from(root)].rooted, t as u16);
        }
        let Some(place) = self.closers[t].place else { return };
        if place.node != root && !self.unchanged(t, &place) {
            self.close_again(t);
        }
    }

    fn unchanged(&self, t: usize, place: &Place) -> bool {
        let n = place.node;
        if self.at(n).is_none() || self.born(n) != place.born || self.mark(n) != place.mark {
            return false;
        }
        // On a mark of its own it was repaired, and must not look at the
        // first child: whoever deletes one in each gap would have it begin
        // again for ever.
        place.mark == self.mark_of(t) || place.done || self.first_named(n) == place.first
    }

    /// The thread whose `REVOKE` has node `root` as its root, as the node's
    /// word says, if it goes on.
    fn rooted_by(&self, root: u16) -> Option<usize> {
        let t = usize::from(some(get(&self.nodes[usize::from(root)].rooted))?);
        (self.closes(t) && self.closers[t].root == root).then_some(t)
    }

    /// The mark of a new child of `parent`: none, unless a `REVOKE` of
    /// `parent` itself goes on. Its first pass may be past the place of the
    /// child, and would have to run again for each.
    pub(super) fn birth_mark(&self, parent: u16) -> u64 {
        self.rooted_by(parent).map_or(0, |t| self.mark_of(t))
    }

    /// Goes on with the first pass of thread `t`, if it is in one, as far as
    /// `steps` go: whether it is over, and all below the root closed. In the
    /// hold of a `resume_closing`.
    pub fn close_some(&mut self, t: usize, steps: &mut Steps) -> bool {
        let Closer { root, place, .. } = self.closers[t];
        let Some(Place { mut node, mut done, .. }) = place else {
            return true;
        };
        // Nothing but this pass changes a mark in this hold.
        let inner = self.is_closed(root);
        loop {
            if done && node == root {
                self.closers[t].place = None;
                return true;
            }
            if steps.spent() {
                self.stand(t, node, done);
                return false;
            }
            steps.link();
            let to = if done { self.next_sibling(node) } else { self.first_child(node) };
            match to {
                Some(next) => {
                    self.close(t, next, inner, steps);
                    (node, done) = (next, false);
                }
                None if !done => done = true,
                None => {
                    steps.link();
                    node = self.parent(node).expect("below the root");
                }
            }
        }
    }

    /// Closes node `n` for thread `t`, unless it is closed by one that this
    /// one can rely on: `inner` says that this one's own root is closed, so
    /// any that is further out, or as far in as this one, and so goes on
    /// while it matters or leaves what the second pass finds; and another of
    /// the same root. Any other is further in, and a holder below the root
    /// could break it off.
    fn close(&mut self, t: usize, n: u16, inner: bool, steps: &mut Steps) {
        if let Some(other) = self.closer(n)
            && (other == t || inner || self.closers[other].root == self.closers[t].root)
        {
            return;
        }
        tally::links(1);
        steps.marks = steps.marks.saturating_sub(1);
        self.nodes[usize::from(n)].mark.store(self.mark_of(t), Relaxed);
    }

    /// A node with no children at or below `from`, which is at or below
    /// `root`, found by first children; or `None` if a node on the way, other
    /// than `root`, is open.
    pub fn closed_leaf_below(&self, from: u16, root: u16) -> Option<u16> {
        let mut n = from;
        loop {
            if n != root && !self.is_closed(n) {
                return None;
            }
            match self.first_child(n) {
                Some(child) => n = child,
                None => return Some(n),
            }
        }
    }

    /// The first child of `n`, and which use of its node.
    fn first_named(&self, n: u16) -> (u16, u64) {
        match get(&self.nodes[usize::from(n)].child) {
            NIL => (NIL, 0),
            child => (child, self.born(child)),
        }
    }

    /// Puts the place of thread `t` on node `n` as it is now.
    fn stand(&mut self, t: usize, n: u16, done: bool) {
        self.closers[t].place = Some(Place {
            node: n,
            done,
            born: self.born(n),
            mark: self.mark(n),
            first: self.first_named(n),
        });
    }

    /// The thread whose first pass stands on node `n` and has closed it, and
    /// whether it is done below: who must be told if the node goes.
    pub(super) fn stands_on(&self, n: u16) -> Option<(usize, bool)> {
        let t = self.closer(n)?;
        let place = self.closers[t].place?;
        (place.node == n && place.born == self.born(n)).then_some((t, place.done))
    }

    /// Puts the place of thread `t` before what now follows `prev` among the
    /// children of `parent`, or before the first if `prev` is `NIL`.
    pub(super) fn stand_after(&mut self, t: usize, parent: u16, prev: u16) {
        if prev != NIL {
            self.stand(t, prev, true);
        } else if parent != NIL {
            self.stand(t, parent, false);
        } else {
            // The root is gone, and the next hold will find that.
            self.close_again(t);
        }
    }

    /// For tests: whether thread `t`'s first pass has left nothing open
    /// behind it. True as well if it is in none, or is to begin again.
    #[cfg(any(test, feature = "fake"))]
    pub fn closed_behind(&self, t: usize) -> bool {
        let Closer { root, place, .. } = self.closers[t];
        let Some(place) = place.filter(|p| p.node == root || self.unchanged(t, p)) else {
            return true;
        };
        // Back from the place to the root, and all below what is before.
        let (mut n, mut below) = (place.node, place.done);
        loop {
            if (n != root && !self.is_closed(n)) || (below && !self.all_closed(n)) {
                return false;
            }
            if n == root {
                return true;
            }
            (n, below) = match some(get(&self.nodes[usize::from(n)].prev)) {
                Some(prev) => (prev, true),
                None => (some(get(&self.nodes[usize::from(n)].parent)).expect("below the root"), false),
            };
        }
    }

    /// For tests: whether everything below node `n` is closed.
    #[cfg(any(test, feature = "fake"))]
    pub fn all_closed(&self, n: u16) -> bool {
        let mut child = some(get(&self.nodes[usize::from(n)].child));
        while let Some(c) = child {
            if !self.is_closed(c) || !self.all_closed(c) {
                return false;
            }
            child = some(get(&self.nodes[usize::from(c)].next));
        }
        true
    }
}
