//! The first pass of a `REVOKE` (`tree::closing`, `docs/revocation.md` section
//! 9) on the tree alone: that it leaves nothing open behind it whatever the
//! holders do between its holds, and that it ends.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::vec::Vec;

use proptest::prelude::*;

use crate::scheduler::PLACES as ALL;
use crate::tally::watch;
use crate::tree::{Steps, Tree};

const PLACES: usize = 40;
const REVOKERS: usize = 3;

/// A tree, what should be in it, and the `REVOKE`s in progress.
struct Bed<const N: usize, const W: usize> {
    tree: Box<Tree<N, W>>,
    /// Per place: the id of what is there.
    at: Vec<Option<u64>>,
    /// Per id: its parent, and its children in order.
    parent: BTreeMap<u64, Option<u64>>,
    children: BTreeMap<u64, Vec<u64>>,
    last: u64,
    /// Those being deleted, which some of their children have left: of no use
    /// any more, as `cap::Table::get` says.
    deleting: BTreeSet<u64>,
    /// Per thread: the id of its `REVOKE`'s root, and where the walk is.
    revoking: [Option<(u64, Option<u64>)>; REVOKERS],
    /// Marks and links a hold.
    steps: (usize, usize),
}

#[derive(Debug, PartialEq, Eq)]
enum Hold {
    More,
    Done,
    /// Its root went.
    Gone,
}

impl<const N: usize, const W: usize> Bed<N, W> {
    fn new(steps: (usize, usize)) -> Self {
        Bed {
            tree: Box::new(Tree::new()),
            at: vec![None; N],
            parent: BTreeMap::new(),
            children: BTreeMap::new(),
            last: 0,
            deleting: BTreeSet::new(),
            revoking: [None; REVOKERS],
            steps,
        }
    }

    fn place(&self, id: u64) -> Option<usize> {
        self.at.iter().position(|&there| there == Some(id))
    }

    fn node(&self, id: u64) -> u16 {
        self.tree.node(self.place(id).expect("it is there")).expect("a node")
    }

    fn free(&self) -> Option<usize> {
        self.at.iter().position(Option::is_none)
    }

    fn is_closed(&self, id: u64) -> bool {
        self.tree.is_closed(self.node(id))
    }

    /// Whether a call can name it.
    fn usable(&self, id: u64) -> bool {
        self.parent.contains_key(&id) && !self.deleting.contains(&id)
    }

    /// A new one from `parent`, as a call does: not if that is closed.
    fn derive(&mut self, parent: Option<u64>) -> Option<u64> {
        let to = self.free()?;
        if parent.is_some_and(|p| self.is_closed(p) || !self.usable(p)) {
            return None;
        }
        self.last += 1;
        let id = self.last;
        self.tree.insert(to, parent.map(|p| self.place(p).expect("it is there")));
        self.at[to] = Some(id);
        self.parent.insert(id, parent);
        self.children.insert(id, Vec::new());
        if let Some(parent) = parent {
            self.children.get_mut(&parent).expect("it is there").insert(0, id);
        }
        Some(id)
    }

    fn delete(&mut self, id: u64) {
        let place = self.place(id).expect("it is there");
        self.tree.remove(place);
        self.at[place] = None;
        let parent = self.parent.remove(&id).expect("it is there");
        let children = self.children.remove(&id).expect("it is there");
        for child in &children {
            self.parent.insert(*child, parent);
        }
        if let Some(parent) = parent {
            let siblings = self.children.get_mut(&parent).expect("it is there");
            let k = siblings.iter().position(|&s| s == id).expect("a child");
            siblings.splice(k..=k, children);
        }
    }

    /// A hold of its deletion: some of its children go to its parent.
    fn shed(&mut self, id: u64, most: usize) {
        self.deleting.insert(id);
        let place = self.place(id).expect("it is there");
        let (moved, more) = self.tree.shed_children(place, most);
        let parent = self.parent[&id];
        let children = self.children.get_mut(&id).expect("it is there");
        let going: Vec<u64> = children.drain(..most.min(children.len())).collect();
        assert_eq!((moved, more), (going.len(), !children.is_empty()));
        for child in &going {
            self.parent.insert(*child, parent);
        }
        if let Some(parent) = parent {
            let siblings = self.children.get_mut(&parent).expect("it is there");
            let k = siblings.iter().position(|&s| s == id).expect("a child");
            siblings.splice(k..k, going);
        }
    }

