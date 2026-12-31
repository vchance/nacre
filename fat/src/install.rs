//! Writing one file, in an order a power cut cannot spoil.
//!
//! Everything is looked up and checked first, and nothing is written if
//! anything is refused: a volume that is dirty, FAT copies that differ where
//! the change would write, a chain that is broken. Then, in this order:
//!
//! 0. The volume is marked dirty.
//! 1. FSInfo's free count is made unknown, and the data goes into clusters
//!    that are free. So too what a directory needs that nothing shows yet: a
//!    new cluster for it, and the end mark after the place a new entry takes.
//!    Flush.
//! 2. The FAT entries of those clusters.
//! 3. The commit, one of: the directory sector with the file's entry, and a
//!    flush; or, if the directory had no room, the FAT entry that links its
//!    new cluster.
//! 4. The old file's clusters are freed.
//! 5. FSInfo is written, flushed, and the volume marked clean again.
//!
//! Every change of the FAT (the marks of steps 0 and 5 too) is written one
//! copy at a time, with a flush after each.
//!
//! Up to step 3 the volume shows the old file; from it on, the new one. A cut
//! can leave clusters that are marked used and belong to nothing, FAT copies
//! that differ in the entries being written, an unknown free count, and the
//! dirty mark, which tells the next system to look. A volume whose first FAT
//! says it is clean has none of that, except that the second copy's mark may
//! still say dirty.
//!
//! What this cannot promise: a sector that is torn in half, and a device that
//! answers a flush before the data is on its medium (`docs/fat.md`).

use alloc::vec;
use alloc::vec::Vec;

use crate::boot::u32_at;
use crate::device::{Device, MAX_TRANSFER};
use crate::dir::{reserved, short_name, Record, ARCHIVE, ENTRY, PROTECTED};
use crate::table::{EOC, MASK};
use crate::volume::{Volume, CLEAN, MAX_FILE};
use crate::Error;

/// FSInfo's word for "not known".
const UNKNOWN: u32 = u32::MAX;

/// What FSInfo says: hints, and no more than that.
#[derive(Clone, Copy)]
struct Info {
    sector: u64,
    free: u32,
    next: u32,
}

/// Which of the ways to write a file was asked for.
#[cfg_attr(not(feature = "own-volume"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Create,
    Install,
    OnDirty,
}

/// Everything a change will write, decided before it writes anything.
struct Plan {
    /// The parent directory's clusters.
    directory: Vec<u32>,
    /// A cluster to add to the directory, which holds the entry.
    grow: Option<u32>,
    /// Where in the directory the entry goes, when it does not grow.
    index: usize,
    /// The entry after it, to be made the end.
    end: Option<usize>,
    record: Record,
    old: Vec<u32>,
    new: Vec<u32>,
    info: Option<Info>,
}

impl<D: Device> Volume<D> {
    /// Writes `data` as a new file at `path`. A file or directory of that
    /// name, its short name or its long one, is [`Error::Exists`]. When it returns `Ok` the file is on the
    /// medium.
    ///
    /// The parent directory must exist. A volume that is not clean is
    /// [`Error::Dirty`]: nothing on it can be trusted to be what it says.
    ///
    /// After [`Error::Device`] the file may or may not be in place, and the
    /// volume takes no more writes: open it again and look.
    pub fn create(&mut self, path: &[&str], data: &[u8]) -> Result<(), Error> {
        self.change(path, data, Mode::Create)
    }

    /// Whether [`Volume::create`] would find a new file's name at `path` free
    /// and to be had, its data aside. Nothing is written.
    pub fn can_create(&mut self, path: &[&str]) -> Result<(), Error> {
        self.plan(path, 0, Mode::Create).map(drop)
    }

    /// Whether new files of these `sizes` have room together, before the first
    /// of them is written: [`Error::Full`] if not. What the directory may have
    /// to grow by is not counted, so [`Volume::create`] can still say it.
    pub fn room_for(&mut self, sizes: &[u32]) -> Result<(), Error> {
        let cluster = self.layout.cluster_bytes() as u64;
        let count = sizes.iter().map(|&size| u64::from(size).div_ceil(cluster)).sum();
        let hint = self.info()?.map_or(UNKNOWN, |info| info.next);
        if self.has_free(count, hint)? { Ok(()) } else { Err(Error::Full) }
    }

    /// Writes `data` as the file at `path`, in place of one that is there or
    /// as a new one. As [`Volume::create`] otherwise. A file marked read-only,
    /// hidden or system is not replaced.
    ///
    /// A replacement needs free clusters for all of `data`: the old file is
    /// kept until the new one is in place. After [`Error::Device`] the new
    /// file may be in place.
    #[cfg(feature = "own-volume")]
    pub fn install(&mut self, path: &[&str], data: &[u8]) -> Result<(), Error> {
        self.change(path, data, Mode::Install)
    }

