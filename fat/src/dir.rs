//! Directories: 8.3 names and the 32-byte entries.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::boot::{u16_at, u32_at};
use crate::device::{Device, MAX_TRANSFER};
use crate::long::{self, checksum, Parts};
use crate::volume::Volume;
use crate::Error;

/// Bytes of an entry.
pub(crate) const ENTRY: usize = 32;
/// The most entries the specification allows a directory: a place
/// [`crate::Volume::list`] gives is below it.
pub const MAX_ENTRIES: usize = 65536;
/// The most sectors of a folder one [`crate::Volume::list`] reads.
const LIST_SECTORS: usize = 256;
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

/// The name to look for, when a file or a directory is only to be read: any
/// 8.3 name FAT allows, which is more than a new file is given (`short_name`).
/// Only ASCII: what the other bytes mean depends on a code page nobody knows.
pub(crate) fn find_name(component: &str) -> Result<[u8; 11], Error> {
    let (base, ext) = component.split_once('.').unwrap_or((component, ""));
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return Err(Error::Name);
    }
    let ok = |byte: u8| matches!(byte, 0x20..=0x7E) && !br#""*+,./:;<=>?[\]|"#.contains(&byte);
    // A space at an end is the padding of the entry, not part of a name.
    if !base.bytes().all(ok) || !ext.bytes().all(ok) || base.starts_with(' ') || base.ends_with(' ') || ext.ends_with(' ') {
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

/// Whether `name` is one a short name could be, so that it can ask for an
/// entry by it.
pub fn is_short_name(name: &str) -> bool {
    find_name(name).is_ok()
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

/// One file or folder of a directory, as [`crate::Volume::list`] gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The first `length` bytes are the name.
    bytes: [u8; 12],
    length: u8,
    /// The long name, where it has one that holds together.
    long: Option<String>,
    /// The bytes of a file, as its entry says; nothing has checked the chain.
    pub size: u32,
    /// Whether it is a folder.
    pub folder: bool,
    /// Whether `name` asks for this entry: whether it is a name a file is
    /// found by and gives exactly the entry's 11 bytes. It is not for a name
    /// with a dot or a slash inside its base, lower case or bytes outside
    /// ASCII in the entry, or an empty base. Of two entries with the same 11
    /// bytes the first is the one opened.
    pub findable: bool,
}

impl Entry {
    /// `BASE.EXT`, or `BASE`, as the volume holds it: any bytes at all, so a
    /// caller that prints it escapes them.
    pub fn name(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }

    /// The long name: not empty, at most [`crate::MAX_LONG`] bytes, with no
    /// control character. Anything else of Unicode may be in it.
    pub fn long_name(&self) -> Option<&str> {
        self.long.as_deref()
    }

    fn of(record: &Record, long: Option<String>) -> Entry {
        let mut short = [0; 11];
        short.copy_from_slice(&record.0[..11]);
        // A first byte of 0xE5 would say deleted, so it is kept as 0x05.
        if short[0] == 0x05 {
            short[0] = 0xE5;
        }
        let trimmed = |part: &[u8]| part.iter().rposition(|&byte| byte != b' ').map_or(0, |at| at + 1);
        let (base, ext) = (trimmed(&short[..8]), trimmed(&short[8..]));
        let mut bytes = [0; 12];
        bytes[..base].copy_from_slice(&short[..base]);
        let mut length = base;
        if ext != 0 {
            bytes[length] = b'.';
            bytes[length + 1..length + 1 + ext].copy_from_slice(&short[8..8 + ext]);
            length += 1 + ext;
        }
        let folder = record.is_directory();
        let findable = core::str::from_utf8(&bytes[..length])
            .ok()
            .and_then(|name| find_name(name).ok())
            .is_some_and(|found| found == record.0[..11]);
        Entry { bytes, length: length as u8, long, size: if folder { 0 } else { record.size() }, folder, findable }
    }
}

/// A piece of a directory.
#[derive(Debug, PartialEq, Eq)]
pub struct Listing {
    /// Its files and folders, in the order of their entries.
    pub entries: Vec<Entry>,
    /// Where to go on, if there is more.
    pub next: Option<u32>,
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

    /// At most `most` files and folders (at least one) of the folder at `path`,
    /// from the place `from` on: 0, or the `next` of the piece before. The root
    /// is the empty path.
    ///
    /// One call reads at most 256 sectors of the folder (the walk to it comes
    /// on top), so a piece may hold fewer than `most`, or nothing, and still
    /// have a `next`. Only `next` being `None` says the folder has ended.
    ///
    /// A place is the number of a 32-byte entry, so a folder that changed in
    /// between may give a name twice or leave one out. The end of a folder is
    /// marked by an entry, which is not seen from a place past it: such a
    /// `from`, which only a changed folder or a wrong caller gives, may list
    /// old entries.
    pub fn list(&mut self, path: &[&str], from: u32, most: usize) -> Result<Listing, Error> {
        let clusters = self.walk_to_read(path)?.clusters;
        let per_sector = self.layout.sector / ENTRY;
        let per_cluster_sectors = self.layout.per_cluster as usize;
        let per_cluster = per_sector * per_cluster_sectors;
        let slots = (clusters.len() * per_cluster).min(MAX_ENTRIES);
        let mut listing = Listing { entries: Vec::new(), next: None };
        let mut buffer = vec![0; MAX_TRANSFER];
        // The first entry the buffer holds, and the one after its last.
        let mut held = 0..0;
        let mut sectors_left = LIST_SECTORS;
        // A read of several failed: the bad sector may be past the end mark.
        let mut singly = false;
        let mut parts = Parts::new();
        for index in (from as usize).min(slots)..slots {
            if !held.contains(&index) {
                if sectors_left == 0 {
                    // From where a long name begins, so that it stays whole.
                    listing.next = Some(parts.start().unwrap_or(index) as u32);
                    break;
                }
                let (at, _) = self.entry_at(&clusters, index)?;
                let first = index - index % per_sector;
                let wanted = (slots - first).div_ceil(per_sector).min(MAX_TRANSFER / self.layout.sector).min(sectors_left);
                // As far as the folder's clusters lie together.
                let mut cluster = index / per_cluster;
                let mut run = per_cluster_sectors - (index % per_cluster) / per_sector;
                while run < wanted && clusters.get(cluster + 1) == clusters[cluster].checked_add(1).as_ref() {
                    cluster += 1;
                    run += per_cluster_sectors;
                }
                let mut sectors = if singly { 1 } else { run.min(wanted) };
                if let Err(error) = self.read_sectors(at, &mut buffer[..sectors * self.layout.sector]) {
                    if sectors == 1 {
                        return Err(error);
                    }
                    (singly, sectors) = (true, 1);
                    self.read_sectors(at, &mut buffer[..self.layout.sector])?;
                }
                sectors_left -= sectors;
                held = first..first + sectors * per_sector;
            }
            let byte = (index - held.start) * ENTRY;
            let mut record = Record([0; ENTRY]);
            record.0.copy_from_slice(&buffer[byte..byte + ENTRY]);
            match record.0[0] {
                0x00 => break,
                // Deleted; `.` and `..`.
                0xE5 | b'.' => parts.reset(),
                // The parts of long names, which have the label's bit too.
                _ if record.attributes() & 0x3F == 0x0F => parts.part(&record.0, index),
                _ if record.attributes() & LABEL != 0 => parts.reset(),
                _ if listing.entries.len() >= most.max(1) => {
                    listing.next = Some(parts.start().unwrap_or(index) as u32);
                    break;
                }
                _ => {
                    let long = parts.take(&record.0[..11]);
                    listing.entries.push(Entry::of(&record, long));
                }
            }
        }
        Ok(listing)
    }

    /// The volume's label: the 11 bytes of the root's volume entry, any bytes
    /// at all. This is the label other systems show; the boot sector's copy of
    /// it is left behind by some that change it, and is not looked at. No more
    /// is read of a long root than one [`Volume::list`] reads.
    pub fn label(&mut self) -> Result<Option<[u8; 11]>, Error> {
        let clusters = self.chain(self.layout.root, self.directory_limit())?;
        let mut sector = vec![0; self.layout.sector];
        let mut left = LIST_SECTORS;
        for &cluster in &clusters {
            let first = self.layout.sector_of(cluster)?;
            for n in 0..u64::from(self.layout.per_cluster) {
                if left == 0 {
                    return Ok(None);
                }
                left -= 1;
                self.read_sectors(first + n, &mut sector)?;
                for bytes in sector.chunks_exact(ENTRY) {
                    let mut record = Record([0; ENTRY]);
                    record.0.copy_from_slice(bytes);
                    match bytes[0] {
                        0x00 => return Ok(None),
                        0xE5 => {}
                        // A long name's part has the label bit too.
                        _ if record.attributes() & 0x3F == 0x0F => {}
                        _ if record.attributes() & (LABEL | DIRECTORY) == LABEL && record.first_cluster() == 0 => {
                            let mut label = [0; 11];
                            label.copy_from_slice(&bytes[..11]);
                            // A first byte of 0xE5 would say deleted.
                            if label[0] == 0x05 {
                                label[0] = 0xE5;
                            }
                            return Ok(Some(label));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(None)
    }

    /// The entry that `name` asks for in the directory in `clusters`, to read
    /// it: the first whose short name it is, else the first whose long name it
    /// is, without regard to the case of ASCII letters.
    pub(crate) fn seek(&mut self, clusters: &[u32], name: &str) -> Result<Option<Record>, Error> {
        let short = find_name(name).ok();
        if short.is_none() && !long::valid(name) {
            return Err(Error::Name);
        }
        let mut by_long = None;
        let mut parts = Parts::new();
        let mut sector = vec![0; self.layout.sector];
        let mut index = 0;
        for &cluster in clusters {
            let first = self.layout.sector_of(cluster)?;
            for n in 0..u64::from(self.layout.per_cluster) {
                self.read_sectors(first + n, &mut sector)?;
                for bytes in sector.chunks_exact(ENTRY) {
                    let mut record = Record([0; ENTRY]);
                    record.0.copy_from_slice(bytes);
                    match bytes[0] {
                        0x00 => return Ok(by_long),
                        0xE5 | b'.' => parts.reset(),
                        _ if record.attributes() & 0x3F == 0x0F => parts.part(&record.0, index),
                        _ if record.attributes() & LABEL != 0 => parts.reset(),
                        _ => {
                            let long = parts.take(&bytes[..11]);
                            if short.is_some_and(|short| bytes[..11] == short) {
                                return Ok(Some(record));
                            }
                            if by_long.is_none() && long.is_some_and(|long| long.eq_ignore_ascii_case(name)) {
                                by_long = Some(record);
                            }
                        }
                    }
                    index += 1;
                }
            }
        }
        Ok(by_long)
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
