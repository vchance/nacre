//! Making a FAT32 volume with a few files in it (`docs/design-pearl-sticks.md`
//! 4). For the builder of a boot stick, on another computer: one sector a
//! cluster, two FATs, the files laid out one after another, 8.3 names.
//!
//! Nothing here reads a device. [`format32`] hands each write to the caller,
//! who puts the volume where it belongs on a disk.

use alloc::string::String;
use alloc::vec::Vec;

use crate::device::{Fault, MAX_TRANSFER};
use crate::Error;

/// Sectors before the first FAT, as other systems make them.
const RESERVED: u64 = 32;
/// The fewest clusters a FAT32 volume has: fewer, and other systems read it as FAT16.
const MOST_SMALL: u64 = 65_525;
/// The most clusters this writer makes (a FAT of 4 MiB at 1,048,576 entries).
const LEAST_LARGE: u64 = 1 << 20;
const EOC: u32 = 0x0FFF_FFFF;
/// 2027-01-01, as a FAT date: `(year - 1980) << 9 | month << 5 | day`.
const DATE: u16 = (47 << 9) | (1 << 5) | 1;

/// What the volume is like.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    /// Bytes in a sector: 512 or 4096 (the device's logical block, at least).
    pub sector: usize,
    /// Sectors in the volume.
    pub sectors: u64,
    /// The volume's place on the disk, in sectors, as the boot sector says
    /// (its low 32 bits).
    pub hidden: u32,
    /// The volume's serial number.
    pub serial: u32,
    /// The volume's label, padded with blanks.
    pub label: [u8; 11],
}

/// What was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
    /// Clusters of data, one sector each.
    pub clusters: u32,
    /// Clusters the files and folders use.
    pub used: u32,
}

/// The fewest sectors a volume of `sector`-byte sectors can have.
pub fn least_sectors(sector: usize) -> u64 {
    // Enough clusters, then the reserved area and the two FATs that hold them.
    let fat = ((MOST_SMALL + 2) * 4).div_ceil(sector as u64);
    MOST_SMALL + RESERVED + 2 * fat + 16
}