    fn begin(&mut self, t: usize, root: u64) {
        assert!(self.revoking[t].is_none());
        let node = self.node(root);
        self.tree.begin_closing(t, node);
        self.revoking[t] = Some((root, None));
    }

    fn stop(&mut self, t: usize) {
        self.tree.stop_closing(t);
        self.revoking[t] = None;
    }

    /// One hold of thread `t`'s `REVOKE`, as `revoke_batch` is but for what
    /// it unmaps: more of the first pass, then one leaf taken.
    fn hold(&mut self, t: usize) -> Hold {
        let (root, cursor) = self.revoking[t].expect("it revokes");
        if !self.usable(root) {
            self.stop(t);
            return Hold::Gone;
        }
        let top = self.node(root);
        let mut steps = Steps::of(self.steps.0, self.steps.1);
        self.tree.resume_closing(t);
        if !self.tree.close_some(t, &mut steps) {
            return Hold::More;
        }
        let from = cursor.filter(|&id| self.place(id).is_some()).map_or(top, |id| self.node(id));
        let Some(leaf) = self.tree.closed_leaf_below(from, top) else {
            self.revoking[t] = Some((root, None));
            self.tree.close_again(t);
            self.tree.close_some(t, &mut steps);
            return Hold::More;
        };
        if leaf == top {
            self.stop(t);
            return Hold::Done;
        }
        let id = self.at[self.tree.at(leaf).expect("in use")].expect("something is there");
        self.revoking[t] = Some((root, self.parent[&id]));
        self.delete(id);
        Hold::More
    }

    /// Holds of thread `t` with `between` in each gap, until it is done: how
    /// many.
    fn finish(&mut self, t: usize, most: usize, mut between: impl FnMut(&mut Self, usize)) -> usize {
        for k in 0..most {
            match self.hold(t) {
                Hold::More => between(self, k),
                Hold::Done => return k + 1,
                Hold::Gone => panic!("its root went"),
            }
        }
        panic!("the REVOKE does not end");
    }

    fn below(&self, root: u64) -> usize {
        self.children[&root].iter().map(|&c| 1 + self.below(c)).sum()
    }

    /// The links say what the lists say, order and all.
    fn check(&self) {
        self.tree.check();
        for (&id, children) in &self.children {
            let mut from_tree = Vec::new();
            let mut child = self.tree.first_child(self.node(id));
            while let Some(c) = child {
                from_tree.push(self.at[self.tree.at(c).expect("in use")].expect("something is there"));
                child = self.tree.next_sibling(c);
            }
            assert_eq!(&from_tree, children, "the children of {id}");
        }
    }

    fn pick(&self, k: usize) -> Option<u64> {
        let all: Vec<u64> = self.parent.keys().copied().collect();
        (!all.is_empty()).then(|| all[k % all.len()])
    }
}

type Small = Bed<PLACES, { PLACES.div_ceil(64) }>;

