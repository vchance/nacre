//! The boot sector: what kind of volume it starts, and where its parts are.

use crate::Error;

/// The last cluster number a FAT32 volume may use.
const MAX_CLUSTER: u64 = 0x0FFF_FFF6;
/// What BitLocker To Go puts at byte 424 of a FAT32 boot sector,
/// `4967d63b-2e29-4ad8-8399-f6a339e3d001` as it lies on disk.
const BITLOCKER: [u8; 16] =
    [0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0, 0x01];

/// Where the parts of a FAT32 volume are, in its own sectors.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    /// Bytes in a sector.
    pub sector: usize,
    /// Sectors in a cluster.
    pub per_cluster: u32,
    /// First sector of the first FAT.
    pub fat_start: u64,
    /// Sectors of one FAT.
    pub fat_sectors: u64,
    /// The copy that is read.
    pub read_copy: u32,
    /// The copies that are written: `first_copy..end_copy`.
    pub first_copy: u32,
    pub end_copy: u32,
    /// First sector of cluster 2.
    pub data_start: u64,
    /// Sectors of the volume.
    pub sectors: u64,
    /// Clusters are numbered `2..2 + clusters`.
    pub clusters: u32,
    /// First cluster of the root directory.
    pub root: u32,
    /// The FSInfo sector, if the volume names one inside its reserved area.
    pub info: Option<u64>,
    /// The sector of the backup boot sector the volume names, or 0.
    pub backup: u16,
    /// The boot sector's own mark that the volume was not put away.
    pub dirty: bool,
    /// The volume's serial number, as formatting made it.
    pub serial: u32,
}

impl Layout {
    pub fn cluster_bytes(&self) -> usize {
        self.sector * self.per_cluster as usize
    }

    /// Whether `cluster` names data.
    pub fn holds(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster - 2 < self.clusters
    }

    /// The first sector of a cluster the volume holds.
    pub fn sector_of(&self, cluster: u32) -> Result<u64, Error> {
        if !self.holds(cluster) {
            return Err(Error::Chain);
        }
        Ok(self.data_start + u64::from(cluster - 2) * u64::from(self.per_cluster))
    }
}

pub(crate) fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub(crate) fn signed(sector: &[u8]) -> bool {
    sector.len() >= 512 && sector[510] == 0x55 && sector[511] == 0xaa
}

/// Whether `sector` also holds an MBR's partition table that could be meant:
/// every status byte is one a table has, and one entry has a type and a
/// length. A volume's boot code and messages in the same place do not look so.
pub(crate) fn holds_table(sector: &[u8]) -> bool {
    let entries = || sector[446..510].chunks_exact(16);
    signed(sector)
        && entries().all(|entry| entry[0] == 0 || entry[0] == 0x80)
        && entries().any(|entry| entry[4] != 0 && u32_at(entry, 12) != 0)
}

/// Whether `sector` starts a file system, of any kind, rather than a disk.
pub(crate) fn is_boot_sector(sector: &[u8]) -> bool {
    if !signed(sector) || !(sector[0] == 0xE9 || (sector[0] == 0xEB && sector[2] == 0x90)) {
        return false;
    }
    if matches!(&sector[3..11], b"EXFAT   " | b"NTFS    " | b"-FVE-FS-") {
        return true;
    }
    let bytes = u16_at(sector, 11);
    let per_cluster = sector[13];
    matches!(bytes, 512 | 1024 | 2048 | 4096)
        && per_cluster.is_power_of_two()
        && u16_at(sector, 14) != 0
        && matches!(sector[16], 1 | 2)
}

/// The layout of the FAT32 volume `sector` starts, in a partition of `room`
/// bytes on a device with blocks of `block` bytes. Another kind of volume is
/// refused by its name.
pub(crate) fn parse(sector: &[u8], block: usize, room: u128) -> Result<Layout, Error> {
    // Its volumes say they are FAT32, and writing to one would ruin it.
    if signed(sector) && (&sector[3..11] == b"-FVE-FS-" || sector[424..440] == BITLOCKER) {
        return Err(Error::BitLocker);
    }
    if signed(sector) && &sector[3..11] == b"EXFAT   " {
        return Err(Error::ExFat);
    }
    if signed(sector) && &sector[3..11] == b"NTFS    " {
        return Err(Error::Ntfs);
    }
    if !is_boot_sector(sector) {
        return Err(Error::NoVolume);
    }
    let bytes = usize::from(u16_at(sector, 11));
    let per_cluster = u32::from(sector[13]);
    let reserved = u64::from(u16_at(sector, 14));
    let copies = u32::from(sector[16]);
    let root_entries = u16_at(sector, 17);
    let small_total = u16_at(sector, 19);
    let small_fat = u16_at(sector, 22);
    let total = match u32_at(sector, 32) {
        0 => u64::from(small_total),
        total => u64::from(total),
    };
    if small_fat != 0 || root_entries != 0 {
        // The older layout: the count of clusters says which one.
        let fixed = (u64::from(root_entries) * 32).div_ceil(bytes as u64);
        let data = total.saturating_sub(reserved + u64::from(copies) * u64::from(small_fat) + fixed);
        return Err(if data / u64::from(per_cluster) < 4085 { Error::Fat12 } else { Error::Fat16 });
    }
    if &sector[82..90] != b"FAT32   " {
        return Err(Error::Volume);
    }
    if bytes < block || !bytes.is_multiple_of(block) {
        return Err(Error::Sector);
    }
    let fat_sectors = u64::from(u32_at(sector, 36));
    let flags = u16_at(sector, 40);
    let version = u16_at(sector, 42);
    let root = u32_at(sector, 44);
    let info = u64::from(u16_at(sector, 48));
    let backup = u16_at(sector, 50);
    if fat_sectors == 0 || version != 0 || u128::from(total) * bytes as u128 > room {
        return Err(Error::Volume);
    }
    // Bit 7: one copy is in use, the one the low four bits name.
    let (read_copy, first_copy, end_copy) = if flags & 0x80 != 0 {
        let active = u32::from(flags & 0x0F);
        if active >= copies {
            return Err(Error::Volume);
        }
        (active, active, active + 1)
    } else {
        (0, 0, copies)
    };
    let data_start = reserved + u64::from(copies) * fat_sectors;
    if data_start >= total {
        return Err(Error::Volume);
    }
    // No more clusters than one FAT has entries for.
    let entries = (fat_sectors * (bytes as u64 / 4)).saturating_sub(2);
    let clusters = ((total - data_start) / u64::from(per_cluster)).min(entries);
    if clusters == 0 || clusters > MAX_CLUSTER - 1 {
        return Err(Error::Volume);
    }
    let layout = Layout {
        sector: bytes,
        per_cluster,
        fat_start: reserved,
        fat_sectors,
        read_copy,
        first_copy,
        end_copy,
        data_start,
        sectors: total,
        clusters: clusters as u32,
        root,
        info: (info >= 1 && info < reserved).then_some(info),
        backup,
        dirty: sector[65] & 1 != 0,
        // `BS_VolID`, whatever the byte before it says: as util-linux and
        // FreeBSD read it, which is what another computer shows.
        serial: u32_at(sector, 67),
    };
    if !layout.holds(root) {
        return Err(Error::Volume);
    }
    Ok(layout)
}
