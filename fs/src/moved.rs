//! The table of moved blocks (`docs/filesystem-format.md` 5.4): what a pointer's
//! address names may lie at the own place of another address, its new place.
//!
//! The table can be long, so it is not held in memory: it is read from the pool's
//! tree as the last root has it, and only what changed since is held, until the
//! next checkpoint writes that. The nodes it is read from stay as they are until
//! three roots later, so it can be read while that checkpoint is being made.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{PartEntry, PartState, Pointer, TREE_POOL, key, key_numbers, table};
use crate::store::Store;
use crate::tree::Tree;

/// An item of the table: what the addresses from `at` name lies at the own
/// places of those from `place`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub at: u64,
    pub place: u64,
    pub count: u64,
}

impl Item {
    fn end(&self) -> u64 {
        self.at + self.count
    }

    /// The item's value in the tree.
    pub fn encode(place: u64, count: u64) -> Vec<u8> {
        [place.to_le_bytes(), count.to_le_bytes()].concat()
    }

    /// Reads an item. Where its runs lie is [`Store::item`]'s to judge.
    pub fn decode(k: &[u8], v: &[u8]) -> Result<Self, Error> {
        let bad = Error::Corrupt("moved table");
        let ([at], rest) = key_numbers::<1>(k)?;
        let (place, count) = v.split_at_checked(8).ok_or(bad)?;
        let number = |bytes: &[u8]| <[u8; 8]>::try_from(bytes).map(u64::from_le_bytes).map_err(|_| bad);
        let item = Self { at, place: number(place)?, count: number(count)? };
        let fits = |from: u64| from.checked_add(item.count).is_some();
        if !rest.is_empty() || item.count == 0 || !fits(item.at) || !fits(item.place) {
            return Err(bad);
        }
        Ok(item)
    }
}

/// What there is of the table in memory.
#[derive(Default)]
pub(crate) struct Moved {
    /// The pool's tree as the last root has it, if that has any item.
    written: Option<Pointer>,
    /// The items there that are gone or are not what they were.
    hidden: BTreeSet<u64>,
    /// The items made since: where they lie, and how many blocks.
    made: BTreeMap<u64, (u64, u64)>,
    /// The sums that the next root has.
    pub blocks: u64,
    pub entries: u64,
    /// The nodes of that tree which the next checkpoint writes anew because of
    /// what changed.
    paths: BTreeSet<u64>,
}

impl Moved {
    /// As a root has it.
    pub fn of(tree: Pointer, blocks: u64, entries: u64) -> Self {
        Self { written: (entries != 0).then_some(tree), blocks, entries, ..Self::default() }
    }

    /// The next root is written, and has all that changed.
    pub fn settled(&mut self, tree: Pointer) {
        *self = Self::of(tree, self.blocks, self.entries);
    }

    /// How many items have changed since the last root.
    pub fn changes(&self) -> usize {
        self.hidden.len() + self.made.len()
    }

    /// How many nodes of the pool's tree the next checkpoint writes for them:
    /// those on the way to one, and what they make grow.
    pub fn nodes(&self) -> u64 {
        /// An item, its key and lengths, in leaves that are half full.
        const LEAF: u64 = crate::format::NODE as u64 / 2 / 29;
        self.paths.len() as u64 + (self.made.len() as u64).div_ceil(LEAF)
    }

    /// What changed, for the checkpoint that writes it: each item's first
    /// address, and its value, or `None` if it goes.
    pub fn changed(&self) -> Vec<(u64, Option<Vec<u8>>)> {
        let gone = self.hidden.iter().filter(|at| !self.made.contains_key(at)).map(|&at| (at, None));
        gone.chain(self.made.iter().map(|(&at, &(place, count))| (at, Some(Item::encode(place, count))))).collect()
    }
}

fn item_key(at: u64) -> Vec<u8> {
    key(table::MOVED, &[at], &[])
}

/// A run of addresses, and where it lies: at its own place, or elsewhere.
pub(crate) type Piece = (u64, u64, Option<u64>);

