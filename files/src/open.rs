//! Opening the pool on a partition, and the one case in which the partition
//! is formatted (`docs/design-files-on-disk.md` section 5).
//!
//! A pool is never formatted over anything but a blank partition or a format
//! of ours that was cut before its first checkpoint, on a partition the
//! storage manager handed out as the disk's one partition of the Nacre pool
//! type.

use alloc::vec;
use alloc::vec::Vec;

use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::format::{Geometry, Label, RootRecord, SLOTS};
use nacre_fs::{Error, FormatOptions, Fs, OpenOptions};

/// Why a partition is not formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It was not handed out as the disk's one partition of the Nacre pool
    /// type, or no format is allowed on this way to it.
    NotOurs,
    /// The device takes no writes.
    ReadOnly,
    /// Too small to be a pool.
    TooSmall,
    /// A label block holds bytes that are not a Nacre label of this device.
    Foreign,
    /// A root ring is not empty: the pool was checkpointed, or the bytes are
    /// something else's.
    Checkpointed,
    /// Neither label is there and the partition is not all zero.
    NotBlank,
    /// The device did not let itself be read.
    Unread(DeviceError),
    /// The pool is there and does not open.
    Pool(Error),
}

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotOurs => f.write_str("it holds no pool, and it is not to be formatted this way"),
            Self::ReadOnly => f.write_str("it takes no writes, and holds no pool"),
            Self::TooSmall => f.write_str("it is too small to be a pool"),
            Self::Foreign => f.write_str(
                "a label block holds something that is not a Nacre label of this partition (if it was a pool, `nacre-fs` on another machine can look for its second label)",
            ),
            Self::Checkpointed => {
                f.write_str("a root ring is not empty and no root reads (`nacre-fs` on another machine can look for the pool's second label)")
            }
            Self::NotBlank => f.write_str("it holds data and no Nacre label"),
            Self::Unread(error) => write!(f, "it could not be read: {error:?}"),
            Self::Pool(Error::Version(version)) => write!(f, "the pool on it is of format version {version}, which this service does not serve"),
            Self::Pool(Error::MissingPart(_)) => f.write_str("the volume has another partition, which is missing, and it cannot be opened without it"),
            Self::Pool(Error::CopiedPart) => f.write_str("there are two copies of one partition of the volume: one has to be removed"),
            Self::Pool(error) => write!(f, "the pool on it does not open: {error:?}"),
        }
    }
}

/// How the pool was come by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// It was there.
    Existing,
    /// Only an older root reads: opened without writing anything.
    OlderRoot,
    /// Its rings do not say which root counts: opened without writing
    /// anything.
    Unsure,
    /// A part that had only just joined is not there: opened without writing
    /// anything, as the volume was before.
    BeforeJoining,
    /// There was none, and the partition was blank.
    Formatted,
}

/// What a partition of a device says of itself, from the device's own flags:
/// whether it has a volatile write cache, whether it takes a flush, and whether
/// writes to it are refused.
///
/// A write-through device with no flush is durable as it is, so a flush of it
/// does nothing and the pool is written. A volatile cache with no flush is not,
/// and the pool is opened read-only (`nacre_fs::Fs::open`).
pub fn partition_info(blocks: u64, volatile_cache: bool, flush: bool, read_only: bool) -> DeviceInfo {
    DeviceInfo {
        blocks,
        atomic_bytes: BLOCK as u32,
        volatile_cache,
        flush: flush || !volatile_cache,
        fua: false,
        read_only,
    }
}

/// Blocks read at a time.
const CHUNK: u64 = 64;

/// Whether every block of `blocks` starting at `from` is zero.
fn zero<D: BlockDevice>(device: &mut D, from: u64, blocks: u64) -> Result<bool, Refusal> {
    let mut buffer = vec![0u8; CHUNK as usize * BLOCK];
    let mut at = from;
    let end = from + blocks;
    while at < end {
        let count = CHUNK.min(end - at);
        let part = &mut buffer[..count as usize * BLOCK];
        device.read(at, part).map_err(Refusal::Unread)?;
        if part.iter().any(|&byte| byte != 0) {
            return Ok(false);
        }
        at += count;
    }
    Ok(true)
}

