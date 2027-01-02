//! The copy-on-write B+tree.
//!
//! A tree in memory is its root link. A link is either a pointer to a node on
//! the disk, which is never changed, or a node in memory that the next
//! checkpoint will write. Changing an item replaces the links on its path by
//! nodes in memory: each takes a new address then, and the pointer it replaces
//! goes on the `freed` list for the owner to dispose of (the dead list for a
//! volume, the waiting list for the pool tree). `flush` writes the nodes in
//! memory, children first, and the tree is pointers again.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{
    Items, KEY_MAX, KIND_NODE, LEVEL_MAX, NODE, NODE_BLOCKS, NODE_HEADER, NodeImage, Pointer, VALUE_MAX,
    inner_item_size, leaf_item_size,
};
use crate::store::Store;

#[derive(Clone, Debug)]
pub(crate) enum Link {
    Disk(Pointer),
    Mem(Box<Node>),
}

#[derive(Clone, Debug)]
pub(crate) enum Body {
    Leaf(Vec<(Vec<u8>, Vec<u8>)>),
    Inner(Vec<(Vec<u8>, Link)>),
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub level: u8,
    /// Where it will be written (a node in memory) or where it is.
    pub address: u64,
    pub body: Body,
    /// Bytes it takes when encoded.
    pub size: usize,
}

impl Node {
    pub fn from_image(image: NodeImage, address: u64) -> Self {
        let (body, size) = match image.items {
            Items::Leaf(items) => {
                let size = items.iter().map(|(k, v)| leaf_item_size(k, v)).sum::<usize>();
                (Body::Leaf(items), size)
            }
            Items::Inner(items) => {
                let size = items.iter().map(|(k, _)| inner_item_size(k)).sum::<usize>();
                (
                    Body::Inner(items.into_iter().map(|(k, p)| (k, Link::Disk(p))).collect()),
                    size,
                )
            }
        };
        Self {
            level: image.level,
            address,
            body,
            size: NODE_HEADER + size,
        }
    }

    /// An upper bound on the heap this node takes as the cache holds it: its
    /// keys and values, each in a block of its own, the list of them, and the
    /// node's own block and place in the cache.
    pub fn held(&self) -> usize {
        let items = match &self.body {
            Body::Leaf(items) => {
                items.capacity() * size_of::<(Vec<u8>, Vec<u8>)>()
                    + items.iter().map(|(k, v)| block(k.capacity()) + block(v.capacity())).sum::<usize>()
            }
            Body::Inner(children) => {
                children.capacity() * size_of::<(Vec<u8>, Link)>()
                    + children.iter().map(|(k, _)| block(k.capacity())).sum::<usize>()
            }
        };
        block(items) + 256
    }

    /// [`Self::held`] of this node and of every one below it that is in
    /// memory only.
    fn held_below(&self) -> usize {
        let below = match &self.body {
            Body::Leaf(_) => 0,
            Body::Inner(children) => children
                .iter()
                .map(|(_, link)| match link {
                    Link::Mem(child) => child.held_below(),
                    Link::Disk(_) => 0,
                })
                .sum(),
        };
        self.held() + below
    }

    fn is_empty(&self) -> bool {
        match &self.body {
            Body::Leaf(items) => items.is_empty(),
            Body::Inner(children) => children.is_empty(),
        }
    }

    fn first_key(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Leaf(items) => items.first().map(|i| &i.0[..]),
            Body::Inner(children) => children.first().map(|c| &c.0[..]),
        }
    }
}

/// The child a key belongs under: the last whose key is not above it, or the
/// first.
pub(crate) fn child_index(children: &[(Vec<u8>, Link)], key: &[u8]) -> usize {
    match children.binary_search_by(|c| c.0.as_slice().cmp(key)) {
        Ok(i) => i,
        Err(0) => 0,
        Err(i) => i - 1,
    }
}

pub(crate) struct Tree {
    pub root: Link,
    /// `TREE_POOL` or `TREE_VOLUME`: written in every node, checked on read.
    pub kind: u8,
    /// Pointers this tree no longer uses, for the owner to dispose of.
    pub freed: Vec<Pointer>,
    /// While set, deleting does not remove or merge nodes (format note,
    /// section 8).
    pub frozen: bool,
}

type Split = Option<(Vec<u8>, Box<Node>)>;

/// What the program's heap gives for `bytes`: a power of two from 16 bytes to
/// 2 KiB, else whole pages.
pub(crate) const fn block(bytes: usize) -> usize {
    match bytes {
        0 => 0,
        1..=2048 => {
            if bytes < 16 { 16 } else { bytes.next_power_of_two() }
        }
        _ => bytes.next_multiple_of(4096),
    }
}

impl Tree {
    /// The memory of the nodes changed and not yet written.
    pub fn held(&self) -> usize {
        match &self.root {
            Link::Mem(node) => node.held_below(),
            Link::Disk(_) => 0,
        }
    }

