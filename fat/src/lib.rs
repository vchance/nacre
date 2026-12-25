//! FAT32 for the EFI system partition (`docs/fat.md`).
//!
//! The note is accepted. This crate reads and writes the bytes it is
//! given. It does not call a device. The layout is the one the boot stick
//! uses (`scripts/test-matrix.py`): 512-byte sectors, short names, two FAT
//! copies. An update writes a second file and does not change the bytes of
//! a file it was not asked to replace.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

use alloc::vec::Vec;

const EOC: u32 = 0x0FFF_FFF8;
const FAT_MASK: u32 = 0x0FFF_FFFF;
const ENTRY: usize = 32;

/// Why a volume or a file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a FAT32 volume this library reads.
    Volume,
    /// A name is not an 8.3 name.
    Name,
    /// The path is not on the volume.
    NotFound,
    /// A directory has no free slot, or the file does not fit.
    Full,
    /// A cluster chain loops, ends early, or leaves the volume.
    Chain,
}

/// The bytes of `path` on `volume`.
///
/// `path` is `["EFI", "BOOT", "BOOTX64.EFI"]`. The last component is the file.
pub fn read(volume: &[u8], path: &[&str]) -> Result<Vec<u8>, Error> {
    let boot = boot(volume)?;
    let (cluster, size, _dir) = find(volume, &boot, path, false)?;
    read_file(volume, &boot, cluster, size)
}

/// Writes `data` at `path`, leaving every other file's bytes as they were.
///
/// The parent directory must already exist, and `path` must not name a
/// directory. The directory entry is updated only after the new clusters and
/// both FAT copies are written. An existing chain for this name is freed
/// after that update.
pub fn install(volume: &mut [u8], path: &[&str], data: &[u8]) -> Result<(), Error> {
    let boot = boot(volume)?;
    let (parent, name) = parent_and_name(path)?;
    let directory = find(volume, &boot, parent, true)?;
    let slot = find_slot(volume, &boot, directory.0, &name)?;
    let chain = allocate(&boot, volume, data.len())?;
    write_data(volume, &boot, &chain, data)?;
    link(&boot, volume, &chain)?;
    let start = chain.first().copied().unwrap_or(0);
    write_entry(volume, &slot, &name, start, data.len() as u32)?;
    if slot.previous != 0 && slot.previous != start {
        free(&boot, volume, slot.previous)?;
    }
    Ok(())
}

struct Boot {
    bps: usize,
    cluster: usize,
    reserved: usize,
    fats: usize,
    fat_bytes: usize,
    root: u32,
    clusters: u32,
}

fn boot(volume: &[u8]) -> Result<Boot, Error> {
    if volume.len() < 512 || volume[510] != 0x55 || volume[511] != 0xaa {
        return Err(Error::Volume);
    }
    if &volume[82..90] != b"FAT32   " {
        return Err(Error::Volume);
    }
    let bps = u16::from_le_bytes(volume[11..13].try_into().unwrap()) as usize;
    let spc = volume[13] as usize;
    let reserved = u16::from_le_bytes(volume[14..16].try_into().unwrap()) as usize;
    let fats = volume[16] as usize;
    let fat_sectors = u32::from_le_bytes(volume[36..40].try_into().unwrap()) as usize;
    let root = u32::from_le_bytes(volume[44..48].try_into().unwrap());
    let sectors = u32::from_le_bytes(volume[32..36].try_into().unwrap()) as usize;
    if bps != 512 || spc == 0 || reserved == 0 || fats == 0 || fat_sectors == 0 || root < 2 {
        return Err(Error::Volume);
    }
    if sectors.checked_mul(bps).is_none_or(|bytes| bytes > volume.len()) {
        return Err(Error::Volume);
    }
    let data = reserved.checked_add(fats.checked_mul(fat_sectors).ok_or(Error::Volume)?).ok_or(Error::Volume)?;
    if data >= sectors {
        return Err(Error::Volume);
    }
    let clusters = ((sectors - data) / spc) as u32;
    Ok(Boot {
        bps,
        cluster: bps * spc,
        reserved,
        fats,
        fat_bytes: fat_sectors * bps,
        root,
        clusters,
    })
}

fn fat_at(boot: &Boot, copy: usize) -> usize {
    (boot.reserved + copy * (boot.fat_bytes / boot.bps)) * boot.bps
}

fn entry(volume: &[u8], boot: &Boot, cluster: u32) -> Result<u32, Error> {
    if cluster >= boot.clusters + 2 {
        return Err(Error::Chain);
    }
    let at = fat_at(boot, 0) + cluster as usize * 4;
    let bytes = volume.get(at..at + 4).ok_or(Error::Chain)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()) & FAT_MASK)
}

