//! The on-disk format: `docs/filesystem-format.md` as code.
//!
//! Every decoder takes bytes that may be anything. None panics, none
//! reads outside its input, and each refuses what the format note's section
//! 13 says a reader must refuse.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::blake3;
pub use crate::device::{BLOCK, SECTOR};
use crate::rings::{self, PartId};

/// The format version this code reads and writes.
pub const VERSION: u32 = 3;
/// Bytes in a tree node.
pub const NODE: usize = 16384;
/// Blocks in a tree node.
pub const NODE_BLOCKS: u64 = (NODE / BLOCK) as u64;
/// Slots in a root ring.
pub const SLOTS: u64 = 64;
/// Checkpoints a freed block waits before it may be written again.
pub const REUSE_DELAY: u64 = 3;
/// The largest file stored inside the tree.
pub const INLINE_MAX: usize = 2048;
/// The longest name, in bytes.
pub const NAME_MAX: usize = 255;
/// The largest attribute value.
pub const ATTR_MAX: usize = 4096;
/// The longest key of a tree.
pub const KEY_MAX: usize = 264;
/// The largest value of a leaf item.
pub const VALUE_MAX: usize = 4096;
/// The highest level a root may have.
pub const LEVEL_MAX: u8 = 12;
/// The smallest and largest chunk size, as shifts, and the default.
pub const CHUNK_SHIFT_MIN: u8 = 12;
/// See `CHUNK_SHIFT_MIN`.
pub const CHUNK_SHIFT_MAX: u8 = 20;
/// See `CHUNK_SHIFT_MIN`.
pub const CHUNK_SHIFT_DEFAULT: u8 = 17;
/// The smallest part, in blocks.
pub const MIN_BLOCKS: u64 = 256;
/// First addresses of parts are multiples of this: 64 MiB, in blocks.
pub const UNIT: u64 = 16384;
/// Every first address stays below this.
pub const ADDRESS_END: u64 = 1 << 62;
/// The most parts a pool has, those that leave it among them. The record has
/// room for [`PARTS_ROOM`].
pub const PARTS_MOST: usize = 4;
/// Entries of the table of parts.
pub const PARTS_ROOM: usize = 16;
/// Blocks before the data area: a label and ring A.
pub const DATA_FIRST: u64 = 1 + SLOTS;
/// Blocks that are not the data area.
pub const OVERHEAD: u64 = 2 * DATA_FIRST;
/// The largest file: offsets stay below 2^62.
pub const FILE_MAX: u64 = 1 << 62;

/// `EXPERIMENTAL`, in the flags of the label and of the root record.
pub const FLAG_EXPERIMENTAL: u32 = 1;
/// In the flags of the volume record: some object record carries
/// `OBJECT_NO_HISTORY` or `OBJECT_NEVER_PURGE` (format note, 5.1 and 6.1). Set
/// from the first checkpoint that holds such a file, and never taken away.
pub const VOLUME_MARKED: u32 = 1;

/// The hash algorithm id of BLAKE3-256.
pub const HASH_BLAKE3: u8 = 1;
/// Pointer kind: a tree node.
pub const KIND_NODE: u8 = 1;
/// Pointer kind: a chunk of a file.
pub const KIND_CHUNK: u8 = 2;
/// Node header's tree byte: the pool tree.
pub const TREE_POOL: u8 = 1;
/// Node header's tree byte: a volume tree.
pub const TREE_VOLUME: u8 = 2;

/// The first eight bytes of a label block. The NVMe zeroing stick refuses a
/// window that starts with them at either end (`docs/design-nvme.md` section 15).
pub const LABEL_MAGIC: [u8; 8] = *b"PearlLB\0";
pub(crate) const ROOT_MAGIC: [u8; 8] = *b"PearlRT\0";
const NODE_MAGIC: [u8; 4] = *b"NCRN";
/// Where the hash of a label or a root record is: over all before it, to the
/// end of the block.
pub const SEAL: usize = BLOCK - 32;
/// Where a root record's table of parts is.
pub const ROOT_PARTS: usize = 1024;
/// Bytes of an entry of it.
pub const PART_LEN: usize = 64;
/// Bytes of a pointer.
pub const POINTER_LEN: usize = 96;
/// Bytes of a node's header.
pub const NODE_HEADER: usize = 32;
/// Wall-clock seconds that mean "unknown".
pub const NO_WALL: i64 = i64::MIN;

/// A 32-byte hash.
pub type Hash = [u8; 32];

fn corrupt<T>(what: &'static str) -> Result<T, Error> {
    Err(Error::Corrupt(what))
}

/// A cursor over bytes that never reads past the end.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self { bytes, what }
    }
    pub(crate) fn take(&mut self, count: usize) -> Result<&'a [u8], Error> {
        if self.bytes.len() < count {
            return corrupt(self.what);
        }
        let (head, tail) = self.bytes.split_at(count);
        self.bytes = tail;
        Ok(head)
    }
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    pub(crate) fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>()?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    pub(crate) fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub(crate) fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    pub(crate) fn be64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    pub(crate) fn zeros(&mut self, count: usize) -> Result<(), Error> {
        if self.take(count)?.iter().any(|&b| b != 0) {
            return corrupt(self.what);
        }
        Ok(())
    }
    pub(crate) fn rest(&mut self) -> &'a [u8] {
        core::mem::take(&mut self.bytes)
    }
    pub(crate) fn end(&self) -> Result<(), Error> {
        if self.bytes.is_empty() { Ok(()) } else { corrupt(self.what) }
    }
}

