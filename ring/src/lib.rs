//! The ring protocol of docs/ipc.md section 4.8: a header page, a submission
//! and a completion ring of 64-byte descriptors, buffer pools, and doorbell
//! suppression, over shared memory and a way to sleep and wake.
//!
//! The other side may be hostile and rewrite the memory at any moment. Every
//! value read from it is copied out once and then checked, and a bad value is
//! reported as a `ProtocolError`; nothing here panics or reads outside the
//! regions it was given on account of what the peer wrote. The only `unsafe`
//! is in `access` and `mem`.
#![no_std]
#![deny(unsafe_code)]

mod access;
mod descriptor;
mod doorbell;
pub mod mem;
mod pool;
mod ring;

#[cfg(all(test, loom))]
mod loom_tests;
#[cfg(test)]
mod tests;

pub use access::{Access, Plain};
#[cfg(target_os = "none")]
pub use access::Guarded;
pub use descriptor::Descriptor;
pub use doorbell::{Bell, Stats, Words, publish, wait_until};
pub use mem::Region;
pub use pool::{Pool, Pools, POOLS};
pub use ring::{Client, Geometry, Server, init};

/// What the other side did wrong, or what the memory we were given cannot hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The header is missing, is of another version, or holds sizes that are
    /// not powers of two, are too big, or do not fit the region.
    Header,
    /// An index claims more entries are in flight than the ring holds.
    Index,
    /// A descriptor names a buffer outside its pool, or a pool that is not there.
    Buffer,
    /// The caller's output buffer is smaller than the data.
    OutputTooSmall,
    /// The memory is misaligned or too small for what was asked of it.
    Region,
    /// A guarded access faulted: the bytes were not there to read or write.
    /// The host implementation does not return this.
    Lost,
}

/// Either the peer broke the protocol or the doorbell failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    Protocol(ProtocolError),
    Bell(E),
}

impl<E> From<ProtocolError> for Error<E> {
    fn from(error: ProtocolError) -> Self {
        Error::Protocol(error)
    }
}

/// The words both sides update, each on its own 64-byte line so that one side's
/// stores do not pull the other's line back and forth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// Written by the client: how many descriptors it has submitted.
    SubmitHead,
    /// Written by the server: how many it has taken.
    SubmitTail,
    /// Written by the server: how many completions it has posted.
    CompleteHead,
    /// Written by the client: how many it has taken.
    CompleteTail,
    /// Set by the server before it sleeps; the client clears it and signals.
    ServerWake,
    /// The same, the other way.
    ClientWake,
}

impl Word {
    pub const fn offset(self) -> usize {
        64 * match self {
            Word::SubmitHead => 1,
            Word::SubmitTail => 2,
            Word::CompleteHead => 3,
            Word::CompleteTail => 4,
            Word::ServerWake => 5,
            Word::ClientWake => 6,
        }
    }
}
