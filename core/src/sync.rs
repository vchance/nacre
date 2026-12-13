//! A spin lock. Kernel code runs with interrupts masked, so a core holding it
//! is never interrupted.
//!
//! Also where the atomics come from: the standard ones, or loom's model of
//! them when built with `--cfg loom`, so the concurrent pieces can be checked
//! against every interleaving.

use core::ops::{Deref, DerefMut};

#[cfg(not(loom))]
pub use core::sync::atomic;
#[cfg(loom)]
pub use loom::sync::atomic;

use atomic::AtomicBool;
use atomic::Ordering::{Acquire, Relaxed, Release};

#[cfg(not(loom))]
use core::cell::UnsafeCell;
#[cfg(loom)]
use loom::cell::UnsafeCell;

/// Gives a core a moment to let another go ahead. Under loom a spinning thread
/// must yield, or the model never runs the one it waits for.
pub fn spin_hint() {
    #[cfg(loom)]
    loom::thread::yield_now();
    #[cfg(not(loom))]
    core::hint::spin_loop();
}

/// Orders every earlier access before every later one, as the sequentially
/// consistent accesses beside it already do on real hardware. Loom does not
/// model those accesses as sequentially consistent, only its fence, so under
/// loom this is what makes a store-then-load pattern checkable.
pub fn seq_cst_fence() {
    #[cfg(loom)]
    atomic::fence(atomic::Ordering::SeqCst);
}

pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the lock gives one core at a time access to the value.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    #[cfg(not(loom))]
    pub const fn new(value: T) -> Self {
        SpinLock {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Not constant: loom's types are built at run time.
    #[cfg(loom)]
    pub fn new(value: T) -> Self {
        SpinLock {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> Guard<'_, T> {
        // Loom would explore every spurious failure of the weak form, forever.
        #[cfg(loom)]
        let exchange = || self.locked.compare_exchange(false, true, Acquire, Relaxed);
        #[cfg(not(loom))]
        let exchange = || {
            self.locked
                .compare_exchange_weak(false, true, Acquire, Relaxed)
        };
        while exchange().is_err() {
            while self.locked.load(Relaxed) {
                spin_hint();
            }
        }
        Guard { lock: self }
    }

    /// Where the value is. Under loom the access is recorded, so that a missing
    /// acquire or release shows up as a data race.
    fn pointer(&self) -> *mut T {
        #[cfg(loom)]
        return self.value.with_mut(|pointer| pointer);
        #[cfg(not(loom))]
        return self.value.get();
    }
}

pub struct Guard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard means holding the lock.
        unsafe { &*self.lock.pointer() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above.
        unsafe { &mut *self.lock.pointer() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Release);
    }
}