/// Names a run of blocks and what they must hash to (format note, section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    /// Virtual address of the first block.
    pub address: u64,
    /// Bytes stored, and hashed.
    pub length: u32,
    /// BLAKE3 of the stored bytes.
    pub hash: Hash,
    /// The checkpoint that wrote the blocks.
    pub birth: u64,
    /// `KIND_NODE` or `KIND_CHUNK`.
    pub kind: u8,
    /// A node's level.
    pub level: u8,
}

impl Pointer {
    /// Blocks the run takes.
    pub fn blocks(&self) -> u64 {
        (u64::from(self.length)).div_ceil(BLOCK as u64)
    }

    /// The 96 bytes.
    pub fn encode(&self) -> [u8; POINTER_LEN] {
        let mut out = [0; POINTER_LEN];
        out[0..8].copy_from_slice(&self.address.to_le_bytes());
        out[8..12].copy_from_slice(&self.length.to_le_bytes());
        out[12..16].copy_from_slice(&self.length.to_le_bytes());
        out[16..48].copy_from_slice(&self.hash);
        out[48..56].copy_from_slice(&self.birth.to_le_bytes());
        out[88] = HASH_BLAKE3;
        out[90] = self.kind;
        out[91] = self.level;
        out
    }

    /// Reads a pointer, refusing what this version does not write.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes, "pointer");
        let address = r.u64()?;
        let length = r.u32()?;
        let logical = r.u32()?;
        let hash = r.array()?;
        let birth = r.u64()?;
        // The nonce, and the address of a second copy.
        r.zeros(32)?;
        let algorithm = r.u8()?;
        let compression = r.u8()?;
        let kind = r.u8()?;
        let level = r.u8()?;
        let encryption = r.u8()?;
        r.zeros(3)?;
        r.end()?;
        if algorithm != HASH_BLAKE3 || compression != 0 || encryption != 0 || logical != length {
            return corrupt("pointer");
        }
        let fits = match kind {
            KIND_NODE => length as usize == NODE && level <= LEVEL_MAX,
            KIND_CHUNK => length >= 1 && length <= 1 << CHUNK_SHIFT_MAX && level == 0,
            _ => false,
        };
        if !fits || address.checked_add((u64::from(length)).div_ceil(BLOCK as u64)).is_none() {
            return corrupt("pointer");
        }
        Ok(Self {
            address,
            length,
            hash,
            birth,
            kind,
            level,
        })
    }
}

/// Where things are on a part of a given size, and which addresses it has
/// (format note, section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// The part's blocks that the pool uses.
    pub blocks: u64,
    /// Its first address.
    pub first: u64,
}

impl Geometry {
    /// The geometry of a pool's first part, of `blocks` blocks, if that is
    /// enough.
    pub fn new(blocks: u64) -> Option<Self> {
        (MIN_BLOCKS..ADDRESS_END / BLOCK as u64).contains(&blocks).then_some(Self { blocks, first: UNIT })
    }
    /// Blocks in the data area.
    pub fn data_blocks(&self) -> u64 {
        self.blocks - OVERHEAD
    }
    /// The part's addresses.
    pub fn addresses(&self) -> core::ops::Range<u64> {
        self.first..self.first + self.data_blocks()
    }
    /// The part's block that is the own place of `address`, which must be one
    /// of the part's.
    pub fn device_block(&self, address: u64) -> u64 {
        DATA_FIRST + (address - self.first)
    }
    /// The first address a part that joins after this one gets: with one at
    /// least between them that is nobody's.
    pub fn next_first(&self) -> u64 {
        (self.addresses().end + 1).next_multiple_of(UNIT)
    }
    /// The device block of a slot of ring 0 (A) or 1 (B).
    pub fn slot(&self, ring: usize, slot: u64) -> u64 {
        if ring == 0 { 1 + slot } else { self.blocks - DATA_FIRST + slot }
    }
    /// The device blocks of the two labels.
    pub fn labels(&self) -> [u64; 2] {
        [0, self.blocks - 1]
    }
}

/// Hashes a block that is hashed whole.
fn seal(block: &mut [u8]) {
    let hash = blake3::hash(&block[..SEAL]);
    block[SEAL..].copy_from_slice(&hash);
}

fn sealed(block: &[u8]) -> bool {
    blake3::hash(&block[..SEAL])[..] == block[SEAL..]
}

/// The identifier of a new pool's first part. Those of parts that join are
/// their caller's to draw.
pub fn first_part(pool: &[u8; 16]) -> PartId {
    let hash = blake3::hash(&[&b"the first part of pool "[..], pool].concat());
    let mut out = [0; 16];
    out.copy_from_slice(&hash[..16]);
    out
}

/// The label (format note, 2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    /// Format version.
    pub version: u32,
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// This part's identifier.
    pub part: PartId,
    /// The part's blocks.
    pub blocks: u64,
    /// Flags (`FLAG_EXPERIMENTAL`).
    pub flags: u32,
}