/// The 11 bytes of a short name, or `None` if `name` is not one this writer
/// makes: upper-case letters, digits, `-` and `_`, 1 to 8 and then 0 to 3
/// after a dot.
fn short(name: &str, folder: bool) -> Option<[u8; 11]> {
    let (base, ext) = match name.rsplit_once('.') {
        Some(_) if folder => return None,
        Some(parts) => parts,
        None => (name, ""),
    };
    let fine = |text: &str| text.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || !fine(base) || !fine(ext) {
        return None;
    }
    if !crate::new_name_ok(name) {
        return None;
    }
    let mut out = [b' '; 11];
    out[..base.len()].copy_from_slice(base.as_bytes());
    out[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    Some(out)
}

fn entry(name: [u8; 11], attributes: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..11].copy_from_slice(&name);
    out[11] = attributes;
    out[16..18].copy_from_slice(&DATE.to_le_bytes());
    out[18..20].copy_from_slice(&DATE.to_le_bytes());
    out[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    out[24..26].copy_from_slice(&DATE.to_le_bytes());
    out[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    out[28..32].copy_from_slice(&size.to_le_bytes());
    out
}

struct Folder {
    path: String,
    cluster: u32,
    parent: u32,
    entries: Vec<[u8; 32]>,
}

struct Placed<'a> {
    cluster: u32,
    bytes: &'a [u8],
}

fn boot_sector(p: &Params, fat_sectors: u64) -> Vec<u8> {
    let mut b = alloc::vec![0u8; p.sector];
    b[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    b[3..11].copy_from_slice(b"NACRE   ");
    b[11..13].copy_from_slice(&(p.sector as u16).to_le_bytes());
    b[13] = 1;
    b[14..16].copy_from_slice(&(RESERVED as u16).to_le_bytes());
    b[16] = 2;
    b[21] = 0xf8;
    b[24..26].copy_from_slice(&32u16.to_le_bytes());
    b[26..28].copy_from_slice(&64u16.to_le_bytes());
    b[28..32].copy_from_slice(&p.hidden.to_le_bytes());
    b[32..36].copy_from_slice(&(p.sectors as u32).to_le_bytes());
    b[36..40].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
    b[44..48].copy_from_slice(&2u32.to_le_bytes());
    b[48..50].copy_from_slice(&1u16.to_le_bytes());
    b[50..52].copy_from_slice(&6u16.to_le_bytes());
    b[64] = 0x80;
    b[66] = 0x29;
    b[67..71].copy_from_slice(&p.serial.to_le_bytes());
    b[71..82].copy_from_slice(&p.label);
    b[82..90].copy_from_slice(b"FAT32   ");
    b[510] = 0x55;
    b[511] = 0xaa;
    b
}

fn fs_info(p: &Params, free: u32, next: u32) -> Vec<u8> {
    let mut b = alloc::vec![0u8; p.sector];
    b[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    b[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    b[488..492].copy_from_slice(&free.to_le_bytes());
    b[492..496].copy_from_slice(&next.to_le_bytes());
    b[508..512].copy_from_slice(&0xaa55_0000u32.to_le_bytes());
    b
}

/// Writes whole sectors, `at` from the volume's start, in pieces that a
/// device takes at once.
fn put(
    write: &mut dyn FnMut(u64, &[u8]) -> Result<(), Fault>,
    sector: usize,
    mut at: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    debug_assert!(bytes.len().is_multiple_of(sector));
    let piece = (MAX_TRANSFER / sector).max(1) * sector;
    for part in bytes.chunks(piece) {
        write(at, part).map_err(|_| Error::Device)?;
        at += (part.len() / sector) as u64;
    }
    Ok(())
}

/// Makes the volume and writes it. `files` are `("EFI/BOOT/BOOTX64.EFI", bytes)`:
/// folders are made as the paths need them, in the order the paths name them,
/// and no two files have one path. A folder has one cluster, so one holds at
/// most `sector / 32 - 2` names, and the root `sector / 32 - 1` (its first
/// entry is the volume label).
///
/// Every sector that is not data is written, the FATs whole, so that it does
/// not matter what the device held before. Data sectors after the end of a
/// file are not.
pub fn format32(
    p: &Params,
    files: &[(&str, &[u8])],
    write: &mut dyn FnMut(u64, &[u8]) -> Result<(), Fault>,
) -> Result<Made, Error> {
    let sector = p.sector;
    if sector != 512 && sector != 4096 {
        return Err(Error::Sector);
    }
    if p.sectors < least_sectors(sector) || p.sectors > u64::from(u32::MAX) {
        return Err(Error::Volume);
    }
    let mut fat_sectors: u64 = 1;
    let clusters = loop {
        let data = p.sectors.checked_sub(RESERVED + 2 * fat_sectors).ok_or(Error::Volume)?;
        if fat_sectors * (sector as u64 / 4) >= data + 2 {
            break data;
        }
        fat_sectors += 1;
    };
    if !(MOST_SMALL..=LEAST_LARGE).contains(&clusters) {
        return Err(Error::Volume);
    }
    let data_start = RESERVED + 2 * fat_sectors;

    // The tree: folders get a cluster in the order they are first named, then
    // the files after them as they come.
    let mut folders = alloc::vec![Folder { path: String::new(), cluster: 2, parent: 0, entries: alloc::vec![entry(p.label, 0x08, 0, 0)] }];
    let mut placed: Vec<Placed<'_>> = Vec::new();
    let mut next: u32 = 3;
    let mut fat: Vec<u32> = alloc::vec![0; (fat_sectors as usize) * (sector / 4)];
    fat[0] = 0x0FFF_FFF8;
    fat[1] = EOC;
    fat[2] = EOC;
    for (path, bytes) in files {
        let names: Vec<&str> = path.split('/').collect();
        let (name, parents) = names.split_last().ok_or(Error::Name)?;
        let mut at = 0usize;
        let mut prefix = String::new();
        for folder in parents {
            let short = short(folder, true).ok_or(Error::Name)?;
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(folder);
            at = match folders.iter().position(|f| f.path == prefix) {
                Some(found) => found,
                None => {
                    if u64::from(next) >= clusters + 2 {
                        return Err(Error::Full);
                    }
                    let cluster = next;
                    next += 1;
                    fat[cluster as usize] = EOC;
                    let parent = folders[at].cluster;
                    folders[at].entries.push(entry(short, 0x10, cluster, 0));
                    folders.push(Folder { path: prefix.clone(), cluster, parent, entries: Vec::new() });
                    folders.len() - 1
                }
            };
        }
        let short = short(name, false).ok_or(Error::Name)?;
        if folders[at].entries.iter().any(|e| e[..11] == short) {
            return Err(Error::Exists);
        }
        let size = u32::try_from(bytes.len()).map_err(|_| Error::TooLarge)?;
        let count = bytes.len().div_ceil(sector) as u32;
        if u64::from(next) + u64::from(count) > clusters + 2 {
            return Err(Error::Full);
        }
        let start = if count == 0 { 0 } else { next };
        folders[at].entries.push(entry(short, 0x20, start, size));
        if count > 0 {
            for k in 0..count {
                fat[(next + k) as usize] = if k + 1 == count { EOC } else { next + k + 1 };
            }
            placed.push(Placed { cluster: next, bytes });
            next = next.checked_add(count).ok_or(Error::Full)?;
        }
        if u64::from(next - 2) > clusters {
            return Err(Error::Full);
        }
    }
    let room = sector / 32;
    for folder in &folders {
        let dots = if folder.cluster == 2 { 0 } else { 2 };
        if folder.entries.len() + dots > room {
            return Err(Error::Full);
        }
    }
    let used = next - 2;

    // The reserved area, with the backups.
    let boot = boot_sector(p, fat_sectors);
    let info = fs_info(p, clusters as u32 - used, next);
    put(write, sector, 0, &boot)?;
    put(write, sector, 1, &info)?;
    put(write, sector, 2, &alloc::vec![0u8; 4 * sector])?;
    put(write, sector, 6, &boot)?;
    put(write, sector, 7, &info)?;
    put(write, sector, 8, &alloc::vec![0u8; (RESERVED as usize - 8) * sector])?;
    // The FATs, whole.
    let mut bytes = alloc::vec![0u8; fat.len() * 4];
    for (n, value) in fat.iter().enumerate() {
        bytes[n * 4..n * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    put(write, sector, RESERVED, &bytes)?;
    put(write, sector, RESERVED + fat_sectors, &bytes)?;
    // The folders, a cluster each.
    for folder in &folders {
        let mut cluster = alloc::vec![0u8; sector];
        let mut at = 0;
        if folder.cluster != 2 {
            let parent = if folder.parent == 2 { 0 } else { folder.parent };
            cluster[..32].copy_from_slice(&entry(dots(1), 0x10, folder.cluster, 0));
            cluster[32..64].copy_from_slice(&entry(dots(2), 0x10, parent, 0));
            at = 64;
        }
        for one in &folder.entries {
            cluster[at..at + 32].copy_from_slice(one);
            at += 32;
        }
        put(write, sector, data_start + u64::from(folder.cluster - 2), &cluster)?;
    }
    // The files.
    for file in &placed {
        let mut padded = file.bytes.to_vec();
        padded.resize(file.bytes.len().div_ceil(sector) * sector, 0);
        put(write, sector, data_start + u64::from(file.cluster - 2), &padded)?;
    }
    Ok(Made { clusters: clusters as u32, used })
}

/// The name of the `.` or `..` entry.
fn dots(count: usize) -> [u8; 11] {
    let mut name = [b' '; 11];
    name[..count].fill(b'.');
    name
}
