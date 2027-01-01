//! FAT32 over a block device (`docs/fat.md`).
//!
//! The EFI system partition, and a stick from anywhere (`docs/design-usb.md`
//! 7.2). The volume is read a few sectors at a time, never as a whole. It is
//! hostile input: every number in it is checked before it is used, every
//! walk is bounded, and nothing is written outside the partition.
//!
//! [`Volume::create`] makes a new file, and orders its writes so that a power
//! cut leaves it there whole or not at all (`install.rs`). Replacing a file is
//! behind the feature `own-volume`, which is for the system's own partition.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod boot;
mod device;
mod dir;
mod find;
mod format;
mod install;
mod long;
mod table;
mod volume;

pub use device::{Device, Fault, MAX_TRANSFER};
pub use dir::{is_short_name, new_name_ok, Entry, Listing, MAX_ENTRIES};
pub use find::{classify, find, find_capped, Class, Kind, Place, PEARL};
pub use format::{format32, least_sectors, Made, Params};
pub use long::MAX_LONG;
pub use table::MAX_SEARCH;
pub use volume::{File, Volume, MAX_DEPTH, MAX_FILE};

/// Why a disk, a volume, a path or a change was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device did not read, write or flush.
    Device,
    /// The volume or the device takes no writes.
    ReadOnly,
    /// The file is marked read-only, hidden or system, and is not replaced.
    Protected,
    /// There is something of that name already.
    Exists,
    /// The volume was not put away cleanly, and is not written until another
    /// computer has checked it.
    Dirty,
    /// The disk's first sector starts a volume and holds a partition table,
    /// or a GPT's header follows it: one of the two is left over, and writing through it would destroy the
    /// other.
    Ambiguous,
    /// More than one FAT32 volume: the caller has to say which.
    Several,
    /// [`Volume::open`] found an EFI system partition, which a computer boots
    /// from. Only [`Volume::open_at`] opens one.
    SystemPartition,
    /// A BitLocker volume, which is not read.
    BitLocker,
    /// The partition table was refused: bad, overlapping, or out of the disk.
    Table,
    /// No FAT32 volume was found, on the disk or in a primary partition.
    NoVolume,
    /// An exFAT volume, which is not read.
    ExFat,
    /// A FAT16 volume, which is not read.
    Fat16,
    /// A FAT12 volume, which is not read.
    Fat12,
    /// An NTFS volume, which is not read.
    Ntfs,
    /// A sector size that does not fit the device's blocks.
    Sector,
    /// A FAT32 boot sector whose numbers do not hold together.
    Volume,
    /// A name is not one that can be asked for, or a new one is not 8.3, or a
    /// path is empty or too deep.
    Name,
    /// The path is not on the volume.
    NotFound,
    /// The volume or the directory has no room.
    Full,
    /// Not enough free clusters in as much of the FAT as is searched
    /// ([`MAX_SEARCH`]). There may be room further on.
    Searched,
    /// A file is larger than [`MAX_FILE`], or than the caller's limit.
    TooLarge,
    /// A cluster chain loops, leaves the volume, or does not match the size.
    Chain,
    /// Two files or directories claim the same cluster.
    CrossLinked,
    /// The FAT copies differ where a change would write.
    FatsDiffer,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::Device => "the device failed",
            Error::ReadOnly => "it takes no writes",
            Error::Protected => "the file is read-only, hidden or system",
            Error::Exists => "the name is taken",
            Error::Dirty => "the volume was not put away cleanly: check it on another computer",
            Error::Ambiguous => "the first sector is both a volume and a partition table",
            Error::Several => "there is more than one FAT32 volume",
            Error::SystemPartition => "it is an EFI system partition, which a computer boots from",
            Error::BitLocker => "the volume is BitLocker's, which is not read",
            Error::Table => "the partition table was refused",
            Error::NoVolume => "there is no FAT32 volume",
            Error::ExFat => "the volume is exFAT, which is not read",
            Error::Fat16 => "the volume is FAT16, which is not read",
            Error::Fat12 => "the volume is FAT12, which is not read",
            Error::Ntfs => "the volume is NTFS, which is not read",
            Error::Sector => "the sector size does not fit the device",
            Error::Volume => "the FAT32 boot sector does not hold together",
            Error::Name => "not a path of the volume",
            Error::NotFound => "not found",
            Error::Full => "there is no room",
            Error::Searched => "no free space in the part of the volume that is searched",
            Error::TooLarge => "the file is too large",
            Error::Chain => "a cluster chain is broken",
            Error::CrossLinked => "two files claim one cluster",
            Error::FatsDiffer => "the FAT copies differ: check the volume on another computer",
        })
    }
}
