//! The pool: making one, opening one, transactions, and the checkpoint.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Bound;

use crate::ops::{Handle, LOST};
use crate::paged::Paged;
use crate::Error;
use crate::conflict::{ConflictLog, OpenSince};
use crate::device::{BATCH_EXTENTS, BLOCK, BlockDevice, DeviceError};
use crate::format::{
    self, CommitRecord, FLAG_EXPERIMENTAL, Geometry, Hash, KIND_CHUNK, Kind, Label, NAME_MAX, NODE, NODE_BLOCKS, ObjectRecord,
    PartEntry, PartState, PartTable, Pointer, REUSE_DELAY, Retention, RootRecord, SLOTS, Stamp, TimeSaid, TREE_POOL, TREE_VOLUME, UNIT, VERSION, VOLUME_MARKED,
    VolumeRecord, item, key, key_numbers, object_key, table,
};
use crate::moved::Moved;
use crate::rings::{self, Record, Slot, Verdict, Why};
use crate::separate::Leaving;
use crate::store::{Bytes, PartHere, Spot, Store, Written, ringed};
use crate::tree::Tree;

/// The one volume of a pool.
pub(crate) const VOLUME: u64 = 1;
/// The root directory's object id.
pub(crate) const ROOT: u64 = 1;
/// Keys the conflict log remembers before it forgets the oldest commits.
/// The most memory that committed, unwritten content holds once a commit has
/// returned ([`Fs::dirty_held`]): past it the content is written, ahead of the
/// checkpoint that makes it part of the pool. Writing costs no flush. A commit
/// holds at most this and what its own transaction brought. The file service
/// has 32 MiB for all it holds on its smallest machines.
pub const DIRTY_LIMIT: u64 = 2 << 20;

/// The most memory that the trees' changed nodes hold once a commit that is
/// not durable has returned: past it the commit makes a checkpoint.
pub const CHANGED_LIMIT: usize = 2 << 20;
/// How many keys are changed between two looks at it, each of which walks them.
const CHANGED_LOOK: usize = 64;

/// What one chunk held can take beyond its bytes: a heap rounds it up by less
/// than a page, and the map that names it takes some more.
const DIRTY_EACH: u64 = 4096;

/// How to make a pool.
#[derive(Clone, Debug)]
pub struct FormatOptions {
    /// The pool's identifier: 16 random bytes from the caller.
    pub pool: [u8; 16],
    /// The volume's name.
    pub name: String,
    /// The volume's retention policy.
    pub retention: Retention,
    /// The time of making.
    pub stamp: Stamp,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            pool: [0; 16],
            name: String::new(),
            retention: Retention::DEFAULT,
            stamp: Stamp::default(),
        }
    }
}

/// How to open a pool.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    /// Write nothing, ever (`docs/filesystem.md` 23.2).
    pub read_only: bool,
    /// Lets an open for writing go on from an older root when the newest
    /// root's trees do not read, or the rings do not say which root counts
    /// (`docs/filesystem-format.md` 7.2). Without it such an open is refused
    /// with [`Error::OlderRoot`] or [`Error::Unsure`]: going on from the
    /// older root gives up every checkpoint after it, and that is a choice
    /// for a person. With it, the open first makes sure of the root it uses
    /// and erases the records newer than that, so that they can never be
    /// taken for the pool again. A read-only open uses the older root either
    /// way and writes nothing.
    pub allow_rollback: bool,
    /// Has an effect only in a build with `--cfg fuzzing`: hashes are not
    /// compared, so that damaged images reach the code behind them.
    pub skip_verification_for_fuzzing: bool,
    /// The most memory the cached nodes may hold, from the first one read
    /// ([`Fs::set_cache_limit`] changes it later). `None` for the store's own
    /// bound, which suits a host: opening reads the whole map of free space,
    /// and in a bounded heap that must not stay cached.
    pub cache_limit: Option<usize>,
    /// When neither of the places a label is looked for holds one, searches
    /// the device for the second copy of a pool that ends before it
    /// (`docs/filesystem-format.md` 7). It can read the whole device, so the
    /// file service does not set it: a tool on a host does.
    pub search_for_label: bool,
    /// Of several partitions, one that has no label, or one after another that
    /// has a label of another pool, is left out, and what is given to the pool is
    /// the others.
    /// For the file service, which is started again with a partition that was
    /// being joined when it ended, or that had just left: that one may have no
    /// label yet, or none any more (`docs/design-strands.md` 7.3). If the root
    /// names it all the same, it is a part that is missing, and the open says so.
    pub leave_out_strangers: bool,
}

/// Whether a commit must be on the device before `commit` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// All or nothing, durable at the next checkpoint.
    Atomic,
    /// Durable when `commit` returns: a checkpoint is made.
    Durable,
}

/// Who wrote the newest root an opening found ([`Fs::newest_writer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Writer {
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// The sequence number of that root.
    pub sequence: u64,
    /// Its stamp: the writer's boot identifier, monotonic and wall clock.
    pub stamp: Stamp,
    /// The writer's boot is the boot identifier this opening is stamped with now: one start of the machine.
    pub this_start: bool,
    /// This opening has written a root of its own: the newest is its.
    pub written_here: bool,
    /// The open had to step back from a newer root whose trees did not read.
    pub rolled_back: bool,
    /// Nothing will be written.
    pub read_only: bool,
}

/// What a pool is, in numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolInfo {
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// The last durable checkpoint.
    pub sequence: u64,
    /// Openings for writing, this one included once it has written.
    pub epoch: u64,
    /// Device blocks.
    pub blocks: u64,
    /// Blocks of the data area.
    pub data_blocks: u64,
    /// Free blocks. A writable pool that has not written yet ([`Fs::open`])
    /// counts the waiting runs that are due here: it has them before its first
    /// change.
    pub free_blocks: u64,
    /// Blocks waiting for reuse.
    pub waiting_blocks: u64,
    /// Blocks kept back from ordinary transactions.
    pub reserve_blocks: u64,
    /// Nothing will be written.
    pub read_only: bool,
    /// The pool was opened at an older root because the trees of its newest
    /// root, the one with this sequence number, did not read.
    pub rolled_back_from: Option<u64>,
    /// Why the rings did not say which root counts: the pool is read-only.
    pub unsure: Option<Why>,
    /// A part that the newest root names and that is not here: the pool is
    /// shown, for reading only, as it was just before that part joined.
    pub missing_part: Option<rings::PartId>,
    /// A write failed; the pool must be reopened.
    pub failed: bool,
    /// The format may still change and may lose data.
    pub experimental: bool,
    /// Commits given up since the pool was opened because a change needed
    /// their room.
    pub given_up_for_room: u64,
    /// The sequence number of the oldest commit that is kept.
    pub oldest_commit: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum Over {
    /// An item's new value.
    Put(Vec<u8>),
    /// A chunk's new content.
    Data(Vec<u8>),
    /// The item or chunk is deleted.
    Gone,
}

/// What a transaction says of a key, as it lies in [`Txn`].
#[derive(Clone, Copy)]
pub(crate) enum Change<'a> {
    Put(&'a [u8]),
    Data(&'a [u8]),
    Gone,
}

const PUT: u8 = 0;
const DATA: u8 = 1;
const GONE: u8 = 2;

fn change<'a>((key, tag, value): (&'a [u8], u8, &'a [u8])) -> (&'a [u8], Change<'a>) {
    let change = match tag {
        PUT => Change::Put(value),
        DATA => Change::Data(value),
        _ => Change::Gone,
    };
    (key, change)
}

/// An open transaction: a private view that starts at the head
/// (`docs/filesystem.md` section 10). It holds what the transaction wrote and
/// what it read; nothing of it is in the volume until `Fs::commit`.
#[derive(Debug)]
pub struct Txn {
    pub(crate) base: u64,
    /// What it changed, by key. This and the two below take their memory in
    /// whole pages (`paged.rs`): what a transaction held is another's to use
    /// when it ends.
    over: Paged,
    /// The keys it read.
    reads: Paged,
    /// The ranges it listed, each as [`range_key`] makes it.
    ranges: Paged,
    /// Whether anything it did needs space.
    pub(crate) grows: bool,
    /// Objects whose change stamp this transaction set, and whether it
    /// created them: the stamps are set again at commit, to the checkpoint
    /// the transaction really lands in.
    pub(crate) stamps: BTreeMap<u64, bool>,
    /// Whether it gave a file a mark (`FileFlags`): the pool then carries
    /// the feature flag from the checkpoint this lands in.
    pub(crate) flagged: bool,
}

impl Txn {
    pub(crate) fn at(base: u64) -> Self {
        Txn {
            base,
            over: Paged::default(),
            reads: Paged::default(),
            ranges: Paged::default(),
            grows: false,
            stamps: BTreeMap::new(),
            flagged: false,
        }
    }
    /// Notes that `key` was read, for the conflict check.
    pub(crate) fn note_read(&mut self, key: &[u8]) {
        // No name makes a key this long, so no commit can change it.
        if key.len() <= Paged::KEY_MOST && !self.reads.contains(key) {
            self.reads.insert(key, 0, Vec::new());
        }
    }
    /// Notes that the keys in `[low, high)` were listed.
    pub(crate) fn note_range(&mut self, low: &[u8], high: &[u8]) {
        // A longer start than any name makes is cut: the range noted is then
        // wider, never narrower.
        let low = &low[..low.len().min(Paged::KEY_MOST / 2)];
        let key = range_key(low, high);
        if !self.ranges.contains(&key) {
            self.ranges.insert(&key, 0, Vec::new());
        }
    }
    /// The bytes of the heap that what it read holds, kept until it ends: the
    /// pages of the keys and ranges noted. One noted again adds nothing. Not
    /// part of [`Txn::size`].
    pub fn noted(&self) -> u64 {
        self.reads.held() + self.ranges.held()
    }
    /// The bytes of the heap the whole transaction holds, in pages:
    /// [`Txn::noted`], and the changed items. For a caller that bounds what
    /// all transactions hold together.
    pub fn held(&self) -> u64 {
        self.noted() + self.over.held()
    }
    /// What it changes `key` to, if it does.
    pub(crate) fn get(&self, key: &[u8]) -> Option<Change<'_>> {
        self.over.get(key).map(|(tag, value)| change((&[][..], tag, value)).1)
    }
    /// What it changed in the keys from `low` to `high`, in order.
    pub(crate) fn changes_in<'a>(&'a self, low: &[u8], high: &'a [u8]) -> impl Iterator<Item = (&'a [u8], Change<'a>)> {
        self.over.range(Bound::Included(low), Bound::Excluded(high)).map(change)
    }
    /// Everything it changed, in key order.
    pub(crate) fn changes(&self) -> impl Iterator<Item = (&[u8], Change<'_>)> {
        self.over.iter().map(change)
    }
    /// The same, given up.
    fn into_changes(self) -> impl Iterator<Item = (Vec<u8>, Over)> {
        self.over.into_records().map(|(key, tag, value)| {
            let over = match tag {
                PUT => Over::Put(value),
                DATA => Over::Data(value),
                _ => Over::Gone,
            };
            (key, over)
        })
    }
    #[cfg(test)]
    pub(crate) fn read(&self, key: &[u8]) -> bool {
        self.reads.contains(key)
    }
    pub(crate) fn keys_read(&self) -> impl Iterator<Item = &[u8]> {
        self.reads.iter().map(|(key, ..)| key)
    }
    /// The ranges it listed: the first key and the one past the last.
    pub(crate) fn ranges_listed(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.ranges.iter().map(|(key, ..)| {
            let low = usize::from(u16::from_le_bytes([key[0], key[1]]));
            key[2..].split_at(low)
        })
    }
    pub(crate) fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.grows = true;
        self.over.insert(&key, PUT, value);
    }
    /// A put that needs no new space to speak of (a record made smaller or
    /// rewritten).
    pub(crate) fn update(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.over.insert(&key, PUT, value);
    }
    pub(crate) fn data(&mut self, key: Vec<u8>, bytes: Vec<u8>) {
        self.grows = true;
        self.over.insert(&key, DATA, bytes);
    }
    pub(crate) fn gone(&mut self, key: Vec<u8>) {
        self.over.insert(&key, GONE, Vec::new());
    }
    /// When it began, on the pool's count of commits: comparable between
    /// transactions of one open pool.
    pub fn began(&self) -> u64 {
        self.base
    }
    /// Whether it does little but take away: a file or a name removed, or a file
    /// cut at the end of a chunk. The one item it may change beside that is the
    /// record of what is left.
    pub fn takes_away(&self) -> bool {
        let stays = self.changes().filter(|(_, over)| !matches!(over, Change::Gone)).count();
        !self.grows && stays <= 1 && stays < self.over.len()
    }
    /// Whether the transaction changed anything.
    pub fn is_empty(&self) -> bool {
        self.over.is_empty()
    }
    /// How much the transaction holds in memory: the items it changed, and
    /// the bytes of their keys, values and content. For a caller that
    /// bounds what one client may make it keep (review of F3, F-19).
    pub fn size(&self) -> (usize, u64) {
        let bytes = self
            .changes()
            .map(|(k, over)| {
                k.len() as u64
                    + match over {
                        Change::Put(v) | Change::Data(v) => v.len() as u64,
                        Change::Gone => 0,
                    }
            })
            .sum();
        (self.over.len(), bytes)
    }
}

/// A listed range as one key: the low one's length, the low one, the high one.
fn range_key(low: &[u8], high: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(2 + low.len() + high.len());
    key.extend_from_slice(&(low.len() as u16).to_le_bytes());
    key.extend_from_slice(low);
    key.extend_from_slice(high);
    key
}

impl Src<'_> {
    /// The transaction a change goes into.
    pub(crate) fn txn(&mut self) -> Result<&mut Txn, Error> {
        match self {
            Src::Txn(txn) => Ok(txn),
            _ => Err(Error::Denied),
        }
    }
}

/// Where a read looks.
pub(crate) enum Src<'a> {
    /// The head: everything committed.
    Head,
    /// A transaction's view: its own changes over the head.
    Txn(&'a mut Txn),
    /// A kept commit's tree.
    At(Pointer),
}

/// The read a chunk is wanted for.
#[derive(Clone, Copy)]
pub(crate) struct Reading {
    /// The file's chunk size.
    pub chunk: u64,
    /// Where the request ends in the file.
    pub end: u64,
    /// The file's size: nothing is read ahead from there on.
    pub size: u64,
}

/// The tree a file's chunk pointers are in.
pub(crate) enum ChunkPlace {
    /// The head's.
    Head,
    /// A kept commit's.
    At(Tree),
}

struct Loaded {
    pool: Tree,
    vol: VolumeRecord,
    tree: Tree,
    commits: BTreeSet<u64>,
    head_id: Hash,
}

/// A pool on a device, holding one volume.
pub struct Fs<D: BlockDevice> {
    pub(crate) st: Store<D>,
    /// Partitions with a label of this pool that are no part of it.
    aside: Vec<PartHere<D>>,
    /// The fewest blocks a partition that joins may have: [`UNIT`], but for
    /// tests.
    pub(crate) smallest_part: u64,
    /// Of the part that the opening was given first. What it says of the pool
    /// all say.
    pub(crate) label: Label,
    /// The first address of the next part to join.
    next_first: u64,
    /// The partition of the part that is out, until it is cleared, and then
    /// until it is asked for ([`Fs::take_separated`]).
    pub(crate) out: Option<PartHere<D>>,
    pub(crate) separated: Option<D>,
    /// How far the part that is leaving has been moved (`separate.rs`).
    pub(crate) leaving: Box<Leaving>,
    /// The last durable checkpoint.
    pub(crate) seq: u64,
    epoch: u64,
    epoch_counted: bool,
    pub(crate) pool: Tree,
    pub(crate) vol: VolumeRecord,
    /// The next object id to hand out. Ids handed to transactions that never
    /// commit are not used again while the pool is open; the volume record
    /// moves only when a transaction that created an object commits.
    pub(crate) next_id: u64,
    /// The volume's head.
    pub(crate) tree: Tree,
    /// The volume's kept commits.
    pub(crate) commits: BTreeSet<u64>,
    head_id: Hash,
    /// Content committed and not yet written: (object, offset) to bytes.
    pub(crate) dirty: BTreeMap<(u64, u64), Vec<u8>>,
    dirty_bytes: u64,
    /// Keys changed since the changed nodes were last measured.
    changed_keys: usize,
    /// [`DIRTY_LIMIT`], but for tests.
    dirty_limit: u64,
    /// Blocks the dirty chunks will take, the most one of them takes, how many
    /// of them are longer than a node, and the node places those take.
    dirty_blocks: u64,
    dirty_biggest: u64,
    dirty_long: u64,
    dirty_long_places: u64,
    /// Those that are no longer than a node.
    dirty_short: Short,
    dirty_nodes: DirtyNodes,
    pub(crate) vol_dirty: bool,
    pub(crate) pool_dirty: bool,
    pub(crate) read_only: bool,
    /// The newest root's sequence number, when this is not it.
    rolled_back_from: Option<u64>,
    /// [`PoolInfo::unsure`].
    unsure: Option<Why>,
    /// [`PoolInfo::missing_part`].
    missing_part: Option<rings::PartId>,
    pub(crate) failed: bool,
    /// [`Fs::set_give_up_runs`], and the commits found to hold more.
    pub(crate) give_up_runs: u64,
    pub(crate) too_many: BTreeSet<u64>,
    pub(crate) left_unsaid: usize,
    /// [`PoolInfo::given_up_for_room`].
    pub(crate) given_up_for_room: u64,
    /// The checkpoint a durable commit is making, once it is the commit's own
    /// (after any space made for it): see [`Fs::commit_target`].
    target: Option<u64>,
    /// The root in use was read at this opening, and is not known to be on the
    /// medium: see [`Fs::open`]. Boxed: an `Fs` is moved by value on a
    /// service's small stack.
    pub(crate) doubt: Option<Box<Doubt>>,
    /// The stamp of the root this opening read.
    found: Stamp,
    /// How many commits making room could not give up for want of room.
    #[cfg(test)]
    drops_refused: u64,
    /// [`SPILL_NODES`], or what a test set.
    spill_nodes: usize,
    /// See [`Fs::checkpointed`].
    made: u64,
    stamp: Stamp,
    note: String,
    /// What commits made from now say of their clock (format note, 5.3), where they have no note of their own.
    time_said: TimeSaid,
    tick: u64,
    pub(crate) log: ConflictLog,
}

