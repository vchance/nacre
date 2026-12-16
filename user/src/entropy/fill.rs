//! The loop of `fill` and `fill_weak`, apart from the system call: how a
//! buffer is filled 32 bytes a call, and what quality the whole of it has.
//!
//! This file uses nothing of the library but `abi`, so that the host tests of
//! `nacre-core` can include it (`core/src/tests/services.rs`) and run it
//! against a kernel that is seeded part way through.

use abi::entropy::{BYTES, quality};

/// Fills `out` from `read`, one call for each 32 bytes or part of them (and
/// one call for an empty buffer, so that the capability is always checked), and
/// gives the quality word of the whole buffer: every source any call named,
/// and `SEEDED` only if every call had it. A buffer whose first part was
/// given before the generator was seeded is weak, whatever the last call
/// said. The first error ends it.
pub fn fill_from<E>(
    out: &mut [u8],
    mut read: impl FnMut() -> Result<([u8; BYTES], u64), E>,
) -> Result<u64, E> {
    if out.is_empty() {
        // Still one call, whose bytes are dropped: an empty buffer is not a
        // way to be told "seeded" by a capability that is none, or by a
        // generator that is not.
        return read().map(|(_, word)| word);
    }
    let mut sources = 0;
    let mut seeded = quality::SEEDED;
    for chunk in out.chunks_mut(BYTES) {
        let (bytes, word) = read()?;
        chunk.copy_from_slice(&bytes[..chunk.len()]);
        sources |= word & !quality::SEEDED;
        seeded &= word;
    }
    Ok(sources | seeded)
}
