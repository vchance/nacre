//! The on-disk format: `docs/filesystem-format.md` as code.
//!
//! Version 1 is unchanged. Version 2 (`section 14`) adds an object tree and
//! a content sequence on a file record; a version-1 decoder still refuses
//! both. Every decoder takes bytes that may be anything. None panics, none
//! reads outside its input, and each refuses what the format note's section
//! 13 says a reader must refuse.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::blake3;
pub use crate::device::{BLOCK, SECTOR};

/// The format version this code reads and writes. A new pool is this unless
/// [`crate::FormatOptions::version`] says otherwise.
pub const VERSION: u32 = 1;
/// Per-file versions (format note, section 14). The label stays version 1.
pub const VERSION_2: u32 = 2;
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
/// The longest key of a version-1 tree.
pub const KEY_MAX: usize = 264;
/// The longest key of a version-2 object tree: a past attribute, 273 bytes.
pub const KEY_MAX_V2: usize = 273;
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
/// The smallest device, in blocks.
pub const MIN_BLOCKS: u64 = 256;
/// Blocks before the data area: a label and ring A.
pub const DATA_FIRST: u64 = 1 + SLOTS;
/// Blocks that are not the data area.
pub const OVERHEAD: u64 = 2 * DATA_FIRST;
/// The largest file: offsets stay below 2^62.
pub const FILE_MAX: u64 = 1 << 62;

/// `EXPERIMENTAL`, in the flags of the label and of the root record.
pub const FLAG_EXPERIMENTAL: u32 = 1;
/// The feature bits this code knows, in each class. None in version 1.
pub const KNOWN_COMPAT: u64 = 0;
/// See `KNOWN_COMPAT`.
pub const KNOWN_RO_COMPAT: u64 = 0;
/// See `KNOWN_COMPAT`.
pub const KNOWN_INCOMPAT: u64 = FEATURE_FILE_FLAGS;
/// The `incompat` feature "file flags": some object record carries
/// `OBJECT_NO_HISTORY` or `OBJECT_NEVER_PURGE` (format note, section 6.1).
/// Set in the root record from the first checkpoint that holds such a file.
pub const FEATURE_FILE_FLAGS: u64 = 1;

/// The hash algorithm id of BLAKE3-256.
pub const HASH_BLAKE3: u8 = 1;
/// Pointer kind: a tree node.
pub const KIND_NODE: u8 = 1;
/// Pointer kind: a chunk of a file.
pub const KIND_CHUNK: u8 = 2;
/// Node header's tree byte: the pool tree.
pub const TREE_POOL: u8 = 1;
/// Node header's tree byte: a volume tree, and in version 2 the object tree.
pub const TREE_VOLUME: u8 = 2;
/// Node header's tree byte: a version-2 snapshot tree.
pub const TREE_SNAPSHOT: u8 = 3;

/// The first eight bytes of a label block. The NVMe zeroing stick refuses a
/// window that starts with them at either end (`docs/design-nvme.md` section 15).
pub const LABEL_MAGIC: [u8; 8] = *b"NacreFS\0";
const ROOT_MAGIC: [u8; 8] = *b"NacreRT\0";
const NODE_MAGIC: [u8; 4] = *b"NCRN";
/// Bytes of a label.
pub const LABEL_LEN: usize = 256;
/// Bytes of a root record.
pub const ROOT_LEN: usize = 512;
/// Bytes of a pointer.
pub const POINTER_LEN: usize = 88;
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

    /// The 88 bytes.
    pub fn encode(&self) -> [u8; POINTER_LEN] {
        let mut out = [0; POINTER_LEN];
        out[0..8].copy_from_slice(&self.address.to_le_bytes());
        out[8..12].copy_from_slice(&self.length.to_le_bytes());
        out[12..16].copy_from_slice(&self.length.to_le_bytes());
        out[16..48].copy_from_slice(&self.hash);
        out[48..56].copy_from_slice(&self.birth.to_le_bytes());
        out[80] = HASH_BLAKE3;
        out[82] = self.kind;
        out[83] = self.level;
        out
    }

    /// Reads a pointer, refusing what version 1 does not write.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader::new(bytes, "pointer");
        let address = r.u64()?;
        let length = r.u32()?;
        let logical = r.u32()?;
        let hash = r.array()?;
        let birth = r.u64()?;
        r.zeros(24)?;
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

/// Where things are on a device of a given size (format note, section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Device blocks the pool uses.
    pub blocks: u64,
}

