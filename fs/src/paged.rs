//! A sorted map from keys to values that takes its memory in whole pages: what
//! a transaction holds (`fs.rs`).
//!
//! The program's heap hands a freed block under 2 KiB only to its own size
//! (`rt/src/blocks.rs`), and pages to whoever asks next. A transaction that
//! kept each key and value in a block of its own left blocks of every size
//! behind when it ended, and another of another kind could not use them: so
//! the heap grew past what was held, without a limit that followed from the
//! transactions' own. Here nothing a transaction keeps is in a small block.
//!
//! Records lie in order in leaves of one page each, a longer value in pages of
//! its own. Nothing is removed: a transaction only adds and replaces. Keys
//! that are only added leaves the leaves at least a third full on average,
//! whatever order they come in (less two records a leaf), and full where they
//! come in rising order. A record replaced by a shorter one leaves its room
//! behind: no leaves are merged.

use alloc::vec::Vec;
use core::ops::Bound;

/// A leaf, and the least a value kept apart takes.
const LEAF: usize = 4096;
/// The longest value kept in its record. With the longest key
/// ([`Paged::KEY_MOST`]) a record is under half a leaf, so a full leaf splits
/// into two that both have room.
const INLINE: usize = 1024;
/// The tag of a record whose value is kept apart: its value is the place.
const FAR: u8 = 0x80;
/// Before the key: its length and the value's, two bytes each, and the tag.
const HEAD: usize = 5;

#[derive(Debug, Default)]
pub(crate) struct Paged {
    /// Each with a capacity of [`LEAF`], none empty, in key order.
    leaves: Vec<Vec<u8>>,
    far: Vec<Vec<u8>>,
    /// The places of `far` whose value has been replaced by a short one, for
    /// the next long one.
    free: Vec<u32>,
    /// The capacities of `far`, together.
    far_bytes: usize,
    len: usize,
}

/// A record: its key, tag and value as they lie, and where the next starts.
fn record(leaf: &[u8], at: usize) -> (&[u8], u8, &[u8], usize) {
    let key = usize::from(u16::from_le_bytes([leaf[at], leaf[at + 1]]));
    let value = usize::from(u16::from_le_bytes([leaf[at + 2], leaf[at + 3]]));
    let start = at + HEAD;
    let end = start + key + value;
    (&leaf[start..start + key], leaf[at + 4], &leaf[start + key..end], end)
}

/// Where `key` is in `leaf`, or would be, and whether it is there.
fn place(leaf: &[u8], key: &[u8]) -> (usize, bool) {
    let mut at = 0;
    while at < leaf.len() {
        let (found, _, _, next) = record(leaf, at);
        if found >= key {
            return (at, found == key);
        }
        at = next;
    }
    (at, false)
}

impl Paged {
    /// The longest key it takes.
    pub(crate) const KEY_MOST: usize = 1000;

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes of the heap it holds in pages. The vectors of the pages'
    /// places are not counted: 24 bytes a page.
    pub(crate) fn held(&self) -> u64 {
        (self.leaves.len() * LEAF + self.far_bytes) as u64
    }

    /// The leaf `key` is in, or goes into.
    fn leaf(&self, key: &[u8]) -> usize {
        self.leaves.partition_point(|leaf| record(leaf, 0).0 <= key).saturating_sub(1)
    }

