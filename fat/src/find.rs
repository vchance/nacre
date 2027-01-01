//! Finding the FAT32 volumes of a disk: the whole disk (no table), an MBR's
//! primary partitions, or a GPT's partitions.

use alloc::vec;
use alloc::vec::Vec;

use nacre_gpt::Partition;

use crate::boot::{self, Layout};
use crate::device::{Device, MAX_TRANSFER};
use crate::Error;

/// The sector the backup boot sector is in (the specification's, and what
/// every formatter uses).
const BACKUP: u64 = 6;
/// The GPT attribute that asks for no writes.
const GPT_READ_ONLY: u64 = 1 << 60;

/// What a partition table calls the place a volume is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// No table: the volume is the whole device.
    Whole,
    /// An MBR partition, with its type byte.
    Mbr(u8),
    /// A GPT partition, with its type GUID in on-disk order.
    Gpt([u8; 16]),
}

impl Kind {
    /// Whether this is an EFI system partition, which a computer boots from.
    pub fn is_efi_system(&self) -> bool {
        matches!(self, Kind::Mbr(0xEF)) || *self == Kind::Gpt(nacre_gpt::ESP)
    }
}

/// Where a volume is on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// First block of the partition.
    pub start: u64,
    /// Blocks of the partition.
    pub blocks: u64,
    /// Nothing may be written: the table says so, or the volume was found by
    /// its backup boot sector.
    pub read_only: bool,
    /// What the table says it is.
    pub kind: Kind,
}

/// The FAT32 volumes of `device`, in the table's order (a GPT's by where they
/// start). With none, why: the most telling refusal among the partitions.
///
/// Logical partitions of an extended MBR partition are not looked at.
pub fn find<D: Device>(device: &mut D) -> Result<Vec<Place>, Error> {
    find_capped(device, usize::MAX)
}

/// [`find`] that takes no GPT with more than `entries` entry slots, so that
/// the memory a hostile table takes is bounded by it.
pub fn find_capped<D: Device>(device: &mut D, entries: usize) -> Result<Vec<Place>, Error> {
    let block = device.block_bytes();
    if !matches!(block, 512 | 1024 | 2048 | 4096) {
        return Err(Error::Sector);
    }
    let all = device.blocks();
    if all == 0 {
        return Err(Error::NoVolume);
    }
    let mut first = vec![0; block];
    device.read(0, &mut first).map_err(|_| Error::Device)?;
    let whole = Place { start: 0, blocks: all, read_only: false, kind: Kind::Whole };
    if boot::is_boot_sector(&first) {
        return probe(device, whole).map(|(place, _)| vec![place]);
    }
    if !boot::signed(&first) {
        // Perhaps a volume on the whole disk whose first sector is damaged.
        return probe(device, whole).map(|(place, _)| vec![place]);
    }
    let candidates = if (0..4).any(|i| first[446 + i * 16 + 4] == 0xEE) {
        gpt(device, entries)?
    } else {
        mbr(&first, all)?
    };
    let mut found = Vec::new();
    let mut why = Error::NoVolume;
    for place in candidates {
        match probe(device, place) {
            Ok((place, _)) => found.push(place),
            Err(Error::Device) => return Err(Error::Device),
            Err(error) => {
                if why == Error::NoVolume {
                    why = error;
                }
            }
        }
    }
    if found.is_empty() { Err(why) } else { Ok(found) }
}

/// Reads the boot sector of the partition at `place`. If it does not even
/// have its signature, the backup is tried, and the volume is then read only:
/// a stale backup left by a later format of another kind must not be written
/// through.
pub(crate) fn probe<D: Device>(device: &mut D, mut place: Place) -> Result<(Place, Layout), Error> {
    let block = device.block_bytes();
    let end = place.start.checked_add(place.blocks).ok_or(Error::Table)?;
    if place.blocks == 0 || end > device.blocks() {
        return Err(Error::Table);
    }
    let room = u128::from(place.blocks) * block as u128;
    let mut sector = vec![0; block];
    device.read(place.start, &mut sector).map_err(|_| Error::Device)?;
    // Partitions do not start at block 0: this is the disk's first sector.
    if place.start == 0 {
        if boot::is_boot_sector(&sector) && boot::holds_table(&sector) {
            return Err(Error::Ambiguous);
        }
        // Nor is it known whether a GPT's header in the next block is left
        // from before this volume, or this volume from before the GPT.
        if place.blocks > 1 {
            let mut next = vec![0; block];
            device.read(1, &mut next).map_err(|_| Error::Device)?;
            if next.starts_with(b"EFI PART") {
                return Err(Error::Ambiguous);
            }
        }
    }
    if boot::signed(&sector) {
        return boot::parse(&sector, block, room).map(|layout| (place, layout));
    }
    // Where sector 6 is depends on the sector size, which the lost sector had.
    for bytes in [512usize, 1024, 2048, 4096] {
        if bytes < block {
            continue;
        }
        let at = BACKUP * (bytes / block) as u64;
        if at >= place.blocks {
            continue;
        }
        device.read(place.start + at, &mut sector).map_err(|_| Error::Device)?;
        if let Ok(layout) = boot::parse(&sector, block, room)
            && layout.sector == bytes
            && u64::from(layout.backup) == BACKUP
        {
            place.read_only = true;
            return Ok((place, layout));
        }
    }
    Err(Error::NoVolume)
}

