//! A driver's windows: memory or registers that a device shares, reached by
//! one volatile access at a time. `vnet`, `igb` and `xhci` use it.

use crate::mapping::Addr;
use crate::{allocate, map};

const PAGE: usize = 4096;

/// A window of this program's address space that the device shares or
/// answers from: the BAR, or a queue's memory. Every access is one volatile
/// load or store, bounds and alignment checked against the window, so the
/// `unsafe` is in this type alone and its one contract is the constructor's.
/// Nothing read through it is trusted before `nacre_virtio::net` has checked
/// it.
#[derive(Clone, Copy)]
pub struct Mapped {
    base: usize,
    len: usize,
}

impl Mapped {
    /// # Safety
    /// `base..base + len` must be mapped in this program, readable and
    /// writable, and stay mapped for as long as any copy of the handle is
    /// used (device registers, or memory the device may write at any time).
    pub unsafe fn new(base: usize, len: usize) -> Mapped {
        Mapped { base, len }
    }

    /// The part of the window at `offset`, `length` bytes. A part that does
    /// not fit is a bug of this program (the layout was checked).
    pub fn part(&self, offset: usize, length: usize) -> Mapped {
        assert!(offset.checked_add(length).is_some_and(|end| end <= self.len));
        Mapped { base: self.base + offset, len: length }
    }

    /// The address of `size` bytes at `offset`, aligned to `size`.
    fn at(&self, offset: usize, size: usize) -> usize {
        assert!(offset.checked_add(size).is_some_and(|end| end <= self.len), "access outside the window");
        let at = self.base + offset;
        assert!(at % size == 0, "unaligned access");
        at
    }

    pub fn read32(&self, offset: usize) -> u32 {
        // SAFETY: `at` is 4 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 4) as *const u32).read_volatile() }
    }

    pub fn read16(&self, offset: usize) -> u16 {
        // SAFETY: `at` is 2 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 2) as *const u16).read_volatile() }
    }

    pub fn read8(&self, offset: usize) -> u8 {
        // SAFETY: `at` is 1 byte inside the window `new` vouched for.
        unsafe { (self.at(offset, 1) as *const u8).read_volatile() }
    }

    pub fn write32(&self, offset: usize, value: u32) {
        // SAFETY: `at` is 4 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 4) as *mut u32).write_volatile(value) }
    }

    pub fn write64(&self, offset: usize, value: u64) {
        // SAFETY: `at` is 8 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 8) as *mut u64).write_volatile(value) }
    }

    pub fn write16(&self, offset: usize, value: u16) {
        // SAFETY: `at` is 2 bytes, aligned, inside the window `new` vouched for.
        unsafe { (self.at(offset, 2) as *mut u16).write_volatile(value) }
    }

    pub fn write8(&self, offset: usize, value: u8) {
        // SAFETY: `at` is 1 byte inside the window `new` vouched for.
        unsafe { (self.at(offset, 1) as *mut u8).write_volatile(value) }
    }

    /// Copies `bytes` to `offset` (a descriptor slot).
    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) {
        assert!(offset.checked_add(bytes.len()).is_some_and(|end| end <= self.len), "access outside the window");
        // SAFETY: the destination is inside the window `new` vouched for, the
        // source is a slice of this program's own memory: they cannot overlap.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), (self.base + offset) as *mut u8, bytes.len()) }
    }

    /// Zeroes `bytes` at `offset`, while the device does not use the memory:
    /// before the first bring-up, or after a reset.
    pub fn zero(&self, offset: usize, bytes: usize) {
        assert!(offset.checked_add(bytes).is_some_and(|end| end <= self.len), "access outside the window");
        // SAFETY: inside the window `new` vouched for; the callers' contract
        // is that the device is not using it.
        unsafe { core::ptr::write_bytes((self.base + offset) as *mut u8, 0, bytes) }
    }
}

/// One queue's memory: allocated, mapped here and zeroed.
pub fn queue_memory(bytes: usize, at: Addr) -> Result<(u64, Mapped), &'static str> {
    let pages = bytes.div_ceil(PAGE);
    let memory = allocate(pages).map_err(|_| "could not allocate a queue")?;
    map(memory, at).map_err(|_| "could not map a queue")?;
    // SAFETY: `memory` is `pages` pages, mapped writable at `at` just above and
    // kept mapped until this program ends. The device reaches it only once
    // `dma_map` gives it a window, after this zeroing.
    let mapped = unsafe { Mapped::new(at.get(), pages * PAGE) };
    mapped.zero(0, pages * PAGE);
    Ok((memory, mapped))
}