impl<D: BlockDevice> Store<D> {
    /// The part that an address is of, of those the root knows.
    pub fn part_of(&self, address: u64) -> Option<&PartEntry> {
        self.table.iter().find(|part| (part.first..part.first + part.blocks).contains(&address))
    }

    /// Whether the table has to be asked about `address`.
    pub fn may_be_moved(&self, address: u64) -> bool {
        self.moved.entries != 0 && self.part_of(address).is_none_or(|part| part.held != 0)
    }

    /// An item, if it says what one may.
    fn item(&self, k: &[u8], v: &[u8]) -> Result<Item, Error> {
        let item = Item::decode(k, v)?;
        let whole = |part: &PartEntry, from: u64| from >= part.first && from + item.count <= part.first + part.blocks;
        let place = self.table.iter().find(|part| whole(part, item.place));
        let there = place.is_some_and(|part| matches!(part.state, PartState::InUse | PartState::Leaving));
        // Of one part, or of none that the root knows.
        let end = item.at + item.count;
        let one = self.table.iter().all(|part| whole(part, item.at) || end <= part.first || item.at >= part.first + part.blocks);
        if there && one { Ok(item) } else { Err(Error::Corrupt("moved table")) }
    }

    /// The item that `address` is in.
    pub fn covering(&mut self, address: u64) -> Result<Option<Item>, Error> {
        if let Some(tree) = self.moved.written {
            let found = Tree::open(tree, TREE_POOL).last_up_to(self, &item_key(address), &[table::MOVED])?;
            let item = found.map(|(k, v)| self.item(&k, &v)).transpose()?;
            // Items do not overlap: no earlier one there can have it.
            if let Some(item) = item.filter(|item| address < item.end() && !self.moved.hidden.contains(&item.at)) {
                return Ok(Some(item));
            }
        }
        let made = self.moved.made.range(..=address).next_back();
        Ok(made.map(|(&at, &(place, count))| Item { at, place, count }).filter(|item| address < item.end()))
    }

    /// The first item that begins at `address` or after it.
    pub fn next_item(&mut self, address: u64) -> Result<Option<Item>, Error> {
        let mut found = None;
        if let Some(tree) = self.moved.written {
            let hidden = core::mem::take(&mut self.moved.hidden);
            let read = Tree::open(tree, TREE_POOL).scan(self, &item_key(address), Some(&[table::MOVED + 1]), &mut |k, v| {
                let passed = key_numbers::<1>(k).is_ok_and(|([at], _)| hidden.contains(&at));
                if !passed {
                    found = Some((k.to_vec(), v.to_vec()));
                }
                passed
            });
            self.moved.hidden = hidden;
            read?;
        }
        let written = found.map(|(k, v)| self.item(&k, &v)).transpose()?;
        let made = self.moved.made.range(address..).next().map(|(&at, &(place, count))| Item { at, place, count });
        Ok(written.into_iter().chain(made).min_by_key(|item| item.at))
    }

    /// Cuts a run into pieces that each lie at their own places or together
    /// elsewhere. Whoever names the run must be a kept commit: an address of a
    /// part that has gone is in the table, or something is damaged.
    pub fn split(&mut self, address: u64, blocks: u64) -> Result<Vec<Piece>, Error> {
        let end = address.checked_add(blocks).filter(|&end| end > address).ok_or(Error::Corrupt("pointer"))?;
        let part = self.part_of(address).copied();
        // On one part as a whole, or on one that has gone.
        let whole = match &part {
            Some(part) => end <= part.first + part.blocks,
            None => self.part_of(end - 1).is_none(),
        };
        if !whole {
            return Err(Error::Corrupt("pointer outside the data area"));
        }
        let stays = part.is_some_and(|part| matches!(part.state, PartState::InUse | PartState::Leaving));
        let mut pieces = Vec::new();
        let mut at = address;
        while at < end {
            let piece = match self.covering(at)? {
                Some(item) => (at, item.end().min(end) - at, Some(item.place + (at - item.at))),
                None if stays => {
                    let next = self.next_item(at)?.map_or(end, |item| item.at.min(end));
                    (at, next - at, None)
                }
                None => return Err(Error::Corrupt("a block of a part that has left was not moved")),
            };
            at += piece.1;
            pieces.push(piece);
        }
        Ok(pieces)
    }

