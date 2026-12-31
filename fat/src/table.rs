//! Sectors of a volume, and its FAT.

use alloc::vec;
use alloc::vec::Vec;

use crate::boot::u32_at;
use crate::device::{Device, MAX_TRANSFER};
use crate::volume::{Volume, CLEAN};
use crate::Error;

/// The bits of a FAT32 entry that name a cluster. The top four are kept as
/// they are.
pub(crate) const MASK: u32 = 0x0FFF_FFFF;
/// From here on, the end of a chain.
const END: u32 = 0x0FFF_FFF8;
/// The end of a chain, as it is written.
pub(crate) const EOC: u32 = 0x0FFF_FFFF;
/// Bytes of the FAT read at once when a chain is followed, and when free
/// clusters are looked for.
const WINDOW: usize = 4096;
const SEARCH_WINDOW: usize = MAX_TRANSFER;
/// The most FAT entries one change looks through for free clusters: 16 MiB of
/// each copy. A volume with more clusters than this (above 128 GiB with 32 KiB
/// clusters) may refuse a change with [`Error::Searched`] though it has room.
pub const MAX_SEARCH: u32 = 4 << 20;

impl<D: Device> Volume<D> {
    /// The device block of a run of sectors, which must be in the volume.
    fn block_of(&self, sector: u64, bytes: usize) -> Result<u64, Error> {
        let size = self.layout.sector;
        debug_assert!(bytes != 0 && bytes.is_multiple_of(size) && bytes <= MAX_TRANSFER);
        let end = sector.checked_add((bytes / size) as u64).ok_or(Error::Volume)?;
        if end > self.layout.sectors {
            return Err(Error::Volume);
        }
        // Inside the partition: `boot::parse` checked the volume against it.
        Ok(self.place.start + sector * (size / self.device.block_bytes()) as u64)
    }

    pub(crate) fn read_sectors(&mut self, sector: u64, into: &mut [u8]) -> Result<(), Error> {
        let block = self.block_of(sector, into.len())?;
        self.device.read(block, into).map_err(|_| Error::Device)
    }

    /// The only way anything is written.
    pub(crate) fn write_sectors(&mut self, sector: u64, from: &[u8]) -> Result<(), Error> {
        let block = self.block_of(sector, from.len())?;
        if self.place.read_only {
            return Err(Error::ReadOnly);
        }
        self.windows = Default::default();
        self.device.write(block, from).map_err(|_| Error::Device)
    }

    pub(crate) fn flush(&mut self) -> Result<(), Error> {
        self.device.flush().map_err(|_| Error::Device)
    }

    /// Sector `sector` of FAT copy `copy`, read in a window of `window`
    /// bytes unless it is already held.
    fn fat_sector(&mut self, copy: u32, sector: u64, window: usize) -> Result<&[u8], Error> {
        let size = self.layout.sector;
        let slot = copy as usize % 2;
        let (first, bytes) = &self.windows[slot];
        let held = (bytes.len() / size) as u64;
        if sector < *first || sector >= first + held {
            let per_window = (window / size) as u64;
            let first = sector - sector % per_window;
            let count = per_window.min(self.layout.fat_sectors - first);
            let mut bytes = vec![0; count as usize * size];
            let fat = self.layout.fat_start + u64::from(copy) * self.layout.fat_sectors;
            self.read_sectors(fat + first, &mut bytes)?;
            self.windows[slot] = (first, bytes);
        }
        let (first, bytes) = &self.windows[slot];
        let at = (sector - first) as usize * size;
        Ok(&bytes[at..at + size])
    }

    /// The whole word of `cluster` in FAT copy `copy`.
    fn word(&mut self, copy: u32, cluster: u32, window: usize) -> Result<u32, Error> {
        if u64::from(cluster) >= u64::from(self.layout.clusters) + 2 {
            return Err(Error::Chain);
        }
        let per_sector = self.layout.sector as u32 / 4;
        let sector = self.fat_sector(copy, u64::from(cluster / per_sector), window)?;
        Ok(u32_at(sector, (cluster % per_sector) as usize * 4))
    }

    /// The entry of `cluster`, which the FAT has room for (`0..2 + clusters`).
    pub(crate) fn entry(&mut self, cluster: u32) -> Result<u32, Error> {
        Ok(self.word(self.layout.read_copy, cluster, WINDOW)? & MASK)
    }

    /// Refuses unless every copy in use says the same in each FAT sector that
    /// holds one of `clusters`: a change writes the whole sector, from the
    /// copy that is read, over the others. The clean flag may differ: a cut
    /// between the two copies leaves them so.
    pub(crate) fn copies_agree(&mut self, clusters: impl Iterator<Item = u32>) -> Result<(), Error> {
        let per_sector = self.layout.sector as u32 / 4;
        let mut sectors: Vec<u32> = clusters.map(|cluster| cluster / per_sector).collect();
        sectors.sort_unstable();
        sectors.dedup();
        let read = self.layout.read_copy;
        for copy in self.layout.first_copy..self.layout.end_copy {
            if copy == read {
                continue;
            }
            for &sector in &sectors {
                let mut one = self.fat_sector(read, u64::from(sector), WINDOW)?.to_vec();
                let mut other = self.fat_sector(copy, u64::from(sector), WINDOW)?.to_vec();
                if sector == 0 {
                    for fat in [&mut one, &mut other] {
                        let flags = u32_at(fat, 4) | CLEAN;
                        fat[4..8].copy_from_slice(&flags.to_le_bytes());
                    }
                }
                if one != other {
                    return Err(Error::FatsDiffer);
                }
            }
        }
        Ok(())
    }

