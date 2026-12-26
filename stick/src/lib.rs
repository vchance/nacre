//! The calls on the stick endpoint (`docs/design-one-kernel.md` 3.2): their
//! labels, their encoding and limits, what `usbread` does with one
//! ([`server`]), what the shell does ([`client`]), and `usbread`'s session on
//! its disk ([`disk`]). Everything is pure: the programs bring the system
//! calls.
//!
//! Both sides are hostile to each other's eyes: `usbread` parses a hostile
//! stick, so the shell checks every answer.
//!
//! # The messages
//!
//! One `CALL` each, on an endpoint that one program, the shell, holds. The
//! answer's label is a [`Status`]; on any but [`Status::Ok`] its words are 0.
//!
//! | Label | Words | The buffer before | Answer's words | The buffer after |
//! |---|---|---|---|---|
//! | [`op::OPEN`] | [`VERSION`]; with the buffer's capability | | session, [`flag`] | |
//! | [`op::LIST`] | session, length of the path, the entry to start at | the path | entries, their bytes, where to go on or [`NO_NEXT`] | the entries |
//! | [`op::FILE`] | session, length of the path | the path | size | |
//! | [`op::READ`] | session, offset, bytes wanted | | bytes | the bytes |
//! | [`op::CLOSE`] | session | | | |
//!
//! The buffer is [`BUFFER`] bytes of the **caller's** memory. A session number
//! is one `usbread`'s: the next one refuses it ([`Status::NoSession`]).
//! While no `usbread` runs, whoever stands for it answers **every** call
//! [`Status::NoStick`].
//!
//! # Paths
//!
//! Bytes with a length, never a C string and never split at a space: the
//! names from the root, with `/` between them. The empty path is the root.
//! No name may be empty, so there is no `/` at either end.
//!
//! # A listed entry
//!
//! A byte of [`entry`] bits, a byte with the length of the name, the size in
//! 4 bytes, little end first, and the name: at most [`NAME_MAX`] bytes, **any
//! bytes at all**. Only an entry with [`entry::FINDABLE`] can be asked for by
//! its name. A piece may hold no entry and still say where to go on.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod client;
pub mod disk;
pub mod server;

use alloc::vec::Vec;

/// The version `OPEN` names.
pub const VERSION: u64 = 1;
/// Bytes of the caller's buffer: what one `READ` gives at most.
pub const BUFFER: usize = 64 << 10;
/// The same in pages of 4 KiB.
pub const PAGES: usize = BUFFER / 4096;
/// The most bytes of a path: 16 names of 12 and the `/` between them.
pub const MAX_PATH: usize = MAX_DEPTH * (NAME_MAX + 1) - 1;
/// The most names in a path.
pub const MAX_DEPTH: usize = nacre_fat::MAX_DEPTH;
/// The most bytes of a listed name: `BASE.EXT`.
pub const NAME_MAX: usize = 12;
/// The bytes of a listed entry before its name.
const RECORD: usize = 6;
/// The most entries of one `LIST`: what the buffer holds of the longest.
pub const PIECE: usize = BUFFER / (RECORD + NAME_MAX);
/// The largest file that is read.
pub const MAX_FILE: u32 = nacre_fat::MAX_FILE as u32;
/// The most entries of a folder, and so the furthest place to go on from.
pub const MAX_ENTRIES: u32 = nacre_fat::MAX_ENTRIES as u32;
/// "There is no more" in the third word of `LIST`'s answer.
pub const NO_NEXT: u64 = u64::MAX;
/// `usbread` begins no call to its disk for a request this old.
pub const REQUEST_NS: u64 = 45_000_000_000;
/// The longest the shell waits for an answer: [`REQUEST_NS`], the one call to
/// the disk begun just before it, and room.
pub const ANSWER_WAIT_NS: u64 = 100_000_000_000;
const _: () = assert!(ANSWER_WAIT_NS > REQUEST_NS + nacre_blk::DRIVER_CALL_WAIT_NS);

/// The labels of the calls.
pub mod op {
    /// Brings the buffer and opens the volume.
    pub const OPEN: u32 = 1;
    /// A piece of a folder.
    pub const LIST: u32 = 2;
    /// Finds a file and makes it the open one.
    pub const FILE: u32 = 3;
    /// Bytes of the open file.
    pub const READ: u32 = 4;
    /// Gives the session up: the buffer is not touched any more.
    pub const CLOSE: u32 = 5;
}

/// Bits of `OPEN`'s second word.
pub mod flag {
    /// The volume was put away cleanly, and says it had no errors.
    pub const CLEAN: u64 = 1;
}

/// Bits of a listed entry's first byte.
pub mod entry {
    /// It is a folder.
    pub const FOLDER: u8 = 1;
    /// Its name asks for it.
    pub const FINDABLE: u8 = 2;
}