/// What the take-over needs of the opening (format note, 7.3).
#[derive(Clone, Copy)]
pub(crate) struct Doubt {
    record: RootRecord,
    /// The slot for the spare copy of it.
    spare: u64,
}

/// What the chunks that wait for the next checkpoint change in the volume's
/// tree. They are put in it when they are written, and only then does it copy the
/// nodes that name them: until then this is all that says so.
#[derive(Default)]
struct DirtyNodes {
    /// The nodes on the disk above such a chunk. One that another change has
    /// copied since is counted all the same.
    below: BTreeSet<u64>,
    /// Chunks that are new, not written over, and how many rows of them, one
    /// after the other in one file, there are.
    added: u64,
    runs: u64,
    /// Where the last of them ends.
    end: Option<(u64, u64)>,
}

impl DirtyNodes {
    /// New chunks that half a leaf holds, or fewer.
    const HALF_A_LEAF: u64 = 64;

    fn add(&mut self, more: Self) {
        self.below.extend(more.below);
        self.added += more.added;
        self.runs += more.runs;
    }

    /// The most nodes that writing them takes, in a tree of this height. A row
    /// of new ones splits one leaf, and another for each half leaf it fills.
    /// Of the nodes above, one on each level is counted to split. More of them
    /// can only where as many were full, each with a hundred leaves and more
    /// below it: the reserve, a share of the volume, is then far larger than
    /// what they take.
    fn most(&self, height: u64) -> u64 {
        let splits = if self.added == 0 { 0 } else { self.runs + self.added / Self::HALF_A_LEAF + height };
        self.below.len() as u64 + splits
    }
}

/// Runs that are no longer than a node. They do not fill the places they are put
/// in: the next is put where it fits whole.
#[derive(Clone, Copy, Default)]
struct Short {
    nodes: u64,
    /// Chunks of which a place for a node takes one: as long, or a block less.
    whole: u64,
    /// The smaller ones, and their blocks.
    small: u64,
    small_blocks: u64,
}

impl Short {
    const WHOLE: u64 = NODE_BLOCKS / 2 + 1;

    const fn nodes(count: u64) -> Self {
        Self { nodes: count, whole: 0, small: 0, small_blocks: 0 }
    }

    /// A chunk of `blocks`, which are no more than a node's.
    const fn run(blocks: u64) -> Self {
        if blocks >= Self::WHOLE {
            Self { nodes: 0, whole: 1, small: 0, small_blocks: 0 }
        } else {
            Self { nodes: 0, whole: 0, small: 1, small_blocks: blocks }
        }
    }

    const fn and(self, other: Self) -> Self {
        Self {
            nodes: self.nodes + other.nodes,
            whole: self.whole + other.whole,
            small: self.small + other.small,
            small_blocks: self.small_blocks + other.small_blocks,
        }
    }

    const fn less(self, other: Self) -> Self {
        Self {
            nodes: self.nodes - other.nodes,
            whole: self.whole - other.whole,
            small: self.small - other.small,
            small_blocks: self.small_blocks - other.small_blocks,
        }
    }

    /// The blocks they take, at most.
    const fn blocks(self) -> u64 {
        (self.nodes + self.whole) * NODE_BLOCKS + self.small_blocks
    }

    /// The most places of `size` blocks they take. Never more than there are
    /// runs. The chunks come in any order, with `long` longer ones between them;
    /// no node takes its place between two of them ([`Fs::write_chunks`]), so none
    /// sends a small chunk on to a new place. The nodes of the transaction that
    /// is asked about take theirs before, and the others after.
    ///
    /// In places for a node a small one begins a new place only after one that a
    /// whole one or a longer one began, or after one that small ones have filled
    /// but for a block. A longer place is left for the next when less than a node
    /// is free in it.
    fn places(self, size: u64, long: u64) -> u64 {
        if size <= NODE_BLOCKS {
            return self.nodes + self.whole + self.small.min(self.whole + long + 1 + self.small_blocks.div_ceil(Self::WHOLE));
        }
        (self.nodes + self.whole + self.small).min(1 + self.blocks().div_ceil(size + 1 - NODE_BLOCKS))
    }
}

/// What a transaction may take from the free space, at worst, before the
/// next root: blocks in all; how many runs longer than a node, and the
/// longest of them; and the runs no longer than a node.
struct Needs {
    blocks: u64,
    long: u64,
    biggest: u64,
    /// Places for a node that the long ones take.
    long_places: u64,
    short: Short,
    /// Node places kept back for the pool tree while a checkpoint is made.
    pool_runs: u64,
    /// Blocks kept back for what a part that is leaving still holds.
    kept_back: u64,
}

impl Needs {
    const NONE: Self = Self { blocks: 0, long: 0, biggest: NODE_BLOCKS, long_places: 0, short: Short::nodes(0), pool_runs: 0, kept_back: 0 };
}

/// How many commits there is no room to give up are passed over before making
/// room stops looking: each try counts what the drop would write.
const REFUSALS: usize = 8;

/// The second label of a pool that ends before its device does, when the
/// first does not read: a label that names the block it lies in as its pool's
/// last, has the identifier of the root records in ring A, which begins where
/// it does on a device of any size, and has behind it a ring B with at least
/// one of those records in the same slot (every root is written to both, and a
/// file's content that looks like a label has no such ring). Without a root in
/// ring A nothing is searched. Looks from the device's end down, and gives up
/// when the device is gone or [`MOST_UNREAD`] blocks in a row do not read: a
/// drive pulled out may answer as a bad block for every one.
///
/// A label of a version not known here, or no root of a known one in ring
/// A and a newer one there, is the answer as the error it is: the pool has moved on, and
/// nothing older is taken for it.
#[inline(never)]
fn find_second_label<D: BlockDevice>(dev: &mut D, verify: bool) -> Option<Result<Label, Error>> {
    /// Blocks read at once.
    const STEP: u64 = 64;
    let blocks = dev.info().blocks;
    let geo = Geometry::new(blocks)?;
    let mut ring = alloc::vec![0u8; SLOTS as usize * BLOCK];
    for slot in 0..SLOTS {
        read_block(dev, geo.slot(0, slot), &mut ring[slot as usize * BLOCK..][..BLOCK])?;
    }
    let mut newer = None;
    let pool = ring.chunks_exact(BLOCK).find_map(|slot| match RootRecord::decode(slot, verify) {
        Ok(record) => record.map(|record| record.pool),
        Err(error) => {
            if matches!(error, Error::Version(_)) {
                newer = Some(error);
            }
            None
        }
    });
    let Some(pool) = pool else {
        return newer.map(Err);
    };
    let mut buf = alloc::vec![0u8; STEP as usize * BLOCK];
    let mut slot_b = alloc::vec![0u8; BLOCK];
    let mut end = blocks;
    let mut unread = 0;
    while end > 0 {
        let from = end.saturating_sub(STEP);
        let whole = match dev.read(from, &mut buf[..(end - from) as usize * BLOCK]) {
            Ok(()) => true,
            Err(DeviceError::Medium(_)) => false,
            Err(_) => return None,
        };
        for at in (from..end).rev() {
            let block = &mut buf[(at - from) as usize * BLOCK..][..BLOCK];
            // One block that does not read does not hide its neighbours.
            if !whole && !read_block(dev, at, block)? {
                unread += 1;
                if unread == MOST_UNREAD {
                    return None;
                }
                continue;
            }
            unread = 0;
            let label = match Label::decode(block) {
                Ok(label) => label,
                Err(error @ Error::Version(_)) => return Some(Err(error)),
                Err(_) => continue,
            };
            let Some(geo) = Geometry::new(label.blocks).filter(|_| label.pool == pool && label.blocks == at + 1) else {
                continue;
            };
            for slot in 0..SLOTS {
                let a = &ring[slot as usize * BLOCK..][..BLOCK];
                if RootRecord::decode(a, verify).ok().flatten().is_some()
                    && read_block(dev, geo.slot(1, slot), &mut slot_b)?
                    && slot_b == a
                {
                    return Some(Ok(label));
                }
            }
        }
        end = from;
    }
    None
}

/// A part that the newest of `records` name and that is not `here`.
fn missing(records: &[RootRecord], here: &[rings::PartId]) -> rings::PartId {
    let newest = records.iter().map(|record| record.sequence).max();
    let mut named = records.iter().filter(|record| Some(record.sequence) == newest).flat_map(Record::named);
    named.find(|id| !here.contains(id)).unwrap_or_default()
}

/// The partitions of an opening, as a root has them.
struct Arranged<D> {
    /// The parts that it names, in its order and with the addresses it gives
    /// them.
    parts: Vec<PartHere<D>>,
    /// The one that is out, if it is here.
    out: Option<PartHere<D>>,
    /// Those that it does not know.
    aside: Vec<PartHere<D>>,
}

/// All that `record` names are here (`rings::Look::candidates`).
fn arrange<D>(all: Vec<PartHere<D>>, record: &RootRecord) -> Result<Arranged<D>, Error> {
    let entry = |part: &PartHere<D>| record.parts.iter().find(|entry| entry.id == part.label.part);
    let (mut parts, aside): (Vec<_>, Vec<_>) = all.into_iter().partition(|part| entry(part).is_some());
    for part in &mut parts {
        let Some(entry) = entry(part) else { continue };
        part.geo.first = entry.first;
        if part.geo.data_blocks() != entry.blocks {
            return Err(Error::Corrupt("a part is not as large as the root says"));
        }
    }
    parts.sort_by_key(|part| part.geo.first);
    let is_out = |part: &PartHere<D>| entry(part).is_some_and(|entry| entry.state == PartState::Out);
    let out = parts.iter().position(is_out).map(|at| parts.remove(at));
    if parts.len() != record.named().len() {
        return Err(Error::Corrupt("the parts that the root names"));
    }
    Ok(Arranged { parts, out, aside })
}

/// Undoes [`arrange`]: all parts in the order the opening was given them.
fn gather<D>(from: Arranged<D>) -> Vec<PartHere<D>> {
    let mut all: Vec<_> = from.parts.into_iter().chain(from.out).chain(from.aside).collect();
    all.sort_by_key(|part| part.seat);
    all
}

/// Blocks in a row that do not read before the search gives up: 512 KiB.
const MOST_UNREAD: u32 = 128;

/// Reads one block for a search: whether it did, and `None` when the device no
/// longer answers, which ends the search.
fn read_block<D: BlockDevice>(dev: &mut D, at: u64, block: &mut [u8]) -> Option<bool> {
    match dev.read(at, block) {
        Ok(()) => Some(true),
        Err(DeviceError::Medium(_)) => {
            block.fill(0);
            Some(false)
        }
        Err(_) => None,
    }
}

/// The most changed nodes of the pool's tree a checkpoint holds before it
/// writes them (`docs/design-checkpoint-memory.md`); none for the suites that
/// try it, so that every checkpoint of theirs writes early. A node of the free
/// table takes about 65 KiB of heap as read and 100 KiB after an insert
/// (calculated), for all its 16 KiB on the drive: so many are 2 to 3 MiB.
const SPILL_NODES: usize = if cfg!(feature = "small-spill") { 0 } else { 32 };
/// The most entries of the free and waiting tables held at once at opening,
/// beside the maps they are loaded into.
const LOAD_SLICE: usize = 1024;
/// The most changed waiting runs that giving up history holds before it writes
/// them: commit after commit given up from a file whose chunks lie apart would
/// name every block of it at once.
pub(crate) const UNWRITTEN_RUNS: usize = 8192;

/// Runs kept back for the pool tree's own nodes while a checkpoint is made.
const POOL_RUNS: u64 = 8;

/// The most changed items of the moved table whose nodes a checkpoint holds
/// until it can join them: each can be in a node of its own.
const MOVED_JOINED: usize = 16;

fn blocks_of(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(BLOCK as u64)
}

impl<D: BlockDevice> Fs<D> {
    /// Makes a pool on `dev`, destroying what it held, and opens it. The
    /// volume has an empty root directory and one commit, sequence 1.
    pub fn format(mut dev: D, options: FormatOptions) -> Result<Self, Error> {
        let info = dev.info();
        if info.read_only {
            return Err(Error::ReadOnly);
        }
        if options.name.len() > NAME_MAX {
            return Err(Error::InvalidName);
        }
        let geo = Geometry::new(info.blocks).ok_or(Error::NoSpace)?;
        // In three steps, each flushed before the next, so that a power cut
        // leaves the earlier pool whole, or nothing that opens, or the new
        // pool: never the earlier pool at an older root. First the labels go;
        // then every root record (one of an earlier pool with the same
        // identifier would be taken for ours); then the new labels.
        let zeros = alloc::vec![0u8; SLOTS as usize * BLOCK];
        for block in geo.labels() {
            dev.write(block, &zeros[..BLOCK], false).map_err(Error::Device)?;
        }
        dev.flush().map_err(Error::Device)?;
        for ring in 0..2 {
            dev.write(geo.slot(ring, 0), &zeros, false).map_err(Error::Device)?;
        }
        dev.flush().map_err(Error::Device)?;
        let label = Label {
            version: VERSION,
            pool: options.pool,
            part: format::first_part(&options.pool),
            blocks: geo.blocks,
            flags: FLAG_EXPERIMENTAL,
        };
        for block in geo.labels() {
            dev.write(block, &label.encode(), false).map_err(Error::Device)?;
        }
        dev.flush().map_err(Error::Device)?;

        let mut st = Store::new(alloc::vec![PartHere { dev, label, geo, seat: 0 }], PartTable::one(label.part, &geo));
        st.space.release(geo.first, geo.data_blocks())?;
        let pool = Tree::empty(&mut st, TREE_POOL)?;
        let tree = Tree::empty(&mut st, TREE_VOLUME)?;
        let mut fs = Self {
            st,
            aside: Vec::new(),
            smallest_part: UNIT,
            label,
            next_first: geo.next_first(),
            out: None,
            separated: None,
            leaving: Box::default(),
            seq: 0,
            epoch: 0,
            epoch_counted: false,
            pool,
            next_id: ROOT + 1,
            vol: VolumeRecord {
                flags: 0,
                root: ROOT,
                next_object: ROOT + 1,
                head: 0,
                head_blocks: 0,
                dead_blocks: 0,
                retention: options.retention,
                name: options.name,
            },
            tree,
            commits: BTreeSet::new(),
            head_id: [0; 32],
            dirty: BTreeMap::new(),
            dirty_bytes: 0,
            changed_keys: 0,
            dirty_limit: DIRTY_LIMIT,
            dirty_blocks: 0,
            dirty_biggest: 0,
            dirty_long: 0,
            dirty_long_places: 0,
            dirty_short: Short::default(),
            dirty_nodes: DirtyNodes::default(),
            vol_dirty: true,
            pool_dirty: true,
            read_only: false,
            rolled_back_from: None,
            unsure: None,
            missing_part: None,
            failed: false,
            give_up_runs: u64::MAX,
            too_many: BTreeSet::new(),
            left_unsaid: 0,
            given_up_for_room: 0,
            target: None,
            doubt: None,
            found: Stamp::default(),
            #[cfg(test)]
            drops_refused: 0,
            spill_nodes: SPILL_NODES,
            made: 0,
            stamp: options.stamp,
            note: String::new(),
            time_said: TimeSaid::default(),
            tick: 0,
            log: ConflictLog::new(),
        };
        let root = ObjectRecord {
            kind: Kind::Dir,
            chunk_shift: 0,
            flags: 0,
            links: 1,
            size: 0,
            created: 1,
            changed: 1,
            parent: 0,
            stored: 0,
        };
        fs.tree.put(&mut fs.st, &object_key(ROOT, item::RECORD, &[]), root.encode())?;
        fs.checkpoint()?;
        Ok(fs)
    }

    /// Opens the pool on `dev` at the root that counts (format note, 7.2).
    /// Nothing is replayed. Nothing is written, with one exception: an open
    /// for writing that was told to go on from an older root
    /// ([`OpenOptions::allow_rollback`]) makes sure of that one and erases
    /// what is newer. Without that option an open for writing is refused
    /// where the rings do not say which root counts ([`Error::Unsure`]) or
    /// its trees do not read ([`Error::OlderRoot`]); a read-only open uses the
    /// newest that reads.
    ///
    /// The root that was read may be in the drive's volatile cache and nowhere
    /// else: its writer's flush may not have come, or may have failed, with a
    /// later one succeeding all the same. No flush here can tell. So it is in
    /// doubt until this instance has taken the pool over (format note, 7.3),
    /// which it does before its first write of any other kind, and at the
    /// first [`Fs::checkpoint`] even if nothing changed. Until then
    /// [`Fs::durable_pending`] holds.
    ///
    /// Nor is any waiting run made free here (format note, section 8): only
    /// once this root is known to be on the medium is nothing older needed. A
    /// read-only pool shows the runs as the root's tables do.
    pub fn open(dev: D, options: OpenOptions) -> Result<Self, Error> {
        Self::open_parts(alloc::vec![dev], options)
    }