fn set_entry(volume: &mut [u8], boot: &Boot, cluster: u32, value: u32) -> Result<(), Error> {
    if cluster < 2 || cluster >= boot.clusters + 2 {
        return Err(Error::Chain);
    }
    for copy in 0..boot.fats {
        let at = fat_at(boot, copy) + cluster as usize * 4;
        let slot = volume.get_mut(at..at + 4).ok_or(Error::Chain)?;
        let old = u32::from_le_bytes(slot.try_into().unwrap());
        let next = (old & !FAT_MASK) | (value & FAT_MASK);
        slot.copy_from_slice(&next.to_le_bytes());
    }
    Ok(())
}

fn data_at(boot: &Boot, cluster: u32) -> Result<usize, Error> {
    if cluster < 2 || cluster >= boot.clusters + 2 {
        return Err(Error::Chain);
    }
    let index = (cluster - 2) as usize;
    let start = (boot.reserved + boot.fats * (boot.fat_bytes / boot.bps) + index * (boot.cluster / boot.bps)) * boot.bps;
    Ok(start)
}

fn chain(volume: &[u8], boot: &Boot, mut cluster: u32) -> Result<Vec<u32>, Error> {
    let mut out = Vec::new();
    while cluster < EOC {
        if cluster < 2 || out.len() as u32 > boot.clusters {
            return Err(Error::Chain);
        }
        if out.contains(&cluster) {
            return Err(Error::Chain);
        }
        out.push(cluster);
        cluster = entry(volume, boot, cluster)?;
    }
    Ok(out)
}

fn read_file(volume: &[u8], boot: &Boot, cluster: u32, size: u32) -> Result<Vec<u8>, Error> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let clusters = chain(volume, boot, cluster)?;
    let mut out = Vec::with_capacity(size as usize);
    for cluster in clusters {
        if out.len() as u32 >= size {
            break;
        }
        let at = data_at(boot, cluster)?;
        let chunk = volume.get(at..at + boot.cluster).ok_or(Error::Chain)?;
        let need = (size as usize - out.len()).min(chunk.len());
        out.extend_from_slice(&chunk[..need]);
    }
    if out.len() != size as usize {
        return Err(Error::Chain);
    }
    Ok(out)
}

/// Cluster of the file or directory, its size, and whether it is a directory.
fn find(volume: &[u8], boot: &Boot, path: &[&str], want_dir: bool) -> Result<(u32, u32, bool), Error> {
    if path.is_empty() {
        return Ok((boot.root, 0, true));
    }
    let mut cluster = boot.root;
    for (i, component) in path.iter().enumerate() {
        let name = short_name(component)?;
        let last = i + 1 == path.len();
        let (next, size, dir) = lookup(volume, boot, cluster, &name)?;
        if last {
            if dir != want_dir {
                return Err(Error::NotFound);
            }
            return Ok((next, size, dir));
        }
        if !dir {
            return Err(Error::NotFound);
        }
        cluster = next;
    }
    Err(Error::NotFound)
}

fn lookup(volume: &[u8], boot: &Boot, directory: u32, name: &[u8; 11]) -> Result<(u32, u32, bool), Error> {
    for cluster in chain(volume, boot, directory)? {
        let at = data_at(boot, cluster)?;
        let bytes = volume.get(at..at + boot.cluster).ok_or(Error::Chain)?;
        for entry in bytes.chunks_exact(ENTRY) {
            if entry[0] == 0x00 {
                return Err(Error::NotFound);
            }
            if named(entry, name) {
                let size = u32::from_le_bytes(entry[28..32].try_into().unwrap());
                return Ok((first_cluster(entry), size, entry[11] & 0x10 != 0));
            }
        }
    }
    Err(Error::NotFound)
}

/// Whether `entry` is the file or directory `name`. Deleted entries, long
/// name entries and the volume label (attribute bit 0x08) are neither.
fn named(entry: &[u8], name: &[u8; 11]) -> bool {
    entry[0] != 0xE5 && entry[11] & 0x08 == 0 && &entry[..11] == name
}

fn first_cluster(entry: &[u8]) -> u32 {
    let high = u16::from_le_bytes(entry[20..22].try_into().unwrap()) as u32;
    let low = u16::from_le_bytes(entry[26..28].try_into().unwrap()) as u32;
    high << 16 | low
}

fn parent_and_name<'a>(path: &'a [&str]) -> Result<(&'a [&'a str], [u8; 11]), Error> {
    let Some((name, parent)) = path.split_last() else {
        return Err(Error::Name);
    };
    Ok((parent, short_name(name)?))
}

