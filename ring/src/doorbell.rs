//! Doorbell suppression (docs/ipc.md section 4.8), written once for both
//! directions and over the words it needs, so loom can check this very code.
//!
//! Each side has a wake flag. A side that has nothing to do polls a bounded
//! number of times, sets its flag, issues a full fence, looks once more and
//! only then sleeps. A side that publishes something stores its index, issues a
//! full fence and signals only if the peer's flag is set, clearing it. Each is
//! a store followed by a load of what the other stores, so without the fence
//! both could miss the other's store and the sleeper would never wake.

use core::sync::atomic::Ordering::{Relaxed, Release};

use crate::Word;

/// The shared words the protocol touches, and the full fence between them.
/// Real memory implements it with atomics; the loom models with loom's. On
/// the machine those atomics are the guarded routines, and a word whose
/// memory has gone reads as zero.
pub trait Words {
    fn load(&self, word: Word, order: core::sync::atomic::Ordering) -> u32;
    fn store(&self, word: Word, value: u32, order: core::sync::atomic::Ordering);
    fn swap(&self, word: Word, value: u32, order: core::sync::atomic::Ordering) -> u32;
    fn fence(&self);
}

/// How a side sleeps and wakes the other. The user crate implements it with
/// the `WAIT` and `SIGNAL` system calls; the tests with threads.
pub trait Bell {
    type Error;
    /// Blocks until the peer has signalled. A signal sent earlier counts, and a
    /// wake-up with nothing to find is allowed: callers look again.
    fn wait(&mut self) -> Result<(), Self::Error>;
    fn signal(&mut self) -> Result<(), Self::Error>;
}

/// How often the doorbell was needed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Times this side slept and was woken.
    pub waits: u64,
    /// Times this side signalled the peer.
    pub signals: u64,
}

/// Publishes `value` as the new `index`, and wakes the peer if it sleeps.
pub fn publish<W: Words, B: Bell>(
    words: &W,
    bell: &mut B,
    stats: &mut Stats,
    index: Word,
    value: u32,
    peer_flag: Word,
) -> Result<(), B::Error> {
    words.store(index, value, Release);
    words.fence();
    // The cheap load first: under load the flag is clear, and the swap would
    // pull the line in exclusive for nothing.
    if words.load(peer_flag, Relaxed) != 0 && words.swap(peer_flag, 0, Relaxed) != 0 {
        bell.signal()?;
        stats.signals += 1;
    }
    Ok(())
}

/// Returns once `ready` is true: after polling `poll` times, it sleeps behind
/// the wake flag. `ready` must look at the peer's published words each time.
/// It may be true for a nonsense value; the caller validates what it then reads.
pub fn wait_until<W: Words, B: Bell>(
    words: &W,
    bell: &mut B,
    stats: &mut Stats,
    my_flag: Word,
    poll: u32,
    mut ready: impl FnMut() -> bool,
) -> Result<(), B::Error> {
    loop {
        for _ in 0..poll {
            if ready() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        words.store(my_flag, 1, Relaxed);
        words.fence();
        if ready() {
            // A signal may still arrive for the flag the peer saw. It leaves
            // one extra wake-up, which the next wait takes and looks again.
            words.store(my_flag, 0, Relaxed);
            return Ok(());
        }
        bell.wait()?;
        stats.waits += 1;
    }
}
