//! An open volume, and reading from it.

use alloc::vec;
use alloc::vec::Vec;

use crate::boot::Layout;
use crate::device::{Device, MAX_TRANSFER};
use crate::dir::{short_name, Record};
use crate::find::{find, probe, Place};
use crate::Error;

/// The largest file that is written, or replaced. It bounds the memory a
/// change takes: a list of its clusters.
pub const MAX_FILE: usize = 64 << 20;
/// The most components of a path.
pub const MAX_DEPTH: usize = 16;
/// The bits of the FAT's second entry that are set while the volume is as it
/// should be: it was put away, and it had no errors.
pub(crate) const CLEAN: u32 = 0x0800_0000;
const NO_ERROR: u32 = 0x0400_0000;

/// A FAT32 volume on a device.
pub struct Volume<D: Device> {
    pub(crate) device: D,
    pub(crate) place: Place,
    pub(crate) layout: Layout,
    /// A part of each FAT copy: the sector it starts at, and its bytes.
    pub(crate) windows: [(u64, Vec<u8>); 2],
    /// A change stopped part way: what is on the device is not known.
    pub(crate) broken: bool,
}

/// A path's parent directory: its clusters, and those of every directory on
/// the way, sorted.
pub(crate) struct Parent {
    pub clusters: Vec<u32>,
    pub on_the_way: Vec<u32>,
}

impl<D: Device> Volume<D> {
    /// The FAT32 volume of `device`, which must hold exactly one: with more,
    /// [`find`] and [`Volume::open_at`] choose. An EFI system partition is
    /// refused even when it is the only one: it is a computer's, not a
    /// stick's. Nothing is written.
    pub fn open(mut device: D) -> Result<Self, Error> {
        match find(&mut device)?[..] {
            [place] if place.kind.is_efi_system() => Err(Error::SystemPartition),
            [place] => Self::open_at(device, place),
            _ => Err(Error::Several),
        }
    }

    /// The volume at `place`, one of those [`find`] gave.
    pub fn open_at(mut device: D, place: Place) -> Result<Self, Error> {
        let (found, layout) = probe(&mut device, place)?;
        let place = Place { read_only: place.read_only || found.read_only, ..found };
        Ok(Volume { device, place, layout, windows: Default::default(), broken: false })
    }

    /// Where the volume is.
    pub fn place(&self) -> Place {
        self.place
    }

    /// Whether the volume says it was not put away cleanly, or had errors.
    pub fn dirty(&mut self) -> Result<bool, Error> {
        let flags = self.entry(1)?;
        Ok(self.layout.dirty || flags & (CLEAN | NO_ERROR) != (CLEAN | NO_ERROR))
    }

    /// The size of the file at `path`. A directory is not a file.
    pub fn size(&mut self, path: &[&str]) -> Result<u32, Error> {
        Ok(self.file(path)?.size())
    }

    /// The bytes of the file at `path`, if it is at most `limit` of them.
    ///
    /// `path` is `["EFI", "BOOT", "BOOTX64.EFI"]`. The last component is the
    /// file.
    pub fn read(&mut self, path: &[&str], limit: usize) -> Result<Vec<u8>, Error> {
        let record = self.file(path)?;
        let size = record.size();
        if size == 0 {
            return Ok(Vec::new());
        }
        if size as usize > limit.min(MAX_FILE) {
            return Err(Error::TooLarge);
        }
        let chain = self.file_chain(record.first_cluster(), size)?;
        let cluster = self.layout.cluster_bytes();
        let step = self.layout.sector;
        let mut out = vec![0; (chain.len() * cluster).min((size as usize).next_multiple_of(step))];
        let mut at = 0;
        for run in chain.chunk_by(|a, b| *b == *a + 1) {
            let mut sector = self.layout.sector_of(run[0])?;
            let mut left = (run.len() * cluster).min(out.len() - at);
            while left != 0 {
                let n = left.min(MAX_TRANSFER);
                self.read_sectors(sector, &mut out[at..at + n])?;
                sector += (n / step) as u64;
                at += n;
                left -= n;
            }
        }
        out.truncate(size as usize);
        Ok(out)
    }

    fn file(&mut self, path: &[&str]) -> Result<Record, Error> {
        let (name, parent) = path.split_last().ok_or(Error::Name)?;
        let short = short_name(name)?;
        let parent = self.parent(parent)?;
        match self.scan(&parent.clusters, &short, name)?.found {
            Some((_, record)) if !record.is_directory() => Ok(record),
            _ => Err(Error::NotFound),
        }
    }

    /// Walks the directories of `path`, all of which must be there.
    pub(crate) fn parent(&mut self, path: &[&str]) -> Result<Parent, Error> {
        if path.len() >= MAX_DEPTH {
            return Err(Error::Name);
        }
        let limit = self.directory_limit();
        let mut clusters = self.chain(self.layout.root, limit)?;
        let mut on_the_way = clusters.clone();
        for component in path {
            let name = short_name(component)?;
            let record = match self.scan(&clusters, &name, component)?.found {
                Some((_, record)) if record.is_directory() => record,
                _ => return Err(Error::NotFound),
            };
            clusters = self.chain(record.first_cluster(), limit)?;
            on_the_way.extend_from_slice(&clusters);
        }
        on_the_way.sort_unstable();
        // Two directories with one cluster: growing one would change the other.
        if on_the_way.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(Error::CrossLinked);
        }
        Ok(Parent { clusters, on_the_way })
    }
}
