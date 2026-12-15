//! Which slots of a fixed pool are taken, a bit each in atomic words, claimed
//! as frames are (`docs/locking.md` section 3.7): no lock, and two cores take
//! different slots.

use crate::sync::atomic::AtomicU64;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};

/// Which of `N` slots are taken, in `W` words.
pub struct Slots<const N: usize, const W: usize>([AtomicU64; W]);

impl<const N: usize, const W: usize> Slots<N, W> {
    const FITS: () = assert!(W == N.div_ceil(64), "a bit for each slot");

    #[cfg(not(loom))]
    pub const fn new() -> Self {
        #[allow(clippy::let_unit_value)]
        let () = Self::FITS;
        Slots([const { AtomicU64::new(0) }; W])
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        let () = Self::FITS;
        Slots(core::array::from_fn(|_| AtomicU64::new(0)))
    }

    /// Takes the lowest free slot, if there is one. One that is free all the
    /// while this runs is not missed. Acquire: what the slot's last holder
    /// wrote before giving it back is seen.
    pub fn take(&self) -> Option<usize> {
        for (at, word) in self.0.iter().enumerate() {
            let mut taken = word.load(Relaxed);
            loop {
                let bit = taken.trailing_ones() as usize;
                let slot = at * 64 + bit;
                if bit == 64 || slot >= N {
                    break;
                }
                let before = word.fetch_or(1 << bit, Acquire);
                if before & (1 << bit) == 0 {
                    return Some(slot);
                }
                // Another core took it: look at the word as it is now.
                taken = before;
            }
        }
        None
    }

    /// Frees `slot`, which the caller has finished with.
    pub fn give_back(&self, slot: usize) {
        assert!(slot < N);
        let before = self.0[slot / 64].fetch_and(!(1 << (slot % 64)), Release);
        assert!(before & (1 << (slot % 64)) != 0, "slot freed twice");
    }

    /// Frees every slot. Only when nothing else uses the pool.
    pub fn clear(&self) {
        for word in &self.0 {
            word.store(0, Release);
        }
    }
}

impl<const N: usize, const W: usize> Default for Slots<N, W> {
    fn default() -> Self {
        Self::new()
    }
}
