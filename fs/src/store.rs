//! The device as the trees see it: verified runs of blocks, an allocator, and
//! a cache of clean nodes named by their pointers.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::blake3;
use crate::device::{BLOCK, BlockDevice};
use crate::format::{Geometry, Hash, KEY_MAX, KIND_NODE, NODE, NodeImage, Pointer};
use crate::tree::Node;

/// Free space and blocks waiting for reuse (format note, section 8), with a
/// record of which entries changed since they were last written to the pool
/// tree.
#[derive(Default)]
pub(crate) struct Space {
    pub total: u64,
    free: BTreeMap<u64, u64>,
    pub free_blocks: u64,
    waiting: BTreeMap<(u64, u64), u64>,
    pub waiting_blocks: u64,
    cursor: u64,
    touched_free: BTreeSet<u64>,
    touched_waiting: BTreeSet<(u64, u64)>,
}

impl Space {
    pub fn new(total: u64) -> Self {
        Self {
            total,
            ..Self::default()
        }
    }

    fn in_range(&self, start: u64, count: u64) -> Result<u64, Error> {
        match start.checked_add(count) {
            Some(end) if count > 0 && end <= self.total => Ok(end),
            _ => Err(Error::Corrupt("block run outside the data area")),
        }
    }

    /// Takes `count` adjoining free blocks: the first run large enough at or
    /// after where the last allocation ended, then from the start.
    pub fn alloc(&mut self, count: u64) -> Option<u64> {
        let fits = |&(_, &length): &(&u64, &u64)| length >= count;
        let (&start, &length) = self
            .free
            .range(self.cursor..)
            .find(fits)
            .or_else(|| self.free.range(..self.cursor).find(fits))?;
        self.free.remove(&start);
        self.touched_free.insert(start);
        if length > count {
            self.free.insert(start + count, length - count);
            self.touched_free.insert(start + count);
        }
        self.cursor = start + count;
        self.free_blocks -= count;
        Some(start)
    }

    /// Whether `start` is already free or waiting. Conversion must not defer
    /// such a block again.
    pub(crate) fn is_available(&self, start: u64) -> bool {
        let free = self
            .free
            .range(..=start)
            .next_back()
            .is_some_and(|(&s, &len)| start < s.saturating_add(len));
        free || self.waiting.iter().any(|(&(_, s), &len)| s <= start && start < s.saturating_add(len))
    }

    /// Whether `want` runs of `size` blocks can be cut from the free runs.
    /// If so, any `want` allocations of at most `size` blocks succeed,
    /// whatever runs they are taken from: one allocation takes at most one
    /// such place away.
    pub fn slots(&self, size: u64, want: u64) -> bool {
        let mut found = 0;
        let size = size.max(1);
        for (_, &length) in self.free.range(self.cursor..).chain(self.free.range(..self.cursor)) {
            found += length / size;
            if found >= want {
                return true;
            }
        }
        found >= want
    }

