//! The shared memory.
//!
//! Another process can change this memory at any moment, so nothing here hands
//! out a reference to plain bytes. The accesses live in [`crate::access`]:
//! atomics and volatile copies on the host, and the guarded routines on the
//! machine. Every offset is checked against the length first, so a wrong
//! offset is an error, never an access outside the region.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering};

use crate::access::Access;
use crate::{ProtocolError, Word};

#[cfg(not(target_os = "none"))]
use crate::access::Plain as Ops;
#[cfg(target_os = "none")]
use crate::access::Guarded as Ops;

/// A range of memory shared with the other side.
#[derive(Clone, Copy)]
pub struct Region {
    base: *mut u8,
    len: usize,
}

// SAFETY: a region is an address and a length. All access through it is an
// atomic, a volatile access, or a guarded routine, so using it from several
// threads is no worse than the peer using it from another process.
unsafe impl Send for Region {}

/// Every access is aligned to this, so regions must start on it.
pub const ALIGN: usize = 64;

impl Region {
    /// # Safety
    /// `base` must point to `len` bytes that are mapped, readable and writable.
    /// On the host they stay mapped for as long as this region or a copy of it
    /// is used. On a program built for the OS they may be unmapped at any
    /// moment; an access then returns [`ProtocolError::Lost`], and only if
    /// the program has armed `user::guarded` first. Otherwise a lost access
    /// ends the program. Only the peer, which this crate treats as hostile,
    /// may share them.
    pub unsafe fn new(base: *mut u8, len: usize) -> Result<Region, ProtocolError> {
        let end = (base as usize).checked_add(len);
        if !(base as usize).is_multiple_of(ALIGN) || end.is_none() {
            return Err(ProtocolError::Region);
        }
        Ok(Region { base, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The address of `size` bytes at `offset`, if they are inside the region.
    fn at(&self, offset: usize, size: usize) -> Result<*mut u8, ProtocolError> {
        match offset.checked_add(size) {
            Some(end) if end <= self.len => Ok(self.base.wrapping_add(offset)),
            _ => Err(ProtocolError::Region),
        }
    }

    /// The address of one atomic word, aligned and inside the region.
    fn atomic_addr(&self, offset: usize) -> Result<*mut u8, ProtocolError> {
        if !offset.is_multiple_of(core::mem::align_of::<AtomicU32>()) {
            return Err(ProtocolError::Region);
        }
        self.at(offset, core::mem::size_of::<AtomicU32>())
    }

    pub fn load_at(&self, offset: usize, order: Ordering) -> Result<u32, ProtocolError> {
        let address = self.atomic_addr(offset)?;
        // SAFETY: inside the region and aligned for a `u32`. The base is, and
        // so is the offset.
        unsafe { Ops::load_u32(address, order) }
    }

    pub fn store_at(
        &self,
        offset: usize,
        value: u32,
        order: Ordering,
    ) -> Result<(), ProtocolError> {
        let address = self.atomic_addr(offset)?;
        // SAFETY: as in `load_at`, and a store is a write the region allows.
        unsafe { Ops::store_u32(address, value, order) }
    }

    fn swap_at(&self, offset: usize, value: u32, order: Ordering) -> Result<u32, ProtocolError> {
        let address = self.atomic_addr(offset)?;
        // SAFETY: as in `store_at`.
        unsafe { Ops::swap_u32(address, value, order) }
    }

    /// Copies out one 64-byte descriptor as eight words, each read once.
    pub fn read_line(&self, offset: usize) -> Result<[u64; 8], ProtocolError> {
        if !offset.is_multiple_of(8) {
            return Err(ProtocolError::Region);
        }
        let address = self.at(offset, 64)?;
        let mut line = [0; 8];
        for (k, word) in line.iter_mut().enumerate() {
            // SAFETY: inside the region (checked for all 64 bytes), and aligned
            // because the base and the offset are.
            *word = unsafe { Ops::read_u64(address.wrapping_add(k * 8))? };
        }
        Ok(line)
    }

    pub fn write_line(&self, offset: usize, line: &[u64; 8]) -> Result<(), ProtocolError> {
        if !offset.is_multiple_of(8) {
            return Err(ProtocolError::Region);
        }
        let address = self.at(offset, 64)?;
        for (k, &word) in line.iter().enumerate() {
            // SAFETY: as in `read_line`.
            unsafe { Ops::write_u64(address.wrapping_add(k * 8), word)? };
        }
        Ok(())
    }

    /// Copies `out.len()` bytes from `offset`, each read once.
    pub fn read_bytes(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError> {
        let address = self.at(offset, out.len())?;
        // SAFETY: `out` is the caller's, `address` is `out.len()` bytes inside
        // the region, and the two do not overlap.
        unsafe { Ops::read_bytes(address, out.as_mut_ptr(), out.len()) }
    }

    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Result<(), ProtocolError> {
        let address = self.at(offset, bytes.len())?;
        // SAFETY: as in `read_bytes`, writing the region from the caller's bytes.
        unsafe { Ops::write_bytes(bytes.as_ptr(), address, bytes.len()) }
    }
}

impl crate::Words for Region {
    fn load(&self, word: Word, order: Ordering) -> u32 {
        // A header too small for its words is refused when the ring is set up,
        // so a bounds error cannot happen. A mapping that has gone answers
        // `Lost`, and a doorbell word then reads as zero.
        self.load_at(word.offset(), order).unwrap_or(0)
    }

    fn store(&self, word: Word, value: u32, order: Ordering) {
        let _ = self.store_at(word.offset(), value, order);
    }

    fn swap(&self, word: Word, value: u32, order: Ordering) -> u32 {
        // As `load`: a missing word reads as zero, including the old value.
        self.swap_at(word.offset(), value, order).unwrap_or(0)
    }

    fn fence(&self) {
        Ops::fence();
    }
}
