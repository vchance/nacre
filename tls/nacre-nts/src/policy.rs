//! What `time` makes of its answers (`docs/design-time.md` section 4). Times
//! are nanoseconds since 1970 UTC. Whether the clock moves is not decided
//! here: `time` has no right to set it (`nacre-timerule`, applied by root).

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

/// One operator's answer, and when it came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// By our monotonic clock.
    pub at: u64,
    pub time: u64,
    pub bound: u64,
    /// The first and the last moment of the certificate that the operator's
    /// server showed.
    pub valid: (u64, u64),
}

/// Why two answers give no time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disagreement {
    /// They cannot both be right.
    Apart,
    /// A time lies outside the certificate of the server that gave it, or of
    /// the other's.
    OutsideCertificate,
}

/// The first time is taken only from two operators that agree: the answer with
/// the smaller bound of the two, if they can both be right and it lies within
/// both certificates' validity.
pub fn agree(a: &Estimate, b: &Estimate) -> Result<Estimate, Disagreement> {
    // Each as if it had come when the other did.
    let one = u128::from(a.time) + u128::from(b.at);
    let other = u128::from(b.time) + u128::from(a.at);
    if one.abs_diff(other) > u128::from(a.bound) + u128::from(b.bound) {
        return Err(Disagreement::Apart);
    }
    let better = if b.bound < a.bound { *b } else { *a };
    if [a.valid, b.valid].iter().any(|&(from, to)| better.time < from || better.time > to) {
        return Err(Disagreement::OutsideCertificate);
    }
    Ok(better)
}
