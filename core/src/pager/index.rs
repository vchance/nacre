//! A domain's regions by address (`docs/pager.md` section 2): a B+tree in
//! kernel frames, which the domain's budget pays for.
//!
//! A tree is at most `HEIGHT` frames high, so finding the region of an
//! address reads at most that many and allocates nothing: this is the fault
//! path. Leaves hold the regions, sorted by start; a frame above holds, for
//! each child, the lowest start under it, kept exact. A frame is split when an
//! insertion finds it full, and joined with a neighbour when the two fit in
//! one, so any two neighbours hold more than a frame's worth between them.
//! Everything an insertion could need is allocated before the tree is touched.

use super::{Refusal, Region};
use crate::arch::Arch;
use crate::frames::{Blank, FrameBox};

/// Regions in a leaf.
pub const LEAF: usize = 100;
/// Children of a frame above the leaves.
pub const INNER: usize = 250;
/// The most frames between the root and a region, both ends counted.
pub const HEIGHT: usize = 3;

/// The frames an insertion may need, one of each level at most.
pub struct Spares<A: Arch, const L: usize, const I: usize> {
    leaf: Option<FrameBox<A, Leaf<L>>>,
    middle: Option<FrameBox<A, Middle<A, L, I>>>,
    top: Option<FrameBox<A, Top<A, L, I>>>,
}

type Middle<A, const L: usize, const I: usize> = Inner<A, Leaf<L>, I>;
type Top<A, const L: usize, const I: usize> = Inner<A, Middle<A, L, I>, I>;

/// What a frame of any level does.
pub trait Node<A: Arch, const L: usize, const I: usize>: Blank + Sized {
    const CAPACITY: usize;
    fn len(&self) -> usize;
    /// The lowest start under it. It holds something.
    fn min(&self) -> usize;
    /// The region with the highest start at or below `address`.
    fn floor(&self, address: usize) -> Option<Region>;
    /// The lowest start above `address`.
    fn above(&self, address: usize) -> Option<usize>;
    /// How many frames are full, counting from the leaf that would take
    /// `start` upwards, and whether that is all of them up to this one.
    fn full_run(&self, start: usize) -> (usize, bool);
    /// The frame set aside for a neighbour of this one.
    fn spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>>;
    /// Puts `region` under it; the new right neighbour if it had to split.
    fn insert(&mut self, region: Region, spares: &mut Spares<A, L, I>)
    -> Option<FrameBox<A, Self>>;
    /// Takes the region at `start` out, adding to `freed` the frames that
    /// emptied or joined a neighbour.
    fn remove(&mut self, start: usize, freed: &mut usize) -> Option<Region>;
    /// Moves everything in `right`, which follows this one, to its end.
    fn absorb(&mut self, right: &mut Self);
}

pub struct Leaf<const L: usize> {
    len: usize,
    regions: [Option<Region>; L],
}

impl<const L: usize> Blank for Leaf<L> {
    const BLANK: Self = Leaf {
        len: 0,
        regions: [None; L],
    };
}

impl<const L: usize> Leaf<L> {
    fn start(&self, at: usize) -> usize {
        self.regions[at].expect("below len").start
    }

    /// How many regions start at or below `address`.
    fn before(&self, address: usize) -> usize {
        self.regions[..self.len].partition_point(|r| r.expect("below len").start <= address)
    }

    fn put(&mut self, at: usize, region: Region) {
        self.regions.copy_within(at..self.len, at + 1);
        self.regions[at] = Some(region);
        self.len += 1;
    }
}

impl<A: Arch, const L: usize, const I: usize> Node<A, L, I> for Leaf<L> {
    const CAPACITY: usize = L;

    fn len(&self) -> usize {
        self.len
    }

    fn min(&self) -> usize {
        self.start(0)
    }

    fn floor(&self, address: usize) -> Option<Region> {
        self.regions[self.before(address).checked_sub(1)?]
    }

    fn above(&self, address: usize) -> Option<usize> {
        let at = self.before(address);
        (at < self.len).then(|| self.start(at))
    }

