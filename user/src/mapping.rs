//! The addresses a program maps at by choice of its own: queues, registers,
//! buffers, more threads' stacks (`docs/design-aslr.md`, stage 3). Each is an
//! [`Spot`], an offset from a base that is random for each program started, so
//! none of them is known beforehand. The offsets are the layout, set here and
//! there as constants, and keep the windows of one program apart.
//!
//! The base is what the parent drew (`aslr.rs`), or, for a program that was
//! told nothing, [`Base::DEFAULT`]: a machine or build with no random places,
//! and children of a program with no seed.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use loader::place::{WINDOWS, WINDOWS_SPAN};
use loader::Limits;

/// This program's base; 0 is the default.
static BASE: AtomicU64 = AtomicU64::new(0);
/// An address was taken: the base can no longer change.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// Where a program's windows start: this program's, or a child's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Base(u64);

impl Base {
    pub const DEFAULT: Base = Base(Limits::NACRE.user_base + WINDOWS.0);

    pub(crate) fn new(address: u64) -> Base {
        Base(address)
    }

    fn own() -> Base {
        TAKEN.store(true, Relaxed);
        match BASE.load(Relaxed) {
            0 => Base::DEFAULT,
            address => Base(address),
        }
    }
}

/// Takes `base` for this program's own, before any address is taken from it.
pub(crate) fn set_base(base: Base) {
    assert!(!TAKEN.load(Relaxed), "a window was taken before its base was known");
    BASE.store(base.0, Relaxed);
}

/// A place in a program's windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot(usize);

impl Spot {
    pub const fn new(offset: usize) -> Spot {
        assert!((offset as u64) < WINDOWS_SPAN);
        Spot(offset)
    }

    /// The place `bytes` after this one.
    pub const fn plus(self, bytes: usize) -> Spot {
        Spot::new(self.0 + bytes)
    }

    /// From the base: for what is checked when the program is built.
    pub const fn offset(self) -> usize {
        self.0
    }

    /// The address here, in this program.
    pub fn here(self) -> usize {
        Base::own().0 as usize + self.0
    }

    /// The address this place has in a program whose base is `base`: for what
    /// a parent maps into a child (`spawn::child_base`).
    pub fn in_child(self, base: Base) -> usize {
        base.0 as usize + self.0
    }
}