    /// The tree a pointer names.
    pub fn open(root: Pointer, kind: u8) -> Self {
        Self {
            root: Link::Disk(root),
            kind,
            freed: Vec::new(),
            frozen: false,
        }
    }

    /// A tree with nothing in it: one empty leaf, in memory.
    pub fn empty<D: BlockDevice>(st: &mut Store<D>, kind: u8) -> Result<Self, Error> {
        let address = st.alloc_node()?;
        Ok(Self {
            root: Link::Mem(Box::new(Node {
                level: 0,
                address,
                body: Body::Leaf(Vec::new()),
                size: NODE_HEADER,
            })),
            kind,
            freed: Vec::new(),
            frozen: false,
        })
    }

    /// The value of `key`.
    pub fn get<D: BlockDevice>(&self, st: &mut Store<D>, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        fn find<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            let held: Arc<Node>;
            let node: &Node = match link {
                Link::Mem(node) => node,
                Link::Disk(pointer) => {
                    held = st.load(pointer, kind)?;
                    &held
                }
            };
            match &node.body {
                Body::Leaf(items) => Ok(items
                    .binary_search_by(|i| i.0.as_slice().cmp(key))
                    .ok()
                    .map(|i| items[i].1.clone())),
                Body::Inner(children) if children.is_empty() => Ok(None),
                Body::Inner(children) => find(&children[child_index(children, key)].1, st, kind, key),
            }
        }
        find(&self.root, st, self.kind, key)
    }

    /// The last item whose key is not above `key`, if it is not below `low`.
    #[allow(clippy::type_complexity)]
    pub fn last_up_to<D: BlockDevice>(&self, st: &mut Store<D>, key: &[u8], low: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>, Error> {
        fn find<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8, key: &[u8], low: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>, Error> {
            let held: Arc<Node>;
            let node: &Node = match link {
                Link::Mem(node) => node,
                Link::Disk(pointer) => {
                    held = st.load(pointer, kind)?;
                    &held
                }
            };
            match &node.body {
                Body::Leaf(items) => {
                    let after = items.partition_point(|i| i.0.as_slice() <= key);
                    Ok(after.checked_sub(1).map(|i| items[i].clone()).filter(|i| i.0.as_slice() >= low))
                }
                Body::Inner(children) if children.is_empty() => Ok(None),
                Body::Inner(children) => {
                    // The child for the key may hold none that is not above it:
                    // a leaf may be empty.
                    for (first, child) in children[..=child_index(children, key)].iter().rev() {
                        let found = find(child, st, kind, key, low)?;
                        if found.is_some() || first.as_slice() <= low {
                            return Ok(found);
                        }
                    }
                    Ok(None)
                }
            }
        }
        find(&self.root, st, self.kind, key, low)
    }

    /// Copies up to `most` nodes that lie at `places`, and those above them, to
    /// new places, as a change of them would. Whether any was there. An error
    /// means that nothing was changed.
    pub fn move_off<D: BlockDevice>(&mut self, st: &mut Store<D>, places: &core::ops::Range<u64>, most: u64) -> Result<bool, Error> {
        fn any<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8, places: &core::ops::Range<u64>) -> Result<bool, Error> {
            let under = |st: &mut Store<D>, node: &Node| {
                let Body::Inner(children) = &node.body else { return Ok(false) };
                for (_, child) in children {
                    if any(child, st, kind, places)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            match link {
                Link::Mem(node) => under(st, node),
                Link::Disk(pointer) if places.contains(&pointer.address) => Ok(true),
                Link::Disk(pointer) if pointer.level == 0 => Ok(false),
                Link::Disk(pointer) => {
                    let node = st.load(pointer, kind)?;
                    under(st, &node)
                }
            }
        }
        fn off<D: BlockDevice>(
            link: &mut Link,
            st: &mut Store<D>,
            kind: u8,
            freed: &mut Vec<Pointer>,
            places: &core::ops::Range<u64>,
            left: &mut u64,
        ) -> Result<(), Error> {
            if *left == 0 || !any(link, st, kind, places)? {
                return Ok(());
            }
            let one = u64::from(matches!(link, Link::Disk(_)));
            let node = Tree::thaw(link, st, kind, freed)?;
            *left -= one;
            if let Body::Inner(children) = &mut node.body {
                for (_, child) in children {
                    off(child, st, kind, freed, places, left)?;
                }
            }
            Ok(())
        }
        // Reads what `off` copies, in its order.
        fn read<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8, places: &core::ops::Range<u64>, left: &mut u64) -> Result<(), Error> {
            if *left == 0 || !any(link, st, kind, places)? {
                return Ok(());
            }
            let held: Arc<Node>;
            let node: &Node = match link {
                Link::Mem(node) => node,
                Link::Disk(pointer) => {
                    held = st.load(pointer, kind)?;
                    *left -= 1;
                    &held
                }
            };
            if let Body::Inner(children) = &node.body {
                for (_, child) in children {
                    read(child, st, kind, places, left)?;
                }
            }
            Ok(())
        }
        let mut left = most;
        read(&self.root, st, self.kind, places, &mut left)?;
        left = most;
        match off(&mut self.root, st, self.kind, &mut self.freed, places, &mut left) {
            // One that read a moment ago does not now, and the cache has let it
            // go. What was copied until then is a change like any other.
            Err(_) if left != most => Ok(true),
            done => done.map(|()| left != most),
        }
    }

    /// How many leaves may hold a key of `[low, high)`. Reads interior nodes
    /// only.
    pub fn leaves<D: BlockDevice>(&self, st: &mut Store<D>, low: &[u8], high: &[u8]) -> Result<u64, Error> {
        fn count<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8, low: &[u8], high: &[u8]) -> Result<u64, Error> {
            let held: Arc<Node>;
            let node: &Node = match link {
                Link::Mem(node) => node,
                Link::Disk(pointer) if pointer.level == 0 => return Ok(1),
                Link::Disk(pointer) => {
                    held = st.load(pointer, kind)?;
                    &held
                }
            };
            let Body::Inner(children) = &node.body else { return Ok(1) };
            let mut total = 0;
            if !children.is_empty() {
                let start = child_index(children, low);
                for (i, (first, child)) in children.iter().enumerate().skip(start) {
                    if i > start && first.as_slice() >= high {
                        break;
                    }
                    total += count(child, st, kind, low, high)?;
                }
            }
            Ok(total)
        }
        count(&self.root, st, self.kind, low, high)
    }

    /// Calls `visit` with every item whose key is in `[low, high)`, in order,
    /// until it answers false. No `high` means to the end.
    pub fn scan<D: BlockDevice>(
        &self,
        st: &mut Store<D>,
        low: &[u8],
        high: Option<&[u8]>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), Error> {
        fn walk<D: BlockDevice>(
            link: &Link,
            st: &mut Store<D>,
            kind: u8,
            low: &[u8],
            high: Option<&[u8]>,
            visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
        ) -> Result<bool, Error> {
            let held: Arc<Node>;
            let node: &Node = match link {
                Link::Mem(node) => node,
                Link::Disk(pointer) => {
                    held = st.load(pointer, kind)?;
                    &held
                }
            };
            match &node.body {
                Body::Leaf(items) => {
                    let start = items.partition_point(|i| i.0.as_slice() < low);
                    for (key, value) in &items[start..] {
                        if high.is_some_and(|h| key.as_slice() >= h) || !visit(key, value) {
                            return Ok(false);
                        }
                    }
                }
                Body::Inner(children) => {
                    let start = child_index(children, low);
                    for (i, (key, child)) in children.iter().enumerate().skip(start) {
                        if i > start && high.is_some_and(|h| key.as_slice() >= h) {
                            return Ok(false);
                        }
                        if !walk(child, st, kind, low, high, visit)? {
                            return Ok(false);
                        }
                    }
                }
            }
            Ok(true)
        }
        walk(&self.root, st, self.kind, low, high, visit).map(|_| ())
    }

    /// Every item with a key in `[low, high)`.
    #[allow(clippy::type_complexity)]
    pub fn range<D: BlockDevice>(
        &self,
        st: &mut Store<D>,
        low: &[u8],
        high: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let mut out = Vec::new();
        self.scan(st, low, high, &mut |k, v| {
            out.push((k.to_vec(), v.to_vec()));
            true
        })?;
        Ok(out)
    }

    /// Makes a link a node in memory, at a new address.
    fn thaw<'a, D: BlockDevice>(
        link: &'a mut Link,
        st: &mut Store<D>,
        kind: u8,
        freed: &mut Vec<Pointer>,
    ) -> Result<&'a mut Node, Error> {
        if let Link::Disk(pointer) = link {
            let node = st.load(pointer, kind)?;
            // Written early by this checkpoint: no root names its place, so it
            // is written there again, and nothing is freed.
            let address = if st.writing == Some(pointer.birth) {
                pointer.address
            } else {
                let address = st.alloc_node()?;
                freed.push(*pointer);
                address
            };
            st.held += 1;
            let mut node = (*node).clone();
            node.address = address;
            *link = Link::Mem(Box::new(node));
        }
        match link {
            Link::Mem(node) => Ok(node),
            Link::Disk(_) => Err(Error::Corrupt("tree")),
        }
    }

    fn split<D: BlockDevice>(node: &mut Node, st: &mut Store<D>) -> Result<(Vec<u8>, Box<Node>), Error> {
        let address = st.alloc_node()?;
        st.held += 1;
        let half = (node.size - NODE_HEADER) / 2;
        let mut left = 0;
        let (body, moved) = match &mut node.body {
            Body::Leaf(items) => {
                let mut at = 0;
                while at + 1 < items.len() && (left < half || at == 0) {
                    left += leaf_item_size(&items[at].0, &items[at].1);
                    at += 1;
                }
                (Body::Leaf(items.split_off(at)), node.size - NODE_HEADER - left)
            }
            Body::Inner(children) => {
                let mut at = 0;
                while at + 1 < children.len() && (left < half || at == 0) {
                    left += inner_item_size(&children[at].0);
                    at += 1;
                }
                (Body::Inner(children.split_off(at)), node.size - NODE_HEADER - left)
            }
        };
        node.size = NODE_HEADER + left;
        let right = Box::new(Node {
            level: node.level,
            address,
            body,
            size: NODE_HEADER + moved,
        });
        let key = right.first_key().ok_or(Error::Corrupt("tree"))?.to_vec();
        Ok((key, right))
    }

    fn insert<D: BlockDevice>(
        node: &mut Node,
        st: &mut Store<D>,
        kind: u8,
        freed: &mut Vec<Pointer>,
        key: &[u8],
        value: Vec<u8>,
        old: &mut Option<Vec<u8>>,
    ) -> Result<Split, Error> {
        match &mut node.body {
            Body::Leaf(items) => match items.binary_search_by(|i| i.0.as_slice().cmp(key)) {
                Ok(i) => {
                    node.size = node.size - items[i].1.len() + value.len();
                    *old = Some(core::mem::replace(&mut items[i].1, value));
                }
                Err(i) => {
                    node.size += leaf_item_size(key, &value);
                    items.insert(i, (key.to_vec(), value));
                }
            },
            Body::Inner(children) => {
                if children.is_empty() {
                    return Err(Error::Corrupt("tree"));
                }
                let i = child_index(children, key);
                let child = Self::thaw(&mut children[i].1, st, kind, freed)?;
                if let Some((separator, right)) = Self::insert(child, st, kind, freed, key, value, old)? {
                    node.size += inner_item_size(&separator);
                    children.insert(i + 1, (separator, Link::Mem(right)));
                }
            }
        }
        if node.size > NODE {
            return Self::split(node, st).map(Some);
        }
        Ok(None)
    }

    /// Sets `key` to `value`. Answers the value it had.
    pub fn put<D: BlockDevice>(&mut self, st: &mut Store<D>, key: &[u8], value: Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
        if key.is_empty() || key.len() > KEY_MAX || value.len() > VALUE_MAX {
            return Err(Error::TooLarge);
        }
        let mut old = None;
        let root = Self::thaw(&mut self.root, st, self.kind, &mut self.freed)?;
        if let Some((separator, right)) = Self::insert(root, st, self.kind, &mut self.freed, key, value, &mut old)? {
            if root.level >= LEVEL_MAX {
                return Err(Error::TooLarge);
            }
            let address = st.alloc_node()?;
            st.held += 1;
            let first = root.first_key().ok_or(Error::Corrupt("tree"))?.to_vec();
            let size = NODE_HEADER + inner_item_size(&first) + inner_item_size(&separator);
            let above = Link::Mem(Box::new(Node {
                level: root.level + 1,
                address,
                body: Body::Inner(Vec::new()),
                size,
            }));
            let below = core::mem::replace(&mut self.root, above);
            if let Link::Mem(node) = &mut self.root {
                node.body = Body::Inner(vec![(first, below), (separator, Link::Mem(right))]);
            }
        }
        Ok(old)
    }

    /// The encoded size of the node under a link, without changing it.
    fn size_of<D: BlockDevice>(link: &Link, st: &mut Store<D>, kind: u8) -> Result<usize, Error> {
        Ok(match link {
            Link::Mem(node) => node.size,
            Link::Disk(pointer) => st.load(pointer, kind)?.size,
        })
    }

    fn remove<D: BlockDevice>(
        node: &mut Node,
        st: &mut Store<D>,
        kind: u8,
        freed: &mut Vec<Pointer>,
        frozen: bool,
        key: &[u8],
        old: &mut Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let Body::Inner(children) = &mut node.body else {
            if let Body::Leaf(items) = &mut node.body {
                if let Ok(i) = items.binary_search_by(|i| i.0.as_slice().cmp(key)) {
                    let (k, v) = items.remove(i);
                    node.size -= leaf_item_size(&k, &v);
                    *old = Some(v);
                }
            }
            return Ok(());
        };
        if children.is_empty() {
            return Ok(());
        }
        let i = child_index(children, key);
        let child = Self::thaw(&mut children[i].1, st, kind, freed)?;
        Self::remove(child, st, kind, freed, frozen, key, old)?;
        if frozen {
            return Ok(());
        }
        if child.is_empty() {
            let address = child.address;
            let (k, _) = children.remove(i);
            node.size -= inner_item_size(&k);
            st.space.release(address, NODE_BLOCKS)?;
            return Ok(());
        }
        let small = child.size;
        if small >= NODE / 4 || children.len() < 2 {
            return Ok(());
        }
        // Merge with a neighbour under this parent if the two fit in three
        // quarters of a node.
        let (left, right) = if i + 1 < children.len() { (i, i + 1) } else { (i - 1, i) };
        let other = if left == i { right } else { left };
        let other_size = Self::size_of(&children[other].1, st, kind)?;
        if small + other_size - NODE_HEADER > NODE / 4 * 3 {
            return Ok(());
        }
        Self::thaw(&mut children[other].1, st, kind, freed)?;
        let (k, link) = children.remove(right);
        node.size -= inner_item_size(&k);
        let (Link::Mem(mut from), Link::Mem(into)) = (link, &mut children[left].1) else {
            return Err(Error::Corrupt("tree"));
        };
        match (&mut into.body, &mut from.body) {
            (Body::Leaf(a), Body::Leaf(b)) => a.append(b),
            (Body::Inner(a), Body::Inner(b)) => {
                // The first key of a node need not be a lower bound of its
                // first subtree; the key its parent held for it is. Once it
                // is no longer first it must be one.
                if let Some(first) = b.first_mut() {
                    from.size = from.size + k.len() - first.0.len();
                    first.0 = k;
                }
                a.append(b);
            }
            _ => return Err(Error::Corrupt("tree")),
        }
        into.size += from.size - NODE_HEADER;
        st.space.release(from.address, NODE_BLOCKS)?;
        Ok(())
    }

    /// Removes `key`. Answers the value it had.
    pub fn delete<D: BlockDevice>(&mut self, st: &mut Store<D>, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        // Nothing is made dirty for a key that is not there.
        if self.get(st, key)?.is_none() {
            return Ok(None);
        }
        let mut old = None;
        let frozen = self.frozen;
        let root = Self::thaw(&mut self.root, st, self.kind, &mut self.freed)?;
        Self::remove(root, st, self.kind, &mut self.freed, frozen, key, &mut old)?;
        if frozen {
            return Ok(old);
        }
        // A root with no child becomes an empty leaf; a root with one child
        // gives way to it.
        loop {
            let Link::Mem(root) = &mut self.root else { break };
            let Body::Inner(children) = &mut root.body else { break };
            match children.len() {
                0 => {
                    root.body = Body::Leaf(Vec::new());
                    root.level = 0;
                    root.size = NODE_HEADER;
                    break;
                }
                1 => {
                    let address = root.address;
                    let Some((_, only)) = children.pop() else { break };
                    self.root = only;
                    st.space.release(address, NODE_BLOCKS)?;
                }
                _ => break,
            }
        }
        Ok(old)
    }

    /// Writes every node in memory, children first, as born at `birth`.
    /// Answers the root's pointer and how many nodes were written.
    pub fn flush<D: BlockDevice>(&mut self, st: &mut Store<D>, birth: u64) -> Result<(Pointer, u64), Error> {
        fn write<D: BlockDevice>(link: &mut Link, st: &mut Store<D>, kind: u8, birth: u64, count: &mut u64) -> Result<Pointer, Error> {
            let node = match link {
                Link::Disk(pointer) => return Ok(*pointer),
                Link::Mem(node) => node,
            };
            let items = match &mut node.body {
                Body::Leaf(items) => Items::Leaf(items.clone()),
                Body::Inner(children) => {
                    let mut out = Vec::with_capacity(children.len());
                    for (key, child) in children.iter_mut() {
                        out.push((key.clone(), write(child, st, kind, birth, count)?));
                    }
                    Items::Inner(out)
                }
            };
            let image = NodeImage {
                level: node.level,
                tree: kind,
                birth,
                items,
            };
            let bytes = image.encode().ok_or(Error::Corrupt("a node does not fit"))?;
            let hash = st.write_run(node.address, &bytes)?;
            let pointer = Pointer {
                address: node.address,
                length: NODE as u32,
                hash,
                birth,
                kind: KIND_NODE,
                level: node.level,
            };
            st.remember(&pointer, Arc::new(Node::from_image(image, pointer.address)));
            *link = Link::Disk(pointer);
            *count += 1;
            Ok(pointer)
        }
        let mut count = 0;
        let pointer = write(&mut self.root, st, self.kind, birth, &mut count)?;
        Ok((pointer, count))
    }

    /// Nodes in memory: what a flush would write.
    pub fn dirty_nodes(&self) -> u64 {
        fn count(link: &Link) -> u64 {
            match link {
                Link::Disk(_) => 0,
                Link::Mem(node) => match &node.body {
                    Body::Leaf(_) => 1,
                    Body::Inner(children) => 1 + children.iter().map(|c| count(&c.1)).sum::<u64>(),
                },
            }
        }
        count(&self.root)
    }

    /// Adds to `below` the nodes on the disk that a change of `key` would
    /// copy, the root apart, and answers whether the root is one.
    pub fn path<D: BlockDevice>(&self, st: &mut Store<D>, key: &[u8], below: &mut BTreeSet<u64>) -> Result<bool, Error> {
        fn under<D: BlockDevice>(
            node: &Node,
            st: &mut Store<D>,
            kind: u8,
            key: &[u8],
            below: &mut BTreeSet<u64>,
        ) -> Result<(), Error> {
            let Body::Inner(children) = &node.body else { return Ok(()) };
            if children.is_empty() {
                return Ok(());
            }
            match &children[child_index(children, key)].1 {
                Link::Mem(child) => under(child, st, kind, key, below),
                Link::Disk(pointer) => {
                    below.insert(pointer.address);
                    // A leaf is counted without being read.
                    if pointer.level == 0 {
                        return Ok(());
                    }
                    let child = st.load(pointer, kind)?;
                    under(&child, st, kind, key, below)
                }
            }
        }
        match &self.root {
            Link::Mem(node) => under(node, st, self.kind, key, below).map(|()| false),
            Link::Disk(pointer) => {
                let node = st.load(pointer, self.kind)?;
                under(&node, st, self.kind, key, below).map(|()| true)
            }
        }
    }

    /// How many nodes are written and stay when every item in `doomed`, a
    /// sorted list of ranges from a key up to but not with another, is
    /// deleted: the root apart, the nodes on the disk above such an item,
    /// except leaves that hold nothing else and so go.
    pub fn kept<D: BlockDevice>(&self, st: &mut Store<D>, doomed: &[(Vec<u8>, Vec<u8>)]) -> Result<u64, Error> {
        fn under<D: BlockDevice>(
            node: &Node,
            st: &mut Store<D>,
            kind: u8,
            doomed: &[(Vec<u8>, Vec<u8>)],
        ) -> Result<u64, Error> {
            let Body::Inner(children) = &node.body else { return Ok(0) };
            let mut kept = 0;
            for (i, (first, link)) in children.iter().enumerate() {
                // The first child also takes what is before its key.
                let from = if i == 0 { None } else { Some(first) };
                let to = children.get(i + 1).map(|next| &next.0);
                // The first range that does not end before the child.
                let at = doomed.partition_point(|(_, high)| from.is_some_and(|from| high <= from));
                if !doomed.get(at).is_some_and(|(low, _)| to.is_none_or(|to| low < to)) {
                    continue;
                }
                match link {
                    Link::Mem(child) => kept += under(child, st, kind, doomed)?,
                    Link::Disk(pointer) => {
                        let child = st.load(pointer, kind)?;
                        let stays = match &child.body {
                            Body::Leaf(items) => items.iter().any(|(key, _)| {
                                let at = doomed.partition_point(|(_, high)| high <= key);
                                !doomed.get(at).is_some_and(|(low, _)| low <= key)
                            }),
                            Body::Inner(_) => true,
                        };
                        kept += u64::from(stays) + under(&child, st, kind, doomed)?;
                    }
                }
            }
            Ok(kept)
        }
        match &self.root {
            Link::Mem(node) => under(node, st, self.kind, doomed),
            Link::Disk(pointer) => {
                let node = st.load(pointer, self.kind)?;
                Ok(1 + under(&node, st, self.kind, doomed)?)
            }
        }
    }

    /// The root's level plus one.
    /// How many nodes the tree has. Reads its interior nodes, not its
    /// leaves.
    pub fn nodes<D: BlockDevice>(&self, st: &mut Store<D>) -> Result<u64, Error> {
        fn count<D: BlockDevice>(st: &mut Store<D>, kind: u8, link: &Link) -> Result<u64, Error> {
            let children = |st: &mut Store<D>, node: &Node| -> Result<u64, Error> {
                let mut total = 1;
                if let Body::Inner(children) = &node.body {
                    for (_, child) in children {
                        total += count(st, kind, child)?;
                    }
                }
                Ok(total)
            };
            match link {
                Link::Mem(node) => children(st, node),
                Link::Disk(pointer) if pointer.level == 0 => Ok(1),
                Link::Disk(pointer) => {
                    let node = st.load(pointer, kind)?;
                    children(st, &node)
                }
            }
        }
        count(st, self.kind, &self.root)
    }

    pub fn height(&self) -> u64 {
        1 + u64::from(match &self.root {
            Link::Disk(pointer) => pointer.level,
            Link::Mem(node) => node.level,
        })
    }
}

