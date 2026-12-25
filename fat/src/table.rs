//! Sectors of a volume, and its FAT.

use alloc::vec;
use alloc::vec::Vec;

use crate::boot::u32_at;
use crate::device::{Device, MAX_TRANSFER};
use crate::volume::Volume;
use crate::Error;

/// The bits of a FAT32 entry that name a cluster. The top four are kept as
/// they are.
pub(crate) const MASK: u32 = 0x0FFF_FFFF;
/// From here on, the end of a chain.
const END: u32 = 0x0FFF_FFF8;
/// The end of a chain, as it is written.
pub(crate) const EOC: u32 = 0x0FFF_FFFF;
/// Bytes of the FAT read at once.
const WINDOW: usize = 4096;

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
        self.window.clear();
        self.device.write(block, from).map_err(|_| Error::Device)
    }

    pub(crate) fn flush(&mut self) -> Result<(), Error> {
        self.device.flush().map_err(|_| Error::Device)
    }

    /// The entry of `cluster`, which the FAT has room for (`0..2 + clusters`).
    pub(crate) fn entry(&mut self, cluster: u32) -> Result<u32, Error> {
        if u64::from(cluster) >= u64::from(self.layout.clusters) + 2 {
            return Err(Error::Chain);
        }
        let size = self.layout.sector;
        let per_window = (WINDOW / size) as u64;
        let sector = u64::from(cluster) / (size as u64 / 4);
        let first = sector - sector % per_window;
        if self.window.is_empty() || self.window_at != first {
            let count = per_window.min(self.layout.fat_sectors - first);
            let mut window = vec![0; count as usize * size];
            let copy = u64::from(self.layout.read_copy);
            self.read_sectors(self.layout.fat_start + copy * self.layout.fat_sectors + first, &mut window)?;
            self.window = window;
            self.window_at = first;
        }
        let at = (u64::from(cluster) * 4 - first * size as u64) as usize;
        Ok(u32_at(&self.window, at) & MASK)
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
    /// of them in `claimed`. Only as much of the FAT is read as that takes.
    pub(crate) fn free_clusters(&mut self, count: usize, hint: u32, claimed: &[u32]) -> Result<Vec<u32>, Error> {
        let mut out = Vec::new();
        if count == 0 {
            return Ok(out);
        }
        let all = self.layout.clusters;
        let from = if self.layout.holds(hint) { hint - 2 } else { 0 };
        for step in 0..all {
            let cluster = 2 + ((u64::from(from) + u64::from(step)) % u64::from(all)) as u32;
            if self.entry(cluster)? == 0 && claimed.binary_search(&cluster).is_err() {
                out.push(cluster);
                if out.len() == count {
                    return Ok(out);
                }
            }
        }
        Err(Error::Full)
    }

    /// Sets entries, in every copy in use. `changes` is `(cluster, value)`;
    /// each FAT sector they touch is read once and written once to each copy.
    pub(crate) fn set_entries(&mut self, mut changes: Vec<(u32, u32)>) -> Result<(), Error> {
        changes.sort_unstable_by_key(|change| change.0);
        let size = self.layout.sector;
        let per_sector = (size / 4) as u32;
        let mut buffer = vec![0; size];
        let mut rest = changes.as_slice();
        while let Some(&(first, _)) = rest.first() {
            if u64::from(first) >= u64::from(self.layout.clusters) + 2 {
                return Err(Error::Chain);
            }
            let sector = u64::from(first / per_sector);
            let here = rest.iter().take_while(|change| change.0 / per_sector == first / per_sector).count();
            let fat = self.layout.fat_start;
            let length = self.layout.fat_sectors;
            self.read_sectors(fat + u64::from(self.layout.read_copy) * length + sector, &mut buffer)?;
            for &(cluster, value) in &rest[..here] {
                let at = (cluster % per_sector) as usize * 4;
                let new = (u32_at(&buffer, at) & !MASK) | (value & MASK);
                buffer[at..at + 4].copy_from_slice(&new.to_le_bytes());
            }
            for copy in self.layout.first_copy..self.layout.end_copy {
                self.write_sectors(fat + u64::from(copy) * length + sector, &buffer)?;
            }
            rest = &rest[here..];
        }
        Ok(())
    }
}