/// Whether the partition on `device` may be formatted. It reads and never
/// writes.
///
/// Both label blocks must each be zero or a Nacre label of exactly this many
/// blocks, and every slot of both root rings must be zero: a pool that was
/// ever checkpointed has a slot that is not. With no label at all there is
/// nothing that says the partition is ours, so then all of it must be zero.
pub fn may_format<D: BlockDevice>(nacre_type: bool, device: &mut D) -> Result<(), Refusal> {
    if !nacre_type {
        return Err(Refusal::NotOurs);
    }
    let info = device.info();
    if info.read_only || (info.volatile_cache && !info.flush) {
        return Err(Refusal::ReadOnly);
    }
    let Some(geometry) = Geometry::new(info.blocks) else {
        return Err(Refusal::TooSmall);
    };
    let mut labelled = false;
    let mut block = vec![0u8; BLOCK];
    for at in geometry.labels() {
        device.read(at, &mut block).map_err(Refusal::Unread)?;
        if block.iter().all(|&byte| byte == 0) {
            continue;
        }
        // A label and nothing after it in its block, as format writes it.
        match Label::decode(&block) {
            Ok(label) if label.blocks == info.blocks && block == label.encode() => labelled = true,
            _ => return Err(Refusal::Foreign),
        }
    }
    for ring in 0..2 {
        if !zero(device, geometry.slot(ring, 0), SLOTS)? {
            return Err(Refusal::Checkpointed);
        }
    }
    if !labelled && !zero(device, 0, info.blocks)? {
        return Err(Refusal::NotBlank);
    }
    Ok(())
}

/// How much of a volume a partition holds, the more the greater: what one of
/// several Nacre partitions is taken by (`nacre_store::choose`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holds {
    /// No label and no root record of ours.
    Nothing,
    /// The same, as far as it reads: some of where they would be does not.
    Unread,
    /// A label without a root record, as a format that was cut leaves it, or
    /// a root record without its label.
    Traces,
    /// A volume of a version not known here: it cannot be opened, and one that
    /// can goes before it.
    Unknown,
    /// A label, and a root record of the same volume.
    Volume,
}

/// Looks for a volume where one of this size has its labels and its root
/// rings. It reads them and nothing else, decides nothing about whether the
/// volume opens, and never writes. A label or a root of a version not known
/// here is somebody's volume, and is told apart. A ring with one block that
/// does not read counts as unread, so a volume with one in each ring shows
/// only [`Holds::Traces`].
pub fn holds<D: BlockDevice>(device: &mut D) -> Holds {
    let Some(mut geometry) = Geometry::new(device.info().blocks) else {
        return Holds::Nothing;
    };
    let mut unread = false;
    let mut label = None;
    let mut labelled = false;
    let mut unknown = false;
    let mut block = vec![0u8; BLOCK];
    for at in geometry.labels() {
        if device.read(at, &mut block).is_err() {
            unread = true;
            continue;
        }
        match Label::decode(&block) {
            Ok(found) if label.is_none() && found.blocks <= geometry.blocks => label = Some(found),
            Ok(_) => labelled = true,
            Err(Error::Version(_)) => unknown = true,
            Err(_) => {}
        }
    }
    // A volume smaller than its partition has its second ring further in.
    if let Some(found) = label {
        labelled = true;
        geometry = Geometry::new(found.blocks).unwrap_or(geometry);
    }
    let mut rooted = false;
    let mut slots = vec![0u8; SLOTS as usize * BLOCK];
    for ring in 0..2 {
        if device.read(geometry.slot(ring, 0), &mut slots).is_err() {
            unread = true;
            continue;
        }
        for slot in slots.chunks_exact(BLOCK) {
            match RootRecord::decode(slot, true) {
                Ok(Some(root)) => rooted |= label.is_none_or(|label| label.pool == root.pool),
                // Of another version, or whole and not allowed: `Fs::open`
                // refuses either.
                Err(_) => unknown = true,
                Ok(None) => {}
            }
        }
    }
    // One record of such a version is enough for the volume not to open.
    if unknown {
        return Holds::Unknown;
    }
    match (labelled, rooted) {
        (true, true) => Holds::Volume,
        (false, false) if unread => Holds::Unread,
        (false, false) => Holds::Nothing,
        _ => Holds::Traces,
    }
}