/// A place in a tree that is all on the disk: before an item, or before a
/// subtree not yet entered.
struct Cursor {
    root: Option<Pointer>,
    stack: Vec<(Arc<Node>, usize)>,
    kind: u8,
}

impl Cursor {
    fn settle(&mut self) {
        while let Some((node, at)) = self.stack.last() {
            let length = match &node.body {
                Body::Leaf(items) => items.len(),
                Body::Inner(children) => children.len(),
            };
            if *at < length {
                break;
            }
            self.stack.pop();
            if let Some(above) = self.stack.last_mut() {
                above.1 += 1;
            }
        }
    }

    /// The subtree the cursor is about to enter, if it is before one.
    fn subtree(&self) -> Option<Pointer> {
        if self.root.is_some() {
            return self.root;
        }
        let (node, at) = self.stack.last()?;
        match &node.body {
            Body::Inner(children) => match children.get(*at)?.1 {
                Link::Disk(pointer) => Some(pointer),
                Link::Mem(_) => None,
            },
            Body::Leaf(_) => None,
        }
    }

    /// Whether the subtree the cursor is before holds no key of `[low, high)`,
    /// as far as its parent says.
    fn outside(&self, low: &[u8], high: Option<&[u8]>) -> bool {
        let Some((node, at)) = self.stack.last() else {
            return false;
        };
        let Body::Inner(children) = &node.body else {
            return false;
        };
        // A child holds the keys from its separator, but for the first, up to
        // the next one.
        let ends_before = children.get(at + 1).is_some_and(|(next, _)| next.as_slice() <= low);
        let begins_after = *at > 0 && high.is_some_and(|high| children.get(*at).is_some_and(|(first, _)| first.as_slice() >= high));
        ends_before || begins_after
    }