    /// Makes blocks free now. For blocks nothing was written to, and for
    /// waiting runs whose time has come.
    pub fn release(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.range(..=start).next_back().map(|(&s, &l)| (s, l));
        let after = self.free.range(start..).next().map(|(&s, &l)| (s, l));
        if before.is_some_and(|(s, l)| s + l > start) || after.is_some_and(|(s, _)| s < end) {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        let mut first = start;
        let mut length = count;
        if let Some((s, l)) = before.filter(|&(s, l)| s + l == start) {
            self.free.remove(&s);
            first = s;
            length += l;
        }
        if let Some((s, l)) = after.filter(|&(s, _)| s == end) {
            self.free.remove(&s);
            self.touched_free.insert(s);
            length += l;
        }
        self.free.insert(first, length);
        self.touched_free.insert(first);
        self.free_blocks += count;
        Ok(())
    }

    /// Puts blocks freed while making checkpoint `sequence` on the waiting
    /// list.
    pub fn defer(&mut self, sequence: u64, start: u64, count: u64) -> Result<(), Error> {
        self.in_range(start, count)?;
        if self.waiting.insert((sequence, start), count).is_some() {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        self.touched_waiting.insert((sequence, start));
        self.waiting_blocks += count;
        Ok(())
    }

    /// Frees the runs that have waited since checkpoint `upto` or earlier.
    pub fn mature(&mut self, upto: u64) -> Result<(), Error> {
        while let Some((&(sequence, start), &count)) = self.waiting.iter().next() {
            if sequence > upto {
                break;
            }
            self.waiting.remove(&(sequence, start));
            self.touched_waiting.insert((sequence, start));
            self.waiting_blocks -= count;
            self.release(start, count)?;
        }
        Ok(())
    }

    /// Entries that changed since the last call, with what they are now.
    #[allow(clippy::type_complexity)]
    pub fn take_touched(&mut self) -> (Vec<(u64, Option<u64>)>, Vec<((u64, u64), Option<u64>)>) {
        let free = core::mem::take(&mut self.touched_free);
        let waiting = core::mem::take(&mut self.touched_waiting);
        (
            free.into_iter().map(|k| (k, self.free.get(&k).copied())).collect(),
            waiting.into_iter().map(|k| (k, self.waiting.get(&k).copied())).collect(),
        )
    }

    pub fn untouched(&self) -> bool {
        self.touched_free.is_empty() && self.touched_waiting.is_empty()
    }

    /// Loads an entry of the free table as it is on the disk.
    pub fn load_free(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.range(..=start).next_back().map(|(&s, &l)| s + l);
        let after = self.free.range(start..).next().map(|(&s, _)| s);
        if before.is_some_and(|e| e >= start) || after.is_some_and(|s| s <= end) {
            return Err(Error::Corrupt("free runs overlap or touch"));
        }
        self.free.insert(start, count);
        self.free_blocks += count;
        Ok(())
    }

    /// Loads an entry of the waiting table as it is on the disk.
    pub fn load_waiting(&mut self, sequence: u64, start: u64, count: u64) -> Result<(), Error> {
        self.in_range(start, count)?;
        self.waiting.insert((sequence, start), count);
        self.waiting_blocks = self
            .waiting_blocks
            .checked_add(count)
            .ok_or(Error::Corrupt("waiting table"))?;
        Ok(())
    }
}

/// What was written, by kind (`docs/filesystem.md` section 21).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Written {
    /// Bytes of file content.
    pub data_bytes: u64,
    /// Bytes of volume-tree nodes.
    pub volume_node_bytes: u64,
    /// Bytes of pool-tree nodes.
    pub pool_node_bytes: u64,
    /// Bytes of root records.
    pub root_bytes: u64,
    /// Flushes.
    pub flushes: u64,
    /// Checkpoints.
    pub checkpoints: u64,
}

impl Written {
    /// Every byte written to the device.
    pub fn total(&self) -> u64 {
        self.data_bytes + self.volume_node_bytes + self.pool_node_bytes + self.root_bytes
    }
}

const CACHE_NODES: usize = 512;

pub(crate) struct Store<D> {
    pub dev: D,
    pub geo: Geometry,
    pub space: Space,
    /// Clean nodes, named by address and checked against the hash.
    cache: BTreeMap<u64, (Hash, Arc<Node>)>,
    pub written: Written,
    /// The last file chunk [`Store::read_chunk`] returned, so reading a file
    /// in pieces smaller than its chunks reads each chunk from the device
    /// once. Named by address, length and hash; dropped by every write, flush
    /// and access to the device ([`Store::forget_run`]). `check` and every
    /// other reader go to the device through [`Store::read_run`] instead.
    last_run: Option<(u64, u32, Hash, Arc<[u8]>)>,
    /// False only under the fuzzer, to reach the code behind the hashes.
    pub verify: bool,
    /// Key limit used by the next [`Store::load`]. A caller sets it to the
    /// tree it is about to read. The default is [`KEY_MAX`].
    pub key_max: usize,
}

/// Chunk bytes: owned, or shared with the one-chunk cache so a hit copies nothing.
pub(crate) enum Bytes {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl core::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Owned(v) => v,
            Bytes::Shared(a) => a,
        }
    }
}

impl Bytes {
    /// The bytes as a `Vec`: free when owned, a copy when shared.
    pub(crate) fn into_vec(self) -> Vec<u8> {
        match self {
            Bytes::Owned(v) => v,
            Bytes::Shared(a) => a.to_vec(),
        }
    }
}

/// The largest run [`Store::read_chunk`] keeps. A chunk is up to 1 MiB
/// (`CHUNK_SHIFT_MAX`), so the cache is off for chunks larger than this.
const RUN_KEPT: usize = 256 << 10;

impl<D: BlockDevice> Store<D> {
    pub fn new(dev: D, geo: Geometry) -> Self {
        Self {
            dev,
            geo,
            space: Space::new(geo.data_blocks()),
            cache: BTreeMap::new(),
            written: Written::default(),
            last_run: None,
            verify: true,
            key_max: KEY_MAX,
        }
    }

