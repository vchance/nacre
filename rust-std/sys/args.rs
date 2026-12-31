//! The arguments, from the start block.

pub use super::common::Args;
use crate::ffi::OsString;
use crate::sys::pal::sys::started;

pub fn args() -> Args {
    let args = match started() {
        // SAFETY: an `OsString` here is bytes, and any bytes are one.
        Some(start) => start.args().map(|a| unsafe { OsString::from_encoded_bytes_unchecked(a.to_vec()) }).collect(),
        None => Vec::new(),
    };
    Args::new(args)
}