    fn value<'a>(&'a self, tag: u8, value: &'a [u8]) -> (u8, &'a [u8]) {
        if tag & FAR == 0 {
            return (tag, value);
        }
        (tag & !FAR, &self.far[far_place(value)])
    }

    pub(crate) fn get(&self, key: &[u8]) -> Option<(u8, &[u8])> {
        let leaf = self.leaves.get(self.leaf(key))?;
        let (at, found) = place(leaf, key);
        found.then(|| {
            let (_, tag, value, _) = record(leaf, at);
            self.value(tag, value)
        })
    }

    pub(crate) fn contains(&self, key: &[u8]) -> bool {
        self.get(key).is_some()
    }

    /// Puts `value` at `key` with a tag under 0x80, in the place of what was
    /// there. `true` if nothing was.
    pub(crate) fn insert(&mut self, key: &[u8], tag: u8, value: Vec<u8>) -> bool {
        assert!(key.len() <= Self::KEY_MOST && tag & FAR == 0, "no record of this kind");
        let index = self.leaf(key);
        if self.leaves.is_empty() {
            self.leaves.push(Vec::with_capacity(LEAF));
        }
        let (at, found) = place(&self.leaves[index], key);
        let (old_end, old_far) = if found {
            let (_, tag, value, next) = record(&self.leaves[index], at);
            (next, (tag & FAR != 0).then(|| far_place(value)))
        } else {
            (at, None)
        };
        let apart;
        let (tag, bytes): (u8, &[u8]) = if value.len() <= INLINE {
            if let Some(old) = old_far {
                self.far_bytes -= self.far[old].capacity().next_multiple_of(LEAF);
                self.far[old] = Vec::new();
                self.free.push(old as u32);
            }
            (tag, &value)
        } else {
            let mut value = value;
            // Whole pages, so that the heap takes it as a large block.
            value.reserve_exact(value.len().next_multiple_of(LEAF) - value.len());
            self.far_bytes += value.capacity().next_multiple_of(LEAF);
            let slot = match old_far {
                Some(old) => {
                    self.far_bytes -= self.far[old].capacity().next_multiple_of(LEAF);
                    self.far[old] = value;
                    old
                }
                None => match self.free.pop() {
                    Some(free) => {
                        self.far[free as usize] = value;
                        free as usize
                    }
                    None => {
                        self.far.push(value);
                        self.far.len() - 1
                    }
                },
            };
            apart = (slot as u32).to_le_bytes();
            (tag | FAR, &apart)
        };
        let mut new = Vec::with_capacity(HEAD + key.len() + bytes.len());
        new.extend_from_slice(&(key.len() as u16).to_le_bytes());
        new.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        new.push(tag);
        new.extend_from_slice(key);
        new.extend_from_slice(bytes);
        self.len += usize::from(!found);
        self.put(index, at, old_end, &new);
        !found
    }

    /// Replaces the bytes from `at` to `end` of a leaf with the record `new`,
    /// splitting the leaf if it has no room.
    fn put(&mut self, index: usize, at: usize, end: usize, new: &[u8]) {
        let leaf = &mut self.leaves[index];
        if leaf.len() - (end - at) + new.len() <= LEAF {
            leaf.splice(at..end, new.iter().copied());
            return;
        }
        // Past the end of a full leaf, which only a new key is: before the
        // first of the next, if that has room. So keys put in order fill their
        // pages, and keys that fall towards a full one share theirs.
        if at == leaf.len()
            && let Some(next) = self.leaves.get_mut(index + 1)
            && next.len() + new.len() <= LEAF
        {
            next.splice(0..0, new.iter().copied());
            return;
        }
        let leaf = &mut self.leaves[index];
        let mut right = Vec::with_capacity(LEAF);
        if at == leaf.len() {
            right.extend_from_slice(new);
            self.leaves.insert(index + 1, right);
            return;
        }
        // The first record goes left, and those after it that end before the
        // middle: the left one has at most half a leaf or one record, and
        // room for another.
        let mut split = 0;
        loop {
            let next = record(leaf, split).3;
            if split > 0 && next > leaf.len() / 2 {
                break;
            }
            split = next;
        }
        right.extend_from_slice(&leaf[split..]);
        leaf.truncate(split);
        if at < split || (at == split && end == at) {
            leaf.splice(at..end, new.iter().copied());
            self.leaves.insert(index + 1, right);
        } else {
            // It may split again: the right one is shorter than the whole was.
            self.leaves.insert(index + 1, right);
            self.put(index + 1, at - split, end - split, new);
        }
    }

    /// The records with keys from `low` to `high`, in order.
    pub(crate) fn range<'a>(&'a self, low: Bound<&[u8]>, high: Bound<&'a [u8]>) -> Range<'a> {
        let (leaf, at) = match low {
            Bound::Unbounded => (0, 0),
            Bound::Included(key) | Bound::Excluded(key) => {
                let index = self.leaf(key);
                let at = self.leaves.get(index).map_or(0, |leaf| {
                    let (at, found) = place(leaf, key);
                    if found && matches!(low, Bound::Excluded(_)) { record(leaf, at).3 } else { at }
                });
                (index, at)
            }
        };
        Range { map: self, leaf, at, high }
    }

    pub(crate) fn iter(&self) -> Range<'_> {
        self.range(Bound::Unbounded, Bound::Unbounded)
    }

    /// Every record, its key copied and its value taken: the pages of a leaf
    /// are given back when its last record has been.
    pub(crate) fn into_records(self) -> IntoRecords {
        let mut leaves = self.leaves;
        leaves.reverse();
        IntoRecords { leaves, far: self.far, at: 0 }
    }
}

