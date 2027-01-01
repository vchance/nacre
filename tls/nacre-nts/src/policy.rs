//! What is done with an answer (`docs/design-time.md` section 4). Times are
//! nanoseconds since 1970 UTC.

/// The time now by an answer: the server's, and half of what the round trip
/// took beyond the server's own part; and how far off that may be.
///
/// `round` is the round trip by our monotonic clock, so nothing of it depends
/// on what our wall clock shows.
pub fn estimate(received: u64, sent: u64, root: u64, round: u64) -> (u64, u64) {
    let path = round.saturating_sub(sent.saturating_sub(received));
    (sent.saturating_add(path / 2), (path / 2).saturating_add(root).max(1))
}

/// An error larger than this, once the clock was good, is not applied: the
/// person decides (NTP's panic threshold).
pub const LARGE: u64 = 1_000_000_000_000;
/// A time a person typed stays when the network differs by more than this.
pub const TYPED_STAYS: u64 = 180_000_000_000;
/// Nothing is moved for less than this.
const SMALL: u64 = 500_000_000;

/// What the clock is before the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// None, or the machine's, or network time never authenticated.
    Unproven,
    /// Typed by a person.
    Typed,
    /// Set from the network before, and within `bound` now.
    Network { bound: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Set,
    /// Close enough as it is.
    Keep,
    /// Not applied, and said: both times are shown.
    TypedStays,
    TooLarge,
    /// Before the newest time known to have passed.
    BelowFloor,
}

/// `floor`: the newest of the build's list of authorities and the last good
/// time saved. `now`: what our clock shows, if it has one.
pub fn verdict(clock: Clock, now: Option<u64>, time: u64, floor: u64) -> Verdict {
    if time < floor {
        return Verdict::BelowFloor;
    }
    let Some(now) = now else { return Verdict::Set };
    let off = now.abs_diff(time);
    match clock {
        Clock::Unproven => Verdict::Set,
        Clock::Typed if off > TYPED_STAYS => Verdict::TypedStays,
        Clock::Typed => Verdict::Set,
        Clock::Network { .. } if off > LARGE => Verdict::TooLarge,
        Clock::Network { bound } if off > bound.max(SMALL) => Verdict::Set,
        Clock::Network { .. } => Verdict::Keep,
    }
}