    /// The label of a partition, and with it the part that it is.
    fn part_on(mut dev: D, seat: usize, options: &OpenOptions, verify: bool) -> Result<PartHere<D>, Error> {
        let info = dev.info();
        if info.blocks == 0 {
            return Err(Error::NotFormatted);
        }
        let mut block = alloc::vec![0u8; BLOCK];
        let mut label = Err(Error::NotFormatted);
        for at in [0, info.blocks - 1] {
            let read = dev.read(at, &mut block).map_err(Error::Device).and_then(|()| Label::decode(&block));
            match read {
                Ok(found) => {
                    label = Ok(found);
                    break;
                }
                // A version not known here, in either place that is looked at:
                // the pool has moved on, and an older label is not taken.
                Err(error @ Error::Version(_)) => {
                    label = Err(error);
                    break;
                }
                // The first copy's reason is the one reported, unless the
                // second is better news.
                Err(error) if at == 0 => label = Err(error),
                Err(_) => {}
            }
        }
        // A pool smaller than its device (the partition grew, or an image was
        // copied to a larger one) has its second label inside the device.
        let label = match label {
            Err(error @ (Error::NotFormatted | Error::Device(_))) if options.search_for_label => {
                find_second_label(&mut dev, verify).unwrap_or(Err(error))?
            }
            other => other?,
        };
        if label.blocks > info.blocks {
            return Err(Error::Corrupt("the device is smaller than its label says"));
        }
        // The root record says what its first address is.
        let geo = Geometry::new(label.blocks).ok_or(Error::Corrupt("label"))?;
        Ok(PartHere { dev, label, geo, seat })
    }

    /// As [`Fs::open`], with every partition that may be a part of the pool,
    /// in any order. Each must have a label, and all the same pool's. One that
    /// the root does not name (a joining that was cut left it) is kept aside
    /// ([`Fs::aside`]). Nothing is written to it, but that going back to an
    /// older root erases what is newer there too.
    // Out of line, with the other rare and large frames below: a service
    // runs on a small stack.
    #[inline(never)]
    pub fn open_parts(devices: Vec<D>, options: OpenOptions) -> Result<Self, Error> {
        let verify = !(cfg!(fuzzing) && options.skip_verification_for_fuzzing);
        let mut read_only = options.read_only;
        let mut all = Vec::with_capacity(devices.len());
        let mut without = false;
        for (seat, dev) in devices.into_iter().enumerate() {
            let part = match Self::part_on(dev, seat, &options, verify) {
                Err(Error::NotFormatted) if options.leave_out_strangers => {
                    without = true;
                    continue;
                }
                part => part?,
            };
            let first = all.first().map(|first: &PartHere<D>| first.label.pool);
            if options.leave_out_strangers && first.is_some_and(|pool| pool != part.label.pool) {
                continue;
            }
            all.push(part);
        }
        let label = all.first().ok_or(if without { Error::NotFormatted } else { Error::InvalidArgument })?.label;
        if all.iter().any(|part| part.label.pool != label.pool) {
            return Err(Error::InvalidArgument);
        }
        let mut decode = |bytes: &[u8]| match RootRecord::decode(bytes, verify) {
            Ok(Some(record)) if record.pool == label.pool => Slot::Record(record),
            Err(Error::Version(version)) => Slot::Version(version),
            // Its hash was right, and its magic. (The fuzzer does not compare
            // hashes, and is to get past this.)
            Err(_) if verify && bytes[16..32] == label.pool => Slot::Refused,
            _ => Slot::Other,
        };
        let found = rings::look(&mut ringed(&mut all), &mut decode);
        // One part that takes no writes is enough; a partition that no record
        // names is none, and nothing is written to it.
        read_only |= all.iter().any(|part| {
            let info = part.dev.info();
            let named = |record: &RootRecord| record.parts.iter().any(|entry| entry.id == part.label.part);
            (info.read_only || (info.volatile_cache && !info.flush)) && (found.records().is_empty() || found.records().iter().any(named))
        });
        let absent = || {
            let here: Vec<_> = all.iter().map(|part| part.label.part).collect();
            missing(found.records(), &here)
        };
        let mut missing_part = None;
        let (counts, unsure) = match found.verdict() {
            Verdict::Version(version) => return Err(Error::Version(version)),
            Verdict::Refused => return Err(Error::Corrupt("a root record that this version does not allow")),
            Verdict::Blank | Verdict::NoRecord => {
                return Err(found.unread().map_or(Error::NotFormatted, Error::Device));
            }
            Verdict::Copies => return Err(Error::CopiedPart),
            // For reading, as it was before the part that is missing joined.
            Verdict::BeforeJoining(at) if read_only => {
                missing_part = Some(absent());
                (Some(at), None)
            }
            Verdict::BeforeJoining(_) | Verdict::Missing => return Err(Error::MissingPart(absent())),
            Verdict::ReadOnly(why) => (None, Some(why)),
            Verdict::Opens(at) => (Some(at), None),
        };
        if let Some(why) = unsure.filter(|&why| !read_only && (!options.allow_rollback || why == Why::TwoNewest)) {
            return Err(Error::Unsure(why));
        }
        // The root that counts, and after it the newest that reads.
        let mut candidates = found.candidates();
        let newest = candidates.first().map_or(0, |&at| found.records()[at].sequence);
        if let Some(at) = counts {
            candidates.retain(|&other| other != at);
            candidates.insert(0, at);
        }

        let mut first_error = None;
        for at in candidates {
            let record = &found.records()[at];
            let Arranged { parts, mut out, mut aside } = arrange(all, record)?;
            let mut st = Store::new(parts, record.parts);
            st.moved = Moved::of(record.tree, record.moved, record.moved_entries);
            st.verify = verify;
            if let Some(limit) = options.cache_limit {
                st.cache_limit = limit;
            }
            match Self::load(&mut st, record) {
                Ok(loaded) => {
                    let Loaded { pool, vol, tree, commits, head_id } = loaded;
                    let older = counts != Some(at);
                    let mut spare = found.spare(at);
                    if older && !read_only {
                        if !options.allow_rollback {
                            return Err(Error::OlderRoot { newest, readable: record.sequence });
                        }
                        let mut every = gather(Arranged { parts: core::mem::take(&mut st.parts), out, aside });
                        rings::roll_back(&mut ringed(&mut every), &found, at, &record.encode()).map_err(Error::Device)?;
                        // The rings are as at any opening now, or this is one
                        // that is not to be written.
                        let now = rings::look(&mut ringed(&mut every), &mut decode);
                        Arranged { parts: st.parts, out, aside } = arrange(every, record)?;
                        match now.verdict() {
                            Verdict::Opens(at) if now.records()[at] == *record => spare = now.spare(at),
                            Verdict::ReadOnly(why) => return Err(Error::Unsure(why)),
                            _ => return Err(Error::Corrupt("the rings after going back")),
                        }
                    }
                    let rolled_back_from = (older && record.sequence != newest).then_some(newest);
                    return Ok(Self {
                        st,
                        aside,
                        smallest_part: UNIT,
                        label,
                        next_first: record.next_first,
                        out,
                        separated: None,
                        leaving: Box::new(Leaving::found(record.sequence)),
                        seq: record.sequence,
                        epoch: record.epoch,
                        epoch_counted: false,
                        pool,
                        next_id: vol.next_object,
                        vol,
                        tree,
                        commits,
                        head_id,
                        dirty: BTreeMap::new(),
                        dirty_bytes: 0,
                        changed_keys: 0,
                        dirty_limit: DIRTY_LIMIT,
                        dirty_blocks: 0,
                        dirty_biggest: 0,
                        dirty_long: 0,
                        dirty_long_places: 0,
                        dirty_short: Short::default(),
                        dirty_nodes: DirtyNodes::default(),
                        vol_dirty: false,
                        pool_dirty: false,
                        read_only,
                        rolled_back_from,
                        unsure: unsure.filter(|_| read_only),
                        missing_part,
                        failed: false,
                        give_up_runs: u64::MAX,
                        too_many: BTreeSet::new(),
                        left_unsaid: 0,
                        given_up_for_room: 0,
                        target: None,
                        #[cfg(test)]
                        drops_refused: 0,
                        spill_nodes: SPILL_NODES,
                        doubt: Some(Box::new(Doubt { record: *record, spare })),
                        found: record.stamp,
                        made: 0,
                        stamp: Stamp::default(),
                        note: String::new(),
                        time_said: TimeSaid::default(),
                        tick: 0,
                        log: ConflictLog::new(),
                    });
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                    all = gather(Arranged { parts: st.parts, out, aside });
                }
            }
        }
        Err(first_error.unwrap_or(Error::NotFormatted))
    }

    fn load(st: &mut Store<D>, record: &RootRecord) -> Result<Loaded, Error> {
        let pool = Tree::open(record.tree, TREE_POOL);
        st.load(&record.tree, TREE_POOL)?;
        let bytes = pool.get(st, &key(table::VOLUME, &[VOLUME], &[]))?.ok_or(Error::Corrupt("no volume"))?;
        let vol = VolumeRecord::decode(&bytes)?;

        let mut commits = BTreeSet::new();
        let mut bad = false;
        pool.scan(
            st,
            &key(table::COMMIT, &[VOLUME], &[]),
            Some(&key(table::COMMIT, &[VOLUME + 1], &[])),
            &mut |k, _| {
                match key_numbers::<2>(k) {
                    Ok(([_, sequence], [])) if sequence >= 1 && sequence <= record.sequence => {
                        commits.insert(sequence);
                    }
                    _ => bad = true,
                }
                true
            },
        )?;
        if bad || commits.last() != Some(&vol.head) {
            return Err(Error::Corrupt("commit table"));
        }
        let head = pool
            .get(st, &key(table::COMMIT, &[VOLUME, vol.head], &[]))?
            .ok_or(Error::Corrupt("no head commit"))?;
        let head = CommitRecord::decode(&head)?;
        if head.sequence != vol.head || head.tree.birth > head.sequence {
            return Err(Error::Corrupt("head commit"));
        }
        st.load(&head.tree, TREE_VOLUME)?;
        let tree = Tree::open(head.tree, TREE_VOLUME);

        // In slices: there is an entry for every run, and a list of them all
        // beside the maps they go into is several MiB.
        let mut from = alloc::vec![table::FREE];
        let mut runs: Vec<(u8, [u64; 2], u64)> = Vec::new();
        // Every key must be above the one before it: a tree that says
        // otherwise would have an entry counted twice, or read for ever.
        let mut last: Vec<u8> = Vec::new();
        loop {
            let mut next = None;
            pool.scan(st, &from, Some(&[table::WAITING + 1]), &mut |k, v| {
                let length = <[u8; 8]>::try_from(v).map(u64::from_le_bytes);
                let numbers = if k[0] == table::FREE {
                    key_numbers::<1>(k).ok().filter(|(_, rest)| rest.is_empty()).map(|([start], _)| [0, start])
                } else {
                    key_numbers::<2>(k).ok().filter(|(_, rest)| rest.is_empty()).map(|(n, _)| n)
                };
                let ordered = k > &last[..];
                last.clear();
                last.extend_from_slice(k);
                match (numbers.filter(|_| ordered), length) {
                    (Some(numbers), Ok(length)) => runs.push((k[0], numbers, length)),
                    _ => bad = true,
                }
                let more = !bad && runs.len() < LOAD_SLICE;
                if !more {
                    next = Some([k, &[0]].concat());
                }
                more
            })?;
            if bad {
                return Err(Error::Corrupt("free table"));
            }
            for (which, [sequence, start], length) in runs.drain(..) {
                if which == table::FREE {
                    st.space.load_free(start, length)?;
                } else if sequence <= record.sequence {
                    st.space.load_waiting(sequence, start, length)?;
                } else {
                    return Err(Error::Corrupt("waiting table"));
                }
            }
            match next {
                Some(next) => from = next,
                None => break,
            }
        }
        if st.space.free_blocks != record.free || st.space.waiting_blocks != record.waiting {
            return Err(Error::Corrupt("free space does not add up"));
        }
        let held: u64 = record.parts.iter().map(|part| part.held).sum();
        if held > record.moved || record.moved_entries > record.moved || (record.moved == 0) != (record.moved_entries == 0) {
            return Err(Error::Corrupt("the moved blocks do not add up"));
        }
        let closed = record.parts.iter().find(|part| matches!(part.state, PartState::Leaving | PartState::Emptied));
        st.space.close(closed.map(PartEntry::addresses));
        Ok(Loaded {
            pool,
            vol,
            tree,
            commits,
            head_id: head.id(),
        })
    }

    /// Gives the device back. Changes not in a checkpoint are lost, as in a
    /// crash. Of a pool of several parts it is the first's, as in
    /// [`Fs::device`].
    pub fn into_device(mut self) -> D {
        self.st.parts.swap_remove(0).dev
    }

    /// All its devices, the parts' in their order, one that is out and not
    /// cleared yet, and then those aside.
    pub fn into_devices(self) -> Vec<D> {
        self.st.parts.into_iter().chain(self.out).chain(self.aside).map(|part| part.dev).collect()
    }

    /// The device of the first part.
    pub fn device(&self) -> &D {
        &self.st.parts[0].dev
    }

    /// The same, to inject faults.
    pub fn device_mut(&mut self) -> &mut D {
        self.st.forget_run();
        &mut self.st.parts[0].dev
    }

    /// Every part's device, in the parts' order.
    pub fn devices(&self) -> impl Iterator<Item = &D> {
        self.st.parts.iter().map(|part| &part.dev)
    }

    /// What the root says of each part.
    pub fn parts(&self) -> &[PartEntry] {
        &self.st.table
    }

    /// Every partition that was given with the pool and is here: its
    /// identifier, its device, and what the root says of it; `None` for one
    /// that is no part ([`Fs::aside`]).
    pub fn partitions(&self) -> impl Iterator<Item = (rings::PartId, &D, Option<PartState>)> {
        let state = |id: &rings::PartId| self.st.table.iter().find(|entry| entry.id == *id).map(|entry| entry.state);
        let parts = self.st.parts.iter().chain(&self.out).map(move |part| (part, state(&part.label.part)));
        parts.chain(self.aside.iter().map(|part| (part, None))).map(|(part, state)| (part.label.part, &part.dev, state))
    }

    /// For a test: where the run that a pointer names lies, each piece as the
    /// part's number, its block there, and how many.
    #[doc(hidden)]
    pub fn places(&mut self, address: u64, blocks: u64) -> Result<Vec<(usize, u64, u64)>, Error> {
        let pieces = if self.st.may_be_moved(address) { self.st.resolve(address, blocks)? } else { alloc::vec![(address, blocks)] };
        let place = |&(at, blocks): &(u64, u64)| self.st.place(at, blocks).map(|(part, block)| (part, block, blocks));
        pieces.iter().map(place).collect::<Option<_>>().ok_or(Error::Corrupt("pointer outside the data area"))
    }

    /// The identifiers of the partitions that [`Fs::open_parts`] was given and
    /// that are no part of the pool: [`Fs::join`] may take them.
    pub fn aside(&self) -> Vec<rings::PartId> {
        self.aside.iter().map(|part| part.label.part).collect()
    }

    /// Gives back the device of one of them, before it is joined, or closed.
    pub fn take_aside(&mut self, id: &rings::PartId) -> Option<D> {
        let at = self.aside.iter().position(|part| part.label.part == *id)?;
        Some(self.aside.remove(at).dev)
    }

    /// The first address of a part that joins now.
    pub(crate) fn next_first(&self) -> u64 {
        self.next_first
    }

    /// For a test: the fewest blocks of a partition that [`Fs::join`] takes.
    #[doc(hidden)]
    pub fn set_smallest_part(&mut self, blocks: u64) {
        self.smallest_part = blocks;
    }

    /// The checkpoint that joins `part` (format note, 14.1, step 4). `table` is
    /// the parts with it. Its blocks are free for this checkpoint already:
    /// nothing counts before the root does, so a full pool can be joined.
    pub(crate) fn add_part(&mut self, part: PartHere<D>, table: PartTable) -> Result<u64, Error> {
        debug_assert!(!self.unsaved() && self.doubt.is_none(), "a joining with other changes");
        self.run_change(|fs| {
            fs.st.space.grow(part.geo.addresses())?;
            fs.next_first = part.geo.next_first();
            fs.st.table = table;
            fs.st.parts.push(part);
            fs.pool_dirty = true;
            fs.checkpoint_now()
        })
    }

    /// The volume's name, as it was formatted with.
    pub fn volume_name(&self) -> &str {
        &self.vol.name
    }

    /// The most runs of adjoining blocks that giving up one commit may free
    /// from now on: a commit that alone holds more is kept
    /// ([`Error::TooManyPieces`]), because freeing it takes memory for every
    /// run at once. There is no bound until this is called, which suits a
    /// host.
    pub fn set_give_up_runs(&mut self, runs: u64) {
        self.give_up_runs = runs;
        self.too_many.clear();
    }

    /// How many commits were found, since the last call, to be too large to
    /// give up ([`Error::TooManyPieces`]), for a log. Each is counted once.
    pub fn take_kept_commits(&mut self) -> usize {
        core::mem::take(&mut self.left_unsaid)
    }

    /// [`PoolInfo::given_up_for_room`] alone, which costs nothing.
    pub fn given_up_for_room(&self) -> u64 {
        self.given_up_for_room
    }