impl Label {
    /// The label's block.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; BLOCK];
        out[0..8].copy_from_slice(&LABEL_MAGIC);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out[16..32].copy_from_slice(&self.pool);
        out[32..48].copy_from_slice(&self.part);
        out[48..56].copy_from_slice(&self.blocks.to_le_bytes());
        out[56..60].copy_from_slice(&(BLOCK as u32).to_le_bytes());
        out[60..64].copy_from_slice(&(NODE as u32).to_le_bytes());
        out[64..68].copy_from_slice(&(SLOTS as u32).to_le_bytes());
        out[68..72].copy_from_slice(&u32::from(HASH_BLAKE3).to_le_bytes());
        seal(&mut out);
        out
    }

    /// Reads a label from the start of its block. `NotFormatted` when the
    /// magic or the hash is wrong; `Version` for a version this code does not
    /// know.
    pub fn decode(block: &[u8]) -> Result<Self, Error> {
        let Some(bytes) = block.get(..BLOCK) else {
            return Err(Error::NotFormatted);
        };
        if bytes[0..8] != LABEL_MAGIC || !sealed(bytes) {
            return Err(Error::NotFormatted);
        }
        let mut r = Reader::new(&bytes[8..SEAL], "label");
        let version = r.u32()?;
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let flags = r.u32()?;
        let pool = r.array()?;
        let part = r.array()?;
        let blocks = r.u64()?;
        let sizes = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
        r.zeros(SEAL - 72)?;
        let label = Self {
            version,
            pool,
            part,
            blocks,
            flags,
        };
        let right = Geometry::new(blocks).is_some()
            && part != [0; 16]
            && sizes == [BLOCK as u32, NODE as u32, SLOTS as u32, u32::from(HASH_BLAKE3)]
            && flags & !FLAG_EXPERIMENTAL == 0;
        if !right {
            return corrupt("label");
        }
        Ok(label)
    }
}

/// How far the wall clock of a commit could be trusted when it was made, as the commit's note says it (format note, 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TimeKind {
    /// Nothing says: no note, or one of another form.
    #[default]
    Unknown = 0,
    /// The machine's clock, its zone not known.
    Hardware = 1,
    /// The machine's clock, read with a zone that was given.
    HardwareZone = 2,
    /// Typed by a person.
    Hand = 3,
    /// From the network, with no proof of who said it.
    Unproven = 4,
    /// From the network, authenticated.
    Network = 5,
}

impl TimeKind {
    const ALL: [TimeKind; 6] = [Self::Unknown, Self::Hardware, Self::HardwareZone, Self::Hand, Self::Unproven, Self::Network];

    /// The note of a commit made with such a clock; empty where nothing is known.
    pub fn note(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Hardware => "time=hw",
            Self::HardwareZone => "time=hw-zone",
            Self::Hand => "time=hand",
            Self::Unproven => "time=net-unproven",
            Self::Network => "time=net",
        }
    }

    /// What a note says. A note is anything anybody wrote: one that is not exactly of the form says nothing.
    pub fn of_note(note: &str) -> Self {
        let (word, bound) = match note.split_once(',') {
            Some((word, bound)) => (word, Some(bound)),
            None => (note, None),
        };
        let well = |bound: &str| {
            let digits = bound.strip_prefix('±').and_then(|rest| rest.strip_suffix('s'));
            digits.is_some_and(|d| (1..=10).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
        };
        if bound.is_some_and(|bound| !well(bound)) {
            return Self::Unknown;
        }
        Self::ALL.into_iter().find(|kind| *kind != Self::Unknown && kind.note() == word).unwrap_or_default()
    }

    /// The kind with this number, as the file service's answers carry it.
    pub fn of_number(number: u8) -> Self {
        Self::ALL.get(usize::from(number)).copied().unwrap_or_default()
    }

    /// Whether a time of this kind is to be shown with a mark.
    pub fn doubtful(self) -> bool {
        !matches!(self, Self::HardwareZone | Self::Network)
    }
}

/// What is to be said of a commit's time: its kind, and where something says one, how far off it may be in seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeSaid {
    /// What the clock rested on.
    pub kind: TimeKind,
    /// The bound on its error.
    pub bound: Option<u64>,
}

impl From<TimeKind> for TimeSaid {
    fn from(kind: TimeKind) -> Self {
        Self { kind, bound: None }
    }
}

/// The largest bound a note holds: ten digits.
const BOUND_MOST: u64 = 9_999_999_999;

impl TimeSaid {
    /// The note of the commit; empty where nothing is known.
    pub fn note(self) -> String {
        let word = self.kind.note();
        match self.bound {
            Some(bound) if !word.is_empty() => format!("{word},±{}s", bound.min(BOUND_MOST)),
            _ => word.into(),
        }
    }
}

/// When something was written: what is always true, and the wall clock as an
/// annotation (`docs/filesystem.md` section 14).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The boot's random identifier.
    pub boot: [u8; 16],
    /// The monotonic clock, nanoseconds.
    pub monotonic: u64,
    /// Wall-clock seconds, if the machine knew.
    pub wall: Option<i64>,
}

impl Default for Stamp {
    fn default() -> Self {
        Self {
            boot: [0; 16],
            monotonic: 0,
            wall: None,
        }
    }
}

fn wall_encode(wall: Option<i64>) -> [u8; 8] {
    wall.filter(|&w| w != NO_WALL).unwrap_or(NO_WALL).to_le_bytes()
}

fn wall_decode(raw: u64) -> Option<i64> {
    Some(raw as i64).filter(|&w| w != NO_WALL)
}

