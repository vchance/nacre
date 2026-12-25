//! FAT32 over a block device (`docs/fat.md`).
//!
//! The EFI system partition, and a stick from anywhere (`docs/design-usb.md`
//! 7.2). The volume is read a few sectors at a time, never as a whole. It is
//! hostile input: every number in it is checked before it is used, every
//! walk is bounded, and nothing is written outside the partition.
//!
//! [`Volume::install`] changes one file and orders its writes so that a
//! power cut leaves the old file or the new one (`install.rs`).
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod boot;
mod device;
mod dir;
mod find;
mod install;
mod table;
mod volume;

pub use device::{Device, Fault, MAX_TRANSFER};
pub use find::{find, Place};
pub use volume::{Volume, MAX_DEPTH, MAX_FILE};

/// Why a disk, a volume, a path or a change was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device did not read, write or flush.
    Device,
    /// The volume, the device or the file takes no writes.
    ReadOnly,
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
    /// A name is not an 8.3 name, or a path is empty or too deep.
    Name,
    /// The path is not on the volume.
    NotFound,
    /// The volume or the directory has no room.
    Full,
    /// A file is larger than [`MAX_FILE`], or than the caller's limit.
    TooLarge,
    /// A cluster chain loops, leaves the volume, or does not match the size.
    Chain,
    /// Two files or directories claim the same cluster.
    CrossLinked,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::Device => "the device failed",
            Error::ReadOnly => "it takes no writes",
            Error::Table => "the partition table was refused",
            Error::NoVolume => "there is no FAT32 volume",
            Error::ExFat => "the volume is exFAT, which is not read",
            Error::Fat16 => "the volume is FAT16, which is not read",
            Error::Fat12 => "the volume is FAT12, which is not read",
            Error::Ntfs => "the volume is NTFS, which is not read",
            Error::Sector => "the sector size does not fit the device",
            Error::Volume => "the FAT32 boot sector does not hold together",
            Error::Name => "not an 8.3 path",
            Error::NotFound => "not found",
            Error::Full => "there is no room",
            Error::TooLarge => "the file is too large",
            Error::Chain => "a cluster chain is broken",
            Error::CrossLinked => "two files claim one cluster",
        })
    }
}