#[derive(Debug, Clone)]
enum Op {
    Root,
    Derive(usize),
    Move(usize),
    Delete(usize),
    Shed(usize, usize),
    Begin(usize, usize),
    Hold(usize),
    Stop(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let any = 0..1000usize;
    let t = 0..REVOKERS;
    prop_oneof![
        1 => Just(Op::Root),
        12 => any.clone().prop_map(Op::Derive),
        2 => any.clone().prop_map(Op::Move),
        4 => any.clone().prop_map(Op::Delete),
        2 => (any.clone(), 1..4usize).prop_map(|(k, n)| Op::Shed(k, n)),
        2 => (t.clone(), any).prop_map(|(t, k)| Op::Begin(t, k)),
        12 => t.clone().prop_map(Op::Hold),
        1 => t.prop_map(Op::Stop),
    ]
}

/// Random calls among the holds of up to `revokers` `REVOKE`s at once; then
/// the callers stop, and each `REVOKE` ends.
fn run(ops: Vec<Op>, revokers: usize, steps: (usize, usize)) {
    let mut bed = Small::new(steps);
    for op in ops {
        match op {
            Op::Root => {
                bed.derive(None);
            }
            Op::Derive(k) => {
                if let Some(id) = bed.pick(k) {
                    bed.derive(Some(id));
                }
            }
            Op::Move(k) => {
                if let (Some(id), Some(to)) = (bed.pick(k), bed.free())
                    && !bed.is_closed(id)
                    && bed.usable(id)
                {
                    let from = bed.place(id).expect("it is there");
                    bed.tree.relocate(from, to);
                    bed.at.swap(from, to);
                }
            }
            Op::Delete(k) => {
                if let Some(id) = bed.pick(k) {
                    bed.delete(id);
                }
            }
            Op::Shed(k, n) => {
                if let Some(id) = bed.pick(k) {
                    bed.shed(id, n);
                }
            }
            Op::Begin(t, k) => {
                let free = bed.revoking.iter().filter(|r| r.is_some()).count() < revokers;
                if let Some(id) = bed.pick(k)
                    && free
                    && bed.usable(id)
                    && bed.revoking[t].is_none()
                {
                    bed.begin(t, id);
                }
            }
            Op::Hold(t) => {
                if bed.revoking[t].is_some() {
                    let root = bed.revoking[t].expect("checked").0;
                    if bed.hold(t) == Hold::Done {
                        assert_eq!(bed.below(root), 0);
                    }
                }
            }
            Op::Stop(t) => bed.stop(t),
        }
        bed.check();
        // With more than one, what a broken off one leaves open may be behind
        // another, whose second pass finds it.
        if revokers == 1 {
            for t in 0..REVOKERS {
                // One whose root went stops at its next hold.
                let goes_on = bed.revoking[t].is_some_and(|(root, _)| bed.usable(root));
                assert!(!goes_on || bed.tree.closed_behind(t), "the first pass of {t} left something open");
            }
        }
    }
    for _ in 0..40 * PLACES {
        for t in 0..REVOKERS {
            if let Some((root, _)) = bed.revoking[t]
                && bed.hold(t) == Hold::Done
            {
                assert_eq!(bed.below(root), 0);
            }
        }
    }
    bed.check();
    assert_eq!(bed.revoking, [None; REVOKERS], "a REVOKE nobody hinders does not end");
}

fn cases() -> ProptestConfig {
    ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 512 })
}

proptest! {
    #![proptest_config(cases())]

    /// One `REVOKE` at a time: all behind its first pass is closed, after
    /// every call.
    #[test]
    fn a_first_pass_leaves_nothing_open_behind_it(
        ops in prop::collection::vec(op(), 0..250),
        marks in 1..5usize,
        links in 1..12usize,
    ) {
        run(ops, 1, (marks, links));
    }

    /// Three at once, of any roots, in each other's trees.
    #[test]
    fn several_revokes_at_once_each_take_all(
        ops in prop::collection::vec(op(), 0..250),
        marks in 1..5usize,
        links in 1..12usize,
    ) {
        run(ops, REVOKERS, (marks, links));
    }
}

/// A root with `n` children, the first of them (the last made) returned.
fn wide(bed: &mut Small, n: usize) -> (u64, u64) {
    let root = bed.derive(None).expect("room");
    let mut first = root;
    for _ in 0..n {
        first = bed.derive(Some(root)).expect("room");
    }
    (root, first)
}

/// The reviewer's case: a closed node behind more others than a hold closes,
/// with its children to come. In every gap its first child is deleted and one
/// more derived at the open end of the chain below. A pass that looked at the
/// first child on a mark of its own would begin again each time.
#[test]
fn deleting_first_children_does_not_make_a_pass_begin_again() {
    let mut bed = Small::new((4, 16));
    let root = bed.derive(None).unwrap();
    // First made, so last among the children.
    let node = bed.derive(Some(root)).unwrap();
    for _ in 0..12 {
        bed.derive(Some(root)).unwrap();
    }
    let mut chain = VecDeque::new();
    let mut end = node;
    for _ in 0..8 {
        end = bed.derive(Some(end)).unwrap();
        chain.push_back(end);
    }
    bed.begin(0, root);
    let holds = bed.finish(0, 200, |bed, _| {
        while let Some(first) = chain.pop_front() {
            if bed.place(first).is_some() {
                bed.delete(first);
                break;
            }
        }
        if let Some(&end) = chain.back()
            && bed.place(end).is_some()
            && let Some(more) = bed.derive(Some(end))
        {
            chain.push_back(more);
        }
        bed.check();
    });
    assert!(holds < 60, "{holds} holds");
}

