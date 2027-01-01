//! The working folder: there is none (`posix-logic/src/path.rs`: a path without a
//! `/` at its start is read from the top), so it is `/` and it does not change.
//! A file is reached only through what the run handed over; `/tmp` is where a
//! program that wants a temporary file looks, and is there only if the run gave it.

use crate::io;
use crate::path::{Path, PathBuf};
use crate::sys::pal::unsupported;

pub fn getcwd() -> io::Result<PathBuf> {
    Ok(PathBuf::from("/"))
}

pub fn chdir(_: &Path) -> io::Result<()> {
    unsupported()
}

pub fn temp_dir() -> PathBuf {
    PathBuf::from("/tmp")
}
