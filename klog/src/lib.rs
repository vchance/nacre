//! The ring the kernel keeps its own log lines in, and how the shell's `log`
//! reads it (docs/terminal.md, "The kernel's log").
//!
//! The kernel is the one writer, from any core and any context: early boot, an
//! interrupt, a panic. A reader is a program that has the ring's pages mapped
//! read-only, and reads while the kernel writes. Neither takes a lock or waits.
//!
//! The ring is [`Ring`]: a page with the number of bytes ever logged, and then
//! whole pages of slots, two bytes each. Byte `i` of the log goes to slot
//! `i % N`, as one atomic store of the byte and a **tag** that says which time
//! round the ring it is of (`lap % 255 + 1`, so that 0 is a slot never
//! written). A writer reserves its bytes' places by one atomic addition, then
//! stores them. So a reader of byte `i` finds in its slot
//!
//! * the tag of `i`: the byte, whole, since byte and tag are one store;
//! * any other: the byte is not there. It is still being written, or has been
//!   written over by a later one.
//!
//! A writer that stopped for 255 times round the ring (4 MiB of log with 16,384
//! slots) between its two steps could be taken for a current one; nothing
//! worse than a wrong character follows. A writer delayed between the two steps
//! for one time round or more may also store its old byte over a newer one:
//! the slot then has the old tag, and the newer byte stays `?`. All accesses
//! are relaxed: no byte says anything about other memory.
#![no_std]
#![forbid(unsafe_code)]

mod reader;
pub use reader::Reader;

#[cfg(loom)]
use loom::sync::atomic::{AtomicU16, AtomicU64, Ordering::Relaxed};
#[cfg(not(loom))]
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering::Relaxed};

/// The bytes of the header's page: where the slots start.
pub const HEADER: usize = 4096;

/// The first page. Only these two words are ever written in it.
// The loom model's atomics are large, and aligned so they overflow its stacks;
// the layout is what a reader of the kernel's pages relies on.
#[cfg_attr(not(loom), repr(C, align(4096)))]
pub struct Header {
    /// Bytes ever logged, or reserved and about to be.
    pub head: AtomicU64,
    /// How many slots follow; 0 until the kernel hands the ring out.
    pub slots: AtomicU64,
}

/// Whole pages, and nothing but the ring in them.
#[cfg_attr(not(loom), repr(C, align(4096)))]
pub struct Ring<const N: usize> {
    header: Header,
    slots: [AtomicU16; N],
}

fn tag(index: u64, slots: usize) -> u16 {
    (index / slots as u64 % 255) as u16 + 1
}

#[cfg(not(loom))]
impl<const N: usize> Ring<N> {
    /// All zeroes, so that a static one is in the zeroed memory of an image.
    pub const fn new() -> Self {
        Ring {
            header: Header { head: AtomicU64::new(0), slots: AtomicU64::new(0) },
            slots: [const { AtomicU16::new(0) }; N],
        }
    }
}

#[cfg(not(loom))]
impl<const N: usize> Default for Ring<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(loom)]
impl<const N: usize> Ring<N> {
    pub fn new() -> Self {
        Ring {
            header: Header { head: AtomicU64::new(0), slots: AtomicU64::new(0) },
            slots: core::array::from_fn(|_| AtomicU16::new(0)),
        }
    }
}

impl<const N: usize> Ring<N> {
    /// Logs `bytes`, and returns the place of the first in the log. Their
    /// places follow one another, whoever else writes.
    pub fn push(&self, bytes: &[u8]) -> u64 {
        let first = self.header.head.fetch_add(bytes.len() as u64, Relaxed);
        for (index, &byte) in (first..).zip(bytes) {
            let value = tag(index, N) << 8 | u16::from(byte);
            self.slots[(index % N as u64) as usize].store(value, Relaxed);
        }
        first
    }

    /// Says in the header how many slots there are, for a reader of the pages.
    pub fn publish(&self) {
        self.header.slots.store(N as u64, Relaxed);
    }

    pub fn view(&self) -> View<'_> {
        View { head: &self.header.head, slots: &self.slots }
    }
}

/// A ring as a reader has it.
#[derive(Clone, Copy)]
pub struct View<'a> {
    head: &'a AtomicU64,
    slots: &'a [AtomicU16],
}

impl<'a> View<'a> {
    /// Of a header and the slots it says follow it; `slots` is not empty.
    pub fn new(header: &'a Header, slots: &'a [AtomicU16]) -> Self {
        View { head: &header.head, slots }
    }

    /// Bytes ever logged.
    pub fn head(&self) -> u64 {
        self.head.load(Relaxed)
    }

    /// The place of the oldest byte the ring still has room for.
    pub fn oldest(&self) -> u64 {
        self.head().saturating_sub(self.slots.len() as u64)
    }

    /// Byte `index` of the log, if its slot holds it.
    pub fn get(&self, index: u64) -> Option<u8> {
        let n = self.slots.len();
        let value = self.slots.get((index % n.max(1) as u64) as usize)?.load(Relaxed);
        (value >> 8 == tag(index, n)).then_some(value as u8)
    }
}
