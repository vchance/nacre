//! A lock between the threads of one program, which sleeps on a notification
//! when another thread has it: spinning would waste the holder's time slice if
//! both were on one core.

use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::{NEVER, signal, wait_until};

const FREE: u32 = 0;
const HELD: u32 = 1;
/// Held, and somebody may be asleep waiting for it.
const WANTED: u32 = 2;

pub struct Mutex<T> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

// SAFETY: `data` is only reached through `with`, which lets one thread at a
// time at it.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(data: T) -> Self {
        Mutex {
            state: AtomicU32::new(FREE),
            data: UnsafeCell::new(data),
        }
    }

    /// Runs `f` with the data, alone. `wake` is a notification of this
    /// program's used for this lock and nothing else; every caller passes the
    /// same one. Not reentrant.
    pub fn with<R>(&self, wake: u64, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_bits(wake, 0, f)
    }

    /// As [`Mutex::with`], where `wake` is waited on for other things too: a
    /// capability without a badge, whose signal is bit 0. That bit is this
    /// lock's, and every other wait names its own.
    pub fn with_first_bit<R>(&self, wake: u64, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_bits(wake, 1, f)
    }

    fn with_bits<R>(&self, wake: u64, mask: u64, f: impl FnOnce(&mut T) -> R) -> R {
        if self
            .state
            .compare_exchange(FREE, HELD, Acquire, Relaxed)
            .is_err()
        {
            // A signal sent before the wait is kept, so none is lost.
            while self.state.swap(WANTED, Acquire) != FREE {
                let _ = wait_until(wake, mask, NEVER);
            }
        }
        // SAFETY: the state says this thread alone holds the lock.
        let result = f(unsafe { &mut *self.data.get() });
        if self.state.swap(FREE, Release) == WANTED {
            let _ = signal(wake);
        }
        result
    }
}