impl Geometry {
    /// The geometry of a device of `blocks` blocks, if it is large enough.
    pub fn new(blocks: u64) -> Option<Self> {
        (blocks >= MIN_BLOCKS && blocks < u64::MAX / BLOCK as u64).then_some(Self { blocks })
    }
    /// Blocks in the data area.
    pub fn data_blocks(&self) -> u64 {
        self.blocks - OVERHEAD
    }
    /// The device block of a virtual address.
    pub fn device_block(&self, address: u64) -> u64 {
        DATA_FIRST + address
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

/// The label (format note, 2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    /// Format version.
    pub version: u32,
    /// Feature flags: ignorable, read-only if unknown, refuse if unknown.
    pub features: [u64; 3],
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// Device blocks.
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
        out[12..16].copy_from_slice(&(LABEL_LEN as u32).to_le_bytes());
        for (i, f) in self.features.iter().enumerate() {
            out[16 + 8 * i..24 + 8 * i].copy_from_slice(&f.to_le_bytes());
        }
        out[40..56].copy_from_slice(&self.pool);
        out[56..64].copy_from_slice(&self.blocks.to_le_bytes());
        out[64..68].copy_from_slice(&(BLOCK as u32).to_le_bytes());
        out[68..72].copy_from_slice(&(NODE as u32).to_le_bytes());
        out[72..76].copy_from_slice(&(SLOTS as u32).to_le_bytes());
        out[76..80].copy_from_slice(&u32::from(HASH_BLAKE3).to_le_bytes());
        out[80..88].copy_from_slice(&1u64.to_le_bytes());
        out[88..96].copy_from_slice(&self.blocks.wrapping_sub(DATA_FIRST).to_le_bytes());
        out[96..104].copy_from_slice(&DATA_FIRST.to_le_bytes());
        out[104..112].copy_from_slice(&self.blocks.wrapping_sub(OVERHEAD).to_le_bytes());
        out[112..116].copy_from_slice(&self.flags.to_le_bytes());
        let hash = blake3::hash(&out[..224]);
        out[224..256].copy_from_slice(&hash);
        out
    }

    /// Reads a label from the start of its block. `NotFormatted` when the
    /// magic or the hash is wrong; `Version` for a version this code does not
    /// know.
    pub fn decode(block: &[u8]) -> Result<Self, Error> {
        let Some(bytes) = block.get(..LABEL_LEN) else {
            return Err(Error::NotFormatted);
        };
        if bytes[0..8] != LABEL_MAGIC || blake3::hash(&bytes[..224])[..] != bytes[224..256] {
            return Err(Error::NotFormatted);
        }
        let mut r = Reader::new(&bytes[8..224], "label");
        let version = r.u32()?;
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let length = r.u32()?;
        let features = [r.u64()?, r.u64()?, r.u64()?];
        let pool = r.array()?;
        let blocks = r.u64()?;
        let sizes = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
        let places = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
        let flags = r.u32()?;
        r.zeros(108)?;
        let label = Self {
            version,
            features,
            pool,
            blocks,
            flags,
        };
        let right = Geometry::new(blocks).is_some()
            && length == LABEL_LEN as u32
            && sizes == [BLOCK as u32, NODE as u32, SLOTS as u32, u32::from(HASH_BLAKE3)]
            && places == [1, blocks.wrapping_sub(DATA_FIRST), DATA_FIRST, blocks.wrapping_sub(OVERHEAD)]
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

/// The root record (format note, 2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootRecord {
    /// Format version.
    pub version: u32,
    /// Flags (`FLAG_EXPERIMENTAL`).
    pub flags: u32,
    /// Feature flags.
    pub features: [u64; 3],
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
    /// When it was written.
    pub stamp: Stamp,
    /// The object tree, version 2. `None` in version 1, which encodes as
    /// zeros and is what a version-1 reader requires.
    pub object_tree: Option<Pointer>,
}

impl RootRecord {
    /// The record's slot block.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; BLOCK];
        out[0..8].copy_from_slice(&ROOT_MAGIC);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        for (i, f) in self.features.iter().enumerate() {
            out[16 + 8 * i..24 + 8 * i].copy_from_slice(&f.to_le_bytes());
        }
        out[40..56].copy_from_slice(&self.pool);
        out[56..64].copy_from_slice(&self.sequence.to_le_bytes());
        out[64..72].copy_from_slice(&self.epoch.to_le_bytes());
        out[72..160].copy_from_slice(&self.tree.encode());
        out[160..168].copy_from_slice(&self.free.to_le_bytes());
        out[168..176].copy_from_slice(&self.waiting.to_le_bytes());
        out[176..192].copy_from_slice(&self.stamp.boot);
        out[192..200].copy_from_slice(&self.stamp.monotonic.to_le_bytes());
        out[200..208].copy_from_slice(&wall_encode(self.stamp.wall));
        if let Some(tree) = &self.object_tree {
            out[208..296].copy_from_slice(&tree.encode());
        }
        let hash = blake3::hash(&out[..480]);
        out[480..512].copy_from_slice(&hash);
        out
    }