    /// Who wrote the newest root this opening found, and whether this opening has written one since (`docs/design-pearl-sticks.md` 7.2, the
    /// writer of a stick). Nothing is read from the medium: the record was read by the open. Taking the pool over writes that same root
    /// again, and not one of this opening. "This start" is the boot identifier the stamp this pool is given now (`set_time`) carries:
    /// nonzero and equal.
    pub fn newest_writer(&self) -> Writer {
        let written_here = self.made != 0;
        let stamp = if written_here { self.stamp } else { self.found };
        let this_start = written_here || (stamp.boot != [0; 16] && stamp.boot == self.stamp.boot);
        Writer {
            pool: self.label.pool,
            sequence: self.seq,
            stamp,
            this_start,
            written_here,
            rolled_back: self.rolled_back_from.is_some(),
            read_only: self.read_only,
        }
    }

    /// What the pool is.
    pub fn info(&self) -> PoolInfo {
        // A writable pool whose root is in doubt takes the pool over before
        // the first change, and has these then: they are counted as free.
        let due = match self.seq.checked_sub(REUSE_DELAY) {
            Some(upto) if self.doubt.is_some() && !self.read_only => self.st.space.due_next(upto),
            _ => 0,
        };
        // A part that is leaving is counted as gone, and what it still holds as
        // moved already.
        let in_use = |part: &&PartEntry| part.state == PartState::InUse;
        PoolInfo {
            pool: self.label.pool,
            sequence: self.seq,
            epoch: self.epoch,
            blocks: self.parts().iter().filter(in_use).map(|part| part.blocks + format::OVERHEAD).sum(),
            data_blocks: self.parts().iter().filter(in_use).map(|part| part.blocks).sum(),
            free_blocks: (self.st.space.open_free() + due).saturating_sub(self.to_move()),
            waiting_blocks: self.st.space.open_waiting() - due,
            reserve_blocks: self.reserve(),
            read_only: self.read_only,
            rolled_back_from: self.rolled_back_from,
            unsure: self.unsure,
            missing_part: self.missing_part,
            failed: self.failed || self.st.write_failed,
            experimental: self.label.flags & FLAG_EXPERIMENTAL != 0,
            given_up_for_room: self.given_up_for_room,
            oldest_commit: self.commits.first().copied().unwrap_or(self.vol.head),
        }
    }

    /// The sequence number of the checkpoint the last durable [`Fs::commit`]
    /// was making when it failed: the commit's own, after any checkpoint that
    /// made space for it (which is an earlier number), or `None` if it never
    /// got as far as its own. A caller that lost the device mid-commit asks
    /// the reopened pool whether that number is its head.
    pub const fn commit_target(&self) -> Option<u64> {
        self.target
    }

    /// Whether something the pool answers from is not known to be on the
    /// medium: changes in no checkpoint ([`Fs::unsaved`]), or a root that was
    /// read at the opening ([`Fs::open`]). A caller must not say that anything
    /// is durable while this holds; [`Fs::checkpoint`] ends it, or fails. A
    /// read-only pool that was opened stays so.
    pub fn durable_pending(&self) -> bool {
        self.unsaved() || self.doubt.is_some()
    }

    /// Whether `handle`'s object is one this pool has given a number. A handle
    /// that was held across an opening may name an object that was never
    /// written, and its number is the next one made (see [`Handle::gone`]).
    pub fn has_made(&self, handle: &Handle) -> bool {
        handle.id() < self.next_id
    }

    /// Forgets [`Fs::commit_target`], before a request.
    pub fn clear_commit_target(&mut self) {
        self.target = None;
    }

    /// Bytes written to the device since the pool was opened, by kind.
    pub fn written(&self) -> Written {
        self.st.written
    }

    /// Runs of blocks read from the device for the trees and files since the
    /// pool was opened, for a caller that bounds what one request costs.
    pub fn device_reads(&self) -> u64 {
        self.st.reads
    }

    /// Sets the time the next checkpoints are stamped with. The core has no
    /// clock: time is an input. Nothing is said of its wall clock until
    /// [`Self::set_time_kind`] says it: what was said of another time does not
    /// go with this one.
    pub fn set_time(&mut self, stamp: Stamp) {
        self.stamp = stamp;
        self.time_said = TimeSaid::default();
    }

    /// Says how far the time just given to [`Self::set_time`] can be trusted, for the commits with it.
    pub fn set_time_kind(&mut self, said: impl Into<TimeSaid>) {
        self.time_said = said.into();
    }

    /// The note of the commit being made: the one that was set, or else what is to be said of its time.
    fn take_note(&mut self) -> String {
        match self.note.is_empty() && self.stamp.wall.is_some() {
            true => self.time_said.note(),
            false => core::mem::take(&mut self.note),
        }
    }

    /// Sets the note of the next commit.
    pub fn set_note(&mut self, note: &str) -> Result<(), Error> {
        if note.len() > NAME_MAX {
            return Err(Error::TooLarge);
        }
        self.note = note.into();
        Ok(())
    }

    /// The sequence number the next checkpoint will have: what a change made
    /// now is stamped with.
    pub(crate) fn next(&self) -> u64 {
        self.seq + 1
    }

    /// The blocks kept back so that what takes away can always be done (format
    /// note, 8.1).
    pub(crate) fn reserve(&self) -> u64 {
        let moved = self.st.moved.entries.saturating_mul(3).div_ceil(64);
        (self.st.data_blocks() / 64).max(64).saturating_add(moved)
    }

    pub(crate) fn writable(&self) -> Result<(), Error> {
        if self.failed || self.st.write_failed {
            Err(Error::Failed)
        } else if self.read_only {
            Err(Error::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// No root names what was queued and never landed, whoever met the failed
    /// write and took it for something else.
    fn all_written(&self) -> Result<(), Error> {
        if self.st.write_failed { Err(Error::Failed) } else { Ok(()) }
    }

    /// Runs a change to the head. If it fails the pool is failed: what is in
    /// memory may be half done, and is never written
    /// (`docs/filesystem.md` 10.4).
    pub(crate) fn mutate<T>(&mut self, change: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        self.take_over()?;
        self.run_change(change)
    }

    pub(crate) fn run_change<T>(&mut self, change: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        let result = change(self);
        if result.is_err() {
            self.failed = true;
            self.st.discard();
        }
        result
    }

    // ---- reading items ----

    pub(crate) fn commit_record(&mut self, sequence: u64) -> Result<CommitRecord, Error> {
        if !self.commits.contains(&sequence) {
            return Err(Error::NotFound);
        }
        let bytes = self
            .pool
            .get(&mut self.st, &key(table::COMMIT, &[VOLUME, sequence], &[]))?
            .ok_or(Error::Corrupt("commit table"))?;
        let record = CommitRecord::decode(&bytes)?;
        if record.sequence != sequence || record.tree.birth > sequence {
            return Err(Error::Corrupt("commit record"));
        }
        Ok(record)
    }

    pub(crate) fn item(&mut self, src: &mut Src<'_>, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        match src {
            Src::Head => self.tree.get(&mut self.st, key),
            Src::At(root) => Tree::open(*root, TREE_VOLUME).get(&mut self.st, key),
            Src::Txn(txn) => {
                txn.note_read(key);
                match txn.get(key) {
                    Some(Change::Put(value)) => Ok(Some(value.to_vec())),
                    Some(Change::Gone) => Ok(None),
                    Some(Change::Data(_)) => Err(Error::Corrupt("a chunk read as an item")),
                    None => self.tree.get(&mut self.st, key),
                }
            }
        }
    }

    /// The first `most` of [`Self::items`] in a range of directory entries.
    /// No more of the tree is read than holds them, and no more than them is
    /// held, so that a listing of a long folder costs each request its own
    /// names and not all that follow.
    #[allow(clippy::type_complexity)]
    pub(crate) fn entries_first(&mut self, src: &mut Src<'_>, low: &[u8], high: &[u8], most: usize) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        if let Src::Txn(txn) = src {
            txn.note_range(low, high);
        }
        let mut out = Vec::new();
        if most == 0 {
            return Ok(out);
        }
        // What the transaction changed, laid over the tree as it is read: no
        // more than `most` entries are ever held, however long the folder.
        let at = match src {
            Src::At(root) => Some(*root),
            _ => None,
        };
        let mut over = match src {
            Src::Txn(txn) => Some(txn.changes_in(low, high).peekable()),
            _ => None,
        };
        let mut take = |k: &[u8], v: &[u8]| {
            let mut stored = true;
            while let Some((key, change)) = over.as_mut().and_then(|over| over.next_if(|(key, _)| *key <= k)) {
                stored &= key != k;
                if let Change::Put(value) = change {
                    out.push((key.to_vec(), value.to_vec()));
                    if out.len() == most {
                        return false;
                    }
                }
            }
            if stored {
                out.push((k.to_vec(), v.to_vec()));
            }
            out.len() < most
        };
        match at {
            Some(root) => Tree::open(root, TREE_VOLUME).scan(&mut self.st, low, Some(high), &mut take)?,
            None => self.tree.scan(&mut self.st, low, Some(high), &mut take)?,
        }
        // What was added after the last entry of the tree.
        for (key, change) in over.into_iter().flatten() {
            if out.len() == most {
                break;
            }
            if let Change::Put(value) = change {
                out.push((key.to_vec(), value.to_vec()));
            }
        }
        Ok(out)
    }

    /// The items with keys in `[low, high)`, chunks excluded by the callers'
    /// choice of range.
    #[allow(clippy::type_complexity)]
    pub(crate) fn items(&mut self, src: &mut Src<'_>, low: &[u8], high: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        match src {
            Src::Head => self.tree.range(&mut self.st, low, Some(high)),
            Src::At(root) => Tree::open(*root, TREE_VOLUME).range(&mut self.st, low, Some(high)),
            Src::Txn(txn) => {
                txn.note_range(low, high);
                let mut merged: BTreeMap<Vec<u8>, Vec<u8>> =
                    self.tree.range(&mut self.st, low, Some(high))?.into_iter().collect();
                for (k, over) in txn.changes_in(low, high) {
                    match over {
                        Change::Put(value) => {
                            merged.insert(k.to_vec(), value.to_vec());
                        }
                        Change::Gone => {
                            merged.remove(k);
                        }
                        Change::Data(_) => {}
                    }
                }
                Ok(merged.into_iter().collect())
            }
        }
    }

    /// The bytes of the chunk at `offset` that `pointer`, found at `place`,
    /// names. If they are not in memory, chunks that follow it may be read in
    /// the same request ([`Store::read_chunk`]): the ones this request goes on
    /// to, and the next few when the file is being read in order.
    pub(crate) fn stored_chunk(
        &mut self,
        src: &Src<'_>,
        place: &ChunkPlace,
        object: u64,
        offset: u64,
        pointer: Pointer,
        reading: Reading,
    ) -> Result<Bytes, Error> {
        if pointer.kind != KIND_CHUNK {
            return Err(Error::Corrupt("chunk pointer"));
        }
        let spot = Spot { object, offset, chunk: reading.chunk };
        let need = reading.end.div_ceil(reading.chunk).saturating_mul(reading.chunk).saturating_sub(offset);
        let mut room = match self.st.kept_chunk(spot, &pointer, need) {
            Ok(bytes) => return Ok(bytes),
            Err(ahead) => ahead.saturating_sub(pointer.blocks() as usize * BLOCK),
        };
        let mut next = Vec::new();
        let mut at = offset;
        while next.len() + 1 < BATCH_EXTENTS {
            at = match at.checked_add(reading.chunk) {
                // Not worth asking for one that would not fit.
                Some(at) if at < reading.size && room >= (reading.chunk.min(reading.size - at)) as usize => at,
                _ => break,
            };
            // Not noted as read by a transaction: nobody asked for it, and it
            // must not make a commit conflict.
            match self.next_pointer(src, place, object, at) {
                Ok(Some(pointer)) if pointer.blocks() as usize * BLOCK <= room => {
                    room -= pointer.blocks() as usize * BLOCK;
                    next.push((at, pointer));
                }
                // The request took as long as one may: no second one after it.
                // Something wrong there is for the read that asks for it.
                Err(error) => {
                    self.st.stop_ahead(object);
                    if matches!(error, Error::Device(DeviceError::Timeout)) {
                        return Err(error);
                    }
                    break;
                }
                // A hole, or a change not written yet.
                _ => break,
            }
        }
        self.st.read_chunk(spot, &pointer, &next)
    }

    /// Where the stored chunk of `object` at `offset` is, unless the view has
    /// a newer one in memory.
    fn next_pointer(&mut self, src: &Src<'_>, place: &ChunkPlace, object: u64, offset: u64) -> Result<Option<Pointer>, Error> {
        let logical = format::chunk_key(object, offset);
        if matches!(src, Src::Txn(txn) if txn.get(&logical).is_some())
            || (!matches!(src, Src::At(_)) && self.dirty.contains_key(&(object, offset)))
        {
            return Ok(None);
        }
        let value = match place {
            ChunkPlace::Head => self.tree.get(&mut self.st, &logical)?,
            ChunkPlace::At(tree) => tree.get(&mut self.st, &logical)?,
        };
        let pointer = value.map(|value| Pointer::decode(&value)).transpose()?;
        Ok(pointer.filter(|p| p.kind == KIND_CHUNK))
    }

    /// The stored bytes of the chunk of `object` at `offset`.
    pub(crate) fn chunk(&mut self, src: &mut Src<'_>, object: u64, offset: u64, chunk: u64) -> Result<Option<Vec<u8>>, Error> {
        let only = Reading { chunk, end: offset.saturating_add(1), size: 0 };
        Ok(self.chunk_bytes(src, object, offset, only)?.map(Bytes::into_vec))
    }

    /// [`Self::chunk`] without the copy when the bytes are the cache's.
    pub(crate) fn chunk_bytes(
        &mut self,
        src: &mut Src<'_>,
        object: u64,
        offset: u64,
        reading: Reading,
    ) -> Result<Option<Bytes>, Error> {
        let k = format::chunk_key(object, offset);
        if let Src::At(root) = src {
            let tree = Tree::open(*root, TREE_VOLUME);
            let Some(value) = tree.get(&mut self.st, &k)? else { return Ok(None) };
            return self.stored_chunk(src, &ChunkPlace::At(tree), object, offset, Pointer::decode(&value)?, reading).map(Some);
        }
        if let Src::Txn(txn) = src {
            txn.note_read(&k);
            match txn.get(&k) {
                Some(Change::Data(bytes)) => return Ok(Some(Bytes::Owned(bytes.to_vec()))),
                Some(Change::Gone) => return Ok(None),
                Some(Change::Put(_)) => return Err(Error::Corrupt("an item read as a chunk")),
                None => {}
            }
        }
        if let Some(bytes) = self.dirty.get(&(object, offset)) {
            return Ok(Some(Bytes::Owned(bytes.clone())));
        }
        let Some(value) = self.tree.get(&mut self.st, &k)? else { return Ok(None) };
        self.stored_chunk(src, &ChunkPlace::Head, object, offset, Pointer::decode(&value)?, reading).map(Some)
    }

    /// Of the chunks of `object` at and past `from`, where every `step`th one
    /// after the first begins, ascending. One walk of the file's keys that
    /// holds no more than what it answers.
    pub(crate) fn chunk_marks(&mut self, src: &mut Src<'_>, object: u64, from: u64, step: usize) -> Result<Vec<u64>, Error> {
        let mut marks = Vec::new();
        let mut count = 0usize;
        let mut take = |offset| {
            if count > 0 && count % step == 0 {
                marks.push(offset);
            }
            count += 1;
        };
        let low = format::chunk_key(object, from);
        let high = object_key(object, item::CHUNK + 1, &[]);
        // What the tree does not say: chunks not written yet, and what the
        // transaction changed. Each is there or gone.
        let mut over = BTreeMap::new();
        if !matches!(src, Src::At(_)) {
            over.extend(self.dirty.range((object, from)..=(object, u64::MAX)).map(|(&(_, offset), _)| (offset, true)));
        }
        if let Src::Txn(txn) = src {
            txn.note_range(&low, &high);
            for (k, change) in txn.changes_in(&low, &high) {
                let offset = format::object_key_parts(k).and_then(|(_, _, rest)| format::chunk_offset(rest))?;
                over.insert(offset, !matches!(change, Change::Gone));
            }
        }
        let mut over = over.into_iter().peekable();
        let mut bad = false;
        let mut visit = |k: &[u8], _: &[u8]| {
            let Ok(offset) = format::object_key_parts(k).and_then(|(_, _, rest)| format::chunk_offset(rest)) else {
                bad = true;
                return true;
            };
            let mut there = true;
            while let Some((other, is)) = over.next_if(|&(other, _)| other <= offset) {
                if other == offset {
                    there = is;
                } else if is {
                    take(other);
                }
            }
            if there {
                take(offset);
            }
            true
        };
        match src {
            Src::At(root) => Tree::open(*root, TREE_VOLUME).scan(&mut self.st, &low, Some(&high), &mut visit)?,
            _ => self.tree.scan(&mut self.st, &low, Some(&high), &mut visit)?,
        }
        if bad {
            return Err(Error::Corrupt("chunk key"));
        }
        over.filter(|(_, there)| *there).for_each(|(offset, _)| take(offset));
        Ok(marks)
    }

