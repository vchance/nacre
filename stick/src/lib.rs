//! The calls on the stick endpoint (`docs/design-one-kernel.md` 3.2): their
//! labels, their encoding and limits, what `usbread` does with one
//! ([`server`]), what the shell does ([`client`], and [`save`] for a file it
//! puts on the stick), and `usbread`'s session on its disk ([`disk`]).
//! Everything is pure: the programs bring the system calls.
//!
//! Both sides are hostile to each other's eyes: `usbread` parses a hostile
//! stick, so the shell checks every answer.
//!
//! # The messages
//!
//! **There are two kinds of endpoint** (`docs/plan-more-programs.md` 5.2). The
//! stick endpoint is one for the whole boot and the USB supervisor alone
//! receives on it: the shell asks it which sticks are there ([`list`]), asks it
//! for the way to one ([`op::TAKE`]) and for an eject ([`op::EJECT`]). Each
//! stick's reader has an endpoint of its own, which ends with it: every other
//! call below is on it, through the capability `TAKE` gave.
//!
//! One `CALL` each, on an endpoint that the shell holds with badge 0, and on
//! which a program holds what the shell made for it (below). The answer's
//! label is a [`Status`]; on any but [`Status::Ok`] its words are 0,
//! but for the fourth of `OPEN`'s, the USB port of the stick (0: not known),
//! and the first of `SAVE`'s ([`Status::TooOften`]) and of `BEGIN`'s: which
//! file it is said of, from 1 (0: of none).
//!
//! | Label | Words | The buffer before | Answer's words | The buffer after |
//! |---|---|---|---|---|
//! | [`op::OPEN`] | [`VERSION`]; with the buffer's capability | | session, [`flag`], bytes of the facts, port | the [`Facts`] |
//! | [`op::LIST`] | session, length of the path, the entry to start at | the path | entries, their bytes, where to go on or [`NO_NEXT`] | the entries |
//! | [`op::FILE`] | session, length of the path | the path | size | |
//! | [`op::READ`] | session, offset, bytes wanted | | bytes | the bytes |
//! | [`op::CLOSE`] | session | | | |
//! | [`op::GRANT`] | session, bytes of the paths, how many, the grant's number | the folders | the grant's number | |
//! | [`op::UNGRANT`] | the grant's number | | | |
//! | [`op::ATTACH`] | [`VERSION`]; with the buffer's capability | | session | |
//! | [`op::SAVE`] | session | | | |
//! | [`op::BEGIN`] | [`VERSION`], how many files, bytes of the list, of the facts; with the buffer's capability | the list ([`encode_files`]), the [`Facts`] | the save's number | |
//! | [`op::PUT`] | number, offset, bytes, which file, from 0 | the bytes | where to go on | |
//! | [`op::COMMIT`] | number, bytes of the file, which file | | the same bytes | |
//! | [`op::QUIT`] | | | | |
//! | [`op::EJECT`] | 1 to ask again | | 1 if changes were lost | |
//! | [`op::TAKE`] | the stick's number, 0 | | | a capability comes with `Ok` and `Pearl` |
//!
//! # Saving files (`docs/design-stick-write.md`)
//!
//! In the one kernel that saves to a stick. `usbread` writes nothing: `SAVE`
//! asks it to make way for `usbput`, which alone answers `BEGIN`, `PUT`,
//! `COMMIT` and `QUIT` (its side is in `nacre-report`, so that nothing
//! `usbread` is built from can write). While the two change places every call
//! of the shell's is answered [`Status::Switching`]. All five are badge 0's.
//! `BEGIN` names up to [`MAX_SAVES`] files, which come one after another. The
//! shell sends the whole of one before its `COMMIT`, and nothing on the stick
//! is changed before the first. One `usbput` takes one save: after an answer
//! that is not `Ok`, after the last file's `COMMIT` and after `QUIT` it makes
//! way for a new `usbread`.
//! A kernel that does not save answers all of it [`Status::Invalid`].
//!
//! # A program's folders
//!
//! **Badge 0, the shell's, alone may `OPEN`, `GRANT` and `UNGRANT`.** `GRANT`
//! names up to [`ROOTS`] folders of the volume that the shell's session has
//! open, each a path below the root (never the root itself), written one after
//! another as its length in 2 bytes, little end first, and its bytes. Its
//! number is the badge the shell puts on the capability it hands the program,
//! and **the shell chooses it**, above every one used before (it takes the
//! time): so it can take back a grant whose answer never came.
//! With that badge a program may `ATTACH`, `LIST`, `FILE`, `READ` and `CLOSE`,
//! and a path is read **below one of its folders**: the third word of `FILE`
//! says which, and the fourth of `LIST`. Every request walks from the root of
//! the volume through that folder's path, so a folder chain that leads back up
//! is refused as any cross-linked one is. **A damaged or crafted stick can
//! still lead below a granted folder to clusters that belong elsewhere on the
//! same volume**; nothing past the volume is read, as every cluster number is
//! checked against it.
//!
//! A grant is its `usbread`'s: the next one, on the same stick or another,
//! does not know it. Every request of a badge that is not one of the grants is
//! answered [`Status::NoGrant`]. There are [`GRANTS`] at most, beside the
//! shell's session, which no program can take.
//!
//! A program's request reads the disk [`PROGRAM_READS`] times at most and for
//! [`PROGRAM_NS`] at most. After one that read, **that grant's** next are
//! answered [`Status::Later`], with nothing read, until as long again has
//! passed, whatever others ask. So a program has half of `usbread`'s time at
//! most and another is not held up by it. Beside that, **no program's request
//! begins** for [`PAUSE_NS`] after any program's, nor for [`SHELL_TURN_NS`]
//! after any of the shell's: a series of the shell's requests, a copy, is not
//! broken into, and the shell waits for one program's request at most. A
//! program asks again for [`LATER_WAIT_NS`] before it gives up, so one that
//! waits through a longer series gets an error.
//!
//! The buffer is [`BUFFER`] bytes of the **caller's** memory. A session number
//! is one `usbread`'s: the next one refuses it ([`Status::NoSession`]). A
//! client of another [`VERSION`] is answered [`Status::Invalid`] at `OPEN`
//! (`ATTACH` takes those from [`ATTACH_OLDEST`] on). A reader's endpoint ends
//! with it: a call on it then brings no answer, and the shell asks the
//! supervisor for the way to the stick again (`TAKE`), which answers why there
//! is none.
//!
//! # Paths
//!
//! UTF-8 with a length, never a C string and never split at a space: the
//! names from the root, short or long, with `/` between them. The empty path
//! is the root. No name may be empty, so there is no `/` at either end.
//!
//! # A listed entry
//!
//! A byte of [`entry`] bits, a byte with the length of the short name, two
//! with the length of the long one (0 for none), the size in 4 bytes, little
//! end first, and the two names: the short one at most [`NAME_MAX`] bytes,
//! **any bytes at all**, the long one at most [`LONG_MAX`] bytes of UTF-8,
//! **any characters at all**. A short name asks for its entry only with
//! [`entry::FINDABLE`]; a long one always does. A piece may hold no entry and
//! still say where to go on.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod client;
#[cfg(feature = "server")]
pub mod list;
#[cfg(feature = "server")]
pub mod pearl;
#[cfg(feature = "server")]
pub mod disk;
#[cfg(feature = "server")]
pub mod save;
#[cfg(feature = "server")]
pub mod server;