    fn full_run(&self, _: usize) -> (usize, bool) {
        (usize::from(self.len == L), self.len == L)
    }

    fn spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>> {
        spares.leaf.take()
    }

    fn insert(
        &mut self,
        region: Region,
        spares: &mut Spares<A, L, I>,
    ) -> Option<FrameBox<A, Self>> {
        let at = self.before(region.start);
        if self.len < L {
            self.put(at, region);
            return None;
        }
        let mut right = <Self as Node<A, L, I>>::spare(spares).expect("set aside");
        let keep = L / 2;
        for k in keep..L {
            right.regions[k - keep] = self.regions[k].take();
        }
        (right.len, self.len) = (L - keep, keep);
        if at <= keep {
            self.put(at, region);
        } else {
            right.put(at - keep, region);
        }
        Some(right)
    }

    fn remove(&mut self, start: usize, _: &mut usize) -> Option<Region> {
        let at = self.before(start).checked_sub(1)?;
        let region = self.regions[at].filter(|r| r.start == start)?;
        self.regions.copy_within(at + 1..self.len, at);
        self.len -= 1;
        self.regions[self.len] = None;
        Some(region)
    }

    fn absorb(&mut self, right: &mut Self) {
        for k in 0..right.len {
            self.regions[self.len + k] = right.regions[k].take();
        }
        self.len += right.len;
        right.len = 0;
    }
}

/// A frame above others: `keys[k]` is the lowest start under `children[k]`.
pub struct Inner<A: Arch, C, const I: usize> {
    len: usize,
    keys: [usize; I],
    children: [Option<FrameBox<A, C>>; I],
}

impl<A: Arch, C, const I: usize> Blank for Inner<A, C, I> {
    const BLANK: Self = Inner {
        len: 0,
        keys: [0; I],
        children: [const { None }; I],
    };
}

impl<A: Arch, C, const I: usize> Inner<A, C, I> {
    /// How many children have a key at or below `address`.
    fn before(&self, address: usize) -> usize {
        self.keys[..self.len].partition_point(|&key| key <= address)
    }

    fn child(&self, at: usize) -> &C {
        self.children[at].as_deref().expect("below len")
    }

    fn put(&mut self, at: usize, key: usize, child: FrameBox<A, C>) {
        self.keys.copy_within(at..self.len, at + 1);
        self.keys[at] = key;
        self.children[at..=self.len].rotate_right(1);
        self.children[at] = Some(child);
        self.len += 1;
    }

    fn take(&mut self, at: usize) -> FrameBox<A, C> {
        let child = self.children[at].take().expect("below len");
        self.children[at..self.len].rotate_left(1);
        self.keys.copy_within(at + 1..self.len, at);
        self.len -= 1;
        child
    }
}

/// Joins children `at` and `at + 1` of `above` if one frame holds both.
fn join<A: Arch, C: Node<A, L, I>, const L: usize, const I: usize>(
    above: &mut Inner<A, C, I>,
    at: usize,
    freed: &mut usize,
) {
    if at + 1 >= above.len || above.child(at).len() + above.child(at + 1).len() > C::CAPACITY {
        return;
    }
    let mut right = above.take(at + 1);
    above.children[at]
        .as_mut()
        .expect("below len")
        .absorb(&mut right);
    *freed += 1;
}

/// Which spare is a frame of this type.
pub trait InnerSpare<A: Arch, const L: usize, const I: usize>: Sized {
    fn inner_spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>>;
}

impl<A: Arch, const L: usize, const I: usize> InnerSpare<A, L, I> for Middle<A, L, I> {
    fn inner_spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>> {
        spares.middle.take()
    }
}

impl<A: Arch, const L: usize, const I: usize> InnerSpare<A, L, I> for Top<A, L, I> {
    fn inner_spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>> {
        spares.top.take()
    }
}