    /// The offsets, from `from` up, at which `object` has a chunk.
    /// Where the chunks of `object` at and past `from` begin; of more than
    /// `keep`, only the last `keep`, so that asking about a large file takes
    /// little memory.
    pub(crate) fn chunk_offsets(&mut self, src: &mut Src<'_>, object: u64, from: u64, keep: usize) -> Result<Vec<u64>, Error> {
        let low = format::chunk_key(object, from);
        let high = object_key(object, item::CHUNK + 1, &[]);
        let mut offsets = BTreeSet::new();
        let mut bad = false;
        let mut visit = |k: &[u8], _: &[u8]| {
            match format::object_key_parts(k).and_then(|(_, _, rest)| format::chunk_offset(rest)) {
                Ok(offset) => {
                    offsets.insert(offset);
                    if offsets.len() > keep {
                        offsets.pop_first();
                    }
                }
                Err(_) => bad = true,
            }
            true
        };
        match src {
            Src::At(root) => Tree::open(*root, TREE_VOLUME).scan(&mut self.st, &low, Some(&high), &mut visit)?,
            _ => self.tree.scan(&mut self.st, &low, Some(&high), &mut visit)?,
        }
        if bad {
            return Err(Error::Corrupt("chunk key"));
        }
        if !matches!(src, Src::At(_)) {
            for (&(_, offset), _) in self.dirty.range((object, from)..=(object, u64::MAX)) {
                offsets.insert(offset);
                if offsets.len() > keep {
                    offsets.pop_first();
                }
            }
        }
        if let Src::Txn(txn) = src {
            txn.note_range(&low, &high);
            for (k, over) in txn.changes_in(&low, &high) {
                let offset = format::object_key_parts(k).and_then(|(_, _, rest)| format::chunk_offset(rest))?;
                match over {
                    Change::Gone => {
                        offsets.remove(&offset);
                    }
                    _ => {
                        offsets.insert(offset);
                    }
                }
            }
        }
        Ok(offsets.into_iter().collect())
    }

    // ---- transactions ----

    /// Starts a transaction.
    pub fn begin(&mut self) -> Txn {
        Txn::at(self.tick)
    }

    /// Drops a transaction. Nothing of it was in the volume.
    pub fn abort(&mut self, txn: Txn) {
        drop(txn);
    }

    fn conflicts(&self, owner: u64, txn: &Txn) -> bool {
        self.log.conflicts(owner, txn)
    }

    /// Blocks a transaction may need, at worst, to reach the next root.
    /// `nodes` is how many nodes the head's tree has, when the caller went
    /// to the trouble of counting them.
    fn needs(&self, txn: &Txn, nodes: Option<u64>) -> Needs {
        let mut data = 0;
        let mut bytes = 0;
        let mut long = 0;
        let mut long_places = 0;
        let mut short = Short::default();
        let mut biggest = NODE_BLOCKS;
        // Chunks that do not follow the one before: where such a one is new, a
        // leaf of its own may split for it.
        let (mut apart, mut end) = (0u64, None);
        for (k, over) in txn.changes() {
            match over {
                Change::Data(d) => {
                    let blocks = blocks_of(d.len());
                    data += blocks;
                    if blocks > NODE_BLOCKS {
                        long += 1;
                        long_places += blocks.div_ceil(NODE_BLOCKS);
                        biggest = biggest.max(blocks);
                    } else {
                        short = short.and(Short::run(blocks));
                    }
                    let at = format::object_key_parts(k).and_then(|(object, _, rest)| Ok((object, format::chunk_offset(rest)?))).ok();
                    if at.is_none() || at != end {
                        apart += 1;
                    }
                    end = at.map(|(object, offset)| (object, offset + d.len() as u64));
                }
                Change::Put(v) => bytes += k.len() + v.len() + 4,
                Change::Gone => bytes += 64,
            }
        }
        let items = txn.over.len() as u64;
        // Nodes made new: no more than the paths of the items, nor than the
        // nodes the head has, plus splits, plus the dead list's growth.
        let paths = (items * self.tree.height()).min(nodes.unwrap_or(self.vol.head_blocks / NODE_BLOCKS + 1));
        let mut nodes = paths + (bytes / (NODE / 2)) as u64 + self.tree.height() + 2;
        nodes += items / 128;
        // What the two nodes above cover of them is one.
        nodes += apart.saturating_sub(1);
        Needs {
            blocks: data + nodes * NODE_BLOCKS,
            long,
            biggest,
            long_places,
            short: short.and(Short::nodes(nodes)),
            pool_runs: POOL_RUNS,
            kept_back: self.room_for_move(),
        }
    }

    /// What [`Self::needs`] asks for, for a transaction that only takes
    /// away: the nodes on the paths to what it changes are counted, not
    /// estimated. The estimate is generous, and on a full pool there is only
    /// the reserve to be generous with.
    fn needs_to_take(&mut self, txn: &Txn) -> Result<Needs, Error> {
        let mut needs = self.needs(txn, None);
        let mut bytes = 0;
        let mut below = BTreeSet::new();
        let mut root = false;
        for (k, _) in txn.changes() {
            root |= self.tree.path(&mut self.st, k, &mut below)?;
        }
        // A node that gets small takes its neighbour with it: at most
        // twice as many, and no more than there are.
        let beside = 2 * below.len() as u64;
        let there = self.tree.nodes(&mut self.st)?;
        let mut nodes = beside.min(there) + u64::from(root);
        for (k, over) in txn.changes() {
            match over {
                Change::Put(v) => bytes += k.len() + v.len() + 4,
                Change::Gone => bytes += 64,
                Change::Data(_) => {}
            }
        }
        // What the dead list grows by.
        nodes += (bytes / (NODE / 2)) as u64;
        // Chunks that no kept version has are freed at once, each perhaps with
        // an item of the moved table.
        if self.st.moved.entries != 0 {
            let chunks = txn.changes().filter(|(k, over)| matches!(over, Change::Gone) && k.get(8) == Some(&item::CHUNK)).count();
            nodes += (chunks as u64).min(self.moved_leaves()?);
        }
        needs.blocks = nodes * NODE_BLOCKS;
        needs.short = Short::nodes(nodes);
        // It may use what the move of a part waits for.
        needs.kept_back = 0;
        needs.pool_runs = self.pool_runs()?;
        Ok(needs)
    }

    /// What `txn` needs as the pool stands.
    fn needs_now(&mut self, txn: &Txn, extra: u64) -> Result<Needs, Error> {
        // A transaction with data is one that grows, so one that does not
        // has no long run.
        if !txn.grows {
            return self.needs_to_take(txn);
        }
        let needs = self.needs(txn, None);
        if self.enough(&needs, extra) {
            return Ok(needs);
        }
        // The quick estimate is generous; count before giving history up.
        let nodes = self.tree.nodes(&mut self.st)?;
        Ok(self.needs(txn, Some(nodes)))
    }

    /// Whether the free space holds what `needs` asks for and what earlier
    /// commits still have to write, with `extra` blocks to spare. Blocks are
    /// not enough: a chunk or a node is one run, and free space in pieces
    /// smaller than it is of no use to it.
    ///
    /// The test: count the places a longest run fits. A long run takes at
    /// most one away. The allocator goes forward from where it last took, so
    /// short runs fill a place as far as they fit ([`Short::places`]) before
    /// they start on the next, and are set back to a new place at most once for
    /// each long run between them. Where the free space is in long runs they
    /// take fewer ([`crate::store::Space::slots_beside`]).
    fn enough(&self, needs: &Needs, extra: u64) -> bool {
        let space = &self.st.space;
        let biggest = needs.biggest.max(self.dirty_biggest);
        let long = needs.long + self.dirty_long;
        let pool_runs = needs.pool_runs + self.pending_nodes();
        let unwritten = self.unwritten_blocks();
        let short = needs.short.and(self.unwritten_short());
        let all_short = short.and(Short::nodes(pool_runs));
        space.open_free() >= needs.blocks + unwritten + extra + needs.kept_back
            && space.slots_beside(biggest, 2 * long + 2, all_short.blocks(), all_short.places(biggest, long))
            // What is kept back must be where nodes fit, or it is of no use
            // to the removal it is kept for.
            && (extra == 0
                || space.slots_beside(
                    NODE_BLOCKS,
                    extra.div_ceil(NODE_BLOCKS),
                    needs.blocks + unwritten,
                    needs.long_places + self.dirty_long_places + short.places(NODE_BLOCKS, long),
                ))
    }

    /// The runs of [`Self::unwritten_blocks`] that are no longer than a node.
    fn unwritten_short(&self) -> Short {
        self.dirty_short.and(Short::nodes(self.dirty_nodes.most(self.tree.height())))
    }

    /// Blocks that earlier commits still take from the free space, when the next
    /// checkpoint writes their chunks: the chunks, and the nodes of the
    /// volume's tree that name them. A commit's other changes have their nodes'
    /// places already.
    fn unwritten_blocks(&self) -> u64 {
        self.dirty_blocks + self.dirty_nodes.most(self.tree.height()) * NODE_BLOCKS
    }

    /// Commits a transaction: all of it or none. `Conflict` if another
    /// transaction committed, since this one began, a change to anything this
    /// one read or wrote. With `Durable` a checkpoint follows.
    ///
    /// Answers the sequence number of the commit it is in, or will be in.
    pub fn commit(&mut self, txn: Txn, durability: Durability) -> Result<u64, Error> {
        self.commit_as(0, txn, durability)
    }

    /// Whether what `txn` changes fits in the share of the conflict log that
    /// `owner`, any number, has. What makes room is forgotten changes, and a
    /// transaction that may have needed one conflicts; none that is among
    /// `open.kept` ever does for that. If the answer is no, nothing was changed.
    ///
    /// A caller with several clients asks this right before [`Self::commit_as`]
    /// (`docs/design-storage-fairness.md`).
    pub fn log_has_room(&mut self, owner: u64, txn: &mut Txn, open: &OpenSince) -> bool {
        self.log.room(owner, txn, open, self.tick)
    }

    /// The bytes of content and of items that `txn` gives the next checkpoint to
    /// write. Content that replaces what waits for that checkpoint already counts
    /// only as far as it is larger. The trees' nodes are not here:
    /// [`Self::tree_bytes`].
    pub fn stores(&self, txn: &Txn) -> (u64, u64) {
        let (mut content, mut items) = (0, 0);
        for (k, over) in txn.changes() {
            match over {
                Change::Gone => {}
                Change::Data(v) => {
                    let waits = format::object_key_parts(k)
                        .and_then(|(object, _, rest)| Ok((object, format::chunk_offset(rest)?)))
                        .ok()
                        .and_then(|at| self.dirty.get(&at));
                    content += blocks_of(v.len()).saturating_sub(waits.map_or(0, |old| blocks_of(old.len()))) * BLOCK as u64;
                }
                Change::Put(v) => items += (k.len() + v.len()) as u64,
            }
        }
        (content, items)
    }

    /// The runs of adjoining blocks that are free or waiting for reuse, for
    /// the test of the file service's heap.
    #[doc(hidden)]
    pub fn free_pieces(&self) -> u64 {
        self.st.space.pieces()
    }

    /// The bytes of tree nodes that checkpoints of this open pool have written,
    /// without the pool's own tables, whose old nodes no version keeps.
    pub fn tree_bytes(&self) -> u64 {
        self.st.written.volume_node_bytes
    }

    /// The bytes of a path from the root of the volume's tree: what a checkpoint
    /// writes of it for the smallest change.
    pub fn path_bytes(&self) -> u64 {
        self.tree.height() * NODE as u64
    }

