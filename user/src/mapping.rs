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

/// A place in a program's windows: where it starts, and the bytes set aside
/// from there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    offset: usize,
    size: usize,
}

impl Spot {
    pub const fn new(offset: usize, size: usize) -> Spot {
        assert!(size > 0 && offset as u64 + size as u64 <= WINDOWS_SPAN, "a spot past the windows");
        Spot { offset, size }
    }

    /// `size` bytes just after this one.
    pub const fn after(self, size: usize) -> Spot {
        Spot::new(self.offset + self.size, size)
    }

    /// From the base: for what is checked when the program is built.
    pub const fn offset(self) -> usize {
        self.offset
    }

    /// Where it is in this program, to map there.
    pub fn at(self) -> Addr {
        Addr(Base::own().0 as usize + self.offset)
    }

    /// The same, as a number: for pointers into what is mapped there.
    pub fn here(self) -> usize {
        self.at().get()
    }

    /// Where it is in a program whose base is `base`: for what a parent maps
    /// into a child (`spawn::child_base`).
    pub fn in_child(self, base: Base) -> Addr {
        Addr(base.0 as usize + self.offset)
    }
}

/// Whether no two of `spots` share an address.
pub const fn apart(spots: &[Spot]) -> bool {
    let mut i = 0;
    while i < spots.len() {
        let mut j = i + 1;
        while j < spots.len() {
            let (a, b) = (spots[i], spots[j]);
            if a.offset < b.offset + b.size && b.offset < a.offset + a.size {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}

/// An address to map at. `map`, `map_into`, `map_with_notice` and
/// `pager::create` take nothing else, so a number written in a program is not
/// one by mistake: it comes from a [`Spot`], or says that it does not with
/// [`Addr::fixed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Addr(usize);

impl Addr {
    /// An address that is no spot: what a loader worked out, what a heap goes
    /// on from, a test of the kernel's limits. `scripts/check-addresses.py`
    /// lists the files that may say this.
    pub const fn fixed(address: usize) -> Addr {
        Addr(address)
    }

    pub const fn get(self) -> usize {
        self.0
    }
}

impl core::ops::Add<usize> for Addr {
    type Output = Addr;

    fn add(self, bytes: usize) -> Addr {
        Addr(self.0 + bytes)
    }
}