use alloc::string::String;
use alloc::vec::Vec;

/// The version `OPEN` names.
pub const VERSION: u64 = 5;

/// The oldest version `ATTACH` takes. A program carries the client it was built with, and its calls (`ATTACH`, `LIST`, `FILE`, `READ`,
/// `CLOSE`) have not changed since this one: what version 5 changed is the shell's.
pub const ATTACH_OLDEST: u64 = 4;
/// The most grants there are at once.
pub const GRANTS: usize = 4;
/// The most folders of one grant.
pub const ROOTS: usize = 4;
/// The most calls to the disk that one request of a program makes.
pub const PROGRAM_READS: u32 = 8192;
/// The longest one request of a program may go on beginning calls to the disk.
pub const PROGRAM_NS: u64 = 10_000_000_000;
/// The least time after a program's request that the next one waits.
pub const PAUSE_NS: u64 = 1_000_000;
/// How long after a request of the shell's no program's begins: its next one
/// is on the way.
pub const SHELL_TURN_NS: u64 = 100_000_000;
/// How long a request that is answered [`Status::Later`] is made again:
/// longer than the longest pause, which is as long as a request can take,
/// [`PROGRAM_NS`] and the one call to the disk that may be running then.
pub const LATER_WAIT_NS: u64 = 65_000_000_000;
#[cfg(feature = "server")]
const _: () = assert!(LATER_WAIT_NS == PROGRAM_NS + nacre_blk::DRIVER_CALL_WAIT_NS + 10_000_000_000);
/// The longest the shell waits for the answer to `UNGRANT`, which it asks
/// again at its next command: it is not to stand still behind a program.
pub const UNGRANT_WAIT_NS: u64 = 2_000_000_000;
/// Bytes of the caller's buffer: what one `READ` gives at most.
pub const BUFFER: usize = 64 << 10;
/// The same in pages of 4 KiB.
pub const PAGES: usize = BUFFER / 4096;
/// The most bytes of a path: more than a line of the shell holds.
pub const MAX_PATH: usize = 1024;
/// The most names in a path.
pub const MAX_DEPTH: usize = 16;
#[cfg(feature = "server")]
const _: () = assert!(MAX_DEPTH == nacre_fat::MAX_DEPTH);
/// The most bytes of a listed short name: `BASE.EXT`.
pub const NAME_MAX: usize = 12;
/// The most bytes of a long name.
pub const LONG_MAX: usize = 765;
#[cfg(feature = "server")]
const _: () = assert!(LONG_MAX == nacre_fat::MAX_LONG);
/// The bytes of a listed entry before its names.
const RECORD: usize = 8;
/// The most entries of one `LIST`: what the buffer holds of the longest.
pub const PIECE: usize = BUFFER / (RECORD + NAME_MAX + LONG_MAX);
/// The largest file that is read.
pub const MAX_FILE: u32 = 64 << 20;
#[cfg(feature = "server")]
const _: () = assert!(MAX_FILE == nacre_fat::MAX_FILE as u32);
/// The most entries of a folder, and so the furthest place to go on from.
pub const MAX_ENTRIES: u32 = 65536;
#[cfg(feature = "server")]
const _: () = assert!(MAX_ENTRIES == nacre_fat::MAX_ENTRIES as u32);
/// "There is no more" in the third word of `LIST`'s answer.
pub const NO_NEXT: u64 = u64::MAX;
/// `usbread` begins no call to its disk for a request this old.
pub const REQUEST_NS: u64 = 45_000_000_000;
/// The longest the shell waits for an answer: [`REQUEST_NS`], the one call to
/// the disk begun just before it, and room.
pub const ANSWER_WAIT_NS: u64 = 100_000_000_000;
#[cfg(feature = "server")]
const _: () = assert!(ANSWER_WAIT_NS > REQUEST_NS + nacre_blk::DRIVER_CALL_WAIT_NS);

