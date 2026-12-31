//! `REPORT`, the interface of the program `usbfat`, and what is done with a
//! report (`docs/design-usb.md` 4.2 (4), 5.2, 6.4, 6.5).
//!
//! A sender opens a name, appends text and finishes. The text is kept in
//! memory until it is finished, so a sender that dies in the middle leaves no
//! file. Only then is it written, as a **new** file in the root of the one
//! FAT32 volume that has [`MARKER`] in its root, and `usbfat` says it is saved
//! only after the last flush and after reading it back.
//!
//! Everything a sender says is untrusted: lengths are bounded, and the text
//! may hold printable ASCII, tabs and line ends, nothing else. None of the
//! text ever goes to a log.
//!
//! # The messages
//!
//! One `CALL` each. The answer's label is a [`Status`].
//!
//! | Label | Words | From |
//! |---|---|---|
//! | [`op::OPEN`] | length of the name, the name in words 1 and 2 | anyone |
//! | [`op::APPEND`] | length (1 to [`CHUNK`]), the bytes in words 1 to 3 | the badge that opened |
//! | [`op::FINISH`] | none. Saved: length of the name, the name in words 1 and 2, bytes in word 3 | the badge that opened |
//! | [`op::DROP`] | a badge | [`SUPERVISOR_BADGE`] |
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod client;
pub mod hist;
mod inbox;
mod look;
mod name;
mod nvme;
pub mod put;
mod rt;
mod save;
mod session;

pub use client::{send, Refused};
pub use inbox::{Inbox, Server};
pub use look::{end, keep, left_out, marked, not_saved, Identity, Marked, Marks, NotChosen, Same, CUT, END};
pub use name::{Name, MAX_NAME};
pub use nvme::{nvme_report, Lines, Look, Wrong, AT_LIMIT};
pub use rt::rt_report;
pub use save::{choose, save, Disk, Why, MARKER, MAX_CLASHES, MAX_NAMES, MAX_PARTITIONS};
pub use session::{Session, Wire};

/// The most bytes of one report.
pub const MAX_REPORT: usize = 256 * 1024;
/// The most bytes of text one `APPEND` carries.
pub const CHUNK: usize = 24;
/// A report nobody has added to for this long is given up when another sender
/// asks to open one.
pub const IDLE_NS: u64 = 60_000_000_000;
/// The longest a report may take, from the first `OPEN` of its badge. Opening
/// again does not start the time again; only a `FINISH` does.
pub const TOTAL_NS: u64 = 180_000_000_000;
/// The most reports of one badge that one `usbfat` takes: between two starts of
/// it, which is each time its stick is put in or its driver started again, and
/// not for a whole boot. Root's are not counted.
pub const MAX_REPORTS: u32 = 16;
/// The most of all badges together, root's aside.
pub const MAX_ALL_REPORTS: u32 = 64;
/// What the name of a report must begin with, unless it is root's: a space of
/// names that no system reads as its settings when it starts.
pub const SENDER_PREFIX: &str = "NR";
/// The most badges whose unfinished report is timed.
pub const MAX_WAITING: usize = 32;
/// The badge of the root task's capability, which alone may [`op::DROP`].
pub const SUPERVISOR_BADGE: u64 = 1;

/// The labels of the calls.
pub mod op {
    /// Begins a report under a name.
    pub const OPEN: u32 = 1;
    /// Adds text.
    pub const APPEND: u32 = 2;
    /// Writes the report to the stick.
    pub const FINISH: u32 = 3;
    /// Gives up the report of a sender that has ended.
    pub const DROP: u32 = 4;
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
    /// Done; for `FINISH`, the report is on the stick.
    Ok = 0, "done";
    /// Not a message of this interface.
    Invalid = 1, "the request was not understood";
    /// Another sender's report is open.
    Busy = 2, "another report is being written: try again shortly";
    /// Nothing is open under this badge.
    NotOpen = 3, "no report is open: start it again";
    /// The name is not one a new file can have.
    BadName = 4, "the name must be 8 letters or digits at most and end in .TXT, and a program's must begin with NR";
    /// The report is over [`MAX_REPORT`]; it is given up.
    TooLong = 5, "the report is longer than 256 KiB and was given up";
    /// The text holds a byte that is not allowed; it is given up.
    BadText = 6, "the report holds characters other than plain text and was given up";
    /// No volume has [`MARKER`].
    NoStick = 7, "no stick for reports: make an empty file NACRE.RPT in the root of a FAT32 stick";
    /// More than one volume has [`MARKER`].
    Several = 8, "more than one volume has NACRE.RPT: leave only one";
    /// The volume is dirty or damaged.
    NeedsCheck = 9, "this stick needs a check on another computer";
    /// No room.
    Full = 10, "the stick is full: delete some files on it";
    /// The volume takes no writes.
    ReadOnly = 11, "the stick takes no writes: is it write-protected?";
    /// The stick did not read, write or flush.
    Failed = 12, "the stick failed: the report is not on it";
    /// What was read back differs.
    Mismatch = 13, "what the stick gave back is not what was written: do not trust this stick";
    /// Every name tried is taken.
    NoName = 14, "every name for this report is taken: move old reports off the stick";
    /// The stick cannot be made to store what it was given.
    NoFlush = 15, "this stick cannot confirm that data is stored: use another";
    /// [`MARKER`] is on an EFI system partition only.
    BootStick = 16, "this is a boot stick: use another";
    /// Over [`TOTAL_NS`] since its first `OPEN`.
    TooSlow = 17, "the report took too long and was given up: no more from this program until the stick is put in again";
    /// [`MAX_REPORTS`] have been finished.
    TooMany = 18, "no more reports are taken until the stick is taken out and put in again";
    /// The stick failed after something was written to it.
    Broken = 19, "the stick failed while being written: the report may not be on it, and it now needs a check on another computer";
    /// `FINISH` was not answered. Only a sender's own side says this.
    Unknown = 20, "no answer: the report may or may not be on the stick, which may need a check on another computer";
}