    /// [`Volume::install`] that also writes a dirty volume, and leaves it
    /// dirty. For the system's own partition alone (`esp`): no other computer
    /// will check it, and a power cut during one update must not stop the
    /// next. Never for a stick. One cut still does: between the two copies of
    /// a FAT sector it leaves them different, and this then returns
    /// [`Error::FatsDiffer`] until the volume is repaired.
    #[cfg(feature = "own-volume")]
    pub fn install_on_dirty(&mut self, path: &[&str], data: &[u8]) -> Result<(), Error> {
        self.change(path, data, Mode::OnDirty)
    }

    fn change(&mut self, path: &[&str], data: &[u8], mode: Mode) -> Result<(), Error> {
        if self.place.read_only || self.broken {
            return Err(Error::ReadOnly);
        }
        let clean = !self.dirty()?;
        if !clean && mode != Mode::OnDirty {
            return Err(Error::Dirty);
        }
        let plan = self.plan(path, data.len(), mode)?;
        // Entry 1 holds the clean flag, and the tail links a directory's new
        // cluster.
        let tail = plan.grow.and(plan.directory.last().copied());
        self.copies_agree(plan.old.iter().chain(&plan.new).chain(&plan.grow).chain(&tail).copied().chain([1]))?;
        self.broken = true;
        self.apply(&plan, data, clean)?;
        self.broken = false;
        Ok(())
    }

    fn plan(&mut self, path: &[&str], bytes: usize, mode: Mode) -> Result<Plan, Error> {
        let (name, parent) = path.split_last().ok_or(Error::Name)?;
        let short = short_name(name)?;
        if bytes > MAX_FILE {
            return Err(Error::TooLarge);
        }
        let parent = self.parent(parent)?;
        let scan = self.scan(&parent.clusters, &short, name)?;
        let (record, old) = match scan.found {
            Some(_) if mode == Mode::Create => return Err(Error::Exists),
            Some((_, record)) => {
                if record.is_directory() {
                    return Err(Error::NotFound);
                }
                if record.attributes() & PROTECTED != 0 {
                    return Err(Error::Protected);
                }
                if record.size() as usize > MAX_FILE {
                    return Err(Error::TooLarge);
                }
                let old = self.file_chain(record.first_cluster(), record.size())?;
                // Freeing a cluster that something else uses would give its
                // place to the next file.
                for cluster in &old {
                    if parent.on_the_way.binary_search(cluster).is_ok() || scan.others.binary_search(cluster).is_ok() {
                        return Err(Error::CrossLinked);
                    }
                }
                (record, old)
            }
            None if reserved(&short) => return Err(Error::Name),
            // Another system would show two files of one name.
            None if scan.long_name => return Err(Error::Exists),
            None => (Record::new(&short), Vec::new()),
        };
        let index = scan.found.map(|(index, _)| index).or(scan.free);
        if index.is_none() && !self.may_grow(parent.clusters.len()) {
            return Err(Error::Full);
        }
        let info = self.info()?;
        let count = bytes.div_ceil(self.layout.cluster_bytes());
        let hint = info.map_or(UNKNOWN, |info| info.next);
        let mut new = self.free_clusters(count + usize::from(index.is_none()), hint, &scan.others)?;
        let grow = if index.is_none() { new.pop() } else { None };
        // A new entry in the end's place: what follows may be old entries.
        let after = scan.found.is_none() && index.is_some() && index == scan.end;
        let end = match index {
            Some(index) if after && self.entry_at(&parent.clusters, index + 1).is_ok() => Some(index + 1),
            _ => None,
        };
        let mut record = record;
        record.0[11] |= ARCHIVE;
        record.set_data(new.first().copied().unwrap_or(0), bytes as u32);
        Ok(Plan { directory: parent.clusters, grow, index: index.unwrap_or(0), end, record, old, new, info })
    }

    fn apply(&mut self, plan: &Plan, data: &[u8], clean: bool) -> Result<(), Error> {
        // 0. Each copy of the mark is on the medium before anything else is
        // written.
        if clean {
            let flags = self.entry(1)?;
            self.set_entries(vec![(1, flags & !CLEAN)])?;
        }

        // 1. The free count is about to be wrong. Nothing on the volume shows
        // any of the rest yet.
        if let Some(info) = plan.info {
            self.write_info(info.sector, UNKNOWN, info.next)?;
        }
        self.write_data(&plan.new, data)?;
        if let Some(cluster) = plan.grow {
            self.write_directory_cluster(cluster, &plan.record)?;
        } else if let Some(end) = plan.end {
            let (sector, at) = self.entry_at(&plan.directory, end)?;
            // In the entry's own block, it goes with the entry.
            if !self.same_block((sector, at), self.entry_at(&plan.directory, plan.index)?) {
                self.patch(sector, at, &[0; ENTRY])?;
            }
        }
        self.flush()?;

        // 2.
        let mut links: Vec<(u32, u32)> = Vec::with_capacity(plan.new.len() + 1);
        for (i, &cluster) in plan.new.iter().enumerate() {
            links.push((cluster, plan.new.get(i + 1).copied().unwrap_or(EOC)));
        }
        links.extend(plan.grow.map(|cluster| (cluster, EOC)));
        self.set_entries(links)?;

        // 3. The commit.
        match plan.grow {
            Some(cluster) => {
                let tail = *plan.directory.last().ok_or(Error::Chain)?;
                self.set_entries(vec![(tail, cluster)])?;
            }
            None => {
                self.write_entry(plan)?;
                self.flush()?;
            }
        }

        // 4.
        self.set_entries(plan.old.iter().map(|&cluster| (cluster, 0)).collect())?;

        // 5.
        if clean {
            if let Some(info) = plan.info {
                let taken = plan.new.len() + usize::from(plan.grow.is_some());
                let free = u64::from(info.free)
                    .checked_sub(taken as u64)
                    .map(|free| free + plan.old.len() as u64)
                    .filter(|&free| info.free != UNKNOWN && free <= u64::from(self.layout.clusters))
                    .map_or(UNKNOWN, |free| free as u32);
                let last = plan.grow.or(plan.new.last().copied()).unwrap_or(info.next);
                self.write_info(info.sector, free, last)?;
                self.flush()?;
            }
            let flags = self.entry(1)?;
            self.set_entries(vec![(1, (flags | CLEAN) & MASK)])?;
        }
        Ok(())
    }