/// The file in a volume's root that says Nacre may add files there. Nacre
/// never makes it.
pub const MARKER: &str = "NACRE.RPT";
/// The largest file that is saved to a stick: `usbput` holds it whole.
pub const MAX_SAVE: usize = 4 << 20;
/// The most files of one save.
pub const MAX_SAVES: usize = 16;
/// `usbput` ends when the shell has not gone on with a save for this long.
pub const SAVE_IDLE_NS: u64 = 30_000_000_000;
/// The longest `usbput` may be at one request before it is ended.
pub const SAVE_SILENT_NS: u64 = 150_000_000_000;
/// The longest a `usbput` may run, for all files of a save.
pub const SAVE_TOTAL_NS: u64 = 300_000_000_000;
/// No file is begun or written later than this after `usbput` started: what is
/// written then has all of [`SAVE_SILENT_NS`] before the time is over, and 10 s
/// are for the start. So no write is cut off for the time.
pub const SAVE_LAST_NS: u64 = SAVE_TOTAL_NS - SAVE_SILENT_NS - 10_000_000_000;
/// The longest the shell waits for the answer to `BEGIN` or `COMMIT`: until a
/// `usbput` that does not finish has been ended.
pub const SAVE_WAIT_NS: u64 = SAVE_SILENT_NS + 20_000_000_000;

