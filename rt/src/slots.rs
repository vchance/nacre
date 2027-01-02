//! The slots of this program's capability table (docs/ipc.md, "Slots").
//!
//! The kernel never chooses the slot of a new capability: every call that makes
//! one takes it from the caller (`abi/CHANGELOG.md`, 2.0). "Any free slot" is
//! therefore a library service, and this is it: a bitmap of the slots this
//! program believes are taken, shared by all its threads.
//!
//! The bitmap may be wrong in both directions, and neither is dangerous:
//!
//! - A slot believed free that holds a capability (one a parent gave this
//!   program in `Give`, which the library cannot know) makes the call answer
//!   `Occupied` and change nothing; `placed` marks it taken and tries the
//!   next. It costs one call, once.
//! - A slot believed taken that is free (a capability moved away by a message
//!   the library did not see) is only unused until `release` is called for it.
//!
//! The one case that needs the bitmap to be right is a receive window, which
//! must be free when a message arrives (a sender is told `Refused` otherwise).
//! A program that is given capabilities in slots it will receive into calls
//! `reserve` for them first.
//!
//! Slots are handed out from the top down, 63 to 32 and then 30 down (31 is
//! the budget's): parents place what they give from slot 0 up, so the two
//! meet last.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::Error;

const _: () = assert!(abi::SLOTS <= 64, "the bitmap is one word");

/// Bit `s` is set if slot `s` is believed taken. The program's budget starts
/// there.
static TAKEN: AtomicU64 = AtomicU64::new(1 << abi::BUDGET_SLOT | 1 << abi::PRINT_SLOT);

/// The fewest slots that were free after any `take`.
static LOWEST: AtomicUsize = AtomicUsize::new(abi::SLOTS);

const MASK: u64 = if abi::SLOTS == 64 { u64::MAX } else { (1 << abi::SLOTS) - 1 };

/// Marks `slot` as taken: for a capability this program was given at a known
/// slot (the slots `Give` named, for instance).
pub fn reserve(slot: u64) {
    if slot < abi::SLOTS as u64 {
        TAKEN.fetch_or(1 << slot, Relaxed);
    }
}

/// Marks `slot` free: its capability was deleted or moved away.
pub fn release(slot: u64) {
    if slot < abi::SLOTS as u64 && slot != abi::BUDGET_SLOT as u64 && slot != abi::PRINT_SLOT as u64 {
        TAKEN.fetch_and(!(1 << slot), Relaxed);
    }
}

/// Whether `slot` is believed taken.
pub fn is_taken(slot: u64) -> bool {
    slot >= abi::SLOTS as u64 || TAKEN.load(Relaxed) & (1 << slot) != 0
}

/// How many slots are believed free.
pub fn free() -> usize {
    (!TAKEN.load(Relaxed) & MASK).count_ones() as usize
}

/// The fewest free slots this program has had since it started, as `free`
/// counts them: how near its table came to being full.
pub fn lowest() -> usize {
    LOWEST.load(Relaxed)
}

/// Whether `len` slots in a row are believed free.
pub fn in_a_row(len: u64) -> bool {
    let taken = TAKEN.load(Relaxed) | !MASK;
    let run = if len >= 64 { u64::MAX } else { (1u64 << len) - 1 };
    (0..=(abi::SLOTS as u64).saturating_sub(len)).any(|base| taken & (run << base) == 0)
}

/// Takes the highest free slot, `Full` if there is none.
pub fn take() -> Result<u64, Error> {
    take_run(1)
}

/// Takes `len` free slots in a row and returns the first: the highest such
/// run. `len` 0 takes nothing and returns slot 0. `Full` if there is no run.
pub fn take_run(len: u64) -> Result<u64, Error> {
    if len == 0 {
        return Ok(0);
    }
    let mut taken = TAKEN.load(Relaxed);
    loop {
        let run = if len >= 64 { u64::MAX } else { (1u64 << len) - 1 };
        let base = (0..=(abi::SLOTS as u64).saturating_sub(len))
            .rev()
            .find(|&base| taken & (run << base) == 0 && len <= abi::SLOTS as u64)
            .ok_or(Error::Full)?;
        match TAKEN.compare_exchange(taken, taken | run << base, Relaxed, Relaxed) {
            Ok(_) => {
                LOWEST.fetch_min((!(taken | run << base) & MASK).count_ones() as usize, Relaxed);
                return Ok(base);
            }
            Err(now) => taken = now,
        }
    }
}

/// Makes a capability in a slot of this program's choosing: takes a free slot,
/// calls `make` with it, and returns it. A slot that turns out to be taken
/// (`Occupied`) stays marked and the next is tried; any other failure gives the
/// slot back.
pub fn placed(mut make: impl FnMut(u64) -> Result<(), Error>) -> Result<u64, Error> {
    loop {
        let slot = take()?;
        match make(slot) {
            Ok(()) => return Ok(slot),
            Err(Error::Occupied) => continue,
            Err(error) => {
                release(slot);
                return Err(error);
            }
        }
    }
}