impl<A: Arch, C: Node<A, L, I>, const L: usize, const I: usize> Node<A, L, I> for Inner<A, C, I>
where
    Self: InnerSpare<A, L, I>,
{
    const CAPACITY: usize = I;

    fn len(&self) -> usize {
        self.len
    }

    fn min(&self) -> usize {
        self.keys[0]
    }

    fn floor(&self, address: usize) -> Option<Region> {
        self.child(self.before(address).checked_sub(1)?)
            .floor(address)
    }

    fn above(&self, address: usize) -> Option<usize> {
        let at = self.before(address);
        let Some(under) = at.checked_sub(1) else {
            return Some(self.keys[0]);
        };
        self.child(under)
            .above(address)
            .or_else(|| (at < self.len).then(|| self.keys[at]))
    }

    fn full_run(&self, start: usize) -> (usize, bool) {
        let (run, all) = self
            .child(self.before(start).saturating_sub(1))
            .full_run(start);
        if all && self.len == I {
            (run + 1, true)
        } else {
            (run, false)
        }
    }

    fn spare(spares: &mut Spares<A, L, I>) -> Option<FrameBox<A, Self>> {
        Self::inner_spare(spares)
    }

    fn insert(
        &mut self,
        region: Region,
        spares: &mut Spares<A, L, I>,
    ) -> Option<FrameBox<A, Self>> {
        let at = self.before(region.start).saturating_sub(1);
        self.keys[at] = self.keys[at].min(region.start);
        let child = self.children[at].as_mut().expect("below len");
        let split = child.insert(region, spares)?;
        let (at, key) = (at + 1, split.min());
        if self.len < I {
            self.put(at, key, split);
            return None;
        }
        let mut right = Self::inner_spare(spares).expect("set aside");
        let keep = I / 2;
        for k in keep..I {
            right.keys[k - keep] = self.keys[k];
            right.children[k - keep] = self.children[k].take();
        }
        (right.len, self.len) = (I - keep, keep);
        if at <= keep {
            self.put(at, key, split);
        } else {
            right.put(at - keep, key, split);
        }
        Some(right)
    }

    fn remove(&mut self, start: usize, freed: &mut usize) -> Option<Region> {
        let at = self.before(start).checked_sub(1)?;
        let child = self.children[at].as_mut().expect("below len");
        let region = child.remove(start, freed)?;
        if child.len() == 0 {
            drop(self.take(at));
            *freed += 1;
        } else {
            self.keys[at] = child.min();
            // With the next, or what is now here with the one before.
            join::<A, C, L, I>(self, at, freed);
            if at > 0 {
                join::<A, C, L, I>(self, at - 1, freed);
            }
        }
        Some(region)
    }

    fn absorb(&mut self, right: &mut Self) {
        for k in 0..right.len {
            self.keys[self.len + k] = right.keys[k];
            self.children[self.len + k] = right.children[k].take();
        }
        self.len += right.len;
        right.len = 0;
    }
}

enum Root<A: Arch, const L: usize, const I: usize> {
    Empty,
    One(FrameBox<A, Leaf<L>>),
    Two(FrameBox<A, Middle<A, L, I>>),
    Three(FrameBox<A, Top<A, L, I>>),
}

/// The regions of one domain. Empty, it holds no frame.
pub struct Tree<A: Arch, const L: usize = LEAF, const I: usize = INNER> {
    root: Root<A, L, I>,
    frames: usize,
}

impl<A: Arch, const L: usize, const I: usize> Default for Tree<A, L, I> {
    fn default() -> Self {
        Self::new()
    }
}

/// The frame above the two halves of a root that split.
fn grown<A: Arch, C: Node<A, L, I>, const L: usize, const I: usize>(
    mut above: FrameBox<A, Inner<A, C, I>>,
    left: FrameBox<A, C>,
    right: FrameBox<A, C>,
) -> FrameBox<A, Inner<A, C, I>> {
    let (low, high) = (left.min(), right.min());
    above.put(0, low, left);
    above.put(1, high, right);
    above
}

impl<A: Arch, const L: usize, const I: usize> Tree<A, L, I> {
    const SPLITS: () = assert!(L >= 2 && I >= 4, "each half of a split must keep something");

