//! The file service over a drive that returns damaged data: the `files`
//! target, its drive and its model, with damage (see `files.rs`).
//!
//! Run with `cargo +nightly fuzz run files_damage` from the repository root.
#![no_main]

#[path = "files.rs"]
mod files;