fn far_place(value: &[u8]) -> usize {
    u32::from_le_bytes([value[0], value[1], value[2], value[3]]) as usize
}

pub(crate) struct Range<'a> {
    map: &'a Paged,
    leaf: usize,
    at: usize,
    high: Bound<&'a [u8]>,
}

impl<'a> Iterator for Range<'a> {
    type Item = (&'a [u8], u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let mut leaf = self.map.leaves.get(self.leaf)?;
        if self.at >= leaf.len() {
            self.leaf += 1;
            self.at = 0;
            leaf = self.map.leaves.get(self.leaf)?;
        }
        let (key, tag, value, next) = record(leaf, self.at);
        let within = match self.high {
            Bound::Unbounded => true,
            Bound::Included(high) => key <= high,
            Bound::Excluded(high) => key < high,
        };
        if !within {
            return None;
        }
        self.at = next;
        let (tag, value) = self.map.value(tag, value);
        Some((key, tag, value))
    }
}

pub(crate) struct IntoRecords {
    /// The last first.
    leaves: Vec<Vec<u8>>,
    far: Vec<Vec<u8>>,
    at: usize,
}

impl Iterator for IntoRecords {
    type Item = (Vec<u8>, u8, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        let leaf = self.leaves.last()?;
        let (key, tag, value, next) = record(leaf, self.at);
        let key = key.to_vec();
        let value = if tag & FAR == 0 { value.to_vec() } else { core::mem::take(&mut self.far[far_place(value)]) };
        if next >= leaf.len() {
            self.leaves.pop();
            self.at = 0;
        } else {
            self.at = next;
        }
        Some((key, tag & !FAR, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use proptest::prelude::*;

    fn key() -> impl Strategy<Value = Vec<u8>> {
        // Few different ones, so that they are replaced; long ones, so that
        // leaves split, also twice.
        (0..60u8, prop_oneof![Just(1usize), 2..30usize, 900..=Paged::KEY_MOST]).prop_map(|(n, len)| {
            let mut key = alloc::vec![n; 1];
            key.resize(len, n);
            key
        })
    }

    fn value() -> impl Strategy<Value = (u8, usize)> {
        (0..4u8, prop_oneof![Just(0usize), 1..40usize, 900..=INLINE, INLINE + 1..9000])
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(600))]
        #[test]
        fn like_a_tree_map(puts in proptest::collection::vec((key(), value()), 0..300), bounds in (key(), key())) {
            let mut paged = Paged::default();
            let mut model: BTreeMap<Vec<u8>, (u8, Vec<u8>)> = BTreeMap::new();
            let mut most_long = 0;
            for (n, (key, (tag, len))) in puts.into_iter().enumerate() {
                let value = alloc::vec![n as u8; len];
                let new = model.insert(key.clone(), (tag, value.clone())).is_none();
                prop_assert_eq!(paged.insert(&key, tag, value), new);
                prop_assert_eq!(paged.get(&key).map(|(t, v)| (t, v.to_vec())), model.get(&key).cloned());
                prop_assert_eq!(paged.len(), model.len());
                // No more places for long values than there ever were.
                most_long = most_long.max(model.values().filter(|(_, v)| v.len() > INLINE).count());
                prop_assert!(paged.far.len() <= most_long, "{} places for {most_long}", paged.far.len());
            }
            prop_assert!(paged.leaves.iter().all(|l| !l.is_empty() && l.len() <= LEAF && l.capacity() == LEAF));
            prop_assert!(paged.far.iter().all(|v| v.capacity() == 0 || v.capacity() >= LEAF));
            prop_assert_eq!(paged.far_bytes, paged.far.iter().map(|v| v.capacity().next_multiple_of(LEAF)).sum::<usize>());
            let all = |r: Range<'_>| r.map(|(k, t, v)| (k.to_vec(), (t, v.to_vec()))).collect::<Vec<_>>();
            let expected: Vec<_> = model.clone().into_iter().collect();
            prop_assert_eq!(&all(paged.iter()), &expected);
            let (mut low, mut high) = bounds;
            if low > high {
                core::mem::swap(&mut low, &mut high);
            }
            for from in [Bound::Included(&low[..]), Bound::Excluded(&low[..])] {
                let expected: Vec<_> = expected.iter().filter(|(k, _)| {
                    (if matches!(from, Bound::Included(_)) { *k >= low } else { *k > low }) && *k < high
                }).cloned().collect();
                prop_assert_eq!(all(paged.range(from, Bound::Excluded(&high[..]))), expected);
            }
            let taken: Vec<_> = paged.into_records().map(|(k, t, v)| (k, (t, v))).collect();
            prop_assert_eq!(taken, expected);
        }
    }

    /// The bytes the records of `paged` take in its leaves.
    fn lying(paged: &Paged) -> usize {
        paged.leaves.iter().map(Vec::len).sum()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]
        /// Short records that are only added, in runs that rise or fall: the
        /// leaves are a third full on average, at the least.
        #[test]
        fn leaves_are_a_third_full(runs in proptest::collection::vec((any::<u16>(), 1..400u16, any::<bool>(), 0..280usize), 1..12)) {
            let mut paged = Paged::default();
            const RECORD: usize = HEAD + 4 + 280;
            for (from, count, rising, len) in runs {
                for n in 0..count {
                    let at = if rising { from.saturating_add(n) } else { from.saturating_sub(n) };
                    let key = u32::from(at).to_be_bytes();
                    if !paged.contains(&key) {
                        paged.insert(&key, 0, alloc::vec![0; len]);
                    }
                }
                let leaves = paged.leaves.len();
                prop_assert!((leaves - 1) * ((LEAF - 2 * RECORD) / 3) <= lying(&paged), "{} bytes in {leaves} leaves", lying(&paged));
            }
        }
    }

