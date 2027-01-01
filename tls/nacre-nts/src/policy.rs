//! What is done with an answer (`docs/design-time.md` section 4). Times are
//! nanoseconds since 1970 UTC.

/// The time now by an answer: the server's, and half of what the round trip
/// took beyond the server's own part; and how far off that may be.
///
/// `round` is the round trip by our monotonic clock, so nothing of it depends
/// on what our wall clock shows. The bound is half of what the path took and
/// the server's own distance from true time (`root`). `None` where the server
/// says it took longer than the whole round trip.
pub fn estimate(received: u64, sent: u64, root: u64, round: u64) -> Option<(u64, u64)> {
    let path = round.checked_sub(sent.checked_sub(received)?)?;
    Some((sent.saturating_add(path / 2), (path / 2).saturating_add(root).max(1)))
}

/// An answer that may be further off than this is not used, whatever the
/// clock is. One second: a round trip to a public server is a few hundred
/// milliseconds at the worst (a satellite link under a second), so an honest
/// answer is well under it; it is enough for certificates and for the times of
/// versions; and it is below RFC 5905's largest distance (1.5 s). A path held
/// back for longer gets no time taken from it at all.
pub const BOUND_MOST: u64 = 1_000_000_000;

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
    /// The answer may be too far off to be used: ask again.
    Uncertain,
}

/// `floor`: the newest of the build's list of authorities and the last good
/// time saved. `now`: what our clock shows, if it has one. `time` and `bound`:
/// what `estimate` gave.
///
/// A clock that the network set is moved when the two cannot both be right, or
/// when the answer is the more certain one and that is worth something. A path
/// that holds one direction back makes an answer wrong by no more than its own
/// bound, so it can neither make the two disagree nor, being less certain,
/// replace a better clock.
pub fn verdict(clock: Clock, now: Option<u64>, time: u64, bound: u64, floor: u64) -> Verdict {
    if bound > BOUND_MOST {
        return Verdict::Uncertain;
    }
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
        Clock::Network { bound: ours } if off > ours.saturating_add(bound).max(SMALL) => Verdict::Set,
        // More certain than what we have, and either the clock is visibly out
        // or its bound has grown (drift, over days) and is worth renewing.
        Clock::Network { bound: ours } if bound < ours && (off > SMALL || ours - bound > SMALL) => Verdict::Set,
        Clock::Network { .. } => Verdict::Keep,
    }
}