/// The primary partitions of an MBR. All of them must be inside the disk and
/// apart from each other, or a write to one could change another.
fn mbr(first: &[u8], all: u64) -> Result<Vec<Place>, Error> {
    let mut used = Vec::new();
    for i in 0..4 {
        let entry = &first[446 + i * 16..446 + (i + 1) * 16];
        // A status byte that is neither means this is not a table.
        if entry[0] != 0 && entry[0] != 0x80 {
            return Err(Error::NoVolume);
        }
        let kind = entry[4];
        let start = u64::from(boot::u32_at(entry, 8));
        let blocks = u64::from(boot::u32_at(entry, 12));
        if kind == 0 || blocks == 0 {
            continue;
        }
        if start == 0 || start + blocks > all {
            return Err(Error::Table);
        }
        used.push((kind, Place { start, blocks, read_only: false, kind: Kind::Mbr(kind) }));
    }
    for (i, (_, a)) in used.iter().enumerate() {
        for (_, b) in &used[i + 1..] {
            if a.start < b.start + b.blocks && b.start < a.start + a.blocks {
                return Err(Error::Table);
            }
        }
    }
    // Extended partitions hold a table, not a volume.
    Ok(used.into_iter().filter(|(kind, _)| !matches!(kind, 0x05 | 0x0F | 0x85)).map(|(_, place)| place).collect())
}

/// The partitions of a GPT, as `nacre-gpt` accepts one.
fn gpt<D: Device>(device: &mut D, entries: usize) -> Result<Vec<Place>, Error> {
    let mut places = Vec::new();
    for part in table(device, entries)? {
        let blocks = part.blocks().ok_or(Error::Table)?;
        let read_only = part.attributes & GPT_READ_ONLY != 0;
        places.push(Place { start: part.start, blocks, read_only, kind: Kind::Gpt(part.type_guid) });
    }
    Ok(places)
}

/// The GPT of `device`: its used partitions, with their own GUIDs and names.
pub(crate) fn table<D: Device>(device: &mut D, entries: usize) -> Result<Vec<Partition>, Error> {
    let block = device.block_bytes();
    if block != 512 && block != 4096 {
        return Err(Error::Table);
    }
    let all = device.blocks();
    let mut failed = false;
    let parts = nacre_gpt::partitions_capped(all, block, entries, &mut |lba, into| {
        for (n, chunk) in into.chunks_mut(MAX_TRANSFER).enumerate() {
            let at = lba + (n * (MAX_TRANSFER / block)) as u64;
            device.read(at, chunk).map_err(|_| {
                failed = true;
                nacre_gpt::Error::Read
            })?;
        }
        Ok(())
    });
    parts.map_err(|_| if failed { Error::Device } else { Error::Table })
}

/// The type GUID of a Pearl partition (Nacre's own file system), in on-disk
/// order: `48b6bc8e-8ee2-4916-8b74-dcfd944aabca`.
pub const PEARL: [u8; 16] =
    [0x8e, 0xbc, 0xb6, 0x48, 0xe2, 0x8e, 0x16, 0x49, 0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca];

/// What a disk is, as far as which reader serves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// No Pearl partition: a FAT stick, or what the FAT reader makes of it.
    Other,
    /// One Pearl partition, and beside it no FAT volume but EFI system
    /// partitions, which are not opened. The partition is not read.
    Pearl(Place),
    /// A Pearl partition beside a FAT data volume, or two Pearl partitions:
    /// not served.
    Mixed,
}

/// Sorts `device` by its GPT: one Pearl partition (a boot stick's EFI system
/// partition beside it is left unopened), a mix that is not served, or none.
/// Only the table is read, and the boot sectors of partitions that are neither
/// Pearl nor an EFI system partition, to see whether one is a FAT volume.
pub fn classify<D: Device>(device: &mut D, entries: usize) -> Result<Class, Error> {
    let block = device.block_bytes();
    if !matches!(block, 512 | 1024 | 2048 | 4096) {
        return Err(Error::Sector);
    }
    if device.blocks() == 0 {
        return Err(Error::NoVolume);
    }
    let mut first = vec![0; block];
    device.read(0, &mut first).map_err(|_| Error::Device)?;
    if !boot::signed(&first) || !(0..4).any(|i| first[446 + i * 16 + 4] == 0xEE) {
        return Ok(Class::Other);
    }
    let parts = table(device, entries)?;
    let mut pearls = parts.iter().filter(|part| part.type_guid == PEARL);
    let Some(pearl) = pearls.next() else {
        return Ok(Class::Other);
    };
    if pearls.next().is_some() {
        return Ok(Class::Mixed);
    }
    for part in parts.iter().filter(|part| part.type_guid != PEARL && part.type_guid != nacre_gpt::ESP) {
        let blocks = part.blocks().ok_or(Error::Table)?;
        let place = Place { start: part.start, blocks, read_only: false, kind: Kind::Gpt(part.type_guid) };
        match probe(device, place) {
            Ok(_) => return Ok(Class::Mixed),
            Err(Error::Device) => return Err(Error::Device),
            Err(_) => {}
        }
    }
    let blocks = pearl.blocks().ok_or(Error::Table)?;
    let read_only = pearl.attributes & GPT_READ_ONLY != 0;
    Ok(Class::Pearl(Place { start: pearl.start, blocks, read_only, kind: Kind::Gpt(PEARL) }))
}