fn short_name(component: &str) -> Result<[u8; 11], Error> {
    let (base, ext) = component.split_once('.').unwrap_or((component, ""));
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return Err(Error::Name);
    }
    let ok = |byte: u8| byte.is_ascii_alphanumeric();
    if !base.bytes().all(ok) || !ext.bytes().all(ok) {
        return Err(Error::Name);
    }
    let mut out = [b' '; 11];
    for (i, byte) in base.bytes().enumerate() {
        out[i] = byte.to_ascii_uppercase();
    }
    for (i, byte) in ext.bytes().enumerate() {
        out[8 + i] = byte.to_ascii_uppercase();
    }
    Ok(out)
}

fn allocate(boot: &Boot, volume: &[u8], bytes: usize) -> Result<Vec<u32>, Error> {
    let count = if bytes == 0 { 0 } else { bytes.div_ceil(boot.cluster) };
    let mut out = Vec::with_capacity(count);
    let mut cluster = 2u32;
    while out.len() < count {
        if cluster >= boot.clusters + 2 {
            return Err(Error::Full);
        }
        if entry(volume, boot, cluster)? == 0 {
            out.push(cluster);
        }
        cluster += 1;
    }
    Ok(out)
}

fn write_data(volume: &mut [u8], boot: &Boot, chain: &[u32], data: &[u8]) -> Result<(), Error> {
    for (i, &cluster) in chain.iter().enumerate() {
        let at = data_at(boot, cluster)?;
        let slot = volume.get_mut(at..at + boot.cluster).ok_or(Error::Chain)?;
        slot.fill(0);
        let start = i * boot.cluster;
        let end = (start + boot.cluster).min(data.len());
        if start < data.len() {
            slot[..end - start].copy_from_slice(&data[start..end]);
        }
    }
    Ok(())
}

fn link(boot: &Boot, volume: &mut [u8], chain: &[u32]) -> Result<(), Error> {
    for (i, &cluster) in chain.iter().enumerate() {
        let next = chain.get(i + 1).copied().unwrap_or(EOC);
        set_entry(volume, boot, cluster, next)?;
    }
    Ok(())
}

fn free(boot: &Boot, volume: &mut [u8], start: u32) -> Result<(), Error> {
    for cluster in chain(volume, boot, start)? {
        set_entry(volume, boot, cluster, 0)?;
    }
    Ok(())
}

/// Where a directory entry is to be written.
#[derive(Clone, Copy)]
struct Slot {
    /// Byte offset of the entry.
    at: usize,
    /// First cluster of the file it replaces, or 0.
    previous: u32,
    /// Byte offset of the entry to clear so the directory still ends.
    end: Option<usize>,
}

/// The entry of `name`, looked for up to the end of the directory, or the
/// first free slot if there is none. Changes nothing.
fn find_slot(volume: &[u8], boot: &Boot, directory: u32, name: &[u8; 11]) -> Result<Slot, Error> {
    let mut offsets = Vec::new();
    for cluster in chain(volume, boot, directory)? {
        let at = data_at(boot, cluster)?;
        volume.get(at..at + boot.cluster).ok_or(Error::Chain)?;
        offsets.extend((at..at + boot.cluster).step_by(ENTRY));
    }
    let mut free = None;
    for (i, &at) in offsets.iter().enumerate() {
        let entry = &volume[at..at + ENTRY];
        if entry[0] == 0x00 {
            // What follows the end marker may be stale, in this cluster or the next.
            let end = offsets.get(i + 1).copied();
            return Ok(free.unwrap_or(Slot { at, previous: 0, end }));
        }
        if entry[0] == 0xE5 {
            free.get_or_insert(Slot { at, previous: 0, end: None });
        } else if named(entry, name) {
            if entry[11] & 0x10 != 0 {
                return Err(Error::NotFound);
            }
            return Ok(Slot { at, previous: first_cluster(entry), end: None });
        }
    }
    free.ok_or(Error::Full)
}

fn write_entry(volume: &mut [u8], slot: &Slot, name: &[u8; 11], cluster: u32, size: u32) -> Result<(), Error> {
    // The new end goes first: the directory is terminated at every step.
    if let Some(end) = slot.end {
        volume.get_mut(end..end + ENTRY).ok_or(Error::Chain)?.fill(0);
    }
    let mut record = [0u8; ENTRY];
    record[..11].copy_from_slice(name);
    record[11] = 0x20;
    record[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    record[26..28].copy_from_slice(&((cluster & 0xFFFF) as u16).to_le_bytes());
    record[28..32].copy_from_slice(&size.to_le_bytes());
    volume.get_mut(slot.at..slot.at + ENTRY).ok_or(Error::Chain)?.copy_from_slice(&record);
    Ok(())
}