/// How long the shell waits for the answer to a call.
pub const fn answer_wait_ns(label: u32) -> u64 {
    match label {
        op::BEGIN | op::COMMIT => SAVE_WAIT_NS,
        _ => ANSWER_WAIT_NS,
    }
}

#[cfg(feature = "server")]
/// `name` as a new file on a stick has it, in capitals; `None` if it is not
/// 8.3 of letters and digits, or one Windows keeps for a device.
pub fn save_name(name: &str) -> Option<String> {
    // `A.` would be stored as `A`, which is not what the shell then says.
    (name.len() <= NAME_MAX && !name.ends_with('.') && nacre_fat::new_name_ok(name)).then(|| name.to_ascii_uppercase())
}

/// The bytes of a listed file before its name: its size (4 bytes, little end
/// first) and the length of its name.
const FILE_HEAD: usize = 5;
/// The most bytes of the list `BEGIN` brings.
pub const FILES_MAX: usize = MAX_SAVES * (FILE_HEAD + NAME_MAX);

/// The list of the files of a save, each its name and its size. `None` if there
/// is none, there are over [`MAX_SAVES`], or a name is over [`NAME_MAX`] bytes.
pub fn encode_files(files: &[(String, u32)]) -> Option<Vec<u8>> {
    if files.is_empty() || files.len() > MAX_SAVES {
        return None;
    }
    let mut out = Vec::new();
    for (name, size) in files {
        out.extend_from_slice(&size.to_le_bytes());
        out.push(u8::try_from(name.len()).ok().filter(|&length| usize::from(length) <= NAME_MAX)?);
        out.extend_from_slice(name.as_bytes());
    }
    Some(out)
}

/// The `count` files that are exactly `bytes`, or `None`. Their names are any
/// bytes: [`save_name`] is for the caller to ask.
pub fn decode_files(mut bytes: &[u8], count: u64) -> Option<Vec<(&[u8], u32)>> {
    if count == 0 || count > MAX_SAVES as u64 {
        return None;
    }
    let mut files = Vec::new();
    for _ in 0..count {
        let (&[a, b, c, d, length], rest) = bytes.split_first_chunk::<FILE_HEAD>()?;
        let (name, rest) = rest.split_at_checked(usize::from(length)).filter(|(name, _)| name.len() <= NAME_MAX)?;
        files.push((name, u32::from_le_bytes([a, b, c, d])));
        bytes = rest;
    }
    bytes.is_empty().then_some(files)
}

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
    /// The shell hands folders to a program.
    pub const GRANT: u32 = 6;
    /// And takes them back.
    pub const UNGRANT: u32 = 7;
    /// A program brings its buffer.
    pub const ATTACH: u32 = 8;
    /// The shell has a file for the stick: `usbread` is to make way.
    pub const SAVE: u32 = 9;
    /// Brings the buffer and says what is to be saved, and where.
    pub const BEGIN: u32 = 10;
    /// Bytes of the file whose turn it is.
    pub const PUT: u32 = 11;
    /// Writes that file: the one call that changes the stick.
    pub const COMMIT: u32 = 12;
    /// Gives the save up.
    pub const QUIT: u32 = 13;
    /// The shell asks for the Pearl stick to be made safe to remove, and asks again until it is answered otherwise than `Working`
    /// (`docs/design-pearl-sticks.md` 7.1, (b) 2). No buffer.
    pub const EJECT: u32 = 14;
    /// The shell asks the USB supervisor for the way to the stick of this number (from 0; there is one for now). The answer brings the
    /// capability to call its reader (`Ok`), or the grant on a Pearl volume's file service (`Pearl`), or says why there is neither. No buffer.
    pub const TAKE: u32 = 15;
}

