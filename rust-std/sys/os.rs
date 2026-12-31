//! What a program takes from its start block beyond what `std` gives it
//! (docs/plan-rust-std.md, S1). It names what the parent put in the program's
//! capability table, and gives no right the program does not already have.
#![unstable(feature = "nacre_ext", issue = "none")]

// `sys` gives out what its platform layer has (`pub use pal::*`).
use crate::sys::start;
use crate::sys::sys::started;

/// What a handle names, as `start::kind` numbers it.
pub mod kind {
    /// A file handed over to be read: a memory object holding its length, as
    /// eight little-endian bytes, and then its bytes.
    pub const FILE: u32 = 3;
}
const _: () = assert!(kind::FILE == start::kind::FILE);

/// Where a handle is in the program's capability table, and what may be done
/// with it (`abi::rights`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle {
    pub slot: u64,
    pub rights: u32,
}

/// The handle the parent gave of this kind under this name, if it did. Both are
/// asked: a name is of a path for some kinds, and a path may spell any name.
pub fn handle(kind: u32, name: &str) -> Option<Handle> {
    started()?.handles().find(|h| h.kind == kind && h.name == name).map(|h| Handle { slot: h.slot, rights: h.rights })
}