    /// Reads a record from the start of its slot. `Ok(None)` when the slot
    /// holds no record (wrong magic or hash: empty, torn or stale); an error
    /// when it holds one this code must not use.
    pub fn decode(block: &[u8], check_hash: bool) -> Result<Option<Self>, Error> {
        let Some(bytes) = block.get(..ROOT_LEN) else {
            return Ok(None);
        };
        if bytes[0..8] != ROOT_MAGIC {
            return Ok(None);
        }
        if check_hash && blake3::hash(&bytes[..480])[..] != bytes[480..512] {
            return Ok(None);
        }
        let mut r = Reader::new(&bytes[8..480], "root record");
        let version = r.u32()?;
        if version != VERSION && version != VERSION_2 {
            return Err(Error::Version(version));
        }
        let flags = r.u32()?;
        let features = [r.u64()?, r.u64()?, r.u64()?];
        let pool = r.array()?;
        let sequence = r.u64()?;
        let epoch = r.u64()?;
        let tree = Pointer::decode(r.take(POINTER_LEN)?)?;
        let free = r.u64()?;
        let waiting = r.u64()?;
        let boot = r.array()?;
        let monotonic = r.u64()?;
        let wall = wall_decode(r.u64()?);
        let object_tree = if version == VERSION {
            r.zeros(240)?;
            r.zeros(32)?;
            None
        } else {
            let object_tree = Pointer::decode(r.take(POINTER_LEN)?)?;
            r.zeros(152)?;
            r.zeros(32)?;
            if object_tree.kind != KIND_NODE {
                return corrupt("root record");
            }
            Some(object_tree)
        };
        if flags & !FLAG_EXPERIMENTAL != 0 || sequence == 0 || tree.kind != KIND_NODE {
            return corrupt("root record");
        }
        Ok(Some(Self {
            version,
            flags,
            features,
            pool,
            sequence,
            epoch,
            tree,
            free,
            waiting,
            stamp: Stamp { boot, monotonic, wall },
            object_tree,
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
        let mut out = vec![0; 128];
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
        r.zeros(8)?;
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
        r.zeros(16)?;
        let name = r.rest();
        let Ok(name) = core::str::from_utf8(name) else {
            return corrupt("volume record");
        };
        if name.len() > NAME_MAX || root != 1 || next_object <= root {
            return corrupt("volume record");
        }
        Ok(Self {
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
        let mut out = vec![0; 242];
        out[0..88].copy_from_slice(&self.tree.encode());
        out[88..96].copy_from_slice(&self.sequence.to_le_bytes());
        out[96..104].copy_from_slice(&self.parent.to_le_bytes());
        out[104..136].copy_from_slice(&self.parent_id);
        out[168..184].copy_from_slice(&self.stamp.boot);
        out[184..192].copy_from_slice(&self.stamp.monotonic.to_le_bytes());
        out[192..200].copy_from_slice(&wall_encode(self.stamp.wall));
        out[200..208].copy_from_slice(&self.next_object.to_le_bytes());
        out[240..242].copy_from_slice(&(self.note.len() as u16).to_le_bytes());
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
    /// The changed-at of the version that stores this version's bytes.
    /// Zero in a version-1 record and in every directory record, so a
    /// version-1 encoding is unchanged.
    pub content: u64,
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
        out[48..56].copy_from_slice(&self.content.to_le_bytes());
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
        r.zeros(16)?;
        r.end()?;
        let right = match kind {
            Kind::File => {
                (CHUNK_SHIFT_MIN..=CHUNK_SHIFT_MAX).contains(&chunk_shift)
                    && parent == 0
                    && size <= FILE_MAX
                    && flags & !OBJECT_FLAGS == 0
                    && (flags & OBJECT_INLINE == 0 || size <= INLINE_MAX as u64)
                    && flags & (OBJECT_INLINE | OBJECT_NO_HISTORY) != (OBJECT_INLINE | OBJECT_NO_HISTORY)
            }
            Kind::Dir => chunk_shift == 0 && size == 0 && flags == 0 && links == 1,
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
            content: 0,
        })
    }

    /// A version-2 file record. Offset 48 is the content sequence; offset 56
    /// stays zero. A directory, a zero tail that is not zero, or a content
    /// sequence outside `created..=changed` is refused. Version 1 uses
    /// [`decode`](Self::decode), which still requires the zero tail.
    pub fn decode_file(bytes: &[u8]) -> Result<Self, Error> {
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
        let content = r.u64()?;
        r.zeros(8)?;
        r.end()?;
        let right = kind == Kind::File
            && (CHUNK_SHIFT_MIN..=CHUNK_SHIFT_MAX).contains(&chunk_shift)
            && parent == 0
            && size <= FILE_MAX
            && flags & !OBJECT_FLAGS == 0
            && (flags & OBJECT_INLINE == 0 || size <= INLINE_MAX as u64)
            && flags & (OBJECT_INLINE | OBJECT_NO_HISTORY) != (OBJECT_INLINE | OBJECT_NO_HISTORY)
            && content >= created
            && content <= changed;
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
            content,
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

/// Decodes an object record. A version-2 file uses [`ObjectRecord::decode_file`];
/// everything else, including a version-1 file and every directory, uses
/// [`ObjectRecord::decode`].
pub(crate) fn decode_object(version: u32, bytes: &[u8]) -> Result<ObjectRecord, Error> {
    if version == VERSION_2 && bytes.first() == Some(&(Kind::File as u8)) {
        ObjectRecord::decode_file(bytes)
    } else {
        ObjectRecord::decode(bytes)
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
    /// Version 2: a past file version a kept snapshot names, and how many
    /// chunk blocks that version stores (format note, 14.4). Tables `07` to
    /// `09` stay reserved.
    pub const HELD: u8 = 0x0A;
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
    /// A past version of a file: `id, 06, sequence, kind, rest`.
    pub const PAST: u8 = 6;
    /// `NO_HISTORY` was set after the file existed. Empty value. Never removed.
    pub const FORGOT: u8 = 8;
}

/// The key of a past version's item: object, `PAST`, the version's
/// changed-at, then the item kind and the rest.
pub fn past_key(object: u64, sequence: u64, kind: u8, rest: &[u8]) -> Vec<u8> {
    let mut tail = Vec::with_capacity(9 + rest.len());
    tail.extend_from_slice(&sequence.to_be_bytes());
    tail.push(kind);
    tail.extend_from_slice(rest);
    object_key(object, item::PAST, &tail)
}

/// The key that records `NO_HISTORY` set on an existing file.
pub fn forgotten_key(object: u64) -> Vec<u8> {
    object_key(object, item::FORGOT, &[])
}

/// Splits a past-version key into object, sequence, item kind and the rest.
pub fn past_parts(key: &[u8]) -> Result<(u64, u64, u8, &[u8]), Error> {
    let (object, marker, rest) = object_key_parts(key)?;
    if marker != item::PAST {
        return corrupt("key");
    }
    let mut r = Reader::new(rest, "key");
    let sequence = r.be64()?;
    let kind = r.u8()?;
    Ok((object, sequence, kind, r.rest()))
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
    /// The node's 16384 bytes, with version-1 key limits. `None` if the items
    /// do not fit or break a limit: the writer never lets that happen.
    pub fn encode(&self) -> Option<Vec<u8>> {
        self.encode_for(KEY_MAX)
    }

    /// [`encode`](Self::encode) with a key limit. Version 2's object tree
    /// passes [`KEY_MAX_V2`]; everything else passes [`KEY_MAX`].
    pub fn encode_for(&self, key_max: usize) -> Option<Vec<u8>> {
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
                    if key.is_empty() || key.len() > key_max || value.len() > VALUE_MAX {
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
                    if key.is_empty() || key.len() > key_max {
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

    /// Reads a node. The tree byte must be the pool or a volume, and a key
    /// must fit in [`KEY_MAX`]. A snapshot node and a version-2 object-tree
    /// key are refused here; [`decode_for`](Self::decode_for) takes them.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::decode_for(bytes, KEY_MAX, None)
    }

    /// [`decode`](Self::decode) with a key limit. `tree` of `None` allows the
    /// pool and a volume tree; `Some` requires that tree byte, which is how a
    /// snapshot node is read without letting [`decode`](Self::decode) take one.
    pub fn decode_for(bytes: &[u8], key_max: usize, tree: Option<u8>) -> Result<Self, Error> {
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
        let tree_ok = match tree {
            Some(want) => found == want,
            None => found == TREE_POOL || found == TREE_VOLUME,
        };
        if level > LEVEL_MAX || !tree_ok || !(NODE_HEADER..=NODE).contains(&used) {
            return corrupt("node");
        }
        if bytes[used..].iter().any(|&b| b != 0) {
            return corrupt("node");
        }
        let mut r = Reader::new(&bytes[NODE_HEADER..used], "node");
        let key_of = |r: &mut Reader<'_>, length: usize, last: Option<&[u8]>| -> Result<Vec<u8>, Error> {
            if length == 0 || length > key_max {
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
