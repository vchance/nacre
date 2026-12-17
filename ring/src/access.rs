//! How a region touches bytes the peer can change, or take away.
//!
//! [`Plain`] is the host: atomics and volatile accesses, the same ones the
//! loom models and the fuzz target build against. [`Guarded`] is a program
//! built for the OS (`target_os = "none"`, which a host test is not: the
//! host is `aarch64-apple-darwin` or the same shape). It calls the routines
//! in `user::guarded`, one section and one fault exit, and a fault is
//! [`ProtocolError::Lost`]. This crate does not depend on `user`. The
//! symbols are resolved when a program links both.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering, fence};

use crate::ProtocolError;

/// Two result registers: the value (or the bytes a copy did not finish) and
/// a fault word. A word access returns a fault of zero on success, and the
/// address, or 1 if that address was 0, on failure. A copy returns no bytes
/// left on success. The layouts match so one exit serves both.
#[cfg(target_os = "none")]
#[repr(C)]
struct Answer {
    first: u64,
    second: u64,
}

/// The operations [`crate::Region`] uses. The caller has already rejected an
/// offset that is out of range or misaligned.
pub trait Access {
    /// # Safety
    /// `ptr` is aligned for `u32` and addresses a mapped `u32`, or, for
    /// [`Guarded`], memory that may become unmapped after `user::guarded::arm`.
    unsafe fn load_u32(ptr: *mut u8, order: Ordering) -> Result<u32, ProtocolError>;

    /// # Safety
    /// As [`Access::load_u32`], and the caller may write the word.
    unsafe fn store_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<(), ProtocolError>;

    /// # Safety
    /// As [`Access::store_u32`]. Returns the word that was there.
    unsafe fn swap_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<u32, ProtocolError>;

    /// # Safety
    /// `ptr` is aligned for `u64` and addresses a mapped `u64`, with the same
    /// allowance for a mapping that goes away as [`Access::load_u32`].
    unsafe fn read_u64(ptr: *mut u8) -> Result<u64, ProtocolError>;

    /// # Safety
    /// As [`Access::read_u64`], and the caller may write the word.
    unsafe fn write_u64(ptr: *mut u8, value: u64) -> Result<(), ProtocolError>;

    /// # Safety
    /// `from` addresses `len` mapped bytes the caller may read, `to` addresses
    /// `len` bytes the caller may write, and the two ranges do not overlap.
    /// Either may become unmapped under [`Guarded`].
    unsafe fn read_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError>;

    /// # Safety
    /// As [`Access::read_bytes`], with the write on the shared side: `from`
    /// is the caller's bytes and `to` is the region.
    unsafe fn write_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError>;

    /// A sequentially consistent fence. It does not touch the peer's memory.
    fn fence();
}

/// Host accesses. A lost mapping is undefined here, as it was before the
/// guarded routines: the memory the tests hand a region stays mapped.
pub enum Plain {}

impl Access for Plain {
    unsafe fn load_u32(ptr: *mut u8, order: Ordering) -> Result<u32, ProtocolError> {
        // SAFETY: the caller aligned `ptr` and keeps the memory mapped. An
        // atomic is sound to share with the peer.
        Ok(unsafe { &*ptr.cast::<AtomicU32>() }.load(order))
    }

    unsafe fn store_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<(), ProtocolError> {
        // SAFETY: as in `load_u32`, and the caller may write.
        unsafe { &*ptr.cast::<AtomicU32>() }.store(value, order);
        Ok(())
    }

    unsafe fn swap_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<u32, ProtocolError> {
        // SAFETY: as in `store_u32`.
        Ok(unsafe { &*ptr.cast::<AtomicU32>() }.swap(value, order))
    }

    unsafe fn read_u64(ptr: *mut u8) -> Result<u64, ProtocolError> {
        // SAFETY: aligned and in range, as the caller checked. Volatile,
        // because the peer may write it at any time.
        Ok(unsafe { ptr.cast::<u64>().read_volatile() })
    }

    unsafe fn write_u64(ptr: *mut u8, value: u64) -> Result<(), ProtocolError> {
        // SAFETY: as in `read_u64`.
        unsafe { ptr.cast::<u64>().write_volatile(value) };
        Ok(())
    }

    unsafe fn read_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError> {
        for k in 0..len {
            // SAFETY: `k` is in range, and a byte needs no alignment.
            // The read is volatile because the peer may write the source at
            // any time. The destination is the caller's own buffer.
            unsafe {
                let byte = from.add(k).read_volatile();
                to.add(k).write(byte);
            }
        }
        Ok(())
    }

    unsafe fn write_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError> {
        for k in 0..len {
            // SAFETY: as in `read_bytes`, with the volatile write on the
            // shared side and an ordinary read of the caller's bytes.
            unsafe {
                let byte = *from.add(k);
                to.add(k).write_volatile(byte);
            }
        }
        Ok(())
    }

    fn fence() {
        fence(Ordering::SeqCst);
    }
}

/// Machine accesses. Compiled only for the OS targets, so a host test never
/// names the symbols.
#[cfg(target_os = "none")]
pub enum Guarded {}