    /// Reads and verifies the run a pointer names. Never returns bytes that
    /// failed their hash.
    pub fn read_run(&mut self, pointer: &Pointer) -> Result<Vec<u8>, Error> {
        let blocks = pointer.blocks();
        match pointer.address.checked_add(blocks) {
            Some(end) if end <= self.geo.data_blocks() && blocks > 0 => {}
            _ => return Err(Error::Corrupt("pointer outside the data area")),
        }
        let mut bytes = vec![0; blocks as usize * BLOCK];
        self.dev
            .read(self.geo.device_block(pointer.address), &mut bytes)
            .map_err(Error::Device)?;
        bytes.truncate(pointer.length as usize);
        if self.verify && blake3::hash(&bytes) != pointer.hash {
            return Err(Error::Mismatch(pointer.address));
        }
        Ok(bytes)
    }

    /// Drops the remembered chunk. Called wherever the device may change or
    /// be asked to make things durable, so a cached chunk never outlives them.
    pub fn forget_run(&mut self) {
        self.last_run = None;
    }

    /// [`Store::read_run`] for a file's data: the last chunk read is kept, and
    /// a second read of it, whose pointer says the same address, length and
    /// hash, is answered from memory. Only runs of at most [`RUN_KEPT`] bytes
    /// are kept.
    pub fn read_chunk(&mut self, pointer: &Pointer) -> Result<Bytes, Error> {
        if let Some((address, length, hash, bytes)) = &self.last_run
            && *address == pointer.address
            && *length == pointer.length
            && *hash == pointer.hash
        {
            return Ok(Bytes::Shared(bytes.clone()));
        }
        let bytes = self.read_run(pointer)?;
        // Only bytes that were checked against the hash are kept.
        if self.verify && bytes.len() <= RUN_KEPT {
            let kept: Arc<[u8]> = Arc::from(bytes);
            self.last_run = Some((pointer.address, pointer.length, pointer.hash, kept.clone()));
            return Ok(Bytes::Shared(kept));
        }
        Ok(Bytes::Owned(bytes))
    }

    /// The node a pointer names, checked against what its parent says of it.
    pub fn load(&mut self, pointer: &Pointer, tree: u8) -> Result<Arc<Node>, Error> {
        if pointer.kind != KIND_NODE {
            return Err(Error::Corrupt("pointer is not to a node"));
        }
        if let Some((hash, node)) = self.cache.get(&pointer.address) {
            if *hash == pointer.hash && node.level == pointer.level {
                return Ok(node.clone());
            }
        }
        let bytes = self.read_run(pointer)?;
        let image = NodeImage::decode_for(&bytes, self.key_max, Some(tree))?;
        if image.level != pointer.level || image.birth != pointer.birth || image.tree != tree {
            return Err(Error::Corrupt("node is not what its pointer says"));
        }
        let node = Arc::new(Node::from_image(image, pointer.address));
        self.remember(pointer, node.clone());
        Ok(node)
    }

    pub fn remember(&mut self, pointer: &Pointer, node: Arc<Node>) {
        if self.cache.len() >= CACHE_NODES {
            self.cache.clear();
        }
        self.cache.insert(pointer.address, (pointer.hash, node));
    }

    /// Writes `bytes` at a virtual address, zero-filled to whole blocks, and
    /// returns their hash.
    pub fn write_run(&mut self, address: u64, bytes: &[u8]) -> Result<Hash, Error> {
        let blocks = (bytes.len() as u64).div_ceil(BLOCK as u64);
        match address.checked_add(blocks) {
            Some(end) if end <= self.geo.data_blocks() => {}
            _ => return Err(Error::Corrupt("write outside the data area")),
        }
        self.cache.remove(&address);
        self.last_run = None;
        let block = self.geo.device_block(address);
        if bytes.len() % BLOCK == 0 {
            self.dev.write(block, bytes, false).map_err(Error::Device)?;
        } else {
            let mut padded = bytes.to_vec();
            padded.resize(blocks as usize * BLOCK, 0);
            self.dev.write(block, &padded, false).map_err(Error::Device)?;
        }
        Ok(blake3::hash(bytes))
    }

    pub fn alloc(&mut self, blocks: u64) -> Result<u64, Error> {
        self.space.alloc(blocks).ok_or(Error::NoSpace)
    }

    pub fn alloc_node(&mut self) -> Result<u64, Error> {
        self.alloc((NODE / BLOCK) as u64)
    }
}