/// Bits of `OPEN`'s second word.
pub mod flag {
    /// The volume was put away cleanly, and says it had no errors.
    pub const CLEAN: u64 = 1;
    /// The volume has the mark that lets a file be saved to it. Said only by a
    /// kernel that saves.
    pub const MARKED: u64 = 2;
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
    BadName = 17, "that is not a name a stick can have";
    /// Nothing of that name, or a folder where a file is meant, or the reverse.
    NotFound = 18, "not found on the stick";
    /// A file over [`MAX_FILE`].
    TooLarge = 19, "the file is larger than 64 MiB";
    /// `READ` before a `FILE` that was answered [`Status::Ok`].
    NoFile = 20, "no file of the stick is open";
    /// A program's request came while the reader had another's to make up for.
    Later = 21, "the stick is busy";
    /// The badge is not one of this `usbread`'s grants.
    NoGrant = 22, "that folder is not handed over any more";
    /// There are [`GRANTS`] already.
    NoRoom = 23, "too many programs hold folders of the stick";
    /// `usbread` and `usbput` are changing places.
    Switching = 24, "the stick is being switched between reading and writing";
    /// No [`MARKER`]. The file is not named here: these words are in kernels
    /// that must not hold its name.
    NotMarked = 25, "the stick is not marked for files to be saved to it";
    /// A program holds folders of the stick, which a save would take away.
    InUse = 26, "a program holds folders of this stick: end it first";
    /// The volume or the drive takes no writes.
    WriteProtected = 27, "the stick takes no writes: is it write-protected?";
    /// It was not put away cleanly, or its FAT copies differ.
    NeedsCheck = 28, "the stick needs a check on another computer before it is written";
    /// No room for the file.
    Full = 29, "the stick is full";
    /// Something has the name, as its short or its long one.
    Exists = 30, "that name is taken on the stick, and nothing there is replaced";
    /// The drive has no flush.
    NoFlush = 31, "this stick cannot confirm that data is stored: use another";
    /// Over [`MAX_SAVE`].
    TooLong = 32, "the file is larger than 4 MiB, the most that is saved to a stick";
    /// The volume is not the one the shell named.
    Changed = 33, "the stick is not the one that was named";
    /// The stick failed after a write was asked for.
    Broken = 34, "the stick failed while it was written";
    /// What was read back differs.
    Mismatch = 35, "what the stick gave back is not what was written: do not trust this stick";
    /// Another save now could turn the stick's port off. The answer's first
    /// word is the minutes until one may be asked for.
    TooOften = 36, "too many saves in a short time: try again later";
    /// Two files of one save have the same name on a stick.
    Twice = 37, "two of the files would have that name on the stick";
    /// It is later than [`SAVE_LAST_NS`].
    OutOfTime = 38, "no time is left: one copy to a stick may take 5 minutes in all";
    /// One Pearl partition: the stick is read through a file service of its own, and the
    /// answer brings the shell a grant on it.
    Pearl = 39, "this stick holds a Pearl volume, which is read through its own file service";
    /// A Pearl partition beside a FAT volume, or a second one: not served.
    Mixed = 40, "this stick has a Pearl partition beside another volume, which is not served";
    /// A Pearl partition whose place is refused (too small, not aligned, lying about the disk) or that the driver would not give a range of.
    PearlBad = 41, "this stick has a Pearl partition whose place is not one that can be served (under 1 MiB, not aligned, or not inside the disk)";
    /// A Pearl partition whose file service could not be started.
    PearlNoService = 42, "this stick has a Pearl partition, and its file service could not be started";
    /// `EJECT`: asked, and not finished.
    Working = 43, "the stick is being made safe to remove";
    /// `EJECT`: the stick may be taken out. The first word is 1 if changes to it were lost.
    Ejected = 44, "the stick can be removed";
    /// `EJECT`: changes to the stick were lost, and it is still served; the next `EJECT` of it ends it all the same.
    EjectLost = 45, "changes to the stick were lost; eject it again to remove it all the same";
    /// `EJECT`: the stick could not be made safe to remove, and is still served.
    NotEjected = 46, "the stick could not be made safe to remove, and is still served";
}