/// A server gives out from what it revokes, in every gap of both passes.
#[test]
fn children_made_from_the_root_meanwhile_do_not_start_the_pass_again() {
    let mut bed = Small::new((4, 16));
    let (root, _) = wide(&mut bed, 20);
    bed.begin(0, root);
    let mut made = 0;
    // One new one a gap and one taken a hold, so it does not end before the
    // new ones do; but the old ones all go.
    for _ in 0..60 {
        assert_eq!(bed.hold(0), Hold::More);
        if let Some(new) = bed.derive(Some(root)) {
            assert!(bed.is_closed(new), "born open");
            made += 1;
        }
        bed.check();
    }
    assert!(made > 50);
    bed.finish(0, 60, |_, _| {});
    assert_eq!(bed.below(root), 0);
}

/// Two of one root. The one the root's word names is broken off, or done by
/// half and stopped; the other then names itself there, and children of the
/// root are born closed again.
#[test]
fn of_two_revokes_of_one_root_the_one_left_closes_what_is_born() {
    for first in [0, 1] {
        let mut bed = Small::new((4, 16));
        let (root, _) = wide(&mut bed, 24);
        let other = 1 - first;
        bed.begin(first, root);
        assert_eq!(bed.hold(first), Hold::More);
        bed.begin(other, root);
        assert_eq!(bed.hold(other), Hold::More);
        bed.stop(first);
        // Before the other's next hold the word is dead.
        let open = bed.derive(Some(root)).unwrap();
        assert!(!bed.is_closed(open));
        let mut born_open = 0;
        for _ in 0..40 {
            if bed.hold(other) != Hold::More {
                break;
            }
            if let Some(new) = bed.derive(Some(root)) {
                born_open += usize::from(!bed.is_closed(new));
            }
            bed.check();
        }
        assert_eq!(born_open, 0);
        bed.finish(other, 80, |_, _| {});
        assert_eq!(bed.below(root), 0);
    }
}

/// The root goes and its node is used for another capability before the
/// revoker's next hold: what is derived from that one is no business of the
/// `REVOKE`.
#[test]
fn a_node_used_again_is_not_taken_for_the_root() {
    let mut bed = Small::new((4, 16));
    let (root, _) = wide(&mut bed, 12);
    bed.begin(0, root);
    assert_eq!(bed.hold(0), Hold::More);
    let node = bed.node(root);
    bed.delete(root);
    let new = loop {
        let new = bed.derive(None).expect("room");
        if bed.node(new) == node {
            break new;
        }
    };
    let child = bed.derive(Some(new)).unwrap();
    assert!(!bed.is_closed(new) && !bed.is_closed(child));
    assert_eq!(bed.hold(0), Hold::Gone);
    assert!(bed.parent.keys().all(|&id| !bed.is_closed(id)));
    bed.check();
}

/// What a broken off `REVOKE` closed is open at once.
#[test]
fn stopping_opens_everything_at_once() {
    let mut bed = Small::new((8, 32));
    let (root, first) = wide(&mut bed, 20);
    bed.begin(0, root);
    assert_eq!(bed.hold(0), Hold::More);
    assert!(bed.is_closed(first) && bed.derive(Some(first)).is_none());
    bed.stop(0);
    assert!(bed.parent.keys().all(|&id| !bed.is_closed(id)));
    assert!(bed.derive(Some(first)).is_some());
}

