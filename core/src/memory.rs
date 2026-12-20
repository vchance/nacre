//! The domain memory locks (`docs/design-fault-locking.md` section 3): one a
//! domain slot, guarding the domain's address space, its region index, what it
//! is charged, and the mutable part of every region attachment in it.
//!
//! What a lock guards stays where it is stored, in a [`DomainCell`] that names
//! the domain: it is opened only with that domain's [`MemoryGuard`], so a path
//! that does not hold the lock does not compile. Whoever holds the world lock
//! exclusively takes the lock too, uncontended, so that there is one rule.
//!
//! Lock order: `sync::rank::DOMAIN`, after a table and before any IPC object;
//! one domain's at a time.

#[cfg(not(loom))]
use core::cell::UnsafeCell;
#[cfg(loom)]
use loom::cell::UnsafeCell;

use crate::sync::{Guard, SpinLock, array_of, rank};

/// The locks, one for each of `N` domain slots. A kernel has one of these.
pub struct MemoryLocks<const N: usize>([SpinLock<()>; N]);

impl<const N: usize> MemoryLocks<N> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        MemoryLocks(array_of!(N, SpinLock::new(())))
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        MemoryLocks(array_of!(N, SpinLock::new(())))
    }

    /// Takes the lock of domain slot `domain`.
    pub fn lock(&self, domain: usize) -> MemoryGuard<'_> {
        MemoryGuard {
            _lock: self.0[domain].lock_rank(rank::DOMAIN),
            domain,
        }
    }
}

#[cfg(not(loom))]
impl<const N: usize> Default for MemoryLocks<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// One domain's memory lock, held.
pub struct MemoryGuard<'a> {
    _lock: Guard<'a, ()>,
    domain: usize,
}

impl MemoryGuard<'_> {
    /// What `cell` holds, which is this domain's.
    pub fn get<'b, T>(&'b self, cell: &'b DomainCell<T>) -> &'b T {
        // SAFETY: the pointer is valid for as long as the cell is borrowed,
        // and the lock keeps every writer out while the guard is (`pointer`).
        unsafe { &*self.pointer(cell) }
    }

    /// `get`, to change it. The guard is borrowed exclusively, so that it
    /// cannot be had twice.
    pub fn get_mut<'b, T>(&'b mut self, cell: &'b DomainCell<T>) -> &'b mut T {
        // SAFETY: as `get`; and the exclusive borrow of the guard keeps any
        // other reference got through it from living at the same time.
        unsafe { &mut *self.pointer(cell) }
    }

    /// `get_mut` of two cells at once, of different types and so different
    /// cells: a domain's memory and an attachment in it.
    pub fn pair<'b, T: 'static, U: 'static>(
        &'b mut self,
        first: &'b DomainCell<T>,
        second: &'b DomainCell<U>,
    ) -> (&'b mut T, &'b mut U) {
        assert!(
            core::any::TypeId::of::<T>() != core::any::TypeId::of::<U>(),
            "two cells of one type may be one cell"
        );
        // SAFETY: as `get_mut`, and two types are two cells.
        unsafe { (&mut *self.pointer(first), &mut *self.pointer(second)) }
    }

    /// Where the value of `cell` is. The lock of the cell's domain gives its
    /// holder the only access to what that domain's cells hold: a cell names
    /// its domain for good, and there is one `MemoryLocks` in a kernel. Under
    /// loom the access is recorded as a write, so that a missing lock shows up.
    fn pointer<T>(&self, cell: &DomainCell<T>) -> *mut T {
        assert_eq!(cell.domain, self.domain, "another domain's memory");
        #[cfg(loom)]
        return cell.value.with_mut(|pointer| pointer);
        #[cfg(not(loom))]
        return cell.value.get();
    }
}

/// A value that a domain's memory lock guards.
pub struct DomainCell<T> {
    domain: usize,
    value: UnsafeCell<T>,
}

// SAFETY: a shared reference gives access to the value only through the
// domain's lock (`MemoryGuard`), one holder at a time.
unsafe impl<T: Send> Sync for DomainCell<T> {}

impl<T> DomainCell<T> {
    pub fn new(domain: usize, value: T) -> Self {
        DomainCell {
            domain,
            value: UnsafeCell::new(value),
        }
    }

    pub fn domain(&self) -> usize {
        self.domain
    }

    /// The value, of a cell nothing else can reach any more.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}