    /// Whether `cluster` is free in every copy in use.
    fn free(&mut self, cluster: u32) -> Result<bool, Error> {
        for copy in self.layout.first_copy..self.layout.end_copy {
            if self.word(copy, cluster, SEARCH_WINDOW)? & MASK != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The cluster after `cluster` in its chain, or `None` at the end. A free,
    /// reserved, bad or outlying successor is a broken chain.
    fn next(&mut self, cluster: u32) -> Result<Option<u32>, Error> {
        let value = self.entry(cluster)?;
        if value >= END {
            Ok(None)
        } else if self.layout.holds(value) {
            Ok(Some(value))
        } else {
            Err(Error::Chain)
        }
    }

    /// The chain from `start`, of at most `limit` clusters. A loop never ends,
    /// so the limit finds it.
    pub(crate) fn chain(&mut self, start: u32, limit: usize) -> Result<Vec<u32>, Error> {
        if !self.layout.holds(start) {
            return Err(Error::Chain);
        }
        let mut out = Vec::new();
        let mut at = Some(start);
        while let Some(cluster) = at {
            if out.len() >= limit {
                return Err(Error::Chain);
            }
            out.push(cluster);
            at = self.next(cluster)?;
        }
        Ok(out)
    }

    /// The chain of a file of `size` bytes: exactly as long as the size needs.
    pub(crate) fn file_chain(&mut self, start: u32, size: u32) -> Result<Vec<u32>, Error> {
        let want = (size as usize).div_ceil(self.layout.cluster_bytes());
        if want == 0 {
            return if start == 0 { Ok(Vec::new()) } else { Err(Error::Chain) };
        }
        let chain = self.chain(start, want)?;
        if chain.len() != want {
            return Err(Error::Chain);
        }
        Ok(chain)
    }

    /// `count` free clusters, looked for from `hint` on and round to it, none
    /// of them in `claimed`. Only as much of the FAT is read as that takes, and
    /// no more than [`MAX_SEARCH`] entries of it.
    pub(crate) fn free_clusters(&mut self, count: usize, hint: u32, claimed: &[u32]) -> Result<Vec<u32>, Error> {
        let mut out = Vec::new();
        if count == 0 {
            return Ok(out);
        }
        let all = self.layout.clusters;
        let from = if self.layout.holds(hint) { hint - 2 } else { 0 };
        for step in 0..all.min(MAX_SEARCH) {
            let cluster = 2 + ((u64::from(from) + u64::from(step)) % u64::from(all)) as u32;
            if self.free(cluster)? && claimed.binary_search(&cluster).is_err() {
                out.push(cluster);
                if out.len() == count {
                    return Ok(out);
                }
            }
        }
        Err(if all > MAX_SEARCH { Error::Searched } else { Error::Full })
    }

    /// Whether `count` clusters are free, looked for as [`Self::free_clusters`]
    /// does. A volume of which only a part is searched is not said to be full.
    pub(crate) fn has_free(&mut self, mut count: u64, hint: u32) -> Result<bool, Error> {
        let all = self.layout.clusters;
        let from = if self.layout.holds(hint) { hint - 2 } else { 0 };
        for step in 0..all.min(MAX_SEARCH) {
            if count == 0 {
                break;
            }
            let cluster = 2 + ((u64::from(from) + u64::from(step)) % u64::from(all)) as u32;
            count -= u64::from(self.free(cluster)?);
        }
        Ok(count == 0 || all > MAX_SEARCH)
    }

    /// Sets entries, in every copy in use. `changes` is `(cluster, value)`.
    /// The copies are written one after the other with a flush after each, so
    /// that one cut cannot tear both, and a copy is never ahead of the one
    /// before it. When it returns the entries are on the medium.
    pub(crate) fn set_entries(&mut self, mut changes: Vec<(u32, u32)>) -> Result<(), Error> {
        if changes.is_empty() {
            return Ok(());
        }
        changes.sort_unstable_by_key(|change| change.0);
        // Before the first write, not on the way through them.
        if changes.last().is_some_and(|last| u64::from(last.0) >= u64::from(self.layout.clusters) + 2) {
            return Err(Error::Chain);
        }
        let size = self.layout.sector;
        let per_sector = (size / 4) as u32;
        // One sector at a time: the changes of a large file are in many, and
        // they are not all held at once.
        let mut buffer = vec![0; size];
        let read = u64::from(self.layout.read_copy);
        for copy in self.layout.first_copy..self.layout.end_copy {
            let fat = self.layout.fat_start + u64::from(copy) * self.layout.fat_sectors;
            let from = self.layout.fat_start + read * self.layout.fat_sectors;
            let mut rest = changes.as_slice();
            while let Some(&(first, _)) = rest.first() {
                let sector = u64::from(first / per_sector);
                let here = rest.iter().take_while(|change| change.0 / per_sector == first / per_sector).count();
                // The copy that is read is written first, so what the later
                // ones read from it has the changes already; putting them in
                // again changes nothing.
                self.read_sectors(from + sector, &mut buffer)?;
                for &(cluster, value) in &rest[..here] {
                    let at = (cluster % per_sector) as usize * 4;
                    let new = (u32_at(&buffer, at) & !MASK) | (value & MASK);
                    buffer[at..at + 4].copy_from_slice(&new.to_le_bytes());
                }
                self.write_sectors(fat + sector, &buffer)?;
                rest = &rest[here..];
            }
            self.flush()?;
        }
        Ok(())
    }
}