    fn enter<D: BlockDevice>(&mut self, st: &mut Store<D>, pointer: &Pointer) -> Result<(), Error> {
        let node = st.load(pointer, self.kind)?;
        self.root = None;
        self.stack.push((node, 0));
        self.settle();
        Ok(())
    }

    fn skip(&mut self) {
        if self.root.take().is_none() {
            if let Some(top) = self.stack.last_mut() {
                top.1 += 1;
            }
        }
        self.settle();
    }

    fn item(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let (node, at) = self.stack.last()?;
        match &node.body {
            Body::Leaf(items) => items.get(*at).cloned(),
            Body::Inner(_) => None,
        }
    }
}

/// Calls `emit` with every key whose value differs between the trees at
/// `old` and `new`, in key order: the key, its value in `old`, its value in
/// `new`. Subtrees the two share are not read, so the cost follows the size
/// of the difference (`docs/filesystem.md` 6.2).
pub(crate) fn diff<D: BlockDevice>(
    st: &mut Store<D>,
    kind: u8,
    old: Pointer,
    new: Pointer,
    emit: &mut dyn FnMut(&[u8], Option<&[u8]>, Option<&[u8]>),
) -> Result<(), Error> {
    diff_within(st, kind, old, new, &[], None, u64::MAX, &mut |k, before, after| {
        emit(k, before, after);
        true
    })
    .map(drop)
}