    /// Everything `txn` changes, and for each the most bytes of tree nodes that a
    /// checkpoint writes for it, about, beside [`Self::path_bytes`].
    pub fn tree_bytes_at_most(&self, txn: &Txn) -> Vec<(Vec<u8>, u64)> {
        /// What a node keeps beside an item's key and value, at the most.
        const ITEM: usize = 16;
        /// A chunk's item, in nodes that may be half empty.
        const CHUNK: u64 = 256;
        let leaf = NODE as u64;
        // Objects it creates with one number after the other lie side by side: that
        // is their bytes, in nodes that may be half empty, and a leaf where each such
        // run begins. Numbers are given out before the commit, so what another
        // transaction made in between ends a run. One removed again does not: it
        // counts as a leaf itself, below.
        let created = |object: &u64| txn.stamps.get(object) == Some(&true);
        let follows = |object: u64| created(&object.wrapping_sub(1));
        let most = |k: &[u8], over: Change<'_>| {
            let Ok((object, kind, _)) = format::object_key_parts(k) else { return 0 };
            match over {
                Change::Put(v) if created(&object) => {
                    let begins = if kind == item::RECORD && !follows(object) { leaf } else { 0 };
                    begins + 2 * (k.len() + v.len() + ITEM) as u64
                }
                Change::Data(_) if created(&object) => CHUNK,
                // Names may be long, and a client chooses where in a large folder
                // they go: beside the leaf it can take the other half of a split,
                // or a node above that no other shares.
                Change::Put(_) | Change::Gone if kind == item::ENTRY => 2 * NODE as u64,
                // Those taken away from a file are side by side, and the leaf of
                // its record is counted beside them.
                Change::Gone if kind == item::CHUNK => CHUNK,
                _ => leaf,
            }
        };
        txn.changes().map(|(k, over)| (k.to_vec(), most(k, over))).collect()
    }

    /// [`Self::commit`], by one of the clients [`Self::log_has_room`] tells
    /// apart.
    pub fn commit_as(&mut self, owner: u64, mut txn: Txn, durability: Durability) -> Result<u64, Error> {
        self.writable()?;
        self.target = None;
        // What changes nothing writes nothing, not even to take the pool over.
        if txn.over.is_empty() {
            return if durability == Durability::Durable {
                self.target = Some(self.next());
                self.checkpoint()
            } else {
                Ok(if self.vol_dirty { self.next() } else { self.vol.head })
            };
        }
        if self.conflicts(owner, &txn) {
            return Err(Error::Conflict);
        }
        // Before anything is promised about space.
        self.take_over()?;
        let extra = if txn.grows { self.reserve() } else { 0 };
        let mut needs = self.needs_now(&txn, extra)?;
        if !txn.grows {
            // It may use what is kept back, and first tries not to: history
            // is given up for it as for one that adds, so that the reserve is
            // whole again for the next.
            let reserve = self.reserve();
            // What earlier commits changed and no checkpoint has written is
            // written first. A checkpoint needs nodes for the pool's tables
            // that grow with what it writes, and only with the whole reserve
            // free is it known that they are there.
            if self.unsaved() && !self.enough(&needs, reserve) {
                self.checkpoint()?;
                needs = self.needs_now(&txn, extra)?;
            }
            if !self.enough(&needs, reserve) {
                self.reclaim(&needs, reserve, None)?;
                // The trees may be written anew by then.
                needs = self.needs_now(&txn, extra)?;
            }
        }
        // What the chunks that wait need of the tree is an upper bound. It is
        // made exact before anything is refused, or history given up, for it.
        if !self.enough(&needs, extra) && !self.dirty.is_empty() && self.holds_unwritten()? {
            self.checkpoint()?;
            needs = self.needs_now(&txn, extra)?;
        }
        // Making room writes checkpoints, which may write the trees anew: what
        // is needed is counted again after each, and room made once more if it
        // grew past what there is.
        if !self.enough(&needs, extra) {
            let asked = needs.blocks;
            self.reclaim(&needs, extra, None)?;
            needs = self.needs_now(&txn, extra)?;
            if needs.blocks > asked && !self.enough(&needs, extra) {
                self.reclaim(&needs, extra, None)?;
                needs = self.needs_now(&txn, extra)?;
            }
        }
        if !self.enough(&needs, extra) {
            return Err(Error::NoSpace);
        }
        let next = self.next();
        let stamps: Vec<(u64, bool)> = txn.stamps.iter().map(|(&object, &created)| (object, created)).collect();
        for (object, created) in stamps {
            let at = object_key(object, item::RECORD, &[]);
            if let Some(Change::Put(value)) = txn.get(&at) {
                let mut record = ObjectRecord::decode(value)?;
                record.changed = next;
                if created {
                    record.created = next;
                }
                txn.update(at, record.encode());
            }
        }
        let created = txn.stamps.iter().filter(|(_, created)| **created).map(|(&object, _)| object + 1).max();
        // Which of the files whose chunks change keep no history: asked
        // before anything is applied, because a removal takes the record
        // away before the chunks. The mark is fixed when a file is made, so
        // the head's record and the transaction's cannot disagree.
        let mut plain: BTreeSet<u64> = BTreeSet::new();
        // And how many bytes each of them will store: what the head's record
        // says, and the difference that each chunk makes.
        let mut stored: Vec<(u64, u64)> = Vec::new();
        // The nodes that these chunks change when they are written.
        let mut waits = DirtyNodes::default();
        let (mut size, mut whole) = (0, false);
        for (k, change) in txn.changes() {
            let (object, kind, rest) = format::object_key_parts(k)?;
            if kind != item::CHUNK {
                continue;
            }
            if stored.last().is_none_or(|last| last.0 != object) {
                let at = object_key(object, item::RECORD, &[]);
                let head = self.tree.get(&mut self.st, &at)?.map(|bytes| ObjectRecord::decode(&bytes)).transpose()?;
                let made = match txn.get(&at) {
                    Some(Change::Put(bytes)) if head.is_none() => Some(ObjectRecord::decode(bytes)?),
                    _ => None,
                };
                if head.as_ref().or(made.as_ref()).is_some_and(ObjectRecord::no_history) {
                    plain.insert(object);
                }
                let before = head.map_or((0, 0), |record| (record.size, record.stored));
                size = before.0;
                whole = before.0 == before.1;
                stored.push((object, before.1));
            }
            // There is no chunk past the size there was.
            let offset = format::chunk_offset(rest)?;
            let old = if offset < size { self.chunk_length(object, offset)? } else { 0 };
            let new = if let Change::Data(bytes) = change { bytes.len() as u64 } else { 0 };
            // A chunk that was lost is not written over: part of what comes may
            // be zeros that stand for what it held. The file can be removed.
            if whole && offset < size && old == 0 && new > 0 {
                return Err(Error::Corrupt(LOST));
            }
            if let Some((_, sum)) = stored.last_mut() {
                *sum = sum.checked_sub(old).ok_or(Error::Corrupt("the bytes a file stores"))? + new;
            }
            if new > 0 && !self.dirty.contains_key(&(object, offset)) {
                self.tree.path(&mut self.st, k, &mut waits.below)?;
                if old == 0 {
                    let before = self.dirty.range(..(object, offset)).next_back();
                    let follows = waits.end == Some((object, offset))
                        || before.is_some_and(|(&(of, at), bytes)| of == object && at + bytes.len() as u64 == offset);
                    waits.added += 1;
                    waits.runs += u64::from(!follows);
                    waits.end = Some((object, offset + new));
                }
            }
        }
        for (object, sum) in stored {
            let at = object_key(object, item::RECORD, &[]);
            match txn.get(&at) {
                Some(Change::Put(bytes)) => {
                    let record = ObjectRecord::decode(bytes)?;
                    // Above the size only if the file lost a chunk: the sum
                    // still has it. A record that says so could not be read
                    // again, and the file not even be removed.
                    let stored = sum.min(record.size);
                    txn.update(at, ObjectRecord { stored, ..record }.encode());
                }
                Some(Change::Gone) => {}
                // Whatever changes a chunk sets the file's stamp.
                _ => return Err(Error::Internal("a chunk changed and its file's record did not")),
            }
        }
        let flagged = txn.flagged;
        self.mutate(|fs| {
            if flagged {
                fs.vol.flags |= VOLUME_MARKED;
            }
            fs.vol.next_object = fs.vol.next_object.max(created.unwrap_or(0));
            fs.dirty_nodes.add(waits);
            let mut keys = Vec::with_capacity(txn.over.len());
            for (k, over) in txn.into_changes() {
                let (object, kind, rest) = format::object_key_parts(&k)?;
                if kind == item::CHUNK {
                    let offset = format::chunk_offset(rest)?;
                    if let Some(old) = fs.dirty.remove(&(object, offset)) {
                        fs.dirty_bytes -= old.len() as u64;
                        fs.dirty_blocks -= blocks_of(old.len());
                        if blocks_of(old.len()) > NODE_BLOCKS {
                            fs.dirty_long -= 1;
                            fs.dirty_long_places -= blocks_of(old.len()).div_ceil(NODE_BLOCKS);
                        } else {
                            fs.dirty_short = fs.dirty_short.less(Short::run(blocks_of(old.len())));
                        }
                    }
                    match over {
                        Over::Data(bytes) if !bytes.is_empty() => {
                            fs.dirty_bytes += bytes.len() as u64;
                            fs.dirty_blocks += blocks_of(bytes.len());
                            if blocks_of(bytes.len()) > NODE_BLOCKS {
                                fs.dirty_long += 1;
                                fs.dirty_long_places += blocks_of(bytes.len()).div_ceil(NODE_BLOCKS);
                                fs.dirty_biggest = fs.dirty_biggest.max(blocks_of(bytes.len()));
                            } else {
                                fs.dirty_short = fs.dirty_short.and(Short::run(blocks_of(bytes.len())));
                            }
                            fs.dirty.insert((object, offset), bytes);
                        }
                        _ => {
                            if let Some(old) = fs.tree.delete(&mut fs.st, &k)? {
                                fs.kill(Pointer::decode(&old)?, !plain.contains(&object))?;
                            }
                        }
                    }
                } else {
                    match over {
                        Over::Put(value) => {
                            fs.tree.put(&mut fs.st, &k, value)?;
                        }
                        _ => {
                            fs.tree.delete(&mut fs.st, &k)?;
                        }
                    }
                }
                keys.push(k);
            }
            fs.dispose()?;
            fs.tick += 1;
            fs.changed_keys += keys.len();
            fs.log.add(fs.tick, owner, keys);
            fs.vol_dirty = true;
            if fs.dirty_held() > fs.dirty_limit {
                fs.write_chunks()?;
                fs.dispose()?;
            }
            Ok(())
        })?;
        match durability {
            Durability::Durable => {
                self.target = Some(self.next());
                self.checkpoint()
            }
            Durability::Atomic => {
                let at = self.next();
                // Blocks no older commit holds go straight to the waiting
                // runs, and a change that removes them shrinks the tree: the
                // look at what changed nodes hold does not see them.
                if self.st.space.deferred_runs() > UNWRITTEN_RUNS || self.st.moved.changes() > UNWRITTEN_RUNS {
                    self.checkpoint()?;
                }
                if self.changed_keys >= CHANGED_LOOK {
                    self.changed_keys = 0;
                    if self.changed_held() > CHANGED_LIMIT {
                        self.checkpoint()?;
                    }
                }
                Ok(at)
            }
        }
    }

    /// How many bytes the head's chunk at `offset` of `object` holds, 0 if
    /// there is none.
    fn chunk_length(&mut self, object: u64, offset: u64) -> Result<u64, Error> {
        if let Some(bytes) = self.dirty.get(&(object, offset)) {
            return Ok(bytes.len() as u64);
        }
        let pointer = self.tree.get(&mut self.st, &format::chunk_key(object, offset))?;
        Ok(pointer.map(|bytes| Pointer::decode(&bytes)).transpose()?.map_or(0, |pointer| u64::from(pointer.length)))
    }

    // ---- freeing ----

    /// The volume no longer uses the blocks `pointer` names: the dead-list
    /// rule (format note, section 9). With `history` false they are a chunk
    /// of a file that keeps none, and are freed whatever older commits name
    /// them (format note, section 6.1).
    pub(crate) fn kill(&mut self, pointer: Pointer, history: bool) -> Result<(), Error> {
        let k = self.next();
        let count = pointer.blocks();
        if pointer.birth > k {
            return Err(Error::Corrupt("a block born in the future"));
        }
        self.vol.head_blocks = self
            .vol
            .head_blocks
            .checked_sub(count)
            .ok_or(Error::Corrupt("the head's block count"))?;
        if history && self.commits.range(pointer.birth..k).next().is_some() {
            let dead = key(table::DEAD, &[VOLUME, k, pointer.birth, pointer.address], &[]);
            if self.pool.put(&mut self.st, &dead, (count as u32).to_le_bytes().to_vec())?.is_some() {
                return Err(Error::Corrupt("a block died twice"));
            }
            self.vol.dead_blocks += count;
        } else {
            self.give_back(k, pointer.address, count)?;
        }
        Ok(())
    }

    /// The blocks that `count` addresses from `address` on name are used no
    /// longer, as of checkpoint `k` (format note, 5.4): what was moved leaves
    /// its new place, and the address itself can be given out again once the
    /// roots from before the move are old enough, if its part still can.
    pub(crate) fn give_back(&mut self, k: u64, address: u64, count: u64) -> Result<(), Error> {
        if !self.st.may_be_moved(address) {
            return self.st.space.defer(k, address, count);
        }
        for (at, blocks, place) in self.st.split(address, count)? {
            if let Some(place) = place {
                self.st.unset_moved(at, blocks)?;
                self.st.space.defer(k, place, blocks)?;
            }
            if self.st.part_of(at).is_some_and(|part| matches!(part.state, PartState::InUse | PartState::Leaving)) {
                self.st.space.defer(k, at, blocks)?;
            }
        }
        Ok(())
    }

    /// Applies the rule to every node the head's tree has replaced.
    pub(crate) fn dispose(&mut self) -> Result<(), Error> {
        for pointer in core::mem::take(&mut self.tree.freed) {
            self.kill(pointer, true)?;
        }
        Ok(())
    }

    /// The most memory the cached nodes may hold: [`crate::CACHE_BYTES`] for a
    /// program whose heap is bounded.
    pub fn set_cache_limit(&mut self, bytes: usize) {
        self.st.cache_limit = bytes;
        self.st.forget_nodes();
    }

    /// Sets what [`DIRTY_LIMIT`] says, for tests: no scenario of theirs
    /// reaches it.
    #[doc(hidden)]
    pub fn set_dirty_limit(&mut self, bytes: u64) {
        self.dirty_limit = bytes;
    }

    /// An upper bound on the memory of the content committed and not yet
    /// written.
    pub fn dirty_held(&self) -> u64 {
        self.dirty_bytes + self.dirty.len() as u64 * DIRTY_EACH
    }

    /// The memory of the trees' nodes changed and not yet written: the
    /// pool's too, which takes an entry for each block a commit stops using.
    pub fn changed_held(&self) -> usize {
        self.pool.held() + self.tree.held()
    }

    // ---- the checkpoint ----

    fn write_chunks(&mut self) -> Result<(), Error> {
        let k = self.next();
        // The file whose chunks are being written, and whether it keeps
        // history: the dirty chunks come in object order.
        let mut owner = (0, true);
        // The places of all of them before the first is named: naming one takes
        // places for the nodes on its path, and a node between two small chunks
        // would send the second on to a new place ([`Short::places`]).
        let mut places = Vec::with_capacity(self.dirty.len());
        for bytes in self.dirty.values() {
            places.push(self.st.alloc(blocks_of(bytes.len()))?);
        }
        for (((object, offset), bytes), address) in core::mem::take(&mut self.dirty).into_iter().zip(places) {
            let blocks = blocks_of(bytes.len());
            let hash = self.st.write_run(address, &bytes)?;
            let pointer = Pointer {
                address,
                length: bytes.len() as u32,
                hash,
                birth: k,
                kind: KIND_CHUNK,
                level: 0,
            };
            let old = self
                .tree
                .put(&mut self.st, &format::chunk_key(object, offset), pointer.encode().to_vec())?;
            if let Some(old) = old {
                if owner.0 != object {
                    let record = self
                        .tree
                        .get(&mut self.st, &object_key(object, item::RECORD, &[]))?
                        .ok_or(Error::Corrupt("a chunk of no object"))?;
                    owner = (object, !ObjectRecord::decode(&record)?.no_history());
                }
                self.kill(Pointer::decode(&old)?, owner.1)?;
            }
            self.vol.head_blocks += blocks;
            self.st.written.data_bytes += blocks * BLOCK as u64;
        }
        self.dirty_bytes = 0;
        self.dirty_blocks = 0;
        self.dirty_biggest = 0;
        self.dirty_long = 0;
        self.dirty_long_places = 0;
        self.dirty_short = Short::default();
        self.dirty_nodes = DirtyNodes::default();
        Ok(())
    }

    /// The device failed a request that was not a change to the head, and for
    /// more than a block that does not read. The pool is failed, as a failed
    /// write is (`docs/filesystem.md` 10.4): nothing more is written until it
    /// is opened again.
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// Makes everything committed durable (format note, section 7), and
    /// leaves a commit if the volume changed. Answers the sequence number of
    /// the last durable checkpoint: a new one, or the old one if there was
    /// nothing to write. The first after an opening takes the pool over
    /// ([`Fs::open`]), so that the old one is durable too.
    ///
    /// If the device fails, the pool is failed: nothing more is done until
    /// it is opened again, which finds the last durable root.
    pub fn checkpoint(&mut self) -> Result<u64, Error> {
        self.take_over()?;
        if !self.vol_dirty && !self.pool_dirty {
            return Ok(self.seq);
        }
        self.run_change(Self::checkpoint_now)
    }

    /// The sequence number of the newest root this instance wrote, 0 if none.
    /// Taking the pool over ([`Fs::open`]) writes none: it shows that the root
    /// slots take writes and nothing of the data area.
    pub const fn checkpointed(&self) -> u64 {
        self.made
    }

    /// An instance's first writes, before any other (format note, 7.3): what
    /// it read at the opening is on the medium after them, and nothing newer
    /// is. It needs no block of the data area, so a full pool can always do it.
    #[inline(never)]
    pub(crate) fn take_over(&mut self) -> Result<(), Error> {
        self.writable()?;
        let Some(Doubt { record, spare }) = self.doubt.as_deref().copied() else {
            return Ok(());
        };
        self.run_change(|fs| {
            debug_assert!(fs.st.queue_is_empty(), "writes queued before the pool was taken over");
            fs.st.forget_run();
            let fua = fs.st.parts.iter().all(|part| part.dev.info().fua);
            // The spare, and zeros in eight slots, in both rings of each part.
            // Counted first: if it fails, some of it may have been written.
            fs.st.written.root_bytes += (18 * BLOCK * fs.st.parts.len()) as u64;
            rings::take_over(&mut ringed(&mut fs.st.parts), &record,&record.encode(), spare).map_err(Error::Device)?;
            fs.st.written.flushes += if fua { 1 } else { 3 };
            fs.doubt = None;
            fs.durable(record.sequence)
        })
    }

    /// Writes a root to both rings of every part. Everything that it names is on the medium.
    fn write_root(&mut self, record: &RootRecord) -> Result<(), Error> {
        self.st.forget_run();
        // Nothing is queued: the flush before emptied it.
        debug_assert!(self.st.queue_is_empty(), "writes queued behind the root records");
        let fua = self.st.parts.iter().all(|part| part.dev.info().fua);
        rings::write_root(&mut ringed(&mut self.st.parts), record, &record.encode()).map_err(Error::Device)?;
        self.st.written.flushes += u64::from(!fua);
        self.st.written.root_bytes += (2 * BLOCK * self.st.parts.len()) as u64;
        self.st.written.checkpoints += 1;
        Ok(())
    }

    /// Root `k` is known to be on the medium: what waited long enough before
    /// it is free.
    fn durable(&mut self, k: u64) -> Result<(), Error> {
        self.seq = k;
        if let Some(upto) = k.checked_sub(REUSE_DELAY) {
            self.st.space.mature(upto)?;
        }
        Ok(())
    }

    /// Writes the pool tree's changed nodes where there are more than may be
    /// held, and flushes: they are written again, in the same places, if they
    /// change again, and no block is written twice between flushes.
    fn write_early(&mut self, k: u64) -> Result<(), Error> {
        // A node written early keeps its place and must never be released,
        // which would make the place free at once: only a frozen tree does
        // not merge, remove or give up its root.
        assert!(self.pool.frozen, "nodes written early from a tree that may release them");
        self.st.held_peak = self.st.held_peak.max(self.st.held);
        if self.st.held <= self.spill_nodes {
            return Ok(());
        }
        let (_, nodes) = self.pool.flush(&mut self.st, k)?;
        self.st.written.pool_node_bytes += nodes * NODE as u64;
        self.st.sync()?;
        self.st.written.flushes += 1;
        self.st.held = 0;
        Ok(())
    }

    /// For a test: the bound of [`SPILL_NODES`].
    #[doc(hidden)]
    pub fn set_spill_nodes(&mut self, most: usize) {
        self.spill_nodes = most;
    }

    /// For a test: the most changed nodes a checkpoint held after an entry.
    #[doc(hidden)]
    pub fn held_peak(&self) -> usize {
        self.st.held_peak
    }

    /// Puts what changed of the moved table into the pool's tree. `early`: the
    /// number of the checkpoint, where nodes may be written early.
    fn write_moved(&mut self, changed: &mut Vec<(u64, Option<Vec<u8>>)>, early: Option<u64>) -> Result<(), Error> {
        for (at, value) in core::mem::take(changed) {
            let at = key(table::MOVED, &[at], &[]);
            match value {
                Some(value) => self.pool.put(&mut self.st, &at, value)?,
                None => self.pool.delete(&mut self.st, &at)?,
            };
            if let Some(k) = early {
                self.write_early(k)?;
            }
        }
        Ok(())
    }

    pub(crate) fn checkpoint_now(&mut self) -> Result<u64, Error> {
        self.all_written()?;
        let k = self.next();
        if self.vol_dirty {
            self.write_chunks()?;
            self.dispose()?;
            let (root, nodes) = self.tree.flush(&mut self.st, k)?;
            self.vol.head_blocks += nodes * NODE_BLOCKS;
            self.st.written.volume_node_bytes += nodes * NODE as u64;
            let record = CommitRecord {
                tree: root,
                sequence: k,
                parent: self.vol.head,
                parent_id: self.head_id,
                stamp: self.stamp,
                next_object: self.vol.next_object,
                note: self.take_note(),
            };
            self.head_id = record.id();
            self.pool
                .put(&mut self.st, &key(table::COMMIT, &[VOLUME, k], &[]), record.encode())?;
            self.vol.head = k;
        }
        self.pool
            .put(&mut self.st, &key(table::VOLUME, &[VOLUME], &[]), self.vol.encode())?;
        // The moved table says nothing of the pool tree's own nodes, so it is
        // written once. Where little of it changed the nodes it leaves small
        // are joined; where much did, they are written early like the others.
        let mut moved = self.st.moved.changed();
        if moved.len() <= MOVED_JOINED {
            self.write_moved(&mut moved, None)?;
        }

        // The free and waiting tables describe the pool tree's own nodes
        // too, so writing them is repeated until nothing changes.
        self.pool.frozen = true;
        self.st.writing = Some(k);
        self.st.held = self.pool.dirty_nodes() as usize;
        self.write_moved(&mut moved, Some(k))?;
        let mut rounds = 0;
        loop {
            for pointer in core::mem::take(&mut self.pool.freed) {
                self.st.space.defer(k, pointer.address, pointer.blocks())?;
            }
            if self.st.space.untouched() {
                break;
            }
            let (free, waiting) = self.st.space.take_touched();
            for (start, now) in free {
                let at = key(table::FREE, &[start], &[]);
                match now {
                    Some(count) => self.pool.put(&mut self.st, &at, count.to_le_bytes().to_vec())?,
                    None => self.pool.delete(&mut self.st, &at)?,
                };
                self.write_early(k)?;
            }
            for ((sequence, start), now) in waiting {
                let at = key(table::WAITING, &[sequence, start], &[]);
                match now {
                    Some(count) => self.pool.put(&mut self.st, &at, count.to_le_bytes().to_vec())?,
                    None => self.pool.delete(&mut self.st, &at)?,
                };
                self.write_early(k)?;
            }
            rounds += 1;
            if rounds > 100_000 {
                return Err(Error::Corrupt("the free table does not settle"));
            }
        }
        self.pool.frozen = false;
        let (root, nodes) = self.pool.flush(&mut self.st, k)?;
        self.st.writing = None;
        self.st.written.pool_node_bytes += nodes * NODE as u64;

        self.st.sync()?;
        self.st.written.flushes += 1;
        if !self.epoch_counted {
            self.epoch += 1;
            self.epoch_counted = true;
        }
        let record = RootRecord {
            version: VERSION,
            flags: self.label.flags,
            pool: self.label.pool,
            sequence: k,
            epoch: self.epoch,
            tree: root,
            free: self.st.space.free_blocks,
            waiting: self.st.space.waiting_blocks,
            moved: self.st.moved.blocks,
            moved_entries: self.st.moved.entries,
            next_first: self.next_first,
            stamp: self.stamp,
            parts: self.st.table,
        };
        self.all_written()?;
        self.write_root(&record)?;
        self.st.moved.settled(root);
        self.leaving.nodes = 0;
        self.leaving.given_back = 0;
        self.leaving.pieces = 0;
        self.leaving.blocks = 0;

        // Durable.
        self.made = k;
        if self.vol_dirty {
            self.commits.insert(k);
        }
        self.vol_dirty = false;
        self.pool_dirty = false;
        self.durable(k)?;
        Ok(k)
    }
}

