//! Random bytes from the kernel's generator (`docs/entropy-and-time.md`),
//! through an entropy capability.
//!
//! The kernel hands out 32 bytes a call, in registers; `fill` makes as many
//! calls as a buffer needs. By default bytes are given only once the
//! generator has been seeded from a source the kernel trusts: before that
//! `fill` answers `Error::NotReady` and writes nothing, and never waits. A
//! machine with no such source stays that way until a driver adds one.
//! `fill_weak` gives bytes regardless and says whether they were weak: for
//! uses where predictable is better than nothing (shuffling a hash table),
//! never for keys.

use abi::entropy::{ALLOW_WEAK, BYTES, CREDIT_SHIFT, quality};
use abi::{call, status};

use crate::{Error, check, syscall8};

mod fill;

/// What the generator has been fed (`abi::entropy::quality`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quality(pub u64);

impl Quality {
    /// Whether the bytes that came with this are fit for keys.
    pub fn seeded(self) -> bool {
        self.0 & quality::SEEDED != 0
    }
}

/// One call: 32 bytes, or why not.
fn read(entropy: u64, flags: u64) -> Result<([u8; BYTES], Quality), (Error, Quality)> {
    let [status, word, words @ ..] = syscall8(call::ENTROPY_READ, [entropy, flags, 0, 0, 0, 0, 0, 0]);
    check(status).map_err(|error| (error, Quality(word)))?;
    let mut bytes = [0; BYTES];
    for (chunk, word) in bytes.chunks_exact_mut(8).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    Ok((bytes, Quality(word)))
}

fn fill_with(entropy: u64, flags: u64, out: &mut [u8]) -> Result<Quality, Error> {
    // The first call says whether there will be bytes, before any is written.
    fill::fill_from(out, || read(entropy, flags).map(|(bytes, quality)| (bytes, quality.0)).map_err(|(error, _)| error))
        .map(Quality)
}

/// Fills `out` with random bytes fit for keys. `NotReady`, with `out`
/// untouched, if the generator is not seeded; `quality` then says what it has.
pub fn fill(entropy: u64, out: &mut [u8]) -> Result<Quality, Error> {
    fill_with(entropy, 0, out)
}

/// Fills `out` whether or not the generator is seeded; the answer says which:
/// it is seeded only if every byte of `out` came from a seeded generator. If
/// the generator was seeded part way through, the buffer is weak.
pub fn fill_weak(entropy: u64, out: &mut [u8]) -> Result<Quality, Error> {
    fill_with(entropy, ALLOW_WEAK, out)
}

/// What the generator has been fed so far, without taking bytes a caller
/// would use: one call, whose bytes are dropped.
pub fn quality(entropy: u64) -> Result<Quality, Error> {
    match read(entropy, 0) {
        Ok((_, quality)) => Ok(quality),
        Err((Error::NotReady, quality)) => Ok(quality),
        Err((error, _)) => Err(error),
    }
}

/// Mixes `bytes` into the kernel's pool, vouching for `credit` bits of
/// entropy in all of them: 0 unless the caller is the driver of a hardware
/// generator and holds the control right. Needs the write right.
/// `Invalid`, with nothing mixed, for more credit than eight bits a byte.
pub fn add(entropy: u64, bytes: &[u8], credit: u64) -> Result<(), Error> {
    if credit > 8 * bytes.len() as u64 {
        return Err(Error::Invalid);
    }
    let mut left = credit;
    // Nothing to add is still one call, of no bytes: the kernel checks the
    // capability and its rights whatever the length.
    let none: &[u8] = &[];
    let chunks = bytes.chunks(BYTES).chain(bytes.is_empty().then_some(none));
    for chunk in chunks {
        // Each call carries as much of the credit as its bytes can.
        let share = left.min(8 * chunk.len() as u64);
        left -= share;
        let mut words = [0u64; 4];
        let mut padded = [0u8; BYTES];
        padded[..chunk.len()].copy_from_slice(chunk);
        for (word, eight) in words.iter_mut().zip(padded.chunks_exact(8)) {
            *word = u64::from_le_bytes(eight.try_into().expect("8 bytes"));
        }
        let what = chunk.len() as u64 | share << CREDIT_SHIFT;
        let [status, ..] =
            syscall8(call::ENTROPY_ADD, [entropy, what, words[0], words[1], words[2], words[3], 0, 0]);
        debug_assert!(status != status::NOT_READY);
        check(status)?;
    }
    Ok(())
}
