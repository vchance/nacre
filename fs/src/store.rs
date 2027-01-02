//! The device as the trees see it: verified runs of blocks, an allocator, and
//! a cache of clean nodes named by their pointers.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::Error;
use crate::blake3;
use crate::device::{BATCH_EXTENTS, BLOCK, BlockDevice, DeviceError};
use crate::rings::Part;
use crate::runs::Runs;
use crate::format::{Geometry, Hash, KIND_NODE, Label, NODE, NODE_BLOCKS, NodeImage, PartTable, Pointer, TREE_POOL};
use crate::moved::Moved;
use crate::tree::Node;

/// The most waiting runs one checkpoint frees.
pub(crate) const MATURE_RUNS: usize = 16 << 10;

/// Free space and blocks waiting for reuse (format note, section 8), with a
/// record of which entries changed since they were last written to the pool
/// tree.
#[derive(Default)]
pub(crate) struct Space {
    /// The addresses there are: of each part, rising, and no two touching.
    addresses: Vec<Range<u64>>,
    /// Those of the part that is leaving: nothing is given out of them.
    closed: Option<Range<u64>>,
    free: Runs,
    /// On every part, and how many of them on the one that is leaving.
    pub free_blocks: u64,
    closed_free: u64,
    /// By the sequence number they have waited since.
    waiting: BTreeMap<u64, Runs>,
    pub waiting_blocks: u64,
    closed_waiting: u64,
    cursor: u64,
    /// Sets: the counts say nothing.
    touched_free: Runs,
    touched_waiting: BTreeMap<u64, Runs>,
    touched_waiting_runs: usize,
    /// The entries [`Self::defer`] has added to those to be written, since
    /// the tables were last written.
    deferred: usize,
    /// Places for a node that [`Self::alloc`] has taken, for the tests.
    #[cfg(test)]
    pub node_places_taken: u64,
}

impl Space {
    pub fn new(addresses: Vec<Range<u64>>) -> Self {
        Self {
            addresses,
            ..Self::default()
        }
    }

    /// Adds the addresses of a part that joins, all free.
    pub fn grow(&mut self, addresses: Range<u64>) -> Result<(), Error> {
        self.addresses.push(addresses.clone());
        self.release(addresses.start, addresses.end - addresses.start)
    }

    /// Nothing more is given out of `part`, the addresses of one; or, for
    /// `None`, every part gives again.
    pub fn close(&mut self, part: Option<Range<u64>>) {
        self.closed = part;
        let inside = |&(at, _): &(u64, u64)| self.is_closed(at);
        let free = self.free.iter().filter(inside).map(|(_, count)| count).sum();
        let waiting = self.waiting.values().flat_map(Runs::iter).filter(inside).map(|(_, count)| count).sum();
        (self.closed_free, self.closed_waiting) = (free, waiting);
    }

    fn is_closed(&self, at: u64) -> bool {
        self.closed.as_ref().is_some_and(|part| part.contains(&at))
    }

    /// The free blocks that can be given out.
    pub fn open_free(&self) -> u64 {
        self.free_blocks - self.closed_free
    }

    /// The waiting blocks that can be given out once they are free.
    pub fn open_waiting(&self) -> u64 {
        self.waiting_blocks - self.closed_waiting
    }

    /// The blocks of the closed part that are free, and that wait.
    pub fn closed_blocks(&self) -> (u64, u64) {
        (self.closed_free, self.closed_waiting)
    }

    /// Takes free runs of the closed part out of the table, `most` at most.
    /// How many it took.
    pub fn take_out(&mut self, most: usize) -> usize {
        let Some(part) = self.closed.clone() else { return 0 };
        let runs: Vec<(u64, u64)> = self.free.from(part.start).take_while(|&(at, _)| at < part.end).take(most).collect();
        for &(at, count) in &runs {
            self.free.remove(at);
            self.touched_free.insert(at, 1);
            self.free_blocks -= count;
            self.closed_free -= count;
        }
        runs.len()
    }

    /// The closed part is out: none of its addresses is in either table.
    pub fn forget_closed(&mut self) {
        if let Some(part) = self.closed.take() {
            self.addresses.retain(|other| *other != part);
        }
        (self.closed_free, self.closed_waiting) = (0, 0);
    }

    /// The end of the free or waiting run that `at` is in, if it is in one.
    pub fn idle_until(&self, at: u64) -> Option<u64> {
        let end = |runs: &Runs| runs.at_or_before(at).map(|(start, count)| start + count).filter(|&end| end > at);
        end(&self.free).or_else(|| self.waiting.values().find_map(end))
    }

    /// Where the next free or waiting run after `at` begins.
    pub fn next_idle(&self, at: u64) -> Option<u64> {
        let next = |runs: &Runs| runs.from(at).next().map(|(start, _)| start);
        next(&self.free).into_iter().chain(self.waiting.values().filter_map(next)).min()
    }

    /// The addresses of the closed part, if there is one.
    pub fn closed_part(&self) -> Option<Range<u64>> {
        self.closed.clone()
    }