impl<D: BlockDevice> Fs<D> {
    /// Giving a commit up deletes the items `doomed` of the pool's tree. A
    /// change that runs out of places fails the pool: `NoSpace`, with nothing
    /// changed, where the nodes that stay written have none.
    /// `items` is how many runs it frees, each perhaps with an item of the moved
    /// table.
    pub(crate) fn room_to_drop(&mut self, mut doomed: Vec<(Vec<u8>, Vec<u8>)>, items: u64) -> Result<(), Error> {
        let moved = if self.st.moved.entries == 0 { 0 } else { items.min(self.moved_leaves()?) } + self.pending_nodes();
        // Where there is room for the whole tree, nothing has to be read.
        let all = self.pool.nodes(&mut self.st)? + self.pending_nodes();
        if self.st.space.slots(NODE_BLOCKS, all) {
            return Ok(());
        }
        doomed.sort();
        // One node on the way out, and its neighbour, beside what stays.
        let nodes = self.pool.kept(&mut self.st, &doomed)? + self.pool.height() + 1 + moved;
        if self.st.space.slots(NODE_BLOCKS, nodes) { Ok(()) } else { Err(Error::NoSpace) }
    }

    /// The nodes of the pool's tree that the next checkpoint writes for what
    /// changed in the moved table, and for the blocks that the move of a part has
    /// taken since the last one. Whoever asks for room asks for these too.
    fn pending_nodes(&self) -> u64 {
        self.st.moved.nodes() + self.leaving.nodes
    }

    /// The leaves of the pool's tree that have the moved table.
    pub(crate) fn moved_leaves(&mut self) -> Result<u64, Error> {
        self.pool.leaves(&mut self.st, &[table::MOVED], &[table::MOVED + 1])
    }

    /// Those that have the free runs and the waiting ones.
    pub(crate) fn space_leaves(&mut self) -> Result<u64, Error> {
        self.pool.leaves(&mut self.st, &[table::FREE], &[table::WAITING + 1])
    }

    /// Whether there are places for what the next checkpoint writes, and for
    /// `more` nodes of the pool's tree beside that.
    pub(crate) fn room_for_checkpoint(&mut self, more: u64) -> Result<bool, Error> {
        let pool_runs = self.pool_runs()? + more;
        Ok(self.enough(&Needs { pool_runs, ..Needs::NONE }, 0))
    }

    /// Before one item of the pool's tree is changed from outside a commit: makes
    /// sure that the checkpoint after it has its room, and gives history up for
    /// it, as for a commit. One that adds leaves the reserve whole: `adds` is the
    /// commit it is about, which is not given up. One that takes away, or stays
    /// as large, may use the reserve.
    pub(crate) fn room_for_item(&mut self, adds: Option<u64>) -> Result<(), Error> {
        self.take_over()?;
        let (mut needs, mut extra) = self.needs_of_item(adds.is_some())?;
        // As in a commit: what waits is made exact before anything is given up.
        if !self.enough(&needs, extra) && self.unsaved() && self.holds_unwritten()? {
            self.checkpoint()?;
            (needs, extra) = self.needs_of_item(adds.is_some())?;
        }
        if !self.enough(&needs, extra) {
            self.reclaim(&needs, extra, adds)?;
            (needs, extra) = self.needs_of_item(adds.is_some())?;
        }
        if self.enough(&needs, extra) { Ok(()) } else { Err(Error::NoSpace) }
    }

    /// What one item of the pool's tree needs, and what is kept free beside it.
    fn needs_of_item(&mut self, adds: bool) -> Result<(Needs, u64), Error> {
        let pool_runs = self.pool_runs()?;
        let nodes = if adds {
            // The path to it, a split of each node on it, and a new root.
            2 * self.pool.height() + 1
        } else if self.pool.nodes(&mut self.st)? <= pool_runs {
            // What a checkpoint may need is the whole tree already, and it gets no larger.
            0
        } else {
            // The path, and a neighbour of each node on it.
            2 * self.pool.height()
        };
        let needs = Needs {
            blocks: nodes * NODE_BLOCKS,
            short: Short::nodes(nodes),
            pool_runs,
            kept_back: if adds { self.room_for_move() } else { 0 },
            ..Needs::NONE
        };
        Ok((needs, if adds { self.reserve() } else { 0 }))
    }

    /// Whether there are places for the chunks that wait, and for the nodes that
    /// writing them takes. That was asked when each was let in, with places to
    /// spare. Some of those the nodes of its commit have taken since, so they
    /// are not asked for again.
    fn holds_unwritten(&mut self) -> Result<bool, Error> {
        if self.dirty.is_empty() {
            return Ok(true);
        }
        let nodes = self.pool_runs()? + self.pending_nodes();
        let biggest = self.dirty_biggest.max(NODE_BLOCKS);
        let short = self.unwritten_short().and(Short::nodes(nodes));
        let space = &self.st.space;
        Ok(space.open_free() >= self.unwritten_blocks() && space.slots_beside(biggest, 2 * self.dirty_long, short.blocks(), short.places(biggest, self.dirty_long)))
    }

    /// The node places a checkpoint may need for the pool's own tree. With no
    /// chunk to write that is all it allocates: no more than the tree has,
    /// and a little for what it grows by.
    fn pool_runs(&mut self) -> Result<u64, Error> {
        if !self.dirty.is_empty() {
            return Ok(POOL_RUNS);
        }
        Ok(POOL_RUNS.min(self.pool.nodes(&mut self.st)? + 2))
    }

    /// Between two commits given up: writes what waits once there is much of
    /// it, by checkpoints, which also free it. False where there is no room
    /// for one.
    pub(crate) fn write_runs(&mut self) -> Result<bool, Error> {
        if self.st.space.unwritten_runs() <= UNWRITTEN_RUNS {
            return Ok(true);
        }
        self.mature()
    }

    /// Makes the checkpoints after which what waits is free. False where
    /// there is too little room for one: a checkpoint that runs out fails the
    /// pool.
    pub(crate) fn mature(&mut self) -> Result<bool, Error> {
        for round in 0.. {
            if self.st.space.waiting_blocks == 0 {
                break;
            }
            // A checkpoint frees only so many runs: what the last one could
            // free and did not takes more of them.
            let due = self.seq.checked_sub(REUSE_DELAY);
            if round > REUSE_DELAY + 1 && !due.is_some_and(|upto| self.st.space.has_due(upto)) {
                break;
            }
            let runs = self.pool_runs()? + self.pending_nodes();
            // And for the chunks that wait, which the first of them writes.
            if !self.holds_unwritten()? || !self.st.space.slots(NODE_BLOCKS, runs) {
                return Ok(false);
            }
            self.pool_dirty = true;
            self.checkpoint()?;
        }
        Ok(true)
    }

    /// Finds space for a transaction that needs `needs` free blocks: drops
    /// commits, the oldest first, then makes the checkpoints that let their
    /// blocks be reused. Never the head; never a pinned commit; never one
    /// that alone holds a version of a never-purge file; never `keep`, which is
    /// about to be pinned. No clock is asked.
    /// A commit there is no room to give up is passed over for the next, but
    /// after [`REFUSALS`] of them the round ends: a commit behind those that
    /// could be given up stays untried, and the write may be refused while it
    /// is there. Else history does not make a write fail while history that
    /// could be dropped remains; when none does, the caller answers `NoSpace`
    /// (`docs/review-2026-12-15.md` 12q).
    fn reclaim(&mut self, needs: &Needs, extra: u64, keep: Option<u64>) -> Result<(), Error> {
        let mut pinned = self.pinned()?;
        pinned.extend(keep);
        // Commits found to hold a never-purge version. Once true it stays
        // true while the commit is kept: versions do not come back.
        let mut held: BTreeSet<u64> = BTreeSet::new();
        // It aims for room to spare, in blocks and in runs, so that a pool
        // that lives at its limit does not come back here at every commit.
        let spare = self.st.data_blocks() / 16;
        let blocks = needs.blocks + self.unwritten_blocks() + extra + spare + needs.kept_back;
        let roomy = Needs {
            blocks: needs.blocks,
            long: needs.long,
            biggest: needs.biggest,
            long_places: needs.long_places,
            short: needs.short.and(Short::nodes(spare.div_ceil(NODE_BLOCKS))),
            pool_runs: needs.pool_runs,
            kept_back: needs.kept_back,
        };
        // More commits each round: the free space may have the blocks and
        // not the runs, and only freeing more can join its pieces.
        let mut batch = 8usize;
        loop {
            if self.enough(&roomy, extra) && self.st.space.open_free() >= blocks {
                return Ok(());
            }
            // What waits already is made free before anything more is given
            // up: giving up writes the pool's tables, and with what that
            // takes there may be too little left for the checkpoints.
            if !self.mature()? {
                return Ok(());
            }
            if self.enough(&roomy, extra) && self.st.space.open_free() >= blocks {
                return Ok(());
            }
            let mut dropped = 0;
            // Commits there is no room to give up now: a later one may hold
            // less, and giving it up takes fewer nodes.
            let mut refused: BTreeSet<u64> = BTreeSet::new();
            while dropped < batch || self.st.space.open_free() + self.st.space.open_waiting() < blocks {
                if refused.len() >= REFUSALS {
                    break;
                }
                let mut oldest = None;
                for c in self.commits.clone() {
                    if c == self.vol.head || pinned.contains(&c) || held.contains(&c) || refused.contains(&c) {
                        continue;
                    }
                    if self.holds_never_purge(c)? {
                        held.insert(c);
                        continue;
                    }
                    oldest = Some(c);
                    break;
                }
                let Some(oldest) = oldest else { break };
                // Each commit given up writes the pool's tables. What is
                // dropped already is made free before they take what a
                // checkpoint needs.
                if dropped > 0 && !self.st.space.slots(NODE_BLOCKS, 2 * POOL_RUNS + self.pending_nodes()) {
                    break;
                }
                if dropped > 0 && !self.write_runs()? {
                    break;
                }
                match self.drop_commit(oldest) {
                    Ok(_) => {
                        dropped += 1;
                        self.given_up_for_room += 1;
                    }
                    // Not until what waits is free.
                    Err(Error::NoSpace) => {
                        #[cfg(test)]
                        {
                            self.drops_refused += 1;
                        }
                        refused.insert(oldest);
                    }
                    Err(Error::TooManyPieces) => {
                        held.insert(oldest);
                    }
                    Err(error) => return Err(error),
                }
            }
            if !self.mature()? {
                return Ok(());
            }
            if dropped == 0 {
                return Ok(());
            }
            batch = batch.saturating_mul(4);
        }
    }
}

#[cfg(test)]
mod readahead_tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::store::{STREAM_BYTES, STREAMS};

    const CHUNK: usize = 1 << 17;

    fn pool() -> Fs<MemDevice> {
        Fs::format(MemDevice::new(4096), FormatOptions::default()).unwrap()
    }

    fn file(fs: &mut Fs<MemDevice>, name: &str, bytes: usize) -> crate::Handle {
        let mut txn = fs.begin();
        let root = fs.root();
        let h = fs.create_file(&mut txn, &root, name).unwrap();
        let content: Vec<u8> = (0..bytes).map(|n| (n / 7) as u8).collect();
        fs.write(&mut txn, &h, 0, &content).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.checkpoint().unwrap();
        h
    }

    /// A chunk read ahead for a transaction is not something it read, so a
    /// change to it by another is no conflict on its account.
    #[test]
    fn a_chunk_read_ahead_is_not_noted_as_read() {
        let mut fs = pool();
        let h = file(&mut fs, "f", 6 * CHUNK);
        let mut txn = fs.begin();
        for c in 0..3 {
            fs.read(Some(&mut txn), &h, (c * CHUNK) as u64, 100).unwrap();
        }
        assert_eq!(fs.st.kept(), 2 * CHUNK, "one read, one ahead");
        let noted = |c: usize| txn.read(&format::chunk_key(h.object, (c * CHUNK) as u64));
        assert_eq!([0, 1, 2, 3].map(noted), [true, true, true, false]);
    }

    /// Files of every chunk size, many at once: never more than the bound.
    #[test]
    fn what_is_kept_is_bounded() {
        let mut fs = pool();
        let mut files = Vec::new();
        for shift in [12, 15, 17, 18, 19] {
            let mut txn = fs.begin();
            let root = fs.root();
            let h = fs.create_file_with(&mut txn, &root, &alloc::format!("f{shift}"), shift).unwrap();
            fs.write(&mut txn, &h, 0, &alloc::vec![shift; 10 * CHUNK]).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
            files.push(h);
        }
        fs.checkpoint().unwrap();
        let mut most = 0;
        for pair in 0..files.len() {
            for at in (0..10 * CHUNK).step_by(4096) {
                for h in [&files[pair], &files[(pair + 1) % files.len()]] {
                    fs.read(None, h, at as u64, 4096).unwrap();
                    most = most.max(fs.st.kept());
                }
            }
        }
        assert!(most > STREAM_BYTES && most <= STREAMS * STREAM_BYTES, "{most}");
    }
}