    #[test]
    fn keys_that_fall_towards_a_full_leaf_share_leaves() {
        let mut paged = Paged::default();
        let put = |paged: &mut Paged, n: u64| {
            let mut key = [0; 9];
            key[1..].copy_from_slice(&n.to_be_bytes());
            paged.insert(&key, 0, Vec::new());
        };
        // A full leaf, and then keys above it, the highest first.
        for n in 0..292 {
            put(&mut paged, n);
        }
        for n in (1000..3000).rev() {
            put(&mut paged, n);
        }
        assert!(paged.leaves.len() <= 16, "{} leaves for {} bytes", paged.leaves.len(), lying(&paged));
    }

    #[test]
    fn a_value_that_is_long_and_short_by_turns_takes_one_place() {
        let mut paged = Paged::default();
        for _ in 0..1000 {
            paged.insert(b"a", 0, alloc::vec![1; INLINE + 1]);
            paged.insert(b"b", 0, alloc::vec![2; INLINE + 1]);
            paged.insert(b"a", 0, Vec::new());
            paged.insert(b"b", 0, alloc::vec![2; 1]);
        }
        assert_eq!(paged.far.len(), 2);
        assert_eq!(paged.held(), LEAF as u64);
    }

    #[test]
    fn keys_put_in_order_fill_their_pages() {
        let mut paged = Paged::default();
        for n in 0..10_000u32 {
            paged.insert(&n.to_be_bytes(), 0, Vec::new());
        }
        assert_eq!(paged.held(), (10_000usize.div_ceil(LEAF / (HEAD + 4)) * LEAF) as u64);
    }
}