/// Three `REVOKE`s, each of a capability below the one before, begun in every
/// order a few holds apart, one of them (or none) broken off at every point,
/// while a holder at the bottom derives from whatever is open in every gap.
/// Those left end.
#[test]
fn nested_revokes_end_in_every_order_whichever_is_broken_off() {
    const ORDERS: [[usize; 3]; 6] = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
    for order in ORDERS {
        for broken in [None, Some(0), Some(1), Some(2)] {
            for when in 0..if cfg!(miri) { 2 } else { 24 } {
                // More marks a hold than the holder's three calls a round add.
                let mut bed = Small::new((5, 20));
                let mut roots = [0; 3];
                let mut above = None;
                for root in &mut roots {
                    *root = bed.derive(above).unwrap();
                    above = Some(*root);
                    for _ in 0..3 {
                        bed.derive(above).unwrap();
                    }
                }
                let mut newest = roots[2];
                let mut ended = 0;
                for round in 0.. {
                    assert!(round < 400, "{order:?}, {broken:?} broken off at {when}: no end");
                    if round < 3 {
                        let t = order[round];
                        if bed.place(roots[t]).is_some() {
                            bed.begin(t, roots[t]);
                        } else {
                            ended += 1;
                        }
                    }
                    if round == when
                        && let Some(t) = broken
                        && bed.revoking[t].is_some()
                    {
                        bed.stop(t);
                        ended += 1;
                    }
                    for t in 0..REVOKERS {
                        if bed.revoking[t].is_some() && bed.hold(t) != Hold::More {
                            ended += 1;
                        }
                        // From the newest that is open, or any other below.
                        let open = |bed: &Small, id: u64| bed.place(id).is_some() && !bed.is_closed(id);
                        if !open(&bed, newest) {
                            let all: Vec<u64> = bed.parent.keys().copied().collect();
                            match all.into_iter().rev().find(|&id| !roots.contains(&id) && open(&bed, id)) {
                                Some(id) => newest = id,
                                None => continue,
                            }
                        }
                        if let Some(id) = bed.derive(Some(newest)) {
                            newest = id;
                        }
                    }
                    if round >= 3 && ended == 3 {
                        break;
                    }
                }
                bed.check();
            }
        }
    }
}

/// The bound of `docs/revocation.md` section 9: a tree as large as there can
/// be, and in every gap each other core adds as much as two calls can, at the
/// open end, in the places of what is closed. With 16 domains that is fewer
/// than 40 holds; it grows with the places, and what a hold does does not.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri; runs natively")]
fn a_first_pass_over_a_full_tree_ends_within_its_bound() {
    const WORDS: usize = ALL.div_ceil(64);
    /// What one call adds at most: four copies each way.
    const A_CALL: usize = 2 * crate::ipc::CAPS;
    for cores in [1, 2, 4, 6, 8, 16] {
        // A long branch at the end of many siblings, and the branch alone.
        for siblings in [0, ALL / 2] {
            let mut tree = Box::new(Tree::<ALL, WORDS>::new());
            tree.insert(0, None);
            let mut chain = VecDeque::from([1]);
            tree.insert(1, Some(0));
            for at in 2..siblings {
                tree.insert(at, Some(0));
            }
            for at in siblings.max(2)..ALL {
                tree.insert(at, chain.back().copied());
                chain.push_back(at);
            }
            tree.begin_closing(0, tree.node(0).unwrap());
            let mut holds = 0;
            loop {
                tree.resume_closing(0);
                let mut over = false;
                let (did, _) = watch(|| over = tree.close_some(0, &mut Steps::new(cores)));
                holds += 1;
                let marks = 32 * cores + 64;
                assert!(did.links <= 5 * marks + 2, "{} links in a hold", did.links);
                if over {
                    break;
                }
                assert!(tree.closed_behind(0));
                for _ in 0..2 * A_CALL * (cores - 1) {
                    let (first, end) = (chain[0], *chain.back().unwrap());
                    if !tree.is_closed(tree.node(first).unwrap()) || tree.is_closed(tree.node(end).unwrap()) {
                        break;
                    }
                    tree.remove(first);
                    chain.pop_front();
                    tree.insert(first, Some(end));
                    chain.push_back(first);
                }
            }
            // 1.75 N / (K - 1.75 A), rounded up.
            let bound = (7 * ALL).div_ceil(4 * (4 * cores + 92));
            println!("first pass: {cores} cores, {siblings} siblings: {holds} holds, at most {bound}");
            assert!(holds <= bound, "{cores} cores, {siblings} siblings: {holds} holds, over {bound}");
            assert!(tree.all_closed(tree.node(0).unwrap()));
            tree.check();
        }
    }
}