/// The places counted for short runs, against those really taken.
#[cfg(test)]
mod places_tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::store::Space;

    fn dice(mut seed: u64) -> impl FnMut(u64) -> u64 {
        move |sides| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % sides
        }
    }

    /// The order of a checkpoint: nodes of the transaction asked about, then the
    /// chunks, long ones among them, then the other nodes; in free space in
    /// pieces of every length around a place, from any cursor.
    #[test]
    fn short_runs_take_no_more_places_than_are_counted() {
        let mut dice = dice(1);
        let (mut exact, mut held, mut small_ones) = (0, 0, 0);
        for round in 0..200_000u64 {
            let mut space = Space::new(std::vec![0..1 << 16]);
            let longest = [4, 5, 7, 8, 12, 40][dice(6) as usize];
            let mut at = 0;
            for _ in 0..1 + dice(60) {
                let length = 1 + dice(longest);
                space.release(at, length).unwrap();
                at += length + 1;
            }
            // A cursor anywhere: what was taken to get there is given back.
            for _ in 0..dice(4) {
                let count = 1 + dice(4);
                if let Some(start) = space.alloc(count) {
                    space.release(start, count).unwrap();
                }
            }
            let biggest_long = [5, 8, 32][dice(3) as usize];
            let (mut short, mut long, mut long_places, mut biggest) = (Short::default(), 0, 0, NODE_BLOCKS);
            let mut runs = Vec::new();
            let smallest = dice(3);
            for _ in 0..dice(24) {
                if dice(8) == 0 {
                    let blocks = NODE_BLOCKS + 1 + dice(biggest_long - NODE_BLOCKS);
                    (long, long_places, biggest) = (long + 1, long_places + blocks.div_ceil(NODE_BLOCKS), biggest.max(blocks));
                    runs.push(blocks);
                } else {
                    let blocks = if smallest == 0 { 1 } else { 1 + dice(NODE_BLOCKS) };
                    short = short.and(Short::run(blocks));
                    runs.push(blocks);
                }
            }
            let (before, after) = (dice(4), dice(8));
            short = short.and(Short::nodes(before + after));
            let runs: Vec<u64> = core::iter::repeat_n(NODE_BLOCKS, before as usize).chain(runs).chain(core::iter::repeat_n(NODE_BLOCKS, after as usize)).collect();
            let room = space.slots_beside(biggest, 2 * long + 2, short.blocks(), short.places(biggest, long));
            held += u64::from(room);
            space.node_places_taken = 0;
            let all = runs.iter().all(|&count| space.alloc(count).is_some());
            assert!(all || !room, "round {round}: there was to be room for {runs:?}");
            let counted = long_places + short.places(NODE_BLOCKS, long);
            assert!(space.node_places_taken <= counted, "round {round}: {} places taken, {counted} counted for {runs:?}", space.node_places_taken);
            // The count is not merely large: without what it adds for the small ones it is too low.
            exact += u64::from(all && space.node_places_taken == counted);
            small_ones += u64::from(space.node_places_taken > long_places + short.blocks().div_ceil(NODE_BLOCKS));
        }
        println!("{held} had room, {exact} took all that was counted, {small_ones} more than their blocks fill");
        // Seldom, for a node and a large chunk count a whole place in both.
        assert!(held > 1000 && exact > 1000 && small_ones > 100, "{held}, {exact}, {small_ones}");
    }

    /// Small pools with their free space in pieces, changed at random: before each
    /// checkpoint the places for a node that are counted for what waits, and after
    /// it those that it took.
    #[test]
    fn a_checkpoint_takes_no_more_places_than_are_counted() {
        let (mut looked, mut most, mut close) = (0u64, 0, u64::MAX);
        for seed in 1..=if cfg!(miri) { 1 } else { 60 } {
            let mut dice = dice(seed * 7919);
            let mut fs = Fs::format(MemDevice::new(1024 + dice(3) * 1024), FormatOptions::default()).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            // Chunks of 4, 8, 16 and 128 KiB.
            let files: Vec<_> = (0..24).map(|n| fs.create_file_with(&mut txn, &root, &std::format!("f{n}"), [12, 12, 13, 14, 17][n % 5]).unwrap()).collect();
            fs.commit(txn, Durability::Durable).unwrap();
            for _ in 0..40 {
                for _ in 0..1 + dice(40) {
                    let file = &files[dice(24) as usize];
                    let mut txn = fs.begin();
                    let done = if dice(5) == 0 {
                        fs.truncate(&mut txn, file, dice(60) * BLOCK as u64)
                    } else {
                        fs.write(&mut txn, file, dice(200) * BLOCK as u64, &std::vec![dice(256) as u8; (1 + dice(6)) as usize * BLOCK])
                    };
                    match done.and_then(|()| fs.commit(txn, Durability::Atomic)) {
                        Ok(_) | Err(Error::NoSpace) => {}
                        Err(error) => panic!("seed {seed}: {error:?}"),
                    }
                }
                if fs.dirty.is_empty() {
                    continue;
                }
                let nodes = fs.pool_runs().unwrap() + fs.pending_nodes();
                let counted = fs.dirty_long_places + fs.unwritten_short().and(Short::nodes(nodes)).places(NODE_BLOCKS, fs.dirty_long);
                fs.st.space.node_places_taken = 0;
                fs.checkpoint().unwrap_or_else(|error| panic!("seed {seed}: {error:?}"));
                let taken = fs.st.space.node_places_taken;
                assert!(taken <= counted, "seed {seed}: {taken} places taken, {counted} counted");
                (looked, most, close) = (looked + 1, most.max(taken), close.min(counted - taken));
            }
        }
        println!("{looked} checkpoints, {most} places at most, {close} fewer than counted at the nearest");
        assert!(cfg!(miri) || looked > 1000, "{looked} checkpoints");
    }

    /// A pin that holds everything, in a pool tree of three levels, and removals
    /// until no more is let in: each pin can be taken away all the same.
    #[test]
    fn a_pin_can_always_be_taken_away() {
        let (mut taken, mut refused, mut highest) = (0, 0, 0);
        for (each, durable) in [(1, true), (1, false), (7, false), (1000, false)] {
            let mut fs = Fs::format(MemDevice::new(8192), FormatOptions::default()).unwrap();
            let root = fs.root();
            let mut names = Vec::new();
            // Long names fill many leaves. Each that the pin holds takes a place
            // more when the first of its files is removed: that uses the reserve up.
            const FILES: usize = 4000;
            for some in 0..FILES / 50 {
                let mut txn = fs.begin();
                for n in some * 50..(some + 1) * 50 {
                    let name = std::format!("{n:05}{}", "a".repeat(240));
                    fs.create_file(&mut txn, &root, &name).unwrap();
                    names.push(name);
                }
                fs.commit(txn, Durability::Durable).unwrap();
            }
            let mut names: Vec<String> = (0..FILES).map(|n| core::mem::take(&mut names[n * 389 % FILES])).collect();
            let head = fs.head();
            let pin = |n: usize| std::format!("{:05}{}", n * 389 % 10_007, "p".repeat(240));
            let mut pins = 0;
            while pins < 4000 && fs.pin(&pin(pins), head).is_ok() {
                pins += 1;
                if pins % 20 == 0 {
                    fs.checkpoint().unwrap();
                }
            }
            // The rest is filled, and what was filled is pinned with it.
            for size in [64, 8, 1] {
                loop {
                    let mut txn = fs.begin();
                    let name = std::format!("b{}", names.len());
                    let done = fs
                        .create_file(&mut txn, &root, &name)
                        .and_then(|file| fs.write(&mut txn, &file, 0, &std::vec![2; size * BLOCK]))
                        .and_then(|()| fs.commit(txn, Durability::Durable));
                    match done {
                        Ok(_) => names.push(name),
                        Err(Error::NoSpace) => break,
                        Err(error) => panic!("{error:?}"),
                    }
                }
            }
            let last = fs.head();
            let all = fs.pin("all", last).is_ok();
            highest = highest.max(fs.pool.height());
            let context = std::format!("{each} to a checkpoint, durable {durable}, {pins} pins, all pinned {all}, height {}", fs.pool.height());
            let mut left: Vec<String> = (0..pins).map(pin).chain(all.then(|| "all".into())).collect();
            let mut names = names.into_iter();
            // Removals to the edge, then a pin less, over and over.
            for round in 0..60 {
                let mut since = 0;
                while let Some(name) = names.next() {
                    let mut txn = fs.begin();
                    let done = fs.remove(&mut txn, &root, &name).and_then(|()| fs.commit(txn, if durable { Durability::Durable } else { Durability::Atomic }));
                    match done {
                        Ok(_) => {}
                        Err(Error::NoSpace) => {
                            refused += 1;
                            break;
                        }
                        Err(error) => panic!("{context}: {error:?}"),
                    }
                    since += 1;
                    if since % each == 0 {
                        fs.checkpoint().unwrap_or_else(|e| panic!("{context}: round {round}: {e:?}"));
                    }
                }
                let Some(name) = left.pop() else { break };
                fs.unpin(&name).unwrap_or_else(|e| panic!("{context}: pin {round} to be taken away: {e:?}, {:?}", fs.info()));
                taken += 1;
            }
            fs.checkpoint().unwrap();
            assert!(fs.check().unwrap().ok(), "{context}");
            println!("{context}: {refused} removals refused so far");
        }
        assert!(highest >= 3 && taken > 200 && refused > 0, "height {highest}, {taken} taken away, {refused} removals refused");
    }
}

#[cfg(test)]
mod stored_tests {
    use super::*;
    use crate::device::{FaultDevice, MemDevice};

    /// A queued write that the device did not take, met outside any change: the
    /// pool is failed for it. Nothing is checked as if it were whole, and no
    /// root is written over it.
    #[test]
    fn no_root_is_written_over_a_queued_write_that_failed() {
        let mut fs = Fs::format(FaultDevice::new(1024), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        fs.create_file(&mut txn, &root, "f").unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        assert!(fs.check().unwrap().ok());
        let address = fs.st.alloc(1).unwrap();
        fs.st.write_run(address, &[7; BLOCK]).unwrap();
        fs.device_mut().fail_writes_after = Some(0);
        assert!(matches!(fs.st.drain(), Err(Error::Device(_))));
        // The device takes writes again, which mends nothing.
        fs.device_mut().fail_writes_after = None;
        let writes = fs.device_mut().counts.writes;
        assert!(fs.info().failed);
        assert_eq!(fs.check().map(drop), Err(Error::Busy));
        assert_eq!(fs.checkpoint_now(), Err(Error::Failed));
        let mut txn = fs.begin();
        let made = fs.create_file(&mut txn, &root, "g").and_then(|_| fs.commit(txn, Durability::Durable));
        assert_eq!(made.map(drop), Err(Error::Failed));
        assert_eq!(fs.device_mut().counts.writes, writes, "something was written after it");
    }

    /// A chunk that is not there is a hole only where the file's record leaves
    /// room for one: in a file without holes it is damage, and said.
    #[test]
    fn a_lost_chunk_is_not_read_as_zeros() {
        const PIECE: usize = 4096;
        let mut fs = Fs::format(MemDevice::new(1024), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        let whole = fs.create_file_with(&mut txn, &root, "whole", 12).unwrap();
        fs.write(&mut txn, &whole, 0, &[7; 3 * PIECE]).unwrap();
        let holed = fs.create_file_with(&mut txn, &root, "holed", 12).unwrap();
        fs.write(&mut txn, &holed, 2 * PIECE as u64, &[7; PIECE]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let stored = |fs: &mut Fs<MemDevice>, file: &Handle| fs.record(&mut Src::Head, file.id()).unwrap().stored;
        assert_eq!((stored(&mut fs, &whole), stored(&mut fs, &holed)), (3 * PIECE as u64, PIECE as u64));
        assert_eq!(fs.read(None, &holed, 0, 5).unwrap(), [0; 5]);

        // A file cut and made longer again in one change, and then filled.
        let mut txn = fs.begin();
        fs.truncate(&mut txn, &whole, 10).unwrap();
        fs.truncate(&mut txn, &whole, 2 * PIECE as u64).unwrap();
        assert_eq!(fs.read(Some(&mut txn), &whole, PIECE as u64, 5).unwrap(), [0; 5]);
        fs.commit(txn, Durability::Atomic).unwrap();
        assert_eq!(stored(&mut fs, &whole), 10);
        let mut txn = fs.begin();
        fs.write(&mut txn, &whole, 0, &[8; 2 * PIECE]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        assert_eq!(stored(&mut fs, &whole), 2 * PIECE as u64);
        assert!(fs.check().unwrap().ok());

        fs.tree.delete(&mut fs.st, &format::chunk_key(whole.id(), PIECE as u64)).unwrap().unwrap();
        let lost = |error: Option<Error>| matches!(error, Some(Error::Corrupt(_)));
        assert_eq!(fs.read(None, &whole, 0, PIECE).unwrap(), [8; PIECE]);
        assert!(lost(fs.read(None, &whole, 0, 2 * PIECE).err()));
        // Nor is it made zeros by a change to a part of it.
        let mut txn = fs.begin();
        assert!(lost(fs.read(Some(&mut txn), &whole, PIECE as u64, 1).err()));
        assert!(lost(fs.write(&mut txn, &whole, PIECE as u64 + 1, b"x").err()));
        assert!(lost(fs.truncate(&mut txn, &whole, PIECE as u64 + 1).err()));
    }

    /// Whatever is then done to a file that lost a chunk, its record stays one
    /// that can be read, no zeros take the chunk's place, and it can be removed.
    #[test]
    fn a_file_that_lost_a_chunk_is_not_lost_with_it() {
        const PIECE: u64 = 4096;
        let damaged = || {
            let mut fs = Fs::format(MemDevice::new(1024), FormatOptions::default()).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
            fs.write(&mut txn, &file, 0, &[7; 3 * PIECE as usize]).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
            fs.tree.delete(&mut fs.st, &format::chunk_key(file.id(), PIECE)).unwrap().unwrap();
            (fs, file)
        };
        let readable = |mut fs: Fs<MemDevice>, file: &Handle| {
            fs.stat(None, file).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            fs.remove(&mut txn, &root, "f").unwrap();
            fs.commit(txn, Durability::Atomic).unwrap();
            assert_eq!(fs.stat(None, file), Err(Error::NotFound));
        };
        readable(damaged().0, &damaged().1);
        // The lost chunk written whole; and a part of it, after another change
        // in the same transaction has changed the record.
        for (attribute, at, length) in [(false, PIECE, PIECE), (true, PIECE + 1, 5), (true, 0, 2 * PIECE)] {
            let (mut fs, file) = damaged();
            let mut txn = fs.begin();
            if attribute {
                fs.set_attr(&mut txn, &file, "user.a", Some(b"x")).unwrap();
            }
            fs.write(&mut txn, &file, at, &alloc::vec![8; length as usize]).unwrap();
            assert_eq!(fs.commit(txn, Durability::Atomic), Err(Error::Corrupt(LOST)), "{at}, {length}");
            assert!(!fs.info().failed);
            assert_eq!(fs.read(None, &file, 2 * PIECE, 1).unwrap(), [7]);
            readable(fs, &file);
        }
        // Cut before the lost chunk, and behind it.
        for (size, rest) in [(PIECE, Some(7)), (1, Some(7)), (0, None), (2 * PIECE, Some(7))] {
            let (mut fs, file) = damaged();
            let mut txn = fs.begin();
            fs.truncate(&mut txn, &file, size).unwrap();
            fs.commit(txn, Durability::Atomic).unwrap();
            assert_eq!(fs.stat(None, &file).unwrap().size, size);
            assert_eq!(fs.read(None, &file, 0, 1).unwrap().first().copied(), rest);
            if size > PIECE {
                assert!(matches!(fs.read(None, &file, PIECE, 1), Err(Error::Corrupt(_))));
            }
            readable(fs, &file);
        }
    }

    /// What changes nothing writes nothing to a pool that was only opened.
    #[test]
    fn a_transaction_without_a_change_writes_nothing() {
        let mut fs = Fs::format(MemDevice::new(1024), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file(&mut txn, &root, "f").unwrap();
        fs.write(&mut txn, &file, 0, b"text").unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let image = fs.into_device().into_image();
        let mut fs = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default()).unwrap();
        let mut txn = fs.begin();
        assert_eq!(fs.read(Some(&mut txn), &file, 0, 9).unwrap(), b"text");
        fs.commit(txn, Durability::Atomic).unwrap();
        assert!(fs.durable_pending() && fs.written().total() == 0 && fs.device().image() == &image[..]);
        // And one that says so is counted as written, if it is refused or not.
        let txn = fs.begin();
        fs.commit(txn, Durability::Durable).unwrap();
        assert!(!fs.durable_pending() && fs.written().total() != 0);
    }
}

#[cfg(test)]
mod reclaim_tests {
    use super::*;
    use crate::device::MemDevice;
    extern crate std;

    /// A pool that pins of its head have filled, with a long history none of
    /// which there is room to give up: making room tries a few commits and no
    /// more, however many there are.
    #[test]
    fn making_room_tries_only_a_few_commits_it_cannot_give_up() {
        let mut fs = Fs::format(MemDevice::new(16384), FormatOptions::default()).unwrap();
        let root = fs.root();
        let mut txn = fs.begin();
        let files: Vec<_> = (0..1000).map(|n| fs.create_file(&mut txn, &root, &std::format!("f{n}")).unwrap()).collect();
        for file in &files {
            fs.write(&mut txn, file, 0, &[1; 3000]).unwrap();
        }
        fs.commit(txn, Durability::Durable).unwrap();
        // Each commit keeps versions that lie far apart.
        for round in 0..120 {
            let mut txn = fs.begin();
            for n in 0..20 {
                fs.write(&mut txn, &files[n * 50 + round % 50], 0, &[2; 3000]).unwrap();
            }
            fs.commit(txn, Durability::Durable).unwrap();
        }
        let head = fs.head();
        let mut pins = 0;
        let commits = fs.commits().unwrap().len();
        // Nearly full, and with the places left that are taken away below. By
        // `pin` itself the commits would be given up that are to be here.
        while fs.info().free_blocks > 200 {
            let name = key(table::PIN, &[VOLUME], std::format!("{pins:0200}").as_bytes());
            fs.put_pin(&name, head).unwrap();
            fs.checkpoint().unwrap();
            pins += 1;
        }
        // A copy of the pool is asked for a removal and for a file, with less
        // and less free. What was waiting is free once it is taken over, which
        // is more than a pool in use has: the rest is taken away.
        let image = fs.device().image().to_vec();
        let mut most = 0;
        for nodes in (8..=20).rev() {
            for remove in [true, false] {
                let mut copy = Fs::open(MemDevice::from_image(image.clone()), OpenOptions::default()).unwrap();
                copy.take_over().unwrap();
                // Until what waits is what such checkpoints leave, or it would
                // come back as room that the next lines did not see.
                for _ in 0..8 {
                    copy.pool_dirty = true;
                    copy.checkpoint().unwrap();
                }
                // So many places for nodes, and not a block more.
                let space = &mut copy.st.space;
                let places: Vec<u64> = (0..nodes).map(|_| space.alloc(NODE_BLOCKS).unwrap()).collect();
                while space.alloc(1).is_some() {}
                for at in places {
                    space.release(at, NODE_BLOCKS).unwrap();
                }
                let free = space.free_blocks;
                let mut txn = copy.begin();
                let done = if remove {
                    copy.remove(&mut txn, &root, "f0")
                } else {
                    copy.create_file(&mut txn, &root, "new").map(drop)
                };
                let done = done.and_then(|()| copy.commit(txn, Durability::Durable));
                let said = std::format!("{commits} commits, {pins} pins, {free} free, remove {remove}: {} refused, {done:?}", copy.drops_refused);
                std::println!("{said}");
                assert!(matches!(done, Ok(_) | Err(Error::NoSpace)) && !copy.info().failed, "{said}");
                assert!(copy.drops_refused <= 32, "{said}");
                most = most.max(copy.drops_refused);
            }
        }
        assert!(commits > 100 && most >= REFUSALS as u64, "{commits} commits, {most} refused: the limit was not reached");
    }
}
