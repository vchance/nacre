//! The file system's core: `docs/filesystem.md`, stage F1.
//!
//! A versioned, verified, copy-on-write store. It does no I/O of its own: it
//! is driven through a [`BlockDevice`] the caller supplies, so every write
//! order, crash point and device fault can be reproduced on the host. The
//! bytes on the device are `docs/filesystem-format.md`, and [`format`] is that
//! document as code.
//!
//! [`Fs`] is the store: one pool on one device holding one volume. Programs
//! change it through transactions ([`Fs::begin`], [`Fs::commit`]); a
//! checkpoint ([`Fs::checkpoint`]) makes everything committed durable and
//! leaves a commit that stays readable ([`Fs::open_at`]) until retention drops
//! it. [`model`] is the specification the tests compare it with.
//!
//! No `unsafe`. `no_std` with `alloc` unless the `std` feature is on, which
//! adds the file-backed device and the host tool.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod blake3;
mod check;
mod conflict;
pub mod device;
pub mod format;
mod fs;
mod history;
pub mod join;
pub mod model;
mod moved;
mod ops;
mod paged;
pub mod rings;
mod runs;
pub mod separate;
mod store;
#[cfg(feature = "stick")]
pub mod stick;
mod tree;
pub mod unread;

pub use check::{CheckReport, Unread,ExportCounts, ExportSink, LiveRun, ScrubError, ScrubReport};
pub use conflict::{LOG_BYTES, OWNER_BYTES, OWNER_KEYS, OWNERS, OpenSince};
pub use device::{BlockDevice, DeviceError, DeviceInfo, FaultDevice, MemDevice};
pub use format::{Kind, Retention, Stamp, Tier};
pub use fs::{CHANGED_LIMIT, DIRTY_LIMIT, Durability, FormatOptions, Fs, OpenOptions, PoolInfo, Txn, Writer};
pub use history::{Change, CommitInfo, Listed, RetentionPass, Usage, Version, WallClock, retention_drops};
pub use ops::{DirEntry, FileFlags, Handle, READ_MAX, Rights, Stat};
pub use separate::{Moving, Room, Separation, Slice};
pub use store::{CACHE_BYTES, STREAM_BYTES_MOST, Written};

/// Why an operation was refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The device failed a request.
    Device(DeviceError),
    /// Something on the device is not what the format allows.
    Corrupt(&'static str),
    /// The store broke a rule of its own (not something the device holds): a
    /// bug, caught before it could reach the device. The pool is failed.
    Internal(&'static str),
    /// The blocks at this virtual address do not have the hash their pointer
    /// holds.
    Mismatch(u64),
    /// The device does not hold a pool.
    NotFormatted,
    /// The pool has a format version this code does not know.
    Version(u32),
    /// The pool has a part, the one with this identifier, that is not here.
    MissingPart([u8; 16]),
    /// Two of the partitions have one part's identifier: one is a copy.
    CopiedPart,
    /// The partition cannot join the pool, and why. Nothing was written to it.
    NotJoined(&'static str),
    /// The part cannot leave the pool, or not stay, and why.
    NotSeparated(&'static str),
    /// The other parts have this many free blocks too few for what the part
    /// holds.
    RoomMissing(u64),
    /// The pool's rings do not say which root counts. It can be read, and is
    /// not written.
    Unsure(rings::Why),
    /// The trees of the pool's newest root (`newest`) do not read and an older
    /// root (`readable`) does. An open for writing refuses to choose: going
    /// on from the older root gives up every checkpoint after it. Open
    /// read-only, or say so with `OpenOptions::allow_rollback`.
    OlderRoot {
        /// The sequence number of the newest root record.
        newest: u64,
        /// The newest root whose trees read.
        readable: u64,
    },
    /// The pool is open read-only, or the device takes no writes.
    ReadOnly,
    /// A write to the device failed earlier. Nothing more is done until the
    /// pool is opened again, which is crash recovery
    /// (`docs/filesystem.md` 10.4).
    Failed,
    /// There is not enough free space.
    NoSpace,
    /// No such name, object, attribute, commit or pin.
    NotFound,
    /// The name is taken.
    Exists,
    /// The object is not a directory.
    NotDir,
    /// The object is a directory.
    IsDir,
    /// The directory is not empty.
    NotEmpty,
    /// Not a valid name or path.
    InvalidName,
    /// An argument is out of range.
    InvalidArgument,
    /// Too large for a file, an attribute or a tree.
    TooLarge,
    /// The handle does not carry the right.
    Denied,
    /// Another transaction changed something this one read or wrote.
    Conflict,
    /// The commit is pinned, or is the head.
    Pinned,
    /// The commit alone holds a version of a file marked never-purge.
    NeverPurge,
    /// Giving the commit up would free more separate runs of blocks than
    /// the opener allows ([`Fs::set_give_up_runs`]): it is kept.
    TooManyPieces,
    /// The file keeps no history: only its current content can be read.
    NoHistory,
    /// There are changes not yet in a checkpoint.
    Busy,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}