/// What a pool does with one of its parts (format note, 2.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PartState {
    /// It gets new blocks.
    #[default]
    InUse = 1,
    /// Nothing new is written to it, and what it holds is moved.
    Leaving = 2,
    /// It holds nothing any more.
    Emptied = 3,
    /// It gets no root record, and is not needed.
    Out = 4,
}

/// An entry of the table of parts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartEntry {
    /// The part's identifier, as in its label.
    pub id: PartId,
    /// Its first address.
    pub first: u64,
    /// Blocks of its data area.
    pub blocks: u64,
    /// Addresses of it that are in the moved table.
    pub held: u64,
    /// What is done with it.
    pub state: PartState,
}

impl PartEntry {
    /// The part's addresses.
    pub fn addresses(&self) -> core::ops::Range<u64> {
        self.first..self.first + self.blocks
    }
}

/// The table of parts: one to [`PARTS_MOST`], in the order of their first
/// addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartTable {
    entries: [PartEntry; PARTS_MOST],
    count: usize,
}

impl core::ops::Deref for PartTable {
    type Target = [PartEntry];
    fn deref(&self) -> &[PartEntry] {
        &self.entries[..self.count]
    }
}

impl core::ops::DerefMut for PartTable {
    fn deref_mut(&mut self) -> &mut [PartEntry] {
        &mut self.entries[..self.count]
    }
}

impl PartTable {
    /// The table with these entries, whatever they say; `None` if they are too
    /// many.
    pub fn of(parts: &[PartEntry]) -> Option<Self> {
        let mut entries = [PartEntry::default(); PARTS_MOST];
        entries.get_mut(..parts.len())?.copy_from_slice(parts);
        Some(Self { entries, count: parts.len() })
    }

    /// The table of a pool of one part.
    pub fn one(id: PartId, geometry: &Geometry) -> Self {
        let only = PartEntry { id, first: geometry.first, blocks: geometry.data_blocks(), held: 0, state: PartState::InUse };
        let mut entries = [PartEntry::default(); PARTS_MOST];
        entries[0] = only;
        Self { entries, count: 1 }
    }

    fn encode(&self, out: &mut [u8]) {
        for (part, out) in self.iter().zip(out.chunks_exact_mut(PART_LEN)) {
            out[0..16].copy_from_slice(&part.id);
            out[16..24].copy_from_slice(&part.first.to_le_bytes());
            out[24..32].copy_from_slice(&part.blocks.to_le_bytes());
            out[32..40].copy_from_slice(&part.held.to_le_bytes());
            out[40] = part.state as u8;
        }
    }

    /// Reads the table of a pool that gives out `next` as its next first
    /// address, refusing what the format note's section 13 says.
    fn decode(bytes: &[u8], next: u64) -> Result<Self, Error> {
        let mut table = Self { entries: [PartEntry::default(); PARTS_MOST], count: 0 };
        // The first address the next entry may have.
        let mut from = UNIT;
        for entry in bytes.chunks_exact(PART_LEN).take_while(|entry| entry.iter().any(|&b| b != 0)) {
            let mut r = Reader::new(entry, "table of parts");
            let (id, first, blocks, held): (PartId, u64, u64, u64) = (r.array()?, r.u64()?, r.u64()?, r.u64()?);
            let state = match r.u8()? {
                1 => PartState::InUse,
                2 => PartState::Leaving,
                3 => PartState::Emptied,
                4 => PartState::Out,
                _ => return corrupt("table of parts"),
            };
            r.zeros(23)?;
            let end = first.checked_add(blocks).filter(|&end| end < ADDRESS_END);
            let right = table.count < PARTS_MOST
                && id != [0; 16]
                && table.iter().all(|other| other.id != id)
                && first >= from
                && first % UNIT == 0
                && blocks >= MIN_BLOCKS - OVERHEAD
                && held <= blocks;
            let (true, Some(end)) = (right, end) else {
                return corrupt("table of parts");
            };
            from = end + 1;
            table.entries[table.count] = PartEntry { id, first, blocks, held, state };
            table.count += 1;
        }
        let used = table.iter().filter(|part| part.state == PartState::InUse).count();
        let rest = &bytes[table.count * PART_LEN..];
        if used == 0 || table.count > used + 1 || next < from || next % UNIT != 0 || next >= ADDRESS_END || rest.iter().any(|&b| b != 0) {
            return corrupt("table of parts");
        }
        Ok(table)
    }
}

/// The root record (format note, 2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootRecord {
    /// Format version.
    pub version: u32,
    /// Flags (`FLAG_EXPERIMENTAL`).
    pub flags: u32,
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// The checkpoint's sequence number.
    pub sequence: u64,
    /// Openings for writing so far.
    pub epoch: u64,
    /// The pool tree's root.
    pub tree: Pointer,
    /// Free blocks after this checkpoint.
    pub free: u64,
    /// Blocks waiting for reuse after this checkpoint.
    pub waiting: u64,
    /// Blocks that lie elsewhere than at their own addresses.
    pub moved: u64,
    /// Entries of the moved table.
    pub moved_entries: u64,
    /// The first address of the next part to join.
    pub next_first: u64,
    /// When it was written.
    pub stamp: Stamp,
    /// The pool's parts.
    pub parts: PartTable,
}