/// [`diff`] of the keys in `[low, high)` only, until `emit` answers false.
/// Subtrees wholly outside are not read either. Once it has read the drive
/// `reads` times it stops at the next key it compares and answers that key:
/// every one up to it has been compared, whether it differed or not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn diff_within<D: BlockDevice>(
    st: &mut Store<D>,
    kind: u8,
    old: Pointer,
    new: Pointer,
    low: &[u8],
    high: Option<&[u8]>,
    reads: u64,
    emit: &mut dyn FnMut(&[u8], Option<&[u8]>, Option<&[u8]>) -> bool,
) -> Result<Option<Vec<u8>>, Error> {
    let start = st.reads;
    let inside = |k: &[u8]| k >= low && high.is_none_or(|high| k < high);
    let mut a = Cursor {
        root: Some(old),
        stack: Vec::new(),
        kind,
    };
    let mut b = Cursor {
        root: Some(new),
        stack: Vec::new(),
        kind,
    };
    loop {
        if a.outside(low, high) {
            a.skip();
            continue;
        }
        if b.outside(low, high) {
            b.skip();
            continue;
        }
        match (a.subtree(), b.subtree()) {
            (Some(pa), Some(pb)) => {
                if pa.address == pb.address && pa.hash == pb.hash {
                    a.skip();
                    b.skip();
                } else {
                    if pa.level >= pb.level {
                        a.enter(st, &pa)?;
                    }
                    if pb.level >= pa.level {
                        b.enter(st, &pb)?;
                    }
                }
                continue;
            }
            (Some(pa), None) => {
                a.enter(st, &pa)?;
                continue;
            }
            (None, Some(pb)) => {
                b.enter(st, &pb)?;
                continue;
            }
            (None, None) => {}
        }
        let mut more = true;
        // The key this step compares, if it is one of those asked for.
        let mut reached = None;
        let mut say = |k: &[u8], before: Option<&[u8]>, after: Option<&[u8]>| {
            if inside(k) && before != after {
                more = emit(k, before, after);
            }
        };
        let mut compared = |k: Vec<u8>| {
            if inside(&k) {
                reached = Some(k);
            }
        };
        match (a.item(), b.item()) {
            (None, None) => return Ok(None),
            (Some((k, v)), None) => {
                say(&k, Some(&v), None);
                compared(k);
                a.skip();
            }
            (None, Some((k, v))) => {
                say(&k, None, Some(&v));
                compared(k);
                b.skip();
            }
            (Some((ka, va)), Some((kb, vb))) => match ka.cmp(&kb) {
                core::cmp::Ordering::Less => {
                    say(&ka, Some(&va), None);
                    compared(ka);
                    a.skip();
                }
                core::cmp::Ordering::Greater => {
                    say(&kb, None, Some(&vb));
                    compared(kb);
                    b.skip();
                }
                core::cmp::Ordering::Equal => {
                    say(&ka, Some(&va), Some(&vb));
                    compared(ka);
                    a.skip();
                    b.skip();
                }
            },
        }
        if !more {
            return Ok(None);
        }
        if st.reads - start >= reads && reached.is_some() {
            return Ok(reached);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::format::{Geometry, TREE_VOLUME};
    use alloc::collections::BTreeMap;
    use proptest::prelude::*;

    fn store(blocks: u64) -> Store<MemDevice> {
        let geo = Geometry::new(blocks).unwrap();
        let mut st = crate::store::store_of(alloc::vec![crate::store::one_part(MemDevice::new(blocks), geo)]);
        st.space.release(geo.first, geo.data_blocks()).unwrap();
        st
    }

    /// Frees what the tree no longer uses at once: these tests keep no
    /// history. A pool lets such blocks wait for later checkpoints, so none
    /// can be written again while its first write is still queued; here the
    /// queue goes out first instead.
    fn settle(tree: &mut Tree, st: &mut Store<MemDevice>, seen: &mut u64) {
        if !tree.freed.is_empty() {
            st.drain().unwrap();
        }
        for pointer in tree.freed.drain(..) {
            st.space.release(pointer.address, pointer.blocks()).unwrap();
            *seen += 1;
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Put(u16, usize),
        Delete(u16),
        Flush,
        Reopen,
    }

    fn key(n: u16) -> Vec<u8> {
        // Long keys so that a few hundred items make several levels.
        let mut key = n.to_be_bytes().to_vec();
        key.resize(2 + usize::from(n % 200), b'k');
        key
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]
        #[test]
        fn like_a_map(ops in proptest::collection::vec(prop_oneof![
            6 => (0u16..600, 0usize..3000).prop_map(|(k, v)| Op::Put(k, v)),
            3 => (0u16..600).prop_map(Op::Delete),
            1 => Just(Op::Flush),
            1 => Just(Op::Reopen),
        ], 1..400)) {
            let mut st = store(4096);
            let total = st.space.free_blocks;
            let mut tree = Tree::empty(&mut st, TREE_VOLUME).unwrap();
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            let mut birth = 1;
            let mut freed = 0;
            for op in ops {
                match op {
                    Op::Put(k, v) => {
                        let value = vec![k as u8; v];
                        let old = tree.put(&mut st, &key(k), value.clone()).unwrap();
                        prop_assert_eq!(old, model.insert(key(k), value));
                    }
                    Op::Delete(k) => {
                        let old = tree.delete(&mut st, &key(k)).unwrap();
                        prop_assert_eq!(old, model.remove(&key(k)));
                    }
                    Op::Flush => {
                        tree.flush(&mut st, birth).unwrap();
                        birth += 1;
                    }
                    Op::Reopen => {
                        let (pointer, _) = tree.flush(&mut st, birth).unwrap();
                        birth += 1;
                        settle(&mut tree, &mut st, &mut freed);
                        tree = Tree::open(pointer, TREE_VOLUME);
                    }
                }
                settle(&mut tree, &mut st, &mut freed);
            }
            let all = tree.range(&mut st, &[0], None).unwrap();
            prop_assert_eq!(all, model.clone().into_iter().collect::<Vec<_>>());
            for (k, v) in &model {
                let got = tree.get(&mut st, k).unwrap();
                prop_assert_eq!(got.as_ref(), Some(v));
            }
            // A range in the middle.
            let (low, high) = (key(100), key(400));
            let some = tree.range(&mut st, &low, Some(&high)).unwrap();
            prop_assert_eq!(some, model.range(low.clone()..high.clone()).map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>());
            // Every block is free or a node of the tree.
            let (_, written) = tree.flush(&mut st, birth).unwrap();
            let _ = written;
            let mut nodes = 0;
            fn count(link: &Link, st: &mut Store<MemDevice>, nodes: &mut u64) {
                let Link::Disk(pointer) = link else { panic!("flushed") };
                *nodes += 1;
                let node = st.load(pointer, TREE_VOLUME).unwrap();
                if let Body::Inner(children) = &node.body {
                    for (_, child) in children {
                        count(child, st, nodes);
                    }
                }
            }
            settle(&mut tree, &mut st, &mut freed);
            count(&tree.root, &mut st, &mut nodes);
            prop_assert_eq!(st.space.free_blocks + nodes * NODE_BLOCKS, total);
        }
    }

    #[test]
    fn deep_tree_and_back() {
        let mut st = store(8192);
        let mut tree = Tree::empty(&mut st, TREE_VOLUME).unwrap();
        let mut seen = 0;
        for n in 0..3000u32 {
            let mut k = n.to_be_bytes().to_vec();
            k.resize(200, 1);
            tree.put(&mut st, &k, vec![7; 900]).unwrap();
        }
        assert!(tree.height() >= 3);
        tree.flush(&mut st, 1).unwrap();
        for n in 0..3000u32 {
            let mut k = n.to_be_bytes().to_vec();
            k.resize(200, 1);
            assert_eq!(tree.delete(&mut st, &k).unwrap(), Some(vec![7; 900]));
            settle(&mut tree, &mut st, &mut seen);
        }
        assert_eq!(tree.height(), 1);
        assert_eq!(tree.dirty_nodes(), 1);
        assert_eq!(st.space.free_blocks + NODE_BLOCKS, st.data_blocks());
    }
}