/// The most minutes [`Status::TooOften`] speaks of.
pub const LATER_MAX: u64 = 11;

/// The most bytes of the label a volume has of its own.
pub const LABEL_MAX: usize = 11;
/// The most bytes of a GPT partition's name: 36 characters of UTF-16.
pub const PARTITION_MAX: usize = 108;
/// The bytes of the facts before the two names.
const FACTS: usize = 36;
/// The most bytes of the facts.
pub const FACTS_MAX: usize = FACTS + LABEL_MAX + PARTITION_MAX;

/// What tells one volume from another, as `usbread` found it on the stick
/// (`docs/design-volumes.md` 4). It passes on what is there; the shell names.
///
/// On the wire: the serial (4 bytes, little end first), the bytes of a sector
/// (4), the sectors (8), a byte that is 1 if the partition has a GUID, the
/// length of the label, the length of the partition's name, a 0, the GUID (16,
/// zeros if there is none), the label and the name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The volume's serial number.
    pub serial: u32,
    /// Bytes in one of its sectors.
    pub sector: u32,
    /// Its sectors.
    pub sectors: u64,
    /// The GPT partition's own GUID, on a disk that has one.
    pub guid: Option<[u8; 16]>,
    /// The label the volume has of its own, any bytes; empty for none.
    pub label: Vec<u8>,
    /// The GPT partition's name, any characters; empty for none.
    pub partition: String,
}

impl Facts {
    /// The bytes of the facts, or `None` if a name is too long.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.label.len() > LABEL_MAX || self.partition.len() > PARTITION_MAX {
            return None;
        }
        let mut out = Vec::with_capacity(FACTS + self.label.len() + self.partition.len());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&self.sector.to_le_bytes());
        out.extend_from_slice(&self.sectors.to_le_bytes());
        out.push(u8::from(self.guid.is_some()));
        out.push(self.label.len() as u8);
        out.push(self.partition.len() as u8);
        out.push(0);
        out.extend_from_slice(&self.guid.unwrap_or_default());
        out.extend_from_slice(&self.label);
        out.extend_from_slice(self.partition.as_bytes());
        Some(out)
    }

    /// The facts that are exactly `bytes`, or `None`.
    pub fn decode(bytes: &[u8]) -> Option<Facts> {
        let (head, rest) = bytes.split_first_chunk::<FACTS>()?;
        let serial = u32::from_le_bytes(head[0..4].try_into().ok()?);
        let sector = u32::from_le_bytes(head[4..8].try_into().ok()?);
        let sectors = u64::from_le_bytes(head[8..16].try_into().ok()?);
        let [has_guid, label, partition, zero] = [head[16], head[17], head[18], head[19]];
        let guid: [u8; 16] = head[20..36].try_into().ok()?;
        if !matches!(sector, 512 | 1024 | 2048 | 4096) || has_guid > 1 || zero != 0 || (has_guid == 0 && guid != [0; 16]) {
            return None;
        }
        let (label, partition) = (usize::from(label), usize::from(partition));
        if label > LABEL_MAX || partition > PARTITION_MAX || rest.len() != label + partition {
            return None;
        }
        let (label, partition) = rest.split_at(label);
        Some(Facts {
            serial,
            sector,
            sectors,
            guid: (has_guid == 1).then_some(guid),
            label: label.to_vec(),
            partition: core::str::from_utf8(partition).ok()?.into(),
        })
    }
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
        if part.is_empty() || part.len() > LONG_MAX || names.len() == MAX_DEPTH {
            return None;
        }
        names.push(core::str::from_utf8(part).ok()?);
    }
    Some(names)
}