impl rings::Record for RootRecord {
    fn sequence(&self) -> u64 {
        self.sequence
    }
    fn named(&self) -> Vec<PartId> {
        self.parts.iter().filter(|part| part.state != PartState::Out).map(|part| part.id).collect()
    }
}

impl RootRecord {
    /// The record's slot block.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; BLOCK];
        out[0..8].copy_from_slice(&ROOT_MAGIC);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out[16..32].copy_from_slice(&self.pool);
        out[32..40].copy_from_slice(&self.sequence.to_le_bytes());
        out[40..48].copy_from_slice(&self.epoch.to_le_bytes());
        out[48..144].copy_from_slice(&self.tree.encode());
        out[144..152].copy_from_slice(&self.free.to_le_bytes());
        out[152..160].copy_from_slice(&self.waiting.to_le_bytes());
        out[160..168].copy_from_slice(&self.moved.to_le_bytes());
        out[168..176].copy_from_slice(&self.moved_entries.to_le_bytes());
        out[176..184].copy_from_slice(&self.next_first.to_le_bytes());
        out[192..208].copy_from_slice(&self.stamp.boot);
        out[208..216].copy_from_slice(&self.stamp.monotonic.to_le_bytes());
        out[216..224].copy_from_slice(&wall_encode(self.stamp.wall));
        self.parts.encode(&mut out[ROOT_PARTS..ROOT_PARTS + PARTS_ROOM * PART_LEN]);
        seal(&mut out);
        out
    }

    /// Reads a record from the start of its slot. `Ok(None)` when the slot
    /// holds no record (wrong magic or hash: empty, torn or stale); an error
    /// when it holds one this code must not use.
    pub fn decode(block: &[u8], check_hash: bool) -> Result<Option<Self>, Error> {
        let Some(bytes) = block.get(..BLOCK) else {
            return Ok(None);
        };
        if bytes[0..8] != ROOT_MAGIC {
            return Ok(None);
        }
        if check_hash && !sealed(bytes) {
            return Ok(None);
        }
        let mut r = Reader::new(&bytes[8..SEAL], "root record");
        let version = r.u32()?;
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let flags = r.u32()?;
        let pool = r.array()?;
        let sequence = r.u64()?;
        let epoch = r.u64()?;
        let tree = Pointer::decode(r.take(POINTER_LEN)?)?;
        let free = r.u64()?;
        let waiting = r.u64()?;
        let moved = r.u64()?;
        let moved_entries = r.u64()?;
        let next_first = r.u64()?;
        r.zeros(8)?;
        let boot = r.array()?;
        let monotonic = r.u64()?;
        let wall = wall_decode(r.u64()?);
        r.zeros(ROOT_PARTS - 224)?;
        let parts = PartTable::decode(r.take(PARTS_ROOM * PART_LEN)?, next_first)?;
        // To the hash, the MAC among it.
        r.zeros(SEAL - ROOT_PARTS - PARTS_ROOM * PART_LEN)?;
        if flags & !FLAG_EXPERIMENTAL != 0 || sequence == 0 || tree.kind != KIND_NODE {
            return corrupt("root record");
        }
        Ok(Some(Self {
            version,
            flags,
            pool,
            sequence,
            epoch,
            tree,
            free,
            waiting,
            moved,
            moved_entries,
            next_first,
            stamp: Stamp { boot, monotonic, wall },
            parts,
        }))
    }
}

/// One retention tier: commits younger than `age` seconds keep one every
/// `interval` seconds (0: all).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tier {
    /// Age limit, seconds.
    pub age: u64,
    /// Seconds between kept commits; 0 keeps all.
    pub interval: u64,
}

/// A volume's retention policy (format note, 5.1; `docs/filesystem.md` 6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention(pub [Tier; 4]);

impl Retention {
    /// The note's default table.
    pub const DEFAULT: Self = Self([
        Tier { age: 3600, interval: 0 },
        Tier {
            age: 2 * 86400,
            interval: 3600,
        },
        Tier {
            age: 30 * 86400,
            interval: 86400,
        },
        Tier {
            age: 365 * 86400,
            interval: 7 * 86400,
        },
    ]);
    /// Keep the head and pins only.
    pub const NONE: Self = Self([Tier { age: 0, interval: 0 }; 4]);
}

/// The volume record (format note, 5.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeRecord {
    /// Flags ([`VOLUME_MARKED`]).
    pub flags: u32,
    /// The root directory's object id.
    pub root: u64,
    /// The next object id to hand out.
    pub next_object: u64,
    /// The head commit's sequence number; 0 before the first.
    pub head: u64,
    /// Blocks the head commit reaches.
    pub head_blocks: u64,
    /// Blocks in the dead list.
    pub dead_blocks: u64,
    /// The retention policy.
    pub retention: Retention,
    /// The volume's name.
    pub name: String,
}