/// Which volume a partition of this size says it is a part of, by its label;
/// `None` if neither copy is a label of the version known here. It reads those
/// two blocks. For `nacre_store::same_volume`: whether the partition is a part,
/// and the others are all there, is for [`open_volume`] to find out.
pub fn volume_of<D: BlockDevice>(device: &mut D) -> Option<[u8; 16]> {
    let blocks = device.info().blocks;
    let mut block = vec![0u8; BLOCK];
    let mut label = |at| {
        device.read(at, &mut block).ok()?;
        Label::decode(&block).ok().filter(|label| label.blocks <= blocks).map(|label| label.pool)
    };
    label(0).or_else(|| label(blocks.checked_sub(1)?))
}

/// The most runs of blocks one commit given up may free in the service: each
/// is held several times over until it is written, about 150 bytes in all.
pub const GIVE_UP_RUNS: u64 = 16 << 10;

/// How the service opens its pool: its node cache is bounded from the first
/// node read, for the service has a bounded heap.
pub(crate) fn options() -> OpenOptions {
    OpenOptions { cache_limit: Some(nacre_fs::CACHE_BYTES), leave_out_strangers: true, ..OpenOptions::default() }
}

/// What [`open_pool`] is to do, decided before any pool is held: a program's
/// stack is small, and a pool is not.
enum Plan {
    Open,
    OpenReadOnly,
    Format(FormatOptions),
}

/// Probes through a borrow, so that the device is still here to inspect when
/// there is no pool. An open for writing that was not told to roll back
/// writes nothing.
#[inline(never)]
fn plan<D: BlockDevice>(devices: &mut [D], format: Option<FormatOptions>) -> Result<Plan, Refusal> {
    match Fs::open_parts(devices.iter_mut().collect(), options()).map(drop) {
        Ok(()) => Ok(Plan::Open),
        Err(Error::OlderRoot { .. } | Error::Unsure(_)) => Ok(Plan::OpenReadOnly),
        // Just after a joining the volume can be read as it was before it
        // (`docs/filesystem-format.md` 7.2, line 5); otherwise not at all.
        Err(Error::MissingPart(_)) if Fs::open_parts(devices.iter_mut().collect(), OpenOptions { read_only: true, ..options() }).is_ok() => {
            Ok(Plan::OpenReadOnly)
        }
        // Only ever one that is alone.
        Err(Error::NotFormatted) if devices.len() == 1 => {
            may_format(format.is_some(), &mut devices[0])?;
            format.map(Plan::Format).ok_or(Refusal::NotOurs)
        }
        Err(error) => Err(Refusal::Pool(error)),
    }
}

/// Opens the pool on `device`, or formats it when [`may_format`] allows it.
/// `format` is `None` when this way to the partition never formats.
///
/// A pool whose newest root does not read, or whose rings do not say which root
/// counts, is opened read-only at the newest one that reads.
pub fn open_pool<D: BlockDevice>(device: D, format: Option<FormatOptions>) -> Result<(Fs<D>, Opened), Refusal> {
    open_volume(vec![device], format)
}

/// [`open_pool`] of a volume of several parts, in any order. One that has the
/// volume's label and is no part of it is kept aside (`nacre_fs::Fs::aside`).
pub fn open_volume<D: BlockDevice>(mut devices: Vec<D>, format: Option<FormatOptions>) -> Result<(Fs<D>, Opened), Refusal> {
    let (made, how) = match plan(&mut devices, format)? {
        Plan::Open => (Fs::open_parts(devices, options()), Opened::Existing),
        Plan::OpenReadOnly => {
            let read_only = OpenOptions { read_only: true, ..options() };
            let made = Fs::open_parts(devices, read_only);
            let info = made.as_ref().ok().map(Fs::info);
            let how = match info {
                Some(info) if info.unsure.is_some() => Opened::Unsure,
                Some(info) if info.missing_part.is_some() => Opened::BeforeJoining,
                _ => Opened::OlderRoot,
            };
            (made, how)
        }
        Plan::Format(options) => {
            let device = devices.pop().ok_or(Refusal::NotOurs)?;
            (Fs::format(device, options), Opened::Formatted)
        }
    };
    match made {
        Ok(fs) => Ok((fs, how)),
        Err(error) => Err(Refusal::Pool(error)),
    }
}