/// One listed file or folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    bytes: [u8; NAME_MAX],
    length: u8,
    long: Option<String>,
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
        Some(Entry { bytes, length: name.len() as u8, long: None, size, folder, findable })
    }

    /// The same with a long name; `None` if it is empty or over [`LONG_MAX`]
    /// bytes.
    pub fn with_long(mut self, long: &str) -> Option<Entry> {
        if long.is_empty() || long.len() > LONG_MAX {
            return None;
        }
        self.long = Some(long.into());
        Some(self)
    }

    /// The long name, if it has one: escape it before printing.
    pub fn long_name(&self) -> Option<&str> {
        self.long.as_deref()
    }

    /// `BASE.EXT` or `BASE`, any bytes at all: escape them before printing.
    pub fn name(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }

    /// Puts the entry at the end of `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let bits = if self.folder { entry::FOLDER } else { 0 } | if self.findable { entry::FINDABLE } else { 0 };
        let long = self.long.as_deref().unwrap_or("").as_bytes();
        out.push(bits);
        out.push(self.length);
        out.extend_from_slice(&(long.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(self.name());
        out.extend_from_slice(long);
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
        let [bits, length, low, high, size @ ..] = *head;
        if bits & !(entry::FOLDER | entry::FINDABLE) != 0 {
            return None;
        }
        let (name, rest) = rest.split_at_checked(usize::from(length))?;
        let (long, rest) = rest.split_at_checked(usize::from(u16::from_le_bytes([low, high])))?;
        let folder = bits & entry::FOLDER != 0;
        let mut listed = Entry::new(name, u32::from_le_bytes(size), folder, bits & entry::FINDABLE != 0)?;
        if !long.is_empty() {
            listed = listed.with_long(core::str::from_utf8(long).ok()?)?;
        }
        entries.push(listed);
        bytes = rest;
    }
    bytes.is_empty().then_some(entries)
}

/// The name a person meant: `\u{…}`, as a character the screen cannot show is
/// listed, stands for that character. No name has a `\`, so any other use of
/// one is not a name: `None`.
pub fn typed(path: &str) -> Option<String> {
    let mut name = String::new();
    let mut rest = path;
    while let Some((before, after)) = rest.split_once('\\') {
        name.push_str(before);
        let (hex, after) = after.strip_prefix("u{")?.split_once('}')?;
        if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let character = char::from_u32(u32::from_str_radix(hex, 16).ok()?)?;
        // Not one that would cut the path.
        if character == '/' {
            return None;
        }
        name.push(character);
        rest = after;
    }
    name.push_str(rest);
    Some(name)
}

/// The names a command has listed, so that what it says of a later one does
/// not ask for an earlier one.
#[cfg(feature = "server")]
#[derive(Default)]
pub struct Seen {
    /// Every name, short or long, and the short ones alone.
    names: Vec<u64>,
    shorts: Vec<u64>,
}

/// What an entry's names are to those listed before it.
#[cfg(feature = "server")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Like {
    /// The name it is listed as may ask for another entry: it looks like an
    /// earlier name, or it is a long name with a space that another entry,
    /// listed before or after, could have as its short one. Its short name is
    /// to be said.
    pub unsure: bool,
    /// An earlier entry has its short name, which therefore does not ask for
    /// this one.
    pub taken: bool,
}

#[cfg(feature = "server")]
impl Seen {
    /// Takes `entry`'s names, apart from the case of letters.
    pub fn take(&mut self, entry: &Entry) -> Like {
        // FNV-1a: two names of one hash only get a mark too many.
        let hash = |name: &[u8]| {
            name.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
                (hash ^ u64::from(byte.to_ascii_lowercase())).wrapping_mul(0x100_0000_01b3)
            })
        };
        let long = entry.long_name().map(|name| hash(name.as_bytes()));
        let short = hash(entry.name());
        let spaced = entry.long_name().is_some_and(|name| name.contains(' ') && nacre_fat::is_short_name(name));
        let like = Like {
            unsure: spaced || self.names.contains(&long.unwrap_or(short)),
            taken: self.shorts.contains(&short),
        };
        self.names.extend(long);
        self.names.push(short);
        self.shorts.push(short);
        like
    }
}