#[cfg(target_os = "none")]
unsafe extern "C" {
    fn nacre_guarded_load32_relaxed(ptr: *mut u8) -> Answer;
    fn nacre_guarded_load32_acquire(ptr: *mut u8) -> Answer;
    fn nacre_guarded_load32_seqcst(ptr: *mut u8) -> Answer;
    fn nacre_guarded_store32_relaxed(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_store32_release(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_store32_seqcst(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_swap32_relaxed(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_swap32_acquire(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_swap32_release(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_swap32_acqrel(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_swap32_seqcst(ptr: *mut u8, value: u32) -> Answer;
    fn nacre_guarded_read64(ptr: *mut u8) -> Answer;
    fn nacre_guarded_write64(ptr: *mut u8, value: u64) -> Answer;
    fn nacre_guarded_copy(to: *mut u8, from: *const u8, length: usize) -> Answer;
    fn nacre_guarded_fence();
}

#[cfg(target_os = "none")]
fn word(answer: Answer) -> Result<u64, ProtocolError> {
    if answer.second == 0 {
        Ok(answer.first)
    } else {
        Err(ProtocolError::Lost)
    }
}

#[cfg(target_os = "none")]
fn copied(answer: Answer) -> Result<(), ProtocolError> {
    // The copy's first word is the bytes not copied. Zero means it finished.
    // The address can be zero on a fault, so it is not the test.
    if answer.first == 0 {
        Ok(())
    } else {
        Err(ProtocolError::Lost)
    }
}

/// A load has no release ordering, and a store has no acquire ordering. Those
/// ask for [`Ordering::SeqCst`] here, which is stronger and does not trap in
/// a program with no allocator behind a panic.
#[cfg(target_os = "none")]
impl Access for Guarded {
    unsafe fn load_u32(ptr: *mut u8, order: Ordering) -> Result<u32, ProtocolError> {
        // SAFETY: the caller aligned `ptr`. The routine is a leaf in the
        // recovery range; a fault returns in the second register.
        let answer = unsafe {
            match order {
                Ordering::Relaxed => nacre_guarded_load32_relaxed(ptr),
                Ordering::Acquire => nacre_guarded_load32_acquire(ptr),
                Ordering::Release | Ordering::AcqRel | Ordering::SeqCst => {
                    nacre_guarded_load32_seqcst(ptr)
                }
                // `Ordering` is non-exhaustive. Anything new is asked for as
                // the strongest load, which does not weaken a known one.
                _ => nacre_guarded_load32_seqcst(ptr),
            }
        };
        word(answer).map(|value| value as u32)
    }

    unsafe fn store_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<(), ProtocolError> {
        // SAFETY: as in `load_u32`, and the caller may write.
        let answer = unsafe {
            match order {
                Ordering::Relaxed => nacre_guarded_store32_relaxed(ptr, value),
                Ordering::Release => nacre_guarded_store32_release(ptr, value),
                Ordering::Acquire | Ordering::AcqRel | Ordering::SeqCst => {
                    nacre_guarded_store32_seqcst(ptr, value)
                }
                _ => nacre_guarded_store32_seqcst(ptr, value),
            }
        };
        word(answer).map(|_| ())
    }

    unsafe fn swap_u32(ptr: *mut u8, value: u32, order: Ordering) -> Result<u32, ProtocolError> {
        // SAFETY: as in `store_u32`.
        let answer = unsafe {
            match order {
                Ordering::Relaxed => nacre_guarded_swap32_relaxed(ptr, value),
                Ordering::Acquire => nacre_guarded_swap32_acquire(ptr, value),
                Ordering::Release => nacre_guarded_swap32_release(ptr, value),
                Ordering::AcqRel => nacre_guarded_swap32_acqrel(ptr, value),
                Ordering::SeqCst => nacre_guarded_swap32_seqcst(ptr, value),
                _ => nacre_guarded_swap32_seqcst(ptr, value),
            }
        };
        word(answer).map(|value| value as u32)
    }

    unsafe fn read_u64(ptr: *mut u8) -> Result<u64, ProtocolError> {
        // SAFETY: aligned, as the caller checked. One load, so a fault names
        // this word and not a neighbour.
        word(unsafe { nacre_guarded_read64(ptr) })
    }

    unsafe fn write_u64(ptr: *mut u8, value: u64) -> Result<(), ProtocolError> {
        // SAFETY: as in `read_u64`.
        word(unsafe { nacre_guarded_write64(ptr, value) }).map(|_| ())
    }

    unsafe fn read_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError> {
        // SAFETY: the caller's ranges. One copy, so one fault reports how far
        // it got instead of a loop of byte faults.
        copied(unsafe { nacre_guarded_copy(to, from, len) })
    }

    unsafe fn write_bytes(from: *const u8, to: *mut u8, len: usize) -> Result<(), ProtocolError> {
        // SAFETY: as in `read_bytes`.
        copied(unsafe { nacre_guarded_copy(to, from, len) })
    }

    fn fence() {
        // SAFETY: `nacre_guarded_fence` is outside the recovery range. It
        // orders the accesses around it and touches no peer memory.
        unsafe { nacre_guarded_fence() }
    }
}
