//! Statics the hardware or assembly reaches directly: stacks, page tables, the
//! GDT and IDT. A mutable static would let safe-looking code alias them; this
//! wrapper hands out only a raw pointer, so every access sits in an `unsafe`
//! block that says why it is exclusive.

use core::cell::UnsafeCell;

/// A value in a `static` that is accessed through raw pointers.
#[repr(transparent)]
pub struct RawCell<T>(UnsafeCell<T>);

// SAFETY: the cell gives out only raw pointers. Dereferencing one is `unsafe`,
// and each use site argues that its access is exclusive or otherwise
// synchronised, as it had to for the mutable static this replaces.
unsafe impl<T> Sync for RawCell<T> {}

impl<T> RawCell<T> {
    pub const fn new(value: T) -> Self {
        RawCell(UnsafeCell::new(value))
    }

    /// The address of the value. Safe to take; using it is not.
    pub const fn get(&self) -> *mut T {
        self.0.get()
    }
}