    /// Every free run, and every waiting one.
    #[allow(clippy::type_complexity)]
    pub fn every_run(&self) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
        (self.free.iter().collect(), self.waiting.values().flat_map(Runs::iter).collect())
    }

    /// Whether what is counted is what the runs say, of all parts and of the
    /// closed one.
    pub fn counts_are_right(&self) -> bool {
        let (free, waiting) = self.every_run();
        let sum = |runs: &[(u64, u64)]| runs.iter().map(|run| run.1).sum::<u64>();
        let closed = self.closed.as_ref().map_or((0, 0), |part| {
            let (free, waiting, _) = self.inside(part);
            (free, waiting)
        });
        (sum(&free), sum(&waiting)) == (self.free_blocks, self.waiting_blocks) && closed == self.closed_blocks()
    }

    /// The free and the waiting blocks among the addresses of a part, and how
    /// many runs they are.
    pub fn inside(&self, part: &Range<u64>) -> (u64, u64, u64) {
        let sum = |runs: &Runs| runs.from(part.start).take_while(|&(at, _)| at < part.end).fold((0, 0), |(blocks, n), (_, count)| (blocks + count, n + 1));
        let (free, mut runs) = sum(&self.free);
        let mut waiting = 0;
        for (blocks, n) in self.waiting.values().map(sum) {
            waiting += blocks;
            runs += n;
        }
        (free, waiting, runs)
    }

    fn in_range(&self, start: u64, count: u64) -> Result<u64, Error> {
        match start.checked_add(count) {
            Some(end) if count > 0 && self.addresses.iter().any(|part| start >= part.start && end <= part.end) => Ok(end),
            _ => Err(Error::Corrupt("block run outside the data area")),
        }
    }

    /// Takes `count` adjoining free blocks: the first run large enough at or
    /// after where the last allocation ended, then from the start.
    pub fn alloc(&mut self, count: u64) -> Option<u64> {
        let (start, length) = self.from_cursor().find(|&(_, length)| length >= count)?;
        self.free.remove(start);
        self.touched_free.insert(start, 1);
        if length > count {
            self.free.insert(start + count, length - count);
            self.touched_free.insert(start + count, 1);
        }
        self.cursor = start + count;
        self.free_blocks -= count;
        #[cfg(test)]
        {
            self.node_places_taken += length / NODE_BLOCKS - (length - count) / NODE_BLOCKS;
        }
        Some(start)
    }

    /// Takes up to `most` adjoining free blocks for content that can be cut
    /// anywhere: `most` of them if they are there, else what is left of a run
    /// beside the places for nodes, which nothing else needs, and only then a
    /// whole run.
    pub fn alloc_piece(&mut self, most: u64) -> Option<(u64, u64)> {
        if let Some(start) = self.alloc(most) {
            return Some((start, most));
        }
        let odd = self.from_cursor().find(|&(_, length)| length % NODE_BLOCKS != 0);
        let Some((start, length)) = odd else {
            // Every run is shorter than `most`.
            let (_, length) = self.from_cursor().next()?;
            return self.alloc(length).map(|start| (start, length));
        };
        let count = (length % NODE_BLOCKS).min(most);
        if length == count {
            self.free.remove(start);
        } else {
            self.free.insert(start, length - count);
        }
        self.touched_free.insert(start, 1);
        self.free_blocks -= count;
        Some((start + length - count, count))
    }

    /// Whether `start` is already free or waiting.
    #[cfg(test)]
    pub(crate) fn is_available(&self, start: u64) -> bool {
        let holds = |runs: &Runs| runs.at_or_before(start).is_some_and(|(s, len)| start < s.saturating_add(len));
        holds(&self.free) || self.waiting.values().any(holds)
    }

    /// Whether `want` runs of `size` blocks can be cut from the free runs.
    /// If so, any `want` allocations of at most `size` blocks succeed,
    /// whatever runs they are taken from: one allocation takes at most one
    /// such place away.
    pub fn slots(&self, size: u64, want: u64) -> bool {
        let mut found = 0;
        let size = size.max(1);
        for (_, length) in self.from_cursor() {
            found += length / size;
            if found >= want {
                return true;
            }
        }
        found >= want
    }

    /// The same, with `want` places left over after runs shorter than `size`
    /// were taken first, or between: `blocks` in all, which take at most `most`
    /// places away.
    ///
    /// They take the front of a free run. So the first place of one goes with
    /// the block after what is no whole place, and each other place of it with
    /// `size` blocks more: where the free space is in long runs they take
    /// hardly more places than they fill, and where each run is one place,
    /// perhaps one each. It is enough that the first so many runs hold it.
    pub fn slots_beside(&self, size: u64, want: u64, blocks: u64, most: u64) -> bool {
        let (mut found, mut spare) = (0, 0);
        let size = size.max(1);
        // Where there is plenty no run is looked at: each leaves less than a
        // place unused, so there are at least so many places.
        let unused = (self.free.len() as u64).saturating_mul(size - 1);
        if self.open_free().saturating_sub(unused) / size >= want + most {
            return true;
        }
        for (_, length) in self.from_cursor() {
            if length < size {
                continue;
            }
            found += length / size;
            spare += size - 1 - length % size;
            if found >= want + most.min((blocks + spare) / size) {
                return true;
            }
        }
        want + most == 0
    }

    /// Makes blocks free now. For blocks nothing was written to, and for
    /// waiting runs whose time has come.
    pub fn release(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.at_or_before(start);
        let after = self.free.from(start).next();
        if before.is_some_and(|(s, l)| s + l > start) || after.is_some_and(|(s, _)| s < end) {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        let mut first = start;
        let mut length = count;
        if let Some((s, l)) = before.filter(|&(s, l)| s + l == start) {
            self.free.remove(s);
            first = s;
            length += l;
        }
        if let Some((s, l)) = after.filter(|&(s, _)| s == end) {
            self.free.remove(s);
            self.touched_free.insert(s, 1);
            length += l;
        }
        self.free.insert(first, length);
        self.touched_free.insert(first, 1);
        self.free_blocks += count;
        if self.is_closed(start) {
            self.closed_free += count;
        }
        Ok(())
    }

    /// Puts blocks freed while making checkpoint `sequence` on the waiting
    /// list. Runs of one checkpoint that adjoin become one, so that a large
    /// file given up takes few entries here and on the disk.
    pub fn defer(&mut self, sequence: u64, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        // A run that joins one already waiting is one entry more to write all
        // the same, the one that is gone.
        let touched = self.touched_waiting_runs;
        let runs = self.waiting.get(&sequence);
        let before = runs.and_then(|runs| runs.at_or_before(start));
        let after = runs.and_then(|runs| runs.from(start).next());
        if before.is_some_and(|(at, length)| at + length > start) || after.is_some_and(|(at, _)| at < end) {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        let (mut first, mut length) = (start, count);
        if let Some((at, len)) = before.filter(|&(at, len)| at + len == start) {
            first = at;
            length += len;
        }
        if let Some((at, len)) = after.filter(|&(at, _)| at == end) {
            if let Some(runs) = self.waiting.get_mut(&sequence) {
                runs.remove(at);
            }
            self.touch_waiting(sequence, at);
            length += len;
        }
        self.waiting.entry(sequence).or_default().insert(first, length);
        self.touch_waiting(sequence, first);
        self.deferred += self.touched_waiting_runs - touched;
        self.waiting_blocks += count;
        if self.is_closed(start) {
            self.closed_waiting += count;
        }
        Ok(())
    }

    /// The free runs that can be given out, from where the last allocation
    /// ended, then from the start to there.
    fn from_cursor(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let cursor = self.cursor;
        let within = move |from: u64, to: u64| self.free.from(from).take_while(move |&(start, _)| start < to);
        let open = move || self.addresses.iter().filter(move |part| self.closed.as_ref() != Some(*part));
        let after = open().filter(move |part| part.end > cursor).flat_map(move |part| within(part.start.max(cursor), part.end));
        let before = open().filter(move |part| part.start < cursor).flat_map(move |part| within(part.start, part.end.min(cursor)));
        after.chain(before)
    }

    fn touch_waiting(&mut self, sequence: u64, start: u64) {
        let touched = self.touched_waiting.entry(sequence).or_default();
        let before = touched.len();
        touched.insert(start, 1);
        self.touched_waiting_runs += touched.len() - before;
    }

    /// The blocks of the runs that have waited since `upto` or earlier.
    #[cfg(test)]
    pub fn due(&self, upto: u64) -> u64 {
        self.waiting.range(..=upto).flat_map(|(_, runs)| runs.iter()).map(|(_, count)| count).sum()
    }

    /// The blocks of the due runs that one call of [`Self::mature`] frees and
    /// that can then be given out.
    pub fn due_next(&self, upto: u64) -> u64 {
        let due = self.waiting.range(..=upto).flat_map(|(_, runs)| runs.iter()).take(MATURE_RUNS);
        due.filter(|&(at, _)| !self.is_closed(at)).map(|(_, count)| count).sum()
    }

    /// How many runs have waited since `upto` or earlier.
    #[cfg(test)]
    pub fn due_runs(&self, upto: u64) -> usize {
        self.waiting.range(..=upto).map(|(_, runs)| runs.len()).sum()
    }

    /// Whether a run has waited since `upto` or earlier.
    pub fn has_due(&self, upto: u64) -> bool {
        self.waiting.first_key_value().is_some_and(|(&sequence, _)| sequence <= upto)
    }

    /// Frees runs that have waited since checkpoint `upto` or earlier, the
    /// oldest first and at most [`MATURE_RUNS`] of them: what is freed here
    /// is held several times over until the next checkpoint writes it. The
    /// rest are freed by the checkpoints after.
    pub fn mature(&mut self, upto: u64) -> Result<(), Error> {
        for _ in 0..MATURE_RUNS {
            // No sequence is left with no runs: see `has_due`.
            let Some(mut oldest) = self.waiting.first_entry() else {
                break;
            };
            let sequence = *oldest.key();
            if sequence > upto {
                break;
            }
            let Some((start, count)) = oldest.get().iter().next() else {
                return Err(Error::Corrupt("waiting table"));
            };
            oldest.get_mut().remove(start);
            if oldest.get().is_empty() {
                oldest.remove();
            }
            self.touch_waiting(sequence, start);
            self.waiting_blocks -= count;
            if self.is_closed(start) {
                self.closed_waiting -= count;
            }
            self.release(start, count)?;
        }
        Ok(())
    }

    /// Entries that changed since the last call, with what they are now.
    #[allow(clippy::type_complexity)]
    pub fn take_touched(&mut self) -> (Vec<(u64, Option<u64>)>, Vec<((u64, u64), Option<u64>)>) {
        let free = core::mem::take(&mut self.touched_free);
        let waiting = core::mem::take(&mut self.touched_waiting);
        let entries = core::mem::take(&mut self.touched_waiting_runs);
        self.deferred = 0;
        // Sized first: a list grown by doubling is half as large again while
        // it is made.
        let mut now_free = Vec::with_capacity(free.len());
        now_free.extend(free.iter().map(|(at, _)| (at, self.free.get(at))));
        let mut now_waiting = Vec::with_capacity(entries);
        now_waiting.extend(
            waiting
                .iter()
                .flat_map(|(&sequence, runs)| runs.iter().map(move |(at, _)| (sequence, at)))
                .map(|(sequence, at)| ((sequence, at), self.waiting.get(&sequence).and_then(|runs| runs.get(at)))),
        );
        (now_free, now_waiting)
    }

    /// The free and the waiting runs.
    #[doc(hidden)]
    pub fn pieces(&self) -> u64 {
        (self.free.len() + self.waiting.values().map(Runs::len).sum::<usize>()) as u64
    }

    /// The runs given up and not written yet, those matured aside.
    pub fn deferred_runs(&self) -> usize {
        self.deferred
    }

    /// The waiting runs that changed and are not written yet. Each is held
    /// three times until a checkpoint: in the map, here, and then among the
    /// pool tree's changed nodes.
    pub fn unwritten_runs(&self) -> usize {
        self.touched_waiting_runs
    }

    pub fn untouched(&self) -> bool {
        self.touched_free.is_empty() && self.touched_waiting.is_empty()
    }

    /// Loads an entry of the free table as it is on the disk.
    pub fn load_free(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.at_or_before(start).map(|(s, l)| s + l);
        let after = self.free.from(start).next().map(|(s, _)| s);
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
        self.waiting.entry(sequence).or_default().insert(start, count);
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

/// One of the pool's parts, with the partition it is.
pub(crate) struct PartHere<D> {
    pub dev: D,
    pub label: Label,
    pub geo: Geometry,
    /// Its place among the devices that the opening was given: what
    /// `rings::look` found is in that order.
    pub seat: usize,
}

/// The parts as the rings are asked about them.
pub(crate) fn ringed<D>(parts: &mut [PartHere<D>]) -> Vec<Part<'_, D>> {
    parts.iter_mut().map(|part| Part { id: part.label.part, dev: &mut part.dev, geometry: part.geo }).collect()
}

impl Written {
    /// Every byte written to the device.
    pub fn total(&self) -> u64 {
        self.data_bytes + self.volume_node_bytes + self.pool_node_bytes + self.root_bytes
    }
}

/// The most memory the cached nodes hold, by [`Node::held`], where little may
/// be held ([`crate::Fs::set_cache_limit`]). A count of nodes does not bound it:
/// a node of short names holds several times its size on the device.
pub const CACHE_BYTES: usize = 2 << 20;
/// And otherwise: a walk of a long history reads every node again each time
/// where what it walks does not fit.
const CACHE_BYTES_ROOMY: usize = 16 << 20;
/// What the chunks read ahead take at most.
pub const STREAM_BYTES_MOST: usize = STREAMS * STREAM_BYTES;

pub(crate) struct Store<D> {
    /// The pool's parts that it needs, in the order of their first addresses.
    /// One at least.
    pub parts: Vec<PartHere<D>>,
    /// What the root says of each part, one that is out among them.
    pub table: PartTable,
    /// Where blocks lie that are not at their own place (`moved.rs`).
    pub moved: Moved,
    pub space: Space,
    /// Clean nodes, named by address and checked against the hash, in two
    /// generations of half the bytes each: a node found in the older goes to
    /// the newer, and when the newer is full the older is dropped. So what is
    /// in use stays.
    cache: [BTreeMap<u64, (Hash, Arc<Node>)>; 2],
    /// What each generation holds, and the most both may.
    cached: [usize; 2],
    pub cache_limit: usize,
    pub written: Written,
    /// Calls of [`Store::read_run`].
    pub reads: u64,
    /// The files being read and the chunks kept for each, the one used last
    /// at the end: reading a file in pieces smaller than its chunks reads each
    /// chunk from the device once, and a file read in order has its next
    /// chunks already here ([`Store::read_chunk`]). At most [`STREAMS`], so
    /// this is at most `STREAMS * STREAM_BYTES` of memory. Chunks are named by
    /// address, length and hash, and all dropped by every write, flush and
    /// access to the device ([`Store::forget_run`]). `check` and every other
    /// reader go to the device through [`Store::read_run`] instead.
    streams: Vec<Stream>,
    /// Writes held back, to go to each device in one `write_many`: address
    /// and whole blocks of bytes, pairwise disjoint (asserted when a
    /// write is queued). Nothing between two flushes is ordered (rule 1 of
    /// `docs/design-storage-perf.md` section 3), so holding them back changes no
    /// order the format relies on; the queue is empty before every flush, root
    /// write and read of a queued block ([`Store::drain`]), and a failed
    /// checkpoint's queue never reaches the device ([`Store::discard`]).
    ///
    /// The queue may outlive a request: a checkpoint that fails after queueing
    /// leaves entries, until `Fs::mutate` sees the error and discards them (and
    /// the failed `Fs` is dropped by recovery, which opens a new `Store`), so a
    /// stale write can never reach the device among a later checkpoint's. A
    /// successful checkpoint ends with `sync`, so the queue is empty whenever the
    /// pool is not in the middle of one.
    behind: Vec<(u64, Vec<u8>)>,
    behind_bytes: usize,
    /// Queued writes were handed to a device and it did not take them. A read
    /// may have done that, outside any change: the pool is failed all the same.
    pub(crate) write_failed: bool,
    /// False only under the fuzzer, to reach the code behind the hashes.
    pub verify: bool,
    /// Nodes of the pool's tree changed and held, while a checkpoint counts
    /// them ([`Store::writing`]).
    pub held: usize,
    /// The most [`Store::held`] was after an entry, for the tests.
    pub held_peak: usize,
    /// The number of the checkpoint whose pool tree is being written early: a
    /// node born in it keeps its place when it is changed again.
    pub writing: Option<u64>,
}

/// Chunk bytes: owned, or shared with the chunks kept so a hit copies nothing.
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

/// Files whose reading is followed at once. One more than this, read in turns,
/// and each is forgotten when its turn is over: nothing is read ahead unless
/// a turn covers more than two chunks.
pub(crate) const STREAMS: usize = 2;
/// The most one readahead request asks for, and so what a stream keeps: three
/// chunks of the default size, which one session buffer of the block service
/// holds (`BATCH_BYTES`).
pub(crate) const STREAM_BYTES: usize = 384 << 10;

/// Chunks read one after another before the first is read ahead, and the
/// longest wait after chunks read ahead were lost again and again.
const WAIT_FIRST: u32 = 2;
const WAIT_MOST: u32 = 64;

/// One file being read.
struct Stream {
    object: u64,
    /// The chunk read last, by its offset in the file.
    at: u64,
    /// How many more chunks must be read in order before more is read ahead.
    wait: u32,
    /// What `wait` starts from: doubled each time chunks read ahead are lost
    /// before they are used, halved each time all of them were used.
    hold: u32,
    /// Bytes read ahead with the last request that did, beyond what it was
    /// asked for: doubled when all of them were used, 0 after a loss.
    window: usize,
    /// Something ahead does not read: nothing more is read ahead until the
    /// reader goes elsewhere.
    off: bool,
    /// Chunks checked against their hashes: the one read last, and those read
    /// ahead of it.
    kept: Vec<Kept>,
}

struct Kept {
    offset: u64,
    address: u64,
    length: u32,
    hash: Hash,
    bytes: Arc<[u8]>,
}

/// Where in a file a chunk is, for [`Store::read_chunk`].
#[derive(Clone, Copy)]
pub(crate) struct Spot {
    pub object: u64,
    pub offset: u64,
    /// The file's chunk size.
    pub chunk: u64,
}

impl Stream {
    fn new(object: u64) -> Self {
        Self { object, at: u64::MAX, wait: WAIT_FIRST, hold: WAIT_FIRST, window: 0, off: false, kept: Vec::new() }
    }

    /// Drops the chunks kept. If some were read ahead and not used, that was
    /// for nothing, and it is longer until the next try: a file read a piece at
    /// a time among durable writes, which drop everything, soon has next to
    /// nothing read ahead.
    fn forget(&mut self) {
        if self.kept.iter().any(|k| k.offset > self.at) {
            self.hold = (self.hold * 2).min(WAIT_MOST);
            self.wait = self.hold;
            self.window = 0;
        }
        self.kept.clear();
    }

    /// The reader is at the chunk at `offset` now.
    fn move_to(&mut self, offset: u64, chunk: u64) {
        if self.at == offset {
            return;
        }
        if self.at.checked_add(chunk) == Some(offset) {
            self.wait = self.wait.saturating_sub(1);
            self.kept.retain(|k| k.offset >= offset);
        } else {
            self.forget();
            self.wait = self.hold;
            self.window = 0;
            self.off = false;
        }
        self.at = offset;
    }

    /// The chunk the reader is at is not kept. How many bytes to ask for, that
    /// chunk among them, when the request at hand reads `need` whatever happens.
    fn ask(&mut self, need: usize, chunk: usize) -> usize {
        // Chunks after it that are kept were read for another view of the file.
        self.forget();
        if self.off || self.wait > 0 {
            return need.min(STREAM_BYTES);
        }
        if self.window == 0 {
            self.window = need.max(chunk);
        } else {
            self.window *= 2;
            self.hold = (self.hold / 2).max(WAIT_FIRST);
        }
        self.window = self.window.min(STREAM_BYTES);
        need.saturating_add(self.window).min(STREAM_BYTES)
    }
}

impl Kept {
    fn new(offset: u64, pointer: &Pointer, bytes: Arc<[u8]>) -> Self {
        Self { offset, address: pointer.address, length: pointer.length, hash: pointer.hash, bytes }
    }
}

impl<D: BlockDevice> Store<D> {
    pub fn new(parts: Vec<PartHere<D>>, table: PartTable) -> Self {
        Self {
            space: Space::new(parts.iter().map(|part| part.geo.addresses()).collect()),
            parts,
            table,
            moved: Moved::default(),
            cache: Default::default(),
            cached: [0; 2],
            cache_limit: CACHE_BYTES_ROOMY,
            written: Written::default(),
            reads: 0,
            streams: Vec::new(),
            behind: Vec::new(),
            behind_bytes: 0,
            write_failed: false,
            verify: true,
            held: 0,
            held_peak: 0,
            writing: None,
        }
    }

    /// The blocks of all parts' data areas.
    pub fn data_blocks(&self) -> u64 {
        self.parts.iter().map(|part| part.geo.data_blocks()).sum()
    }

    /// What one request holds, on whichever part.
    fn batch_bytes(&self) -> usize {
        self.parts.iter().map(|part| part.dev.batch_bytes()).min().unwrap_or(0)
    }

    /// Which part has the `blocks` blocks from `address` on, and where; `None`
    /// if they are not all addresses of one part, or none.
    pub(crate) fn place(&self, address: u64, blocks: u64) -> Option<(usize, u64)> {
        let end = address.checked_add(blocks)?;
        let at = self.parts.iter().position(|part| {
            let has = part.geo.addresses();
            blocks > 0 && address >= has.start && end <= has.end
        })?;
        Some((at, self.parts[at].geo.device_block(address)))
    }

    /// Reads the blocks at the own places of `blocks` addresses from `address`
    /// on.
    pub fn read_places(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let blocks = (bytes.len() / BLOCK) as u64;
        let (part, at) = self.place(address, blocks).ok_or(Error::Corrupt("pointer outside the data area"))?;
        self.drain_if_queued(address, blocks)?;
        self.parts[part].dev.read(at, bytes).map_err(Error::Device)
    }

    /// Reads and verifies the run a pointer names, which is in a volume's tree
    /// or names one, so that its blocks may have been moved. Never returns
    /// bytes that failed their hash.
    pub fn read_run(&mut self, pointer: &Pointer) -> Result<Vec<u8>, Error> {
        if !self.may_be_moved(pointer.address) {
            return self.read_own(pointer);
        }
        let pieces = self.resolve(pointer.address, pointer.blocks())?;
        self.read_pieces(pointer, &pieces)
    }

    /// [`Store::read_run`] for a node of the pool's tree, which is always at its
    /// own place.
    fn read_own(&mut self, pointer: &Pointer) -> Result<Vec<u8>, Error> {
        self.read_pieces(pointer, &[(pointer.address, pointer.blocks())])
    }

    fn read_pieces(&mut self, pointer: &Pointer, pieces: &[(u64, u64)]) -> Result<Vec<u8>, Error> {
        self.reads += 1;
        let mut bytes = vec![0; pointer.blocks() as usize * BLOCK];
        let mut rest = &mut bytes[..];
        for &(place, blocks) in pieces {
            let (piece, after) = rest.split_at_mut(blocks as usize * BLOCK);
            self.read_places(place, piece)?;
            rest = after;
        }
        bytes.truncate(pointer.length as usize);
        if self.verify && blake3::hash(&bytes) != pointer.hash {
            return Err(Error::Mismatch(pointer.address));
        }
        Ok(bytes)
    }

    /// Bytes of chunks kept.
    #[cfg(test)]
    pub fn kept(&self) -> usize {
        self.streams.iter().flat_map(|s| &s.kept).map(|k| k.bytes.len()).sum()
    }

    /// Drops the remembered chunks. Called wherever the device may change or
    /// be asked to make things durable, so a cached chunk never outlives them.
    pub fn forget_run(&mut self) {
        self.streams.iter_mut().for_each(Stream::forget);
    }

    /// Something ahead of the reader of `object` does not read: it is not
    /// tried again for every chunk before it.
    pub fn stop_ahead(&mut self, object: u64) {
        if let Some(stream) = self.streams.iter_mut().find(|s| s.object == object) {
            stream.off = true;
        }
    }

    /// The chunk of a file from memory, if it is there, and what to read with
    /// it if it is not: how many bytes, this chunk among them, the caller may
    /// ask [`Store::read_chunk`] for. `need` is how many bytes of chunks from
    /// this one on the request at hand reads whatever happens.
    pub fn kept_chunk(&mut self, spot: Spot, pointer: &Pointer, need: u64) -> Result<Bytes, usize> {
        let found = self.streams.iter().position(|s| s.object == spot.object);
        let mut stream = match found {
            Some(at) => self.streams.remove(at),
            None => Stream::new(spot.object),
        };
        stream.move_to(spot.offset, spot.chunk);
        let hit = stream
            .kept
            .iter()
            .find(|k| k.offset == spot.offset && k.address == pointer.address && k.length == pointer.length && k.hash == pointer.hash)
            .map(|k| Bytes::Shared(k.bytes.clone()));
        let ahead = match hit {
            Some(_) => 0,
            None => stream.ask(usize::try_from(need).unwrap_or(STREAM_BYTES), usize::try_from(spot.chunk).unwrap_or(STREAM_BYTES)),
        };
        if self.streams.len() >= STREAMS {
            self.streams.remove(0);
        }
        self.streams.push(stream);
        hit.ok_or(ahead.min(self.batch_bytes()))
    }

    /// [`Store::read_run`] for a file's data, after [`Store::kept_chunk`] did
    /// not have it: the chunk is kept, and a second read of it, whose pointer
    /// says the same address, length and hash, is answered from memory. The
    /// chunks in `next`, the ones that follow it in the file, are read in the
    /// same request and kept too. Only runs of at most [`RUN_KEPT`] bytes are
    /// kept.
    ///
    /// What goes wrong with a chunk of `next` is not this read's: it is not
    /// kept, and is read by itself if it is asked for.
    pub fn read_chunk(&mut self, spot: Spot, pointer: &Pointer, next: &[(u64, Pointer)]) -> Result<Bytes, Error> {
        if !next.is_empty()
            && self.verify
            && let Some(bytes) = self.read_ahead(spot, pointer, next)?
        {
            return Ok(Bytes::Shared(bytes));
        }
        let bytes = self.read_run(pointer)?;
        // Only bytes that were checked against the hash are kept.
        if self.verify && bytes.len() <= RUN_KEPT {
            let bytes: Arc<[u8]> = Arc::from(bytes);
            self.keep(spot, vec![Kept::new(spot.offset, pointer, bytes.clone())]);
            return Ok(Bytes::Shared(bytes));
        }
        Ok(Bytes::Owned(bytes))
    }

    fn keep(&mut self, spot: Spot, kept: Vec<Kept>) {
        if let Some(stream) = self.streams.iter_mut().find(|s| s.object == spot.object && s.at == spot.offset) {
            stream.kept = kept;
        }
    }

    /// One request for the chunk and those after it that lie on the same part
    /// (the rest is read when it is asked for). `None`: the request
    /// failed, or the chunk is not one to do this with, and the caller reads the
    /// chunk alone (which says what is wrong with it, if it is the one at fault).
    fn read_ahead(&mut self, spot: Spot, pointer: &Pointer, next: &[(u64, Pointer)]) -> Result<Option<Arc<[u8]>>, Error> {
        let mut whole: Vec<(u64, &Pointer)> = Vec::with_capacity(1 + next.len());
        let mut places = Vec::with_capacity(1 + next.len());
        let mut part = None;
        for (offset, p) in core::iter::once((spot.offset, pointer)).chain(next.iter().map(|(offset, p)| (*offset, p))) {
            let place = if self.may_be_moved(p.address) {
                // One that lies in pieces is read by itself.
                match self.resolve(p.address, p.blocks()).as_deref() {
                    Ok([(place, _)]) => *place,
                    _ if offset == spot.offset => return Ok(None),
                    _ => continue,
                }
            } else {
                p.address
            };
            let Some((on, at)) = self.place(place, p.blocks()).filter(|_| p.length as usize <= RUN_KEPT) else {
                return Ok(None);
            };
            if *part.get_or_insert(on) != on {
                continue;
            }
            self.drain_if_queued(place, p.blocks())?;
            whole.push((offset, p));
            places.push(at);
        }
        let Some(part) = part else { return Ok(None) };
        let mut buffers: Vec<Vec<u8>> = whole.iter().map(|(_, p)| vec![0; p.blocks() as usize * BLOCK]).collect();
        let mut extents: Vec<(u64, &mut [u8])> = places.into_iter().zip(&mut buffers).map(|(at, b)| (at, &mut b[..])).collect();
        match self.parts[part].dev.read_many(&mut extents) {
            Ok(()) => {}
            Err(error) => {
                self.stop_ahead(spot.object);
                // It took as long as a request may: no second one on top of it.
                return if error == DeviceError::Timeout { Err(Error::Device(error)) } else { Ok(None) };
            }
        }
        let mut kept = Vec::new();
        for ((offset, p), mut bytes) in whole.into_iter().zip(buffers) {
            bytes.truncate(p.length as usize);
            if blake3::hash(&bytes) == p.hash {
                kept.push(Kept::new(offset, p, Arc::from(bytes)));
            } else if offset == spot.offset {
                return Err(Error::Mismatch(p.address));
            } else {
                self.stop_ahead(spot.object);
            }
        }
        let first = kept.first().map(|k| k.bytes.clone());
        self.keep(spot, kept);
        Ok(first)
    }

    /// The node a pointer names, checked against what its parent says of it.
    pub fn load(&mut self, pointer: &Pointer, tree: u8) -> Result<Arc<Node>, Error> {
        if pointer.kind != KIND_NODE {
            return Err(Error::Corrupt("pointer is not to a node"));
        }
        let right = |(hash, node): &(Hash, Arc<Node>)| (*hash == pointer.hash && node.level == pointer.level).then(|| node.clone());
        if let Some(node) = self.cache[0].get(&pointer.address).and_then(right) {
            return Ok(node);
        }
        if let Some(node) = self.cache[1].get(&pointer.address).and_then(right) {
            self.remember(pointer, node.clone());
            return Ok(node);
        }
        let bytes = if tree == TREE_POOL { self.read_own(pointer)? } else { self.read_run(pointer)? };
        let image = NodeImage::decode(&bytes)?;
        if image.level != pointer.level || image.birth != pointer.birth || image.tree != tree {
            return Err(Error::Corrupt("node is not what its pointer says"));
        }
        let node = Arc::new(Node::from_image(image, pointer.address));
        self.remember(pointer, node.clone());
        Ok(node)
    }

    /// Drops the nodes in memory: what is read next is what the device holds.
    /// For the walks that judge the device.
    pub fn forget_nodes(&mut self) {
        self.cache.iter_mut().for_each(BTreeMap::clear);
        self.cached = [0; 2];
    }

    fn forget_node(&mut self, address: u64) {
        for (cache, cached) in self.cache.iter_mut().zip(&mut self.cached) {
            if let Some((_, node)) = cache.remove(&address) {
                *cached -= node.held();
            }
        }
    }

    pub fn remember(&mut self, pointer: &Pointer, node: Arc<Node>) {
        self.forget_node(pointer.address);
        let held = node.held();
        if self.cached[0] + held > self.cache_limit / 2 {
            self.cache.swap(0, 1);
            self.cache[0].clear();
            self.cached = [0, self.cached[0]];
        }
        self.cached[0] += held;
        self.cache[0].insert(pointer.address, (pointer.hash, node));
    }

    /// Writes `bytes` at a virtual address, zero-filled to whole blocks, and
    /// returns their hash.
    pub fn write_run(&mut self, address: u64, bytes: &[u8]) -> Result<Hash, Error> {
        self.write_blocks(address, bytes)?;
        Ok(blake3::hash(bytes))
    }

    /// [`Store::write_run`] without the hash.
    pub fn write_blocks(&mut self, address: u64, bytes: &[u8]) -> Result<(), Error> {
        let blocks = (bytes.len() as u64).div_ceil(BLOCK as u64);
        if blocks == 0 {
            return Ok(());
        }
        if self.place(address, blocks).is_none() {
            return Err(Error::Corrupt("write outside the data area"));
        }
        self.forget_node(address);
        self.forget_run();
        let mut data = bytes.to_vec();
        data.resize(blocks as usize * BLOCK, 0);
        // No two queued writes name one block: a block freed and reused within
        // one checkpoint would make the device's order matter. The waiting
        // rule keeps that from happening; this is the check that it does.
        // (A vectored driver may have a batch in flight while the next is
        // queued; with depth above 1, the batches in flight are covered too.)
        if self.queued(address, blocks) {
            return Err(Error::Internal("two queued writes overlap"));
        }
        let most = self.batch_bytes();
        if !self.behind.is_empty() && self.behind_bytes + data.len() > most {
            self.drain()?;
        }
        self.behind_bytes += data.len();
        self.behind.push((address, data));
        if self.behind.len() >= BATCH_EXTENTS || self.behind_bytes >= most {
            self.drain()?;
        }
        Ok(())
    }

    /// Whether a queued write names one of the `blocks` blocks from `address`.
    fn queued(&self, address: u64, blocks: u64) -> bool {
        self.behind.iter().any(|(at, data)| *at < address + blocks && address < *at + (data.len() / BLOCK) as u64)
    }

    fn drain_if_queued(&mut self, address: u64, blocks: u64) -> Result<(), Error> {
        if self.queued(address, blocks) { self.drain() } else { Ok(()) }
    }

    /// Hands the queued writes to each device in one request. They are gone
    /// from the queue whatever the answer: a failed batch is a failed write,
    /// and the pool is failed with it.
    pub fn drain(&mut self) -> Result<(), Error> {
        if self.behind.is_empty() {
            return Ok(());
        }
        let queued = core::mem::take(&mut self.behind);
        self.behind_bytes = 0;
        self.forget_run();
        for part in &mut self.parts {
            // A queued write lies on one part as a whole (`write_run`).
            let has = part.geo.addresses();
            let here = queued.iter().filter(|(address, _)| has.contains(address));
            let extents: Vec<(u64, &[u8])> = here.map(|(address, data)| (part.geo.device_block(*address), &data[..])).collect();
            if !extents.is_empty()
                && let Err(error) = part.dev.write_many(&extents, false)
            {
                self.write_failed = true;
                return Err(Error::Device(error));
            }
        }
        Ok(())
    }

    /// Whether no write is held back.
    pub fn queue_is_empty(&self) -> bool {
        self.behind.is_empty()
    }

    /// Forgets the queued writes: a checkpoint that failed wrote nothing the
    /// pool names, and what it queued must not reach the device later, among
    /// the writes of one that did not fail.
    pub fn discard(&mut self) {
        self.behind.clear();
        self.behind_bytes = 0;
    }

    /// Makes every write durable: the queue first, then the flush (rule 1:
    /// everything written before a completed flush is durable).
    pub fn sync(&mut self) -> Result<(), Error> {
        self.drain()?;
        self.forget_run();
        self.parts.iter_mut().try_for_each(|part| part.dev.flush()).map_err(Error::Device)
    }

    pub fn alloc(&mut self, blocks: u64) -> Result<u64, Error> {
        self.space.alloc(blocks).ok_or(Error::NoSpace)
    }

    pub fn alloc_node(&mut self) -> Result<u64, Error> {
        self.alloc((NODE / BLOCK) as u64)
    }
}

/// The one part of a store that a test makes.
#[cfg(test)]
pub(crate) fn one_part<D>(dev: D, geo: Geometry) -> PartHere<D> {
    let label = Label { version: crate::format::VERSION, pool: [1; 16], part: [1; 16], blocks: geo.blocks, flags: 0 };
    PartHere { dev, label, geo, seat: 0 }
}

/// A store of such parts.
#[cfg(test)]
pub(crate) fn store_of<D: BlockDevice>(parts: Vec<PartHere<D>>) -> Store<D> {
    use crate::format::{PartEntry, PartState};
    let entry = |part: &PartHere<D>| PartEntry {
        id: part.label.part,
        first: part.geo.first,
        blocks: part.geo.data_blocks(),
        held: 0,
        state: PartState::InUse,
    };
    let table = PartTable::of(&parts.iter().map(entry).collect::<Vec<_>>()).unwrap();
    Store::new(parts, table)
}

#[cfg(test)]
mod plain;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::FaultDevice;
    use crate::format::UNIT;

    fn store() -> Store<FaultDevice> {
        let geo = Geometry::new(1024).unwrap();
        store_of(vec![one_part(FaultDevice::new(1024), geo)])
    }

    fn dev(st: &Store<FaultDevice>) -> &FaultDevice {
        &st.parts[0].dev
    }

    /// What is queued goes to the part it lies on, and a run over the end of
    /// one is on none.
    #[test]
    fn writes_and_reads_find_their_part() {
        let near = Geometry::new(1024).unwrap();
        let far = Geometry { first: near.next_first(), ..Geometry::new(512).unwrap() };
        let mut st = store_of(vec![one_part(FaultDevice::new(1024), near), one_part(FaultDevice::new(512), far)]);
        let mut pointers = Vec::new();
        for (address, fill) in [(UNIT, 1), (far.first, 2), (UNIT + 1, 3), (far.first + 1, 4)] {
            let hash = st.write_run(address, &[fill; 4096]).unwrap();
            pointers.push((fill, Pointer { address, length: 4096, hash, birth: 1, kind: crate::format::KIND_CHUNK, level: 0 }));
        }
        assert!(st.write_run(near.addresses().end - 1, &[0; 8192]).is_err());
        st.drain().unwrap();
        assert_eq!((st.parts[0].dev.batches, st.parts[1].dev.batches), ((1, 2), (1, 2)));
        assert_eq!(st.parts[1].dev.image()[65 * BLOCK], 2);
        for (fill, pointer) in &pointers {
            assert_eq!(st.read_run(pointer).unwrap(), vec![*fill; 4096]);
        }
        // Read ahead takes what lies on the same part, and leaves the rest.
        let next: Vec<(u64, Pointer)> = (1..).map(|n| n * 4096).zip(pointers[1..].iter().map(|(_, pointer)| *pointer)).collect();
        let spot = Spot { object: 1, offset: 0, chunk: 4096 };
        assert!(st.kept_chunk(spot, &pointers[0].1, 4 * 4096).is_err());
        assert_eq!(&st.read_chunk(spot, &pointers[0].1, &next).unwrap()[..], &[1; 4096]);
        st.sync().unwrap();
        assert_eq!((st.parts[0].dev.counts.flushes, st.parts[1].dev.counts.flushes), (1, 1));
    }

    #[test]
    fn two_queued_writes_to_one_block_are_refused() {
        let mut st = store();
        st.write_run(UNIT + 10, &[1; 8192]).unwrap();
        // The same, inside it, over its end, over its start.
        for at in [10, 11, 9] {
            let why = st.write_run(UNIT + at, &[2; 8192]);
            assert!(matches!(why, Err(Error::Internal("two queued writes overlap"))), "{at}: {why:?}");
        }
        // Next to it, either side.
        st.write_run(UNIT + 12, &[3; 4096]).unwrap();
        st.write_run(UNIT + 9, &[3; 4096]).unwrap();
        assert_eq!(dev(&st).batches, (0, 0), "nothing has gone out");
        st.drain().unwrap();
        assert_eq!(dev(&st).batches, (1, 3));
        // After a drain the block may be written again (the device was asked).
        st.write_run(UNIT + 10, &[4; 4096]).unwrap();
    }

    /// Neither read nor written, whatever a pointer says.
    #[test]
    fn what_lies_outside_the_part_is_refused() {
        let mut st = store();
        let end = st.parts[0].geo.addresses().end;
        for (address, blocks) in [(0, 1), (UNIT - 1, 1), (UNIT - 1, 2), (end - 1, 2), (end, 1), (u64::MAX, 1)] {
            let wrote = st.write_run(address, &vec![1; blocks * BLOCK]);
            assert!(matches!(wrote, Err(Error::Corrupt(_))), "{address}: {wrote:?}");
            let pointer =
                Pointer { address, length: (blocks * BLOCK) as u32, hash: [0; 32], birth: 1, kind: crate::format::KIND_CHUNK, level: 0 };
            assert!(matches!(st.read_run(&pointer), Err(Error::Corrupt(_))), "{address}");
        }
        st.write_run(UNIT, &[1; 4096]).unwrap();
        st.write_run(end - 1, &[1; 4096]).unwrap();
    }

    #[test]
    fn a_read_of_a_queued_block_goes_after_the_write() {
        let mut st = store();
        let hash = st.write_run(UNIT + 20, &[7; 4096]).unwrap();
        let pointer = Pointer { address: UNIT + 20, length: 4096, hash, birth: 1, kind: crate::format::KIND_CHUNK, level: 0 };
        assert_eq!(st.read_run(&pointer).unwrap(), vec![7; 4096]);
        assert_eq!(dev(&st).batches.0, 1);
    }

    #[test]
    fn a_flush_goes_after_every_queued_write_and_a_discarded_queue_never_goes() {
        let mut st = store();
        st.write_run(UNIT + 30, &[1; 4096]).unwrap();
        st.sync().unwrap();
        let log = dev(&st).log().to_vec();
        assert!(matches!(log[0], crate::device::Event::Write { .. }) && log[1] == crate::device::Event::Flush);
        st.write_run(UNIT + 40, &[1; 4096]).unwrap();
        st.discard();
        st.sync().unwrap();
        assert_eq!(dev(&st).log().len(), 3, "only the flush");
    }

    #[test]
    fn the_batch_limits_drain() {
        let mut st = store();
        for i in 0..BATCH_EXTENTS as u64 {
            st.write_run(UNIT + 100 + 2 * i, &[1; 4096]).unwrap();
        }
        assert_eq!(dev(&st).batches, (1, BATCH_EXTENTS as u64), "the 64th extent sends the batch");
        let big = vec![1; dev(&st).batch_bytes() / 2 + 4096];
        st.write_run(UNIT + 300, &big).unwrap();
        st.write_run(UNIT + 500, &big).unwrap();
        assert_eq!(dev(&st).batches.0, 2, "a write that would overfill sends what is queued first");
    }
}

#[cfg(test)]
mod space_tests {
    use super::*;

    #[test]
    fn runs_of_one_checkpoint_that_adjoin_become_one() {
        let mut space = Space::new(vec![0..100]);
        for (start, count) in [(10, 2), (14, 2), (12, 2), (20, 1), (19, 1)] {
            space.defer(5, start, count).unwrap();
        }
        space.defer(6, 16, 1).unwrap();
        let waiting: Vec<_> = space.waiting.iter().flat_map(|(&s, runs)| runs.iter().map(move |(a, c)| ((s, a), c))).collect();
        assert_eq!(waiting, [((5, 10), 6), ((5, 19), 2), ((6, 16), 1)]);
        assert_eq!(space.waiting_blocks, 9);
        for (start, count) in [(10, 1), (15, 2), (9, 2), (20, 3)] {
            assert!(space.defer(5, start, count).is_err(), "{start} {count}");
        }
        space.mature(6).unwrap();
        assert!(space.free.iter().eq([(10, 7), (19, 2)]));
    }

    /// Where it says there is room, every order of the short runs and the long
    /// ones finds its places: in free runs of one place and a little more, and
    /// in long ones.
    #[test]
    fn places_beside_shorter_runs_are_there_in_any_order() {
        let mut seed = 1u64;
        let mut dice = |sides: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % sides
        };
        let (mut held, mut full) = (0, 0);
        for round in 0..30_000u64 {
            let size = [4, 5, 8, 32][dice(4) as usize];
            let longest = [size + 2, 2 * size, 6 * size][dice(3) as usize];
            let mut space = Space::new(vec![0..4096]);
            let mut at = 0;
            for _ in 0..1 + dice(12) {
                let length = 1 + dice(longest);
                space.release(at, length).unwrap();
                at += length + 1;
            }
            space.cursor = dice(at);
            let long = dice(6);
            let mut runs: Vec<u64> = (0..dice(20)).map(|_| 1 + dice(size.min(4))).collect();
            if !space.slots_beside(size, 2 * long, runs.iter().sum(), runs.len() as u64) {
                full += 1;
                continue;
            }
            held += 1;
            for _ in 0..long {
                runs.insert(dice(runs.len() as u64 + 1) as usize, size);
            }
            for (n, &count) in runs.iter().enumerate() {
                assert!(space.alloc(count).is_some(), "round {round}, size {size}: run {n} of {runs:?}");
            }
        }
        assert!(held > 1000 && full > 1000, "{held} held, {full} did not");
    }
}