impl VolumeRecord {
    /// The record's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 144];
        out[0..4].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.root.to_le_bytes());
        out[16..24].copy_from_slice(&self.next_object.to_le_bytes());
        out[24..32].copy_from_slice(&self.head.to_le_bytes());
        out[32..40].copy_from_slice(&self.head_blocks.to_le_bytes());
        out[40..48].copy_from_slice(&self.dead_blocks.to_le_bytes());
        for (i, tier) in self.retention.0.iter().enumerate() {
            out[48 + 16 * i..56 + 16 * i].copy_from_slice(&tier.age.to_le_bytes());
            out[56 + 16 * i..64 + 16 * i].copy_from_slice(&tier.interval.to_le_bytes());
        }
        out.extend_from_slice(self.name.as_bytes());
        out
    }

    /// Reads a record.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes, "volume record");
        let flags = r.u32()?;
        r.zeros(4)?;
        let root = r.u64()?;
        let next_object = r.u64()?;
        let head = r.u64()?;
        let head_blocks = r.u64()?;
        let dead_blocks = r.u64()?;
        let mut tiers = [Tier::default(); 4];
        for tier in &mut tiers {
            *tier = Tier {
                age: r.u64()?,
                interval: r.u64()?,
            };
        }
        r.zeros(32)?;
        let name = r.rest();
        let Ok(name) = core::str::from_utf8(name) else {
            return corrupt("volume record");
        };
        if name.len() > NAME_MAX || root != 1 || next_object <= root || flags & !VOLUME_MARKED != 0 {
            return corrupt("volume record");
        }
        Ok(Self {
            flags,
            root,
            next_object,
            head,
            head_blocks,
            dead_blocks,
            retention: Retention(tiers),
            name: name.into(),
        })
    }
}

/// The commit record (format note, 5.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRecord {
    /// The volume tree's root.
    pub tree: Pointer,
    /// The commit's sequence number.
    pub sequence: u64,
    /// The parent commit's sequence number; 0 for the first.
    pub parent: u64,
    /// The parent commit's id; zero for the first.
    pub parent_id: Hash,
    /// When it was made.
    pub stamp: Stamp,
    /// The next object id at this commit.
    pub next_object: u64,
    /// The committer's note.
    pub note: String,
}

impl CommitRecord {
    /// The record's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 250];
        out[0..96].copy_from_slice(&self.tree.encode());
        out[96..104].copy_from_slice(&self.sequence.to_le_bytes());
        out[104..112].copy_from_slice(&self.parent.to_le_bytes());
        out[112..144].copy_from_slice(&self.parent_id);
        out[176..192].copy_from_slice(&self.stamp.boot);
        out[192..200].copy_from_slice(&self.stamp.monotonic.to_le_bytes());
        out[200..208].copy_from_slice(&wall_encode(self.stamp.wall));
        out[208..216].copy_from_slice(&self.next_object.to_le_bytes());
        out[248..250].copy_from_slice(&(self.note.len() as u16).to_le_bytes());
        out.extend_from_slice(self.note.as_bytes());
        out
    }

    /// The commit's id: the hash of its record.
    pub fn id(&self) -> Hash {
        blake3::hash(&self.encode())
    }

    /// Reads a record.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes, "commit record");
        let tree = Pointer::decode(r.take(POINTER_LEN)?)?;
        let sequence = r.u64()?;
        let parent = r.u64()?;
        let parent_id = r.array()?;
        r.zeros(32)?;
        let boot = r.array()?;
        let monotonic = r.u64()?;
        let wall = wall_decode(r.u64()?);
        let next_object = r.u64()?;
        r.zeros(32)?;
        let length = r.u16()? as usize;
        let note = r.rest();
        let Ok(note) = core::str::from_utf8(note) else {
            return corrupt("commit record");
        };
        if note.len() != length || length > NAME_MAX || tree.kind != KIND_NODE || parent >= sequence {
            return corrupt("commit record");
        }
        Ok(Self {
            tree,
            sequence,
            parent,
            parent_id,
            stamp: Stamp { boot, monotonic, wall },
            next_object,
            note: note.into(),
        })
    }
}

/// What an object is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A file.
    File = 1,
    /// A directory.
    Dir = 2,
}

impl Kind {
    pub(crate) fn from(byte: u8) -> Result<Self, Error> {
        match byte {
            1 => Ok(Self::File),
            2 => Ok(Self::Dir),
            _ => corrupt("object kind"),
        }
    }
}

/// The object record's `INLINE` flag.
pub const OBJECT_INLINE: u16 = 1;
/// The object record's `NO_HISTORY` flag: only the file's current content
/// exists (format note, section 6.1). Set when the file is made and never
/// changed; such a file is never inline.
pub const OBJECT_NO_HISTORY: u16 = 1 << 1;
/// The object record's `NEVER_PURGE` flag: a commit that alone holds a
/// version of this file is not dropped to make room or by retention.
pub const OBJECT_NEVER_PURGE: u16 = 1 << 2;
/// Every flag a file's record may carry.
pub const OBJECT_FLAGS: u16 = OBJECT_INLINE | OBJECT_NO_HISTORY | OBJECT_NEVER_PURGE;

/// The object record (format note, section 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectRecord {
    /// File or directory.
    pub kind: Kind,
    /// A file's chunk size, as a shift.
    pub chunk_shift: u8,
    /// `OBJECT_INLINE`, `OBJECT_NO_HISTORY`, `OBJECT_NEVER_PURGE`.
    pub flags: u16,
    /// Names that hold it.
    pub links: u32,
    /// Bytes in a file.
    pub size: u64,
    /// The commit that created it.
    pub created: u64,
    /// The commit that last changed it.
    pub changed: u64,
    /// A directory's parent.
    pub parent: u64,
    /// The bytes that a file's chunks store, together: as many as `size` where
    /// the file has no holes.
    pub stored: u64,
}

