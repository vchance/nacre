//! Wall-clock time (`docs/entropy-and-time.md`), through a wall-clock
//! capability: nanoseconds of UTC since 1970-01-01T00:00:00, not counting
//! leap seconds.
//!
//! It is the machine's clock as read at boot, carried forward by the
//! monotonic clock, unless a time service has set it since. It can step, in
//! either direction, when set: measure intervals with `user::clock`, which
//! cannot.

use abi::call;
use abi::time::{BOUND_UNKNOWN, SOURCE_MASK, STEPS_SHIFT, ZONE_CLEAR, zone_minutes, zone_word};

use crate::{Error, check, syscall8};

pub use abi::time::{source, standing};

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
    /// How far off the time may be, in nanoseconds, if anything says.
    pub bound: Option<u64>,
    /// The zone the owner gave, in minutes east of UTC.
    pub zone: Option<i16>,
    /// What a boot reading rests on: one of `standing`.
    pub standing: u64,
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
    let [status, wall, monotonic, info, boot, bound, zone, standing] = syscall8(call::TIME_READ, [clock, 0, 0, 0, 0, 0, 0, 0]);
    check(status)?;
    let bound = (bound != BOUND_UNKNOWN).then_some(bound);
    let zone = zone_minutes(zone);
    Ok(Time { wall, monotonic, boot, source: info & SOURCE_MASK, steps: info >> STEPS_SHIFT, bound, zone, standing })
}

/// Sets the clock: it is `wall` nanoseconds since 1970 UTC now. Needs the
/// write right, which only a time service should hold. `Invalid` for a time
/// before 2024 or from the year 2262 (2^63 ns) on.
pub fn set(clock: u64, wall: u64) -> Result<(), Error> {
    let [status, ..] = syscall8(call::TIME_SET, [clock, wall, 0, 0, 0, 0, 0, 0]);
    check(status)
}

/// As `set`, saying where the time came from (`source::SET`, `NETWORK`,
/// `UNPROVEN` or `ZONE`), how far off it may be in nanoseconds if that is
/// known, and the zone; `None` leaves the zone as it is. `Invalid` also for a
/// `ZONE` time with no zone.
pub fn set_from(clock: u64, wall: u64, from: u64, bound: Option<u64>, zone: Option<i16>) -> Result<(), Error> {
    // A bound of no nanoseconds would read as unknown.
    let bound = bound.map_or(BOUND_UNKNOWN, |bound| bound.max(1));
    let zone = zone.map_or(0, zone_word);
    let [status, ..] = syscall8(call::TIME_SET_FROM, [clock, wall, from, bound, zone, 0, 0, 0]);
    check(status)
}

/// Gives the zone, or with `None` takes it away; the time stays. `NotReady` if
/// there is no time yet. Needs the write right.
pub fn set_zone(clock: u64, zone: Option<i16>) -> Result<(), Error> {
    let zone = zone.map_or(ZONE_CLEAR, zone_word);
    let [status, ..] = syscall8(call::TIME_SET_FROM, [clock, 0, 0, 0, zone, 0, 0, 0]);
    check(status)
}
