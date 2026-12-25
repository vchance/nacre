//! Directories: 8.3 names and the 32-byte entries.

use alloc::vec;
use alloc::vec::Vec;

use crate::boot::{u16_at, u32_at};
use crate::device::Device;
use crate::volume::Volume;
use crate::Error;

/// Bytes of an entry.
pub(crate) const ENTRY: usize = 32;
/// The most entries the specification allows a directory.
const MAX_ENTRIES: usize = 65536;
/// Attribute bits.
const READ_ONLY: u8 = 0x01;
const HIDDEN: u8 = 0x02;
const SYSTEM: u8 = 0x04;
/// A file with one of these is not replaced.
pub(crate) const PROTECTED: u8 = READ_ONLY | HIDDEN | SYSTEM;
const LABEL: u8 = 0x08;
const DIRECTORY: u8 = 0x10;
pub(crate) const ARCHIVE: u8 = 0x20;

pub(crate) fn short_name(component: &str) -> Result<[u8; 11], Error> {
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

/// Whether Windows keeps `name` for a device, whatever its extension. A file
/// of that name could not be opened or deleted there.
pub(crate) fn reserved(name: &[u8; 11]) -> bool {
    let base = name[..8].trim_ascii_end();
    matches!(base, b"CON" | b"PRN" | b"AUX" | b"NUL")
        || matches!(base, [b'C', b'O', b'M', n] | [b'L', b'P', b'T', n] if n.is_ascii_digit())
}

/// Whether `name` is one [`crate::Volume::create`] would give a new file.
pub fn new_name_ok(name: &str) -> bool {
    short_name(name).is_ok_and(|short| !reserved(&short))
}

/// A file's or a directory's entry, as it was read.
#[derive(Clone, Copy)]
pub(crate) struct Record(pub [u8; ENTRY]);

impl Record {
    pub fn attributes(&self) -> u8 {
        self.0[11]
    }

    pub fn is_directory(&self) -> bool {
        self.attributes() & DIRECTORY != 0
    }

    pub fn first_cluster(&self) -> u32 {
        u32::from(u16_at(&self.0, 20)) << 16 | u32::from(u16_at(&self.0, 26))
    }

    pub fn size(&self) -> u32 {
        u32_at(&self.0, 28)
    }

    /// Points the entry at other data.
    pub fn set_data(&mut self, cluster: u32, size: u32) {
        self.0[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        self.0[26..28].copy_from_slice(&((cluster & 0xFFFF) as u16).to_le_bytes());
        self.0[28..32].copy_from_slice(&size.to_le_bytes());
    }

    /// A new file's entry. There is no clock here: its dates are the first day
    /// FAT can name.
    pub fn new(name: &[u8; 11]) -> Record {
        let mut bytes = [0; ENTRY];
        bytes[..11].copy_from_slice(name);
        bytes[11] = ARCHIVE;
        for at in [16, 18, 24] {
            bytes[at] = 0x21;
        }
        Record(bytes)
    }
}

/// The checksum of a short name that the parts of its long name carry.
fn checksum(short: &[u8]) -> u8 {
    short.iter().fold(0, |sum: u8, &byte| sum.rotate_right(1).wrapping_add(byte))
}

/// Whether `part`, the long name entry right before `short`, is all of that
/// entry's long name and says `name`, in either case. A name this crate takes
/// is at most 12 characters, and one entry holds 13.
fn long_named(part: &[u8; ENTRY], short: &[u8], name: &str) -> bool {
    const AT: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    // The first part and the last.
    if part[0] != 0x41 || part[13] != checksum(&short[..11]) {
        return false;
    }
    let mut units = AT.iter().map(|&at| u16_at(part, at));
    let same = name
        .trim_end_matches('.')
        .bytes()
        .all(|byte| units.next().is_some_and(|unit| u8::try_from(unit).is_ok_and(|c| c.eq_ignore_ascii_case(&byte))));
    same && units.next().is_none_or(|unit| unit == 0)
}

/// What one look through a directory found, for one name.
pub(crate) struct Scan {
    /// The entry of the name, and where it is.
    pub found: Option<(usize, Record)>,
    /// The first place a new entry could take.
    pub free: Option<usize>,
    /// The place that marks the end, if the directory has one.
    pub end: Option<usize>,
    /// The first cluster of every other file and directory in it, sorted.
    pub others: Vec<u32>,
    /// Whether one of them has the name as its long name.
    pub long_name: bool,
}

impl<D: Device> Volume<D> {
    /// The most clusters a directory of this volume may be.
    pub(crate) fn directory_limit(&self) -> usize {
        (MAX_ENTRIES * ENTRY).div_ceil(self.layout.cluster_bytes())
    }

    /// Whether a directory of `clusters` clusters may have one more.
    pub(crate) fn may_grow(&self, clusters: usize) -> bool {
        clusters < self.directory_limit()
    }

    /// The sector and the byte in it of entry `index` of the directory in
    /// `clusters`.
    pub(crate) fn entry_at(&self, clusters: &[u32], index: usize) -> Result<(u64, usize), Error> {
        let size = self.layout.sector;
        let per_sector = size / ENTRY;
        let per_cluster = per_sector * self.layout.per_cluster as usize;
        let cluster = *clusters.get(index / per_cluster).ok_or(Error::Chain)?;
        let sector = self.layout.sector_of(cluster)? + ((index % per_cluster) / per_sector) as u64;
        Ok((sector, (index % per_sector) * ENTRY))
    }

    /// Looks through the directory in `clusters` for `name`, up to its end.
    /// Deleted entries, long name entries and the volume label are not it.
    /// `long` is the name as it was asked for, to be compared with the long
    /// names of the others.
    pub(crate) fn scan(&mut self, clusters: &[u32], name: &[u8; 11], long: &str) -> Result<Scan, Error> {
        let mut scan = Scan { found: None, free: None, end: None, others: Vec::new(), long_name: false };
        let mut part: Option<[u8; ENTRY]> = None;
        let mut sector = vec![0; self.layout.sector];
        let mut index = 0;
        'all: for &cluster in clusters {
            let first = self.layout.sector_of(cluster)?;
            for n in 0..u64::from(self.layout.per_cluster) {
                self.read_sectors(first + n, &mut sector)?;
                for bytes in sector.chunks_exact(ENTRY) {
                    let mut record = Record([0; ENTRY]);
                    record.0.copy_from_slice(bytes);
                    let before = part.take();
                    if bytes[0] != 0 && bytes[0] != 0xE5 {
                        if record.attributes() & 0x3F == 0x0F {
                            part = Some(record.0);
                        } else if &bytes[..11] != name && before.is_some_and(|part| long_named(&part, bytes, long)) {
                            scan.long_name = true;
                        }
                    }
                    match bytes[0] {
                        0x00 => {
                            scan.end = Some(index);
                            scan.free.get_or_insert(index);
                            break 'all;
                        }
                        0xE5 => {
                            scan.free.get_or_insert(index);
                        }
                        _ if record.attributes() & LABEL != 0 => {}
                        _ if scan.found.is_none() && &bytes[..11] == name => scan.found = Some((index, record)),
                        // `.` and `..` name this directory and its parent.
                        b'.' => {}
                        _ => scan.others.push(record.first_cluster()),
                    }
                    index += 1;
                }
            }
        }
        scan.others.sort_unstable();
        Ok(scan)
    }

    /// The short names of the files and directories in the root, as their
    /// entries hold them, sorted. One look, for a caller that would else ask
    /// for one name after another.
    pub fn root_names(&mut self) -> Result<Vec<[u8; 11]>, Error> {
        let clusters = self.chain(self.layout.root, self.directory_limit())?;
        let mut names = Vec::new();
        let mut sector = vec![0; self.layout.sector];
        'all: for &cluster in &clusters {
            let first = self.layout.sector_of(cluster)?;
            for n in 0..u64::from(self.layout.per_cluster) {
                self.read_sectors(first + n, &mut sector)?;
                for bytes in sector.chunks_exact(ENTRY) {
                    match bytes[0] {
                        0x00 => break 'all,
                        0xE5 => {}
                        // A long name's part has the label bit too.
                        _ if bytes[11] & LABEL != 0 => {}
                        _ => names.extend(<[u8; 11]>::try_from(&bytes[..11])),
                    }
                }
            }
        }
        names.sort_unstable();
        Ok(names)
    }
}