macro_rules! statuses {
    ($($(#[$doc:meta])* $name:ident = $code:literal, $text:literal;)*) => {
        /// What a call is answered with.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Status {
            $($(#[$doc])* $name = $code,)*
        }

        impl Status {
            /// The status of a label.
            pub fn of(label: u32) -> Option<Status> {
                match label {
                    $($code => Some(Status::$name),)*
                    _ => None,
                }
            }

            /// What to tell a person.
            pub fn say(self) -> &'static str {
                match self {
                    $(Status::$name => $text,)*
                }
            }
        }
    };
}

statuses! {
    /// Done.
    Ok = 0, "done";
    /// Not a message of this interface.
    Invalid = 1, "the request was not understood";
    /// The session number is not this `usbread`'s, or nothing is open.
    NoSession = 2, "the stick was changed or its reader restarted";
    /// No `usbread` runs.
    NoStick = 3, "there is no stick, or it is still being started";
    /// The buffer is missing, not 16 pages of memory, or was taken back.
    BadBuffer = 4, "the buffer for the stick could not be used";
    /// The stick did not read.
    Failed = 5, "the stick failed";
    /// The request took [`REQUEST_NS`].
    GaveUp = 6, "gave up: the stick takes too long";
    /// No FAT32 volume.
    NoVolume = 7, "there is no FAT32 volume on this stick";
    /// An NTFS volume.
    Ntfs = 8, "the stick is NTFS, which is not read";
    /// An exFAT volume.
    ExFat = 9, "the stick is exFAT, which is not read";
    /// A FAT16 volume.
    Fat16 = 10, "the stick is FAT16, which is not read";
    /// A FAT12 volume.
    Fat12 = 11, "the stick is FAT12, which is not read";
    /// A BitLocker volume.
    BitLocker = 12, "the stick is encrypted with BitLocker, which is not read";
    /// More than one FAT32 volume.
    Several = 13, "the stick has more than one FAT32 volume";
    /// Only an EFI system partition.
    BootStick = 14, "this is a boot stick, which is not read";
    /// The partition table, the boot sector or a chain does not hold together.
    Damaged = 15, "the stick is damaged: check it on another computer";
    /// The sector size does not fit the drive's blocks.
    Sector = 16, "the stick's sector size is not one that is read";
    /// Not a path of this interface, or not names a file is found by.
    BadName = 17, "the path is not made of 8.3 names";
    /// Nothing of that name, or a folder where a file is meant, or the reverse.
    NotFound = 18, "not found on the stick";
    /// A file over [`MAX_FILE`].
    TooLarge = 19, "the file is larger than 64 MiB";
    /// `READ` before a `FILE` that was answered [`Status::Ok`].
    NoFile = 20, "no file of the stick is open";
}

/// The names of `path`, or `None` if it is not a path of this interface.
/// Whether each is a name a file is found by is for the volume to say.
pub fn split_path(path: &[u8]) -> Option<Vec<&str>> {
    if path.is_empty() {
        return Some(Vec::new());
    }
    if path.len() > MAX_PATH {
        return None;
    }
    let mut names = Vec::new();
    for part in path.split(|&byte| byte == b'/') {
        if part.is_empty() || part.len() > NAME_MAX || !part.is_ascii() || names.len() == MAX_DEPTH {
            return None;
        }
        names.push(core::str::from_utf8(part).ok()?);
    }
    Some(names)
}

/// One listed file or folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    bytes: [u8; NAME_MAX],
    length: u8,
    /// The bytes of a file, as the stick says; 0 for a folder.
    pub size: u32,
    /// Whether it is a folder.
    pub folder: bool,
    /// Whether [`Entry::name`] asks for it.
    pub findable: bool,
}

impl Entry {
    /// An entry of this name; `None` if it is over [`NAME_MAX`] bytes.
    pub fn new(name: &[u8], size: u32, folder: bool, findable: bool) -> Option<Entry> {
        let mut bytes = [0; NAME_MAX];
        bytes.get_mut(..name.len())?.copy_from_slice(name);
        Some(Entry { bytes, length: name.len() as u8, size, folder, findable })
    }

    /// `BASE.EXT` or `BASE`, any bytes at all: escape them before printing.
    pub fn name(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }

    /// Puts the entry at the end of `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let bits = if self.folder { entry::FOLDER } else { 0 } | if self.findable { entry::FINDABLE } else { 0 };
        out.push(bits);
        out.push(self.length);
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(self.name());
    }
}

/// The `count` entries that are exactly `bytes`, or `None`.
pub fn decode_entries(mut bytes: &[u8], count: u64) -> Option<Vec<Entry>> {
    // Before anything is reserved: a count the bytes cannot hold.
    if count > (bytes.len() / RECORD) as u64 {
        return None;
    }
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (head, rest) = bytes.split_first_chunk::<RECORD>()?;
        let [bits, length, size @ ..] = *head;
        if bits & !(entry::FOLDER | entry::FINDABLE) != 0 {
            return None;
        }
        let (name, rest) = rest.split_at_checked(usize::from(length))?;
        let folder = bits & entry::FOLDER != 0;
        entries.push(Entry::new(name, u32::from_le_bytes(size), folder, bits & entry::FINDABLE != 0)?);
        bytes = rest;
    }
    bytes.is_empty().then_some(entries)
}