    /// The data into its clusters, the last one filled out with zeros.
    /// Clusters that follow each other go in one write.
    fn write_data(&mut self, clusters: &[u32], data: &[u8]) -> Result<(), Error> {
        let cluster = self.layout.cluster_bytes();
        let mut at = 0;
        for run in clusters.chunk_by(|a, b| *b == *a + 1) {
            let mut sector = self.layout.sector_of(run[0])?;
            // The whole run is in the volume, not only its first cluster.
            self.layout.sector_of(run[run.len() - 1])?;
            let mut left = run.len() * cluster;
            while left != 0 {
                let n = left.min(MAX_TRANSFER);
                let mut buffer = vec![0; n];
                let have = data.len().saturating_sub(at).min(n);
                if have != 0 {
                    buffer[..have].copy_from_slice(&data[at..at + have]);
                }
                self.write_sectors(sector, &buffer)?;
                sector += (n / self.layout.sector) as u64;
                at += n;
                left -= n;
            }
        }
        Ok(())
    }

    /// A directory's new cluster: the entry, and the end after it.
    fn write_directory_cluster(&mut self, cluster: u32, record: &Record) -> Result<(), Error> {
        let mut sector = self.layout.sector_of(cluster)?;
        let mut left = self.layout.cluster_bytes();
        let mut first = true;
        while left != 0 {
            let mut buffer = vec![0; left.min(MAX_TRANSFER)];
            if first {
                buffer[..ENTRY].copy_from_slice(&record.0);
                first = false;
            }
            self.write_sectors(sector, &buffer)?;
            sector += (buffer.len() / self.layout.sector) as u64;
            left -= buffer.len();
        }
        Ok(())
    }

    /// The entry, and the new end with it when they share a sector.
    fn write_entry(&mut self, plan: &Plan) -> Result<(), Error> {
        let (sector, at) = self.entry_at(&plan.directory, plan.index)?;
        let mut buffer = vec![0; self.layout.sector];
        self.read_sectors(sector, &mut buffer)?;
        buffer[at..at + ENTRY].copy_from_slice(&plan.record.0);
        if let Some(end) = plan.end {
            let (end_sector, end_at) = self.entry_at(&plan.directory, end)?;
            if self.same_block((sector, at), (end_sector, end_at)) {
                buffer[end_at..end_at + ENTRY].fill(0);
            }
        }
        self.write_sectors(sector, &buffer)
    }

    /// Whether two entries are in one block of the device, which is what is
    /// written at once. A sector may be several.
    fn same_block(&self, one: (u64, usize), other: (u64, usize)) -> bool {
        let block = self.device.block_bytes();
        one.0 == other.0 && one.1 / block == other.1 / block
    }

    fn patch(&mut self, sector: u64, at: usize, bytes: &[u8]) -> Result<(), Error> {
        let mut buffer = vec![0; self.layout.sector];
        self.read_sectors(sector, &mut buffer)?;
        buffer[at..at + bytes.len()].copy_from_slice(bytes);
        self.write_sectors(sector, &buffer)
    }

    /// FSInfo, if the volume has one with its three signatures.
    fn info(&mut self) -> Result<Option<Info>, Error> {
        let Some(sector) = self.layout.info else { return Ok(None) };
        let mut buffer = vec![0; self.layout.sector];
        self.read_sectors(sector, &mut buffer)?;
        let signed = u32_at(&buffer, 0) == 0x4161_5252
            && u32_at(&buffer, 484) == 0x6141_7272
            && u32_at(&buffer, 508) == 0xAA55_0000;
        Ok(signed.then(|| Info { sector, free: u32_at(&buffer, 488), next: u32_at(&buffer, 492) }))
    }

    fn write_info(&mut self, sector: u64, free: u32, next: u32) -> Result<(), Error> {
        let mut words = [0; 8];
        words[..4].copy_from_slice(&free.to_le_bytes());
        words[4..].copy_from_slice(&next.to_le_bytes());
        self.patch(sector, 488, &words)
    }
}