impl ObjectRecord {
    /// The 64 bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 64];
        out[0] = self.kind as u8;
        out[1] = self.chunk_shift;
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..8].copy_from_slice(&self.links.to_le_bytes());
        out[8..16].copy_from_slice(&self.size.to_le_bytes());
        out[16..24].copy_from_slice(&self.created.to_le_bytes());
        out[24..32].copy_from_slice(&self.changed.to_le_bytes());
        out[32..40].copy_from_slice(&self.parent.to_le_bytes());
        out[48..56].copy_from_slice(&self.stored.to_le_bytes());
        out
    }

    /// Reads a record.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes, "object record");
        let kind = Kind::from(r.u8()?)?;
        let chunk_shift = r.u8()?;
        let flags = r.u16()?;
        let links = r.u32()?;
        let size = r.u64()?;
        let created = r.u64()?;
        let changed = r.u64()?;
        let parent = r.u64()?;
        r.zeros(8)?;
        let stored = r.u64()?;
        r.zeros(8)?;
        r.end()?;
        let right = match kind {
            Kind::File => {
                (CHUNK_SHIFT_MIN..=CHUNK_SHIFT_MAX).contains(&chunk_shift)
                    && parent == 0
                    && stored <= if flags & OBJECT_INLINE == 0 { size } else { 0 }
                    && size <= FILE_MAX
                    && flags & !OBJECT_FLAGS == 0
                    && (flags & OBJECT_INLINE == 0 || size <= INLINE_MAX as u64)
                    && flags & (OBJECT_INLINE | OBJECT_NO_HISTORY) != (OBJECT_INLINE | OBJECT_NO_HISTORY)
            }
            Kind::Dir => chunk_shift == 0 && size == 0 && flags == 0 && links == 1 && stored == 0,
        };
        if !right {
            return corrupt("object record");
        }
        Ok(Self {
            kind,
            chunk_shift,
            flags,
            links,
            size,
            created,
            changed,
            parent,
            stored,
        })
    }

    /// Whether the content is in the tree.
    pub fn inline(&self) -> bool {
        self.flags & OBJECT_INLINE != 0
    }

    /// Whether only the current content is kept.
    pub fn no_history(&self) -> bool {
        self.flags & OBJECT_NO_HISTORY != 0
    }

    /// Whether a commit that alone holds a version of it is never dropped.
    pub fn never_purge(&self) -> bool {
        self.flags & OBJECT_NEVER_PURGE != 0
    }

    /// The chunk size in bytes.
    pub fn chunk_size(&self) -> u64 {
        1 << self.chunk_shift
    }
}

/// A directory entry's value: the object and its kind.
pub fn entry_encode(object: u64, kind: Kind) -> Vec<u8> {
    let mut out = object.to_le_bytes().to_vec();
    out.push(kind as u8);
    out
}

/// Reads a directory entry's value.
pub fn entry_decode(bytes: &[u8]) -> Result<(u64, Kind), Error> {
    let mut r = Reader::new(bytes, "directory entry");
    let object = r.u64()?;
    let kind = Kind::from(r.u8()?)?;
    r.end()?;
    if object == 0 {
        return corrupt("directory entry");
    }
    Ok((object, kind))
}

/// Whether `name` may be a name (format note, section 6).
pub fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= NAME_MAX && name != "." && name != ".." && !name.bytes().any(|b| b == b'/' || b == 0)
}

/// Pool-tree tables.
pub mod table {
    /// Volumes.
    pub const VOLUME: u8 = 1;
    /// Commits.
    pub const COMMIT: u8 = 2;
    /// Pins.
    pub const PIN: u8 = 3;
    /// The dead list.
    pub const DEAD: u8 = 4;
    /// Free space.
    pub const FREE: u8 = 5;
    /// Blocks waiting for reuse.
    pub const WAITING: u8 = 6;
    /// Blocks that lie elsewhere than at their own addresses.
    pub const MOVED: u8 = 7;
}

/// Kinds of item in a volume tree.
pub mod item {
    /// The object record.
    pub const RECORD: u8 = 1;
    /// An attribute.
    pub const ATTR: u8 = 2;
    /// A directory entry.
    pub const ENTRY: u8 = 3;
    /// A chunk pointer.
    pub const CHUNK: u8 = 4;
    /// Inline content.
    pub const INLINE: u8 = 5;
}

/// A key made of a first byte, big-endian numbers and a tail.
pub fn key(first: u8, numbers: &[u64], tail: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8 * numbers.len() + tail.len());
    out.push(first);
    for n in numbers {
        out.extend_from_slice(&n.to_be_bytes());
    }
    out.extend_from_slice(tail);
    out
}

/// The numbers after the first byte of a pool-tree key, and the tail.
pub fn key_numbers<const N: usize>(key: &[u8]) -> Result<([u64; N], &[u8]), Error> {
    let mut r = Reader::new(key, "key");
    r.u8()?;
    let mut numbers = [0; N];
    for n in &mut numbers {
        *n = r.be64()?;
    }
    Ok((numbers, r.rest()))
}

/// A volume-tree key: object, kind, the rest.
pub fn object_key(object: u64, kind: u8, rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + rest.len());
    out.extend_from_slice(&object.to_be_bytes());
    out.push(kind);
    out.extend_from_slice(rest);
    out
}

