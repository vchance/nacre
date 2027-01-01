//! When the clock is moved by network time (`docs/design-time.md` 4).
//!
//! The `time` program talks to the network and may not set the clock: it
//! sends root a [`Report`], and root, which holds the right, asks [`Guard`]
//! what is to be done. So a `time` program that is taken over can only do what
//! this crate lets a report do. Times are nanoseconds since 1970 UTC.
#![no_std]
#![forbid(unsafe_code)]

const NS: u64 = 1_000_000_000;

/// An answer that may be further off than this is not used, whatever the
/// clock is. One second: a round trip to a public server is a few hundred
/// milliseconds at the worst (a satellite link under a second), so an honest
/// answer is well under it; it is enough for certificates and for the times of
/// versions; and it is below RFC 5905's largest distance (1.5 s).
pub const BOUND_MOST: u64 = NS;
/// An error larger than this, once the clock was good, is not applied: the
/// person decides (NTP's panic threshold).
pub const LARGE: u64 = 1000 * NS;
/// A time a person typed stays when the network differs by more than this.
pub const TYPED_STAYS: u64 = 180 * NS;
/// Nothing is moved for less than this.
const SMALL: u64 = NS / 2;

/// How far network time may move the clock in all, after the first time of a
/// start: at most this is saved up ...
pub const WALK_MOST: u64 = 1000 * NS;
/// ... and it comes back with the time that passes, at 200 ppm of the
/// monotonic clock (one part in this). A machine's own drift is at most about
/// 100 ppm (8.6 s a day), so an honest service never runs out, however long
/// the machine is up; whoever reports false times can walk the clock by no
/// more than `WALK_MOST` and 17 s a day.
const REFILL: u64 = 5000;

/// What the clock is before the answer, by `TIME_READ`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// No time at all.
    None,
    /// The machine's clock, as it is or by a zone, or nothing that is proven.
    Unproven(u64),
    /// Typed by a person.
    Typed(u64),
    /// Set from the network, and within `bound` (grown with age).
    Network { now: u64, bound: u64 },
}

/// What root does with an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// `TIME_SET_FROM`, source `NETWORK`.
    Set { time: u64, bound: u64 },
    /// Close enough as it is.
    Keep,
    TypedStays,
    TooLarge,
    /// Before the newest time known to have passed.
    BelowFloor,
    /// The answer may be too far off to be used.
    Uncertain,
    /// Network time has already moved the clock as far as it may.
    Walked,
}

/// A clock that the network set is moved when the two cannot both be right, or
/// when the answer is the more certain one and that is worth something. A path
/// that holds one direction back makes an answer wrong by no more than its own
/// bound, so it can neither make the two disagree nor, being less certain,
/// replace a clock with a smaller bound. "Better" is by the bound we can
/// claim, not by how good the clock happens to be: once our bound has grown
/// past that of a held answer, that answer is taken, and the clock may then be
/// out by as much as the new bound says. Where the two disagree by too little
/// to be worth a step, the time stays and the bound is widened.
fn verdict(clock: Clock, time: u64, bound: u64, floor: u64) -> Verdict {
    if bound > BOUND_MOST {
        return Verdict::Uncertain;
    }
    if time < floor {
        return Verdict::BelowFloor;
    }
    let set = Verdict::Set { time, bound };
    match clock {
        Clock::None | Clock::Unproven(_) => set,
        Clock::Typed(now) if now.abs_diff(time) > TYPED_STAYS => Verdict::TypedStays,
        Clock::Typed(_) => set,
        Clock::Network { now, bound: ours } => {
            let off = now.abs_diff(time);
            let apart = off > ours.saturating_add(bound);
            if off > LARGE {
                Verdict::TooLarge
            } else if apart && off > SMALL {
                set
            } else if bound < ours && (off > SMALL || ours - bound > SMALL) {
                set
            } else if apart {
                Verdict::Set { time: now, bound: off.saturating_add(bound) }
            } else {
                Verdict::Keep
            }
        }
    }
}

/// The rule with what it remembers from one report to the next.
#[derive(Clone, Copy, Debug)]
pub struct Guard {
    /// The newest of the build's date and the last good time the shell saved.
    floor: u64,
    /// Whether the network has set the clock in this start.
    set: bool,
    /// How far it may still move it, as of `since`.
    left: u64,
    since: u64,
}

impl Guard {
    pub const fn new(floor: u64) -> Self {
        Guard { floor, set: false, left: WALK_MOST, since: 0 }
    }

    /// The floor only rises.
    pub fn raise_floor(&mut self, floor: u64) {
        self.floor = self.floor.max(floor);
    }

    /// What to do with an answer that says it is `time`, within `bound`, when
    /// the monotonic clock reads `monotonic`. The first time of a start may be
    /// any time from the floor on (unless a person's stays); every step after
    /// it is taken from what is left to walk.
    pub fn report(&mut self, clock: Clock, time: u64, bound: u64, monotonic: u64) -> Verdict {
        let refill = monotonic.saturating_sub(self.since) / REFILL;
        self.left = self.left.saturating_add(refill).min(WALK_MOST);
        self.since = monotonic;
        let verdict = verdict(clock, time, bound, self.floor);
        let Verdict::Set { time, .. } = verdict else { return verdict };
        if self.set {
            let now = match clock {
                Clock::None => time,
                Clock::Unproven(now) | Clock::Typed(now) | Clock::Network { now, .. } => now,
            };
            let Some(left) = self.left.checked_sub(now.abs_diff(time)) else { return Verdict::Walked };
            self.left = left;
        }
        self.set = true;
        verdict
    }
}

/// What `time` sends root: one message, which nothing answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// The time less the monotonic clock: it does not age on the way.
    pub offset: u64,
    pub bound: u64,
}

/// The message's label and what its first word says.
pub const REPORT: u64 = 0x454d_4954;
const AGREED: u64 = 1;
/// Root takes one report in this long and drops the others.
pub const TAKEN_EVERY: u64 = 10 * NS;

impl Report {
    pub fn pack(self) -> [u64; 4] {
        [AGREED, self.offset, self.bound, 0]
    }

    /// Every word is checked: the kind, the bound (above 0 and at most
    /// `BOUND_MOST`), that the time at `monotonic` is one the kernel takes,
    /// and the spare word.
    pub fn unpack(label: u64, words: [u64; 4], monotonic: u64, earliest: u64, latest: u64) -> Option<Report> {
        let [kind, offset, bound, spare] = words;
        let time = offset.checked_add(monotonic)?;
        let good = label == REPORT && kind == AGREED && spare == 0 && (1..=BOUND_MOST).contains(&bound) && (earliest..latest).contains(&time);
        good.then_some(Report { offset, bound })
    }
}
