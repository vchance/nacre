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

    #[doc(hidden)]
    pub fn new(address: u64) -> Base {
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
    /// `SIZE` bytes from `OFFSET`: written `spot!(offset, size)`. Both are
    /// constants of the program's text, so no spot is made from a number
    /// worked out while it runs, and one past the windows fails the build.
    pub const fn new<const OFFSET: usize, const SIZE: usize>() -> Spot {
        const { assert!(SIZE > 0 && OFFSET as u64 + SIZE as u64 <= WINDOWS_SPAN, "a spot past the windows") };
        Spot { offset: OFFSET, size: SIZE }
    }

    /// `SIZE` bytes just after this one.
    pub const fn after<const SIZE: usize>(self) -> Spot {
        let offset = self.offset + self.size;
        assert!(SIZE > 0 && offset as u64 + SIZE as u64 <= WINDOWS_SPAN, "a spot past the windows");
        Spot { offset, size: SIZE }
    }

    /// The bytes set aside: for a reader that must not be given more than fits.
    pub const fn size(self) -> usize {
        self.size
    }

    /// From the base: for what is checked when the program is built.
    pub const fn offset(self) -> usize {
        self.offset
    }

    /// The `bytes` from `offset` of this spot, to map there: what is mapped,
    /// which must lie inside the spot (the program ends if it does not).
    #[track_caller]
    pub fn part(self, offset: usize, bytes: usize) -> Addr {
        self.in_child_part(Base::own(), offset, bytes)
    }

    /// The first `bytes` of this spot.
    #[track_caller]
    pub fn at(self, bytes: usize) -> Addr {
        self.part(0, bytes)
    }

    /// Where it starts, as a number: for pointers into what is mapped there.
    pub fn here(self) -> usize {
        Base::own().0 as usize + self.offset
    }

    /// The first `bytes` of it in a program whose base is `base`: for what a
    /// parent maps into a child (`spawn::child_base`).
    #[track_caller]
    pub fn in_child(self, base: Base, bytes: usize) -> Addr {
        self.in_child_part(base, 0, bytes)
    }

    #[track_caller]
    fn in_child_part(self, base: Base, offset: usize, bytes: usize) -> Addr {
        // What is mapped is whole pages.
        let inside = bytes.checked_next_multiple_of(4096).is_some_and(|pages| offset <= self.size && pages <= self.size - offset);
        assert!(inside, "a mapping past its spot");
        Addr(base.0 as usize + self.offset + offset)
    }
}

/// A [`Spot`] of `size` bytes at `offset` from the base.
#[macro_export]
macro_rules! spot {
    ($offset:expr, $size:expr) => {
        $crate::mapping::Spot::new::<{ $offset }, { $size }>()
    };
}

/// Whether no two of the spots in `lists` share an address. A program names in
/// one call every spot it maps at, its own and those of the library it uses
/// (each module's `SPOTS`).
pub const fn apart(lists: &[&[Spot]]) -> bool {
    let (mut i, mut a) = (0, 0);
    while i < lists.len() {
        while a < lists[i].len() {
            let x = lists[i][a];
            let (mut j, mut b) = (i, a + 1);
            while j < lists.len() {
                while b < lists[j].len() {
                    let y = lists[j][b];
                    if x.offset < y.offset + y.size && y.offset < x.offset + x.size {
                        return false;
                    }
                    b += 1;
                }
                (j, b) = (j + 1, 0);
            }
            a += 1;
        }
        (i, a) = (i + 1, 0);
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