/// The key of a chunk.
pub fn chunk_key(object: u64, offset: u64) -> Vec<u8> {
    object_key(object, item::CHUNK, &offset.to_be_bytes())
}

/// Splits a volume-tree key.
pub fn object_key_parts(key: &[u8]) -> Result<(u64, u8, &[u8]), Error> {
    let mut r = Reader::new(key, "key");
    let object = r.be64()?;
    let kind = r.u8()?;
    Ok((object, kind, r.rest()))
}

/// The offset in a chunk key's tail.
pub fn chunk_offset(rest: &[u8]) -> Result<u64, Error> {
    let mut r = Reader::new(rest, "chunk key");
    let offset = r.be64()?;
    r.end()?;
    Ok(offset)
}

/// The items of a node as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Items {
    /// A leaf's keys and values.
    Leaf(Vec<(Vec<u8>, Vec<u8>)>),
    /// An interior node's keys and children.
    Inner(Vec<(Vec<u8>, Pointer)>),
}

/// A tree node as stored (format note, section 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeImage {
    /// 0 for a leaf.
    pub level: u8,
    /// `TREE_POOL` or `TREE_VOLUME`.
    pub tree: u8,
    /// The checkpoint that wrote it.
    pub birth: u64,
    /// What it holds.
    pub items: Items,
}

/// Bytes a leaf item takes in a node.
pub fn leaf_item_size(key: &[u8], value: &[u8]) -> usize {
    4 + key.len() + value.len()
}

/// Bytes an interior item takes in a node.
pub fn inner_item_size(key: &[u8]) -> usize {
    2 + key.len() + POINTER_LEN
}

impl NodeImage {
    /// The node's 16384 bytes. `None` if the items do not fit or break a limit:
    /// the writer never lets that happen.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(NODE);
        out.extend_from_slice(&NODE_MAGIC);
        out.push(self.level);
        out.push(self.tree);
        let count = match &self.items {
            Items::Leaf(items) => items.len(),
            Items::Inner(items) => items.len(),
        };
        out.extend_from_slice(&u16::try_from(count).ok()?.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&self.birth.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        match &self.items {
            Items::Leaf(items) => {
                for (key, value) in items {
                    if key.is_empty() || key.len() > KEY_MAX || value.len() > VALUE_MAX {
                        return None;
                    }
                    out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
                    out.extend_from_slice(key);
                    out.extend_from_slice(value);
                }
            }
            Items::Inner(items) => {
                for (key, pointer) in items {
                    if key.is_empty() || key.len() > KEY_MAX {
                        return None;
                    }
                    out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                    out.extend_from_slice(key);
                    out.extend_from_slice(&pointer.encode());
                }
            }
        }
        if out.len() > NODE {
            return None;
        }
        let used = out.len() as u32;
        out[8..12].copy_from_slice(&used.to_le_bytes());
        out.resize(NODE, 0);
        Some(out)
    }

    /// Reads a node. The tree byte must be the pool's or a volume's.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != NODE || bytes[0..4] != NODE_MAGIC {
            return corrupt("node");
        }
        let mut r = Reader::new(&bytes[4..NODE_HEADER], "node");
        let level = r.u8()?;
        let found = r.u8()?;
        let count = r.u16()? as usize;
        let used = r.u32()? as usize;
        r.zeros(4)?;
        let birth = r.u64()?;
        r.zeros(8)?;
        let tree_ok = found == TREE_POOL || found == TREE_VOLUME;
        if level > LEVEL_MAX || !tree_ok || !(NODE_HEADER..=NODE).contains(&used) {
            return corrupt("node");
        }
        if bytes[used..].iter().any(|&b| b != 0) {
            return corrupt("node");
        }
        let mut r = Reader::new(&bytes[NODE_HEADER..used], "node");
        let key_of = |r: &mut Reader<'_>, length: usize, last: Option<&[u8]>| -> Result<Vec<u8>, Error> {
            if length == 0 || length > KEY_MAX {
                return corrupt("node");
            }
            let key = r.take(length)?;
            if last.is_some_and(|last| last >= key) {
                return corrupt("node");
            }
            Ok(key.to_vec())
        };
        let items = if level == 0 {
            let mut items: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(count.min(NODE / 5));
            for _ in 0..count {
                let key_length = r.u16()? as usize;
                let value_length = r.u16()? as usize;
                if value_length > VALUE_MAX {
                    return corrupt("node");
                }
                let key = key_of(&mut r, key_length, items.last().map(|i| &i.0[..]))?;
                items.push((key, r.take(value_length)?.to_vec()));
            }
            Items::Leaf(items)
        } else {
            let mut items: Vec<(Vec<u8>, Pointer)> = Vec::with_capacity(count.min(NODE / 91));
            for _ in 0..count {
                let key_length = r.u16()? as usize;
                let key = key_of(&mut r, key_length, items.last().map(|i| &i.0[..]))?;
                let pointer = Pointer::decode(r.take(POINTER_LEN)?)?;
                if pointer.kind != KIND_NODE || pointer.level != level - 1 || pointer.birth > birth {
                    return corrupt("node");
                }
                items.push((key, pointer));
            }
            if items.is_empty() {
                return corrupt("node");
            }
            Items::Inner(items)
        };
        r.end()?;
        Ok(Self {
            level,
            tree: found,
            birth,
            items,
        })
    }
}