    /// Where a run lies: the addresses whose own places hold it, in its order.
    pub fn resolve(&mut self, address: u64, blocks: u64) -> Result<Vec<(u64, u64)>, Error> {
        let mut places: Vec<(u64, u64)> = Vec::new();
        for (at, count, place) in self.split(address, blocks)? {
            let place = place.unwrap_or(at);
            match places.last_mut().filter(|last| last.0 + last.1 == place) {
                Some(last) => last.1 += count,
                None => places.push((place, count)),
            }
        }
        Ok(places)
    }

    /// Counts the nodes that a change of the item at `at` writes anew.
    fn note_path(&mut self, at: u64) -> Result<(), Error> {
        if let Some(tree) = self.moved.written {
            let mut paths = core::mem::take(&mut self.moved.paths);
            let read = Tree::open(tree, TREE_POOL).path(self, &item_key(at), &mut paths);
            self.moved.paths = paths;
            read?;
        }
        Ok(())
    }

    fn take_item(&mut self, item: &Item) -> Result<(), Error> {
        if self.moved.made.remove(&item.at).is_none() {
            self.moved.hidden.insert(item.at);
        }
        self.moved.entries = self.moved.entries.checked_sub(1).ok_or(Error::Corrupt("moved table"))?;
        self.note_path(item.at)
    }

    fn put_item(&mut self, item: Item) -> Result<(), Error> {
        self.moved.made.insert(item.at, (item.place, item.count));
        self.moved.entries += 1;
        self.note_path(item.at)
    }

    /// The held blocks of the part that `at` is of, if the root knows it.
    fn count_held(&mut self, at: u64, change: impl FnOnce(u64) -> Option<u64>) -> Result<(), Error> {
        if let Some(part) = self.table.iter_mut().find(|part| (part.first..part.first + part.blocks).contains(&at)) {
            part.held = change(part.held).filter(|&held| held <= part.blocks).ok_or(Error::Corrupt("moved table"))?;
        }
        Ok(())
    }

    /// The `count` blocks from `at` on, which lie together elsewhere, are moved
    /// no longer: their item goes, or is cut. Nothing is said of the places.
    pub fn unset_moved(&mut self, at: u64, count: u64) -> Result<(), Error> {
        let item = self.covering(at)?.filter(|item| at + count <= item.end()).ok_or(Error::Corrupt("moved table"))?;
        self.take_item(&item)?;
        if item.at < at {
            self.put_item(Item { count: at - item.at, ..item })?;
        }
        let end = at + count;
        if end < item.end() {
            self.put_item(Item { at: end, place: item.place + (end - item.at), count: item.end() - end })?;
        }
        self.moved.blocks = self.moved.blocks.checked_sub(count).ok_or(Error::Corrupt("moved table"))?;
        self.count_held(at, |held| held.checked_sub(count))
    }

    /// The `count` blocks from `at` on, none of which is moved, lie from `place`
    /// on now. Joined with the items beside them where both runs go on: parts
    /// do not touch, so that never joins two parts.
    pub fn set_moved(&mut self, at: u64, place: u64, count: u64) -> Result<(), Error> {
        let mut item = Item { at, place, count };
        if let Some(before) = self.covering(at - 1)?
            && before.end() == at
            && before.place + before.count == place
        {
            self.take_item(&before)?;
            item = Item { count: before.count + item.count, ..before };
        }
        if let Some(after) = self.covering(at + count)?
            && after.place == place + count
        {
            self.take_item(&after)?;
            item.count += after.count;
        }
        self.put_item(item)?;
        self.moved.blocks += count;
        self.count_held(at, |held| held.checked_add(count))
    }
}
