//! The shared memory, and the only place in this crate with `unsafe`.
//!
//! Another process can change this memory at any moment, so nothing here hands
//! out a reference to plain bytes. Words that both sides update are atomics;
//! everything else is copied with volatile reads and writes, which the compiler
//! cannot fold, repeat or reorder against each other. Every offset is checked
//! against the length first, so a wrong offset is an error, never an access
//! outside the region.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering, fence};

use crate::{ProtocolError, Word};

/// A range of memory shared with the other side.
#[derive(Clone, Copy)]
pub struct Region {
    base: *mut u8,
    len: usize,
}

// SAFETY: a region is an address and a length. All access through it is atomic
// or volatile, so using it from several threads is no worse than the peer
// using it from another process.
unsafe impl Send for Region {}

/// Every access is aligned to this, so regions must start on it.
pub const ALIGN: usize = 64;

impl Region {
    /// # Safety
    /// `base` must point to `len` bytes that are mapped, readable and writable,
    /// and stay mapped for as long as this region or a copy of it is used.
    /// Only the peer, which this crate treats as hostile, may share them.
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

    fn atomic(&self, offset: usize) -> Result<&AtomicU32, ProtocolError> {
        if !offset.is_multiple_of(core::mem::align_of::<AtomicU32>()) {
            return Err(ProtocolError::Region);
        }
        let address = self.at(offset, core::mem::size_of::<AtomicU32>())?;
        // SAFETY: inside the region, aligned (the base is, and so is the
        // offset), and atomics are sound to share with another process.
        Ok(unsafe { &*(address as *const AtomicU32) })
    }

    pub fn load_at(&self, offset: usize, order: Ordering) -> Result<u32, ProtocolError> {
        Ok(self.atomic(offset)?.load(order))
    }

    pub fn store_at(
        &self,
        offset: usize,
        value: u32,
        order: Ordering,
    ) -> Result<(), ProtocolError> {
        self.atomic(offset)?.store(value, order);
        Ok(())
    }

    /// Copies out one 64-byte descriptor as eight words, each read once.
    pub fn read_line(&self, offset: usize) -> Result<[u64; 8], ProtocolError> {
        if !offset.is_multiple_of(8) {
            return Err(ProtocolError::Region);
        }
        let address = self.at(offset, 64)? as *const u64;
        let mut line = [0; 8];
        for (k, word) in line.iter_mut().enumerate() {
            // SAFETY: inside the region (checked for all 64 bytes), and aligned
            // because the base and the offset are. Volatile, because the peer
            // may write it at any time.
            *word = unsafe { address.add(k).read_volatile() };
        }
        Ok(line)
    }

    pub fn write_line(&self, offset: usize, line: &[u64; 8]) -> Result<(), ProtocolError> {
        if !offset.is_multiple_of(8) {
            return Err(ProtocolError::Region);
        }
        let address = self.at(offset, 64)? as *mut u64;
        for (k, &word) in line.iter().enumerate() {
            // SAFETY: as in `read_line`.
            unsafe { address.add(k).write_volatile(word) };
        }
        Ok(())
    }

    /// Copies `out.len()` bytes from `offset`, each read once.
    pub fn read_bytes(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError> {
        let address = self.at(offset, out.len())? as *const u8;
        for (k, byte) in out.iter_mut().enumerate() {
            // SAFETY: inside the region, and a byte is always aligned.
            // Volatile, because the peer may write it at any time.
            *byte = unsafe { address.add(k).read_volatile() };
        }
        Ok(())
    }

    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Result<(), ProtocolError> {
        let address = self.at(offset, bytes.len())?;
        for (k, &byte) in bytes.iter().enumerate() {
            // SAFETY: as in `read_bytes`.
            unsafe { address.add(k).write_volatile(byte) };
        }
        Ok(())
    }
}

impl crate::Words for Region {
    fn load(&self, word: Word, order: Ordering) -> u32 {
        // A header too small for its words is refused when the ring is set up,
        // so the error cannot happen; zero is as good as any answer.
        self.load_at(word.offset(), order).unwrap_or(0)
    }

    fn store(&self, word: Word, value: u32, order: Ordering) {
        let _ = self.store_at(word.offset(), value, order);
    }

    fn swap(&self, word: Word, value: u32, order: Ordering) -> u32 {
        match self.atomic(word.offset()) {
            Ok(atomic) => atomic.swap(value, order),
            Err(_) => 0,
        }
    }

    fn fence(&self) {
        fence(Ordering::SeqCst);
    }
}
