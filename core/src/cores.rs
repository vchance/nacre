//! What depends on how many cores the machine has. Nothing here or elsewhere
//! has a compile-time limit on that number: whatever a core has to itself is
//! an element of a slice sized at boot, and a set of cores is a slice of
//! words, a bit a core.

use core::cell::UnsafeCell;

use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::AtomicUsize;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};

/// A value written once, at boot, and only read after.
pub struct BootCell<T> {
    /// 0, then `WRITING` while the one writer writes, then `READY`.
    state: AtomicUsize,
    value: UnsafeCell<Option<T>>,
}

const WRITING: usize = 1;
const READY: usize = 2;

// SAFETY: `value` is written by the one caller that moved `state` from 0,
// before it stores `READY`, and read only after `READY` is seen, after which
// nothing writes it. Sharing it then is sharing `&T`, and one thread may have
// made what others read, so `T` must be `Send` and `Sync`.
unsafe impl<T: Send + Sync> Sync for BootCell<T> {}

impl<T> BootCell<T> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        BootCell {
            state: AtomicUsize::new(0),
            value: UnsafeCell::new(None),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        BootCell {
            state: AtomicUsize::new(0),
            value: UnsafeCell::new(None),
        }
    }

    /// Sets the value. A second time is a bug, and panics.
    pub fn set(&self, value: T) {
        let first = self.state.compare_exchange(0, WRITING, Relaxed, Relaxed);
        assert!(first.is_ok(), "set twice");
        // SAFETY: only this caller moved `state` from 0, and nobody reads
        // until `READY`.
        unsafe { *self.value.get() = Some(value) };
        self.state.store(READY, Release);
    }

    pub fn get(&self) -> Option<&T> {
        if self.state.load(Acquire) != READY {
            return None;
        }
        // SAFETY: `READY` is stored after the one write, and never changes.
        unsafe { (*self.value.get()).as_ref() }
    }
}

impl<T> Default for BootCell<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// How many words a set of `cores` cores takes.
pub const fn words(cores: usize) -> usize {
    cores.div_ceil(64)
}

/// A set of cores, over words the caller sized with `words`. Every operation
/// is on one word, so two cores' changes to different words do not meet.
#[derive(Clone, Copy)]
pub struct CoreSet<'a>(pub &'a [AtomicU64]);

impl CoreSet<'_> {
    fn bit(core: usize) -> (usize, u64) {
        (core / 64, 1 << (core % 64))
    }

    /// Adds `core`, sequentially consistently.
    pub fn insert(&self, core: usize) {
        let (word, bit) = Self::bit(core);
        self.0[word].fetch_or(bit, SeqCst);
    }

    /// Takes `core` out; true if it was in.
    pub fn remove(&self, core: usize) -> bool {
        let (word, bit) = Self::bit(core);
        self.0[word].fetch_and(!bit, SeqCst) & bit != 0
    }

    pub fn contains(&self, core: usize) -> bool {
        let (word, bit) = Self::bit(core);
        self.0[word].load(SeqCst) & bit != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|word| word.load(SeqCst) == 0)
    }

    /// Puts every core in, each word with one read-modify-write.
    pub fn fill(&self) {
        for word in self.0 {
            word.fetch_or(u64::MAX, SeqCst);
        }
    }

    /// The members, lowest first, each word read once as it is reached. Only
    /// set bits are visited.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(at, word)| bits(at, word.load(SeqCst)))
    }

    /// Takes every member out and gives them, a word at a time.
    pub fn drain(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(at, word)| bits(at, word.swap(0, SeqCst)))
    }

    /// Some member: `prefer` if it is one, else the lowest of the first word,
    /// from `prefer`'s on and wrapping round, that has any.
    pub fn first_from(&self, prefer: usize) -> Option<usize> {
        let count = self.0.len();
        let (start, _) = Self::bit(prefer);
        if self.contains(prefer) {
            return Some(prefer);
        }
        (0..count).find_map(|k| {
            let at = (start + k) % count;
            let word = self.0[at].load(SeqCst);
            (word != 0).then(|| at * 64 + word.trailing_zeros() as usize)
        })
    }
}

/// The cores whose bits are set in word `at` of a set.
fn bits(at: usize, mut word: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        (word != 0).then(|| {
            let bit = word.trailing_zeros() as usize;
            word &= word - 1;
            at * 64 + bit
        })
    })
}

/// A slice of `len` of `make`'s values that lasts for ever: for the tests,
/// fakes and models, which stand in for the kernel's boot allocator.
#[cfg(any(test, feature = "fake"))]
pub fn leaked<T>(len: usize, make: impl FnMut(usize) -> T) -> &'static [T] {
    std::boxed::Box::leak((0..len).map(make).collect())
}
