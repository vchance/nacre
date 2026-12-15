//! The linked derivation tree on its own, against the obvious model: a parent
//! id for each place, and ancestry found by searching.

use proptest::prelude::*;

use crate::tree::Tree;

const PLACES: usize = 24;

/// Per place: the id of what is there, and of what it was derived from.
type Model = [Option<(u64, Option<u64>)>; PLACES];

/// Whether what was derived from `parent` descends from `root`, as the search
/// the tree replaced found it.
fn descends_from(model: &Model, mut parent: Option<u64>, root: u64) -> bool {
    while let Some(id) = parent {
        if id == root {
            return true;
        }
        parent = model.iter().flatten().find(|e| e.0 == id).and_then(|e| e.1);
    }
    false
}

fn delete(model: &mut Model, tree: &mut Tree<PLACES, { PLACES.div_ceil(64) }>, at: usize) {
    let Some((id, parent)) = model[at].take() else {
        return;
    };
    for entry in model.iter_mut().flatten() {
        if entry.1 == Some(id) {
            entry.1 = parent;
        }
    }
    tree.remove(at);
}

#[derive(Debug, Clone)]
enum Op {
    Root(usize),
    Derive(usize, usize),
    Move(usize, usize),
    Delete(usize),
    Revoke(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let at = 0..PLACES;
    prop_oneof![
        1 => at.clone().prop_map(Op::Root),
        6 => (at.clone(), at.clone()).prop_map(|(a, b)| Op::Derive(a, b)),
        2 => (at.clone(), at.clone()).prop_map(|(a, b)| Op::Move(a, b)),
        2 => at.clone().prop_map(Op::Delete),
        1 => at.prop_map(Op::Revoke),
    ]
}

proptest! {
    /// Whatever is derived, moved, deleted and revoked, the links agree with
    /// each other after every operation, and say what the model says.
    #[test]
    fn the_tree_matches_a_search_for_parents(ops in prop::collection::vec(op(), 0..200)) {
        let mut tree: Tree<PLACES, { PLACES.div_ceil(64) }> = Tree::new();
        let mut model: Model = [None; PLACES];
        for (n, op) in ops.into_iter().enumerate() {
            let id = n as u64 + 1;
            match op {
                Op::Root(at) => if model[at].is_none() {
                    model[at] = Some((id, None));
                    tree.insert(at, None);
                },
                Op::Derive(from, to) => if let (Some((parent, _)), None) = (model[from], model[to]) {
                    model[to] = Some((id, Some(parent)));
                    tree.insert(to, Some(from));
                },
                Op::Move(from, to) => if model[from].is_some() && (from == to || model[to].is_none()) {
                    let entry = model[from].take();
                    model[to] = entry;
                    tree.relocate(from, to);
                },
                Op::Delete(at) => delete(&mut model, &mut tree, at),
                Op::Revoke(at) => if let Some((root, _)) = model[at] {
                    let expect: Vec<bool> = model
                        .iter()
                        .map(|e| e.is_some_and(|e| descends_from(&model, e.1, root)))
                        .collect();
                    let top = tree.node(at).expect("a node");
                    let mut node = top;
                    loop {
                        let leaf = tree.leaf_below(node);
                        if leaf == top {
                            break;
                        }
                        let place = tree.at(leaf).expect("somewhere");
                        prop_assert!(expect[place], "a leaf that is not a descendant");
                        node = tree.parent(leaf).expect("below the root");
                        delete(&mut model, &mut tree, place);
                        tree.check();
                    }
                    for (place, gone) in expect.iter().enumerate() {
                        prop_assert!(!gone || model[place].is_none());
                    }
                    prop_assert!(model[at].is_some(), "the root survives");
                },
            }
            tree.check();
            for (at, entry) in model.iter().enumerate() {
                let node = tree.node(at);
                prop_assert_eq!(node.is_some(), entry.is_some());
                let (Some(node), Some((_, parent))) = (node, entry) else { continue };
                let got = tree.parent(node).and_then(|p| tree.at(p)).and_then(|p| model[p]);
                prop_assert_eq!(got.map(|e| e.0), *parent);
            }
        }
    }
}

#[test]
fn clearing_frees_every_node() {
    let mut tree: Tree<3, 1> = Tree::new();
    tree.insert(0, None);
    tree.insert(1, Some(0));
    tree.insert(2, Some(1));
    tree.clear();
    tree.check();
    for at in 0..3 {
        assert_eq!(tree.node(at), None);
        tree.insert(at, None);
    }
    tree.check();
}

/// Threads put roots at locations of their own at once (the shared calls do, each
/// in its own table): every one gets a node, and the tree is whole.
#[test]
fn roots_put_by_several_threads_at_once_each_get_a_node() {
    const CORES: usize = 4;
    const EACH: usize = if cfg!(miri) { 4 } else { 12 };
    const SLOTS: usize = CORES * EACH;
    let mut tree = Box::new(Tree::<SLOTS, { SLOTS.div_ceil(64) }>::new());
    std::thread::scope(|scope| {
        for core in 0..CORES {
            let tree = &*tree;
            scope.spawn(move || {
                for k in 0..EACH {
                    tree.insert_root(k * CORES + core);
                }
            });
        }
    });
    tree.check();
    // Then the exclusive holder removes them.
    for at in 0..SLOTS {
        tree.remove(at);
    }
    tree.check();
}
