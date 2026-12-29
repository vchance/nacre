//! Wall-clock time (`docs/entropy-and-time.md`), through a wall-clock
//! capability: nanoseconds of UTC since 1970-01-01T00:00:00, not counting
//! leap seconds.
//!
//! It is the machine's clock as read at boot, carried forward by the
//! monotonic clock, unless a time service has set it since. It can step, in
//! either direction, when set: measure intervals with `user::clock`, which
//! cannot.

use abi::call;
use abi::time::{SOURCE_MASK, STEPS_SHIFT};

use crate::{Error, check, syscall8};

pub use abi::time::source;

/// One reading of the wall clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Time {
    /// Nanoseconds since 1970-01-01T00:00:00 UTC.
    pub wall: u64,
    /// What `user::clock` read at the same moment.
    pub monotonic: u64,
    /// The wall-clock time at which the monotonic clock read 0.
    pub boot: u64,
    /// Where the time came from: one of `source`.
    pub source: u64,
    /// How many times the clock has been set since boot. A reader that sees
    /// it change knows the clock stepped, and one that sees the same count in
    /// two readings knows it did not step between them: a reading's time and
    /// count are of one moment.
    pub steps: u64,
}

impl Time {
    /// Whole seconds since 1970.
    pub fn seconds(&self) -> u64 {
        self.wall / 1_000_000_000
    }
}

/// The time now. `NotReady` if the machine has no clock the kernel reads and
/// nothing has set one. Needs the read right.
pub fn now(clock: u64) -> Result<Time, Error> {
    let [status, wall, monotonic, info, boot, ..] = syscall8(call::TIME_READ, [clock, 0, 0, 0, 0, 0, 0, 0]);
    check(status)?;
    Ok(Time { wall, monotonic, boot, source: info & SOURCE_MASK, steps: info >> STEPS_SHIFT })
}

/// Sets the clock: it is `wall` nanoseconds since 1970 UTC now. Needs the
/// write right, which only a time service should hold. `Invalid` for a time
/// before 2024 or from the year 2262 (2^63 ns) on.
pub fn set(clock: u64, wall: u64) -> Result<(), Error> {
    let [status, ..] = syscall8(call::TIME_SET, [clock, wall, 0, 0, 0, 0, 0, 0]);
    check(status)
}