    pub const fn new() -> Self {
        Tree {
            root: Root::Empty,
            frames: 0,
        }
    }

    /// The frames it holds.
    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.root, Root::Empty)
    }

    /// The region with the highest start at or below `address`: at most
    /// `HEIGHT` frames are read.
    pub fn floor(&self, address: usize) -> Option<Region> {
        match &self.root {
            Root::Empty => None,
            Root::One(n) => Node::<A, L, I>::floor(&**n, address),
            Root::Two(n) => n.floor(address),
            Root::Three(n) => n.floor(address),
        }
    }

    /// The lowest start above `address`.
    pub fn above(&self, address: usize) -> Option<usize> {
        match &self.root {
            Root::Empty => None,
            Root::One(n) => Node::<A, L, I>::above(&**n, address),
            Root::Two(n) => n.above(address),
            Root::Three(n) => n.above(address),
        }
    }

    /// How many new frames inserting at `start` takes; `Full` if the tree
    /// would have to grow past `HEIGHT`.
    pub fn needs(&self, start: usize) -> Result<usize, Refusal> {
        let (height, (run, all)) = match &self.root {
            Root::Empty => return Ok(1),
            Root::One(n) => (1, Node::<A, L, I>::full_run(&**n, start)),
            Root::Two(n) => (2, n.full_run(start)),
            Root::Three(n) => (3, n.full_run(start)),
        };
        match all {
            true if height == HEIGHT => Err(Refusal::Full),
            // A new root too.
            true => Ok(run + 1),
            false => Ok(run),
        }
    }

    /// Puts in `region`, whose start no region has. `NoMemory`, with nothing
    /// changed, if the frames it `needs` cannot be had.
    pub fn insert(&mut self, region: Region) -> Result<(), Refusal> {
        let () = Self::SPLITS;
        let needs = self.needs(region.start)?;
        // One frame of each of the first `needs` levels: a neighbour for each
        // that splits, and the root above them if there is to be one.
        let mut spares = Spares::<A, L, I> {
            leaf: None,
            middle: None,
            top: None,
        };
        if needs >= 1 {
            spares.leaf = Some(FrameBox::blank().ok_or(Refusal::NoMemory)?);
        }
        if needs >= 2 {
            spares.middle = Some(FrameBox::blank().ok_or(Refusal::NoMemory)?);
        }
        if needs >= 3 {
            spares.top = Some(FrameBox::blank().ok_or(Refusal::NoMemory)?);
        }
        self.root = match core::mem::replace(&mut self.root, Root::Empty) {
            Root::Empty => {
                let mut leaf = spares.leaf.take().expect("set aside");
                leaf.put(0, region);
                Root::One(leaf)
            }
            Root::One(mut n) => match Node::<A, L, I>::insert(&mut *n, region, &mut spares) {
                None => Root::One(n),
                Some(right) => {
                    let above = spares.middle.take().expect("set aside");
                    Root::Two(grown::<A, _, L, I>(above, n, right))
                }
            },
            Root::Two(mut n) => match n.insert(region, &mut spares) {
                None => Root::Two(n),
                Some(right) => {
                    let above = spares.top.take().expect("set aside");
                    Root::Three(grown::<A, _, L, I>(above, n, right))
                }
            },
            Root::Three(mut n) => {
                let split = n.insert(region, &mut spares);
                assert!(split.is_none(), "a full tree was refused");
                Root::Three(n)
            }
        };
        debug_assert!(
            spares.leaf.is_none() && spares.middle.is_none() && spares.top.is_none(),
            "a frame set aside was not needed"
        );
        self.frames += needs;
        Ok(())
    }

    /// Takes out the region that starts at `start`, and says how many frames
    /// that let go of.
    pub fn remove(&mut self, start: usize) -> Option<(Region, usize)> {
        let mut freed = 0;
        let region = match &mut self.root {
            Root::Empty => None,
            Root::One(n) => Node::<A, L, I>::remove(&mut **n, start, &mut freed),
            Root::Two(n) => n.remove(start, &mut freed),
            Root::Three(n) => n.remove(start, &mut freed),
        }?;
        // A root with one child, or nothing, goes.
        loop {
            self.root = match core::mem::replace(&mut self.root, Root::Empty) {
                Root::One(n) if n.len == 0 => Root::Empty,
                Root::Two(mut n) if n.len == 1 => Root::One(n.take(0)),
                Root::Three(mut n) if n.len == 1 => Root::Two(n.take(0)),
                root => {
                    self.root = root;
                    break;
                }
            };
            freed += 1;
        }
        self.frames -= freed;
        Some((region, freed))
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::cap::ObjectId;
    use crate::fake::{Fake, World};
    use crate::mm::{Kind, PAGE};
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn region(n: usize) -> Region {
        Region {
            start: n * PAGE,
            pages: 1,
            ceiling: Kind::Data,
            deadline: 0,
            object: ObjectId::new(n, 1),
        }
    }

    fn agree<const L: usize, const I: usize>(
        tree: &Tree<Fake, L, I>,
        model: &BTreeMap<usize, Region>,
        address: usize,
    ) {
        let floor = model.range(..=address).next_back().map(|(_, r)| *r);
        assert_eq!(tree.floor(address), floor, "floor of {address:#x}");
        let above = model.range(address + 1..).next().map(|(&s, _)| s);
        assert_eq!(tree.above(address), above, "above {address:#x}");
    }

    #[test]
    fn the_frames_of_the_real_sizes_fit_and_split() {
        let _world = World::new(64);
        let mut tree = Tree::<Fake>::new();
        for n in 1..=LEAF {
            tree.insert(region(2 * n)).unwrap();
        }
        assert_eq!(tree.frames(), 1);
        assert_eq!(tree.needs(PAGE), Ok(2));
        tree.insert(region(1)).unwrap();
        assert_eq!(tree.frames(), 3);
        for n in (1..=LEAF).map(|n| 2 * n).chain([1]) {
            assert_eq!(tree.floor(n * PAGE + 7), Some(region(n)));
            tree.remove(n * PAGE).unwrap();
        }
        assert_eq!((tree.frames(), tree.is_empty()), (0, true));
    }

    #[test]
    fn a_tree_three_high_is_full_and_a_frame_short_changes_nothing() {
        let _world = World::new(64);
        let mut tree = Tree::<Fake, 2, 4>::new();
        let mut n = 0;
        while tree.needs(n * PAGE).is_ok() {
            tree.insert(region(n)).unwrap();
            n += 1;
        }
        assert_eq!(tree.insert(region(n)), Err(Refusal::Full));
        assert_eq!(tree.floor(usize::MAX), Some(region(n - 1)));
        for k in 0..n {
            assert_eq!(tree.remove(k * PAGE).unwrap().0, region(k));
        }
        assert_eq!(tree.frames(), 0);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 256 }))]

        #[test]
        fn a_tree_agrees_with_a_map(steps in prop::collection::vec((any::<bool>(), 0usize..80), 0..400)) {
            let _world = World::new(128);
            let mut tree = Tree::<Fake, 2, 4>::new();
            let mut model = BTreeMap::new();
            for (insert, n) in steps {
                let at = n * PAGE;
                if !insert {
                    let was = model.remove(&at);
                    prop_assert_eq!(tree.remove(at).map(|(r, _)| r), was);
                } else if !model.contains_key(&at) {
                    let before = tree.frames();
                    match tree.needs(at) {
                        Ok(needs) => {
                            tree.insert(region(n)).unwrap();
                            prop_assert_eq!(tree.frames(), before + needs);
                            model.insert(at, region(n));
                        }
                        Err(refusal) => prop_assert_eq!(tree.insert(region(n)), Err(refusal)),
                    }
                }
                for probe in [at, at + 1, at.saturating_sub(1), 0, 41 * PAGE] {
                    agree(&tree, &model, probe);
                }
            }
            for &at in model.keys() {
                prop_assert!(tree.remove(at).is_some());
            }
            prop_assert_eq!(tree.frames(), 0);
        }
    }
}
