//! The parts of the C library that decide something, with no `unsafe` and
//! tested on the host (`docs/design-posix.md` 9): the calendar, `strftime`,
//! which of the files a program was handed a path names, and what its
//! descriptors do with them. All times are
//! UTC: there is no time zone.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod errno;
pub mod files;
pub mod notes;
pub mod path;
pub mod time;
