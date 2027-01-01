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
/// A report is never taken as surer than this: nobody knows a network time to
/// a nanosecond, and a bound of 0 reads as unknown to the kernel.
const BOUND_LEAST: u64 = NS / 1000;
/// No time further than this past the build's own is taken from the network,
/// as a first time or as a saved floor: ten years. Without it one false first
/// time, saved, would be the floor of every later start. Counted from the
/// build and not from the machine's clock, which is what is not proven (and
/// some machines have none); a build that is still run ten years on has a
/// list of authorities that no longer serves either.
pub const AHEAD_MOST: u64 = 10 * 366 * 86_400 * NS;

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
    /// More than `AHEAD_MOST` past the build.
    TooFar,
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
    if time < floor {
        return Verdict::BelowFloor;
    }
    let set = Verdict::Set { time, bound };
    match clock {
        Clock::None | Clock::Unproven(_) => set,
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

/// One operator alone, after two agreed: the clock stays where it is and its
/// bound may come down, when the answer and its bound contain the clock's time.
/// It never steps the clock, and it does nothing for a clock that the network
/// did not set in this start.
fn alone(clock: Clock, time: u64, bound: u64, floor: u64, set: bool) -> Verdict {
    let Clock::Network { now, bound: ours } = clock else { return Verdict::Keep };
    if !set || time < floor {
        return Verdict::Keep;
    }
    let off = now.abs_diff(time);
    let narrower = off.saturating_add(bound);
    if off <= bound && narrower < ours && ours - narrower > ours / 10 {
        Verdict::Set { time: now, bound: narrower }
    } else {
        Verdict::Keep
    }
}

/// The rule with what it remembers from one report to the next.
///
/// The person is never overruled, and overrules it: `person_set` and `auto`
/// start it afresh. Nothing a report says does.
#[derive(Clone, Copy, Debug)]
pub struct Guard {
    /// The build's date.
    build: u64,
    /// The last good time saved, or 0.
    saved: u64,
    /// Whether the network has set the clock since the rule last started.
    set: bool,
    /// How far it may still move it, as of `since`.
    left: u64,
    since: u64,
    /// What a person last typed, less the monotonic clock, and that clock
    /// then.
    typed: Option<(u64, u64)>,
    /// A person has asked for the network's time and it has not come yet.
    asked: bool,
}

impl Guard {
    /// Root makes **one** a start and keeps it, also when `time` or `net` is
    /// started again: a new one would give a free first time.
    pub const fn new(build: u64) -> Self {
        Guard { build, saved: 0, set: false, left: WALK_MOST, since: 0, typed: None, asked: false }
    }

    /// The saved last good time, which is to be saved only from a time that
    /// two operators agreed on. It only rises here, and a time more than
    /// `AHEAD_MOST` past the build is not believed.
    pub fn saved(&mut self, time: u64) {
        if time <= self.build.saturating_add(AHEAD_MOST) {
            self.saved = self.saved.max(time);
        }
    }

    /// No network time before this is taken.
    pub fn floor(&self) -> u64 {
        self.build.max(self.saved)
    }

    /// `date set`: a person typed `time`, and root sets it. The rule starts
    /// again around it: the network moves the clock by `TYPED_STAYS` and drift
    /// in all from what was typed, however small its steps. A saved floor
    /// above it comes down to it (the shell has said so and had a yes).
    pub fn person_set(&mut self, time: u64, monotonic: u64) {
        let saved = self.saved.min(time);
        *self = Guard { saved, typed: Some((time.saturating_sub(monotonic), monotonic)), ..Guard::new(self.build) };
    }

    /// `date auto`: a person asks for the network's time. What they typed and
    /// what the network did before no longer hold it back, and it may move the
    /// clock once by any amount. The saved floor stays.
    pub fn auto(&mut self) {
        *self = Guard { saved: self.saved, asked: true, ..Guard::new(self.build) };
    }

    /// What to do with a report when the monotonic clock reads `monotonic`.
    /// The first time may be any from the floor on (unless a person's stays);
    /// every step after it is taken from what is left to walk.
    pub fn report(&mut self, clock: Clock, report: Report, monotonic: u64) -> Verdict {
        let refill = monotonic.saturating_sub(self.since) / REFILL;
        self.left = self.left.saturating_add(refill).min(WALK_MOST);
        self.since = monotonic;
        let clock = match clock {
            // Asked for: whatever the clock says now gives way.
            Clock::Typed(now) | Clock::Network { now, .. } if self.asked => Clock::Unproven(now),
            // A typed time root was not told of is a person's all the same.
            Clock::Typed(now) if self.typed.is_none() => {
                self.typed = Some((now.saturating_sub(monotonic), monotonic));
                clock
            }
            clock => clock,
        };
        let at = report.offset.saturating_add(monotonic);
        if report.alone {
            return alone(clock, at, report.bound, self.floor(), self.set);
        }
        let verdict = verdict(clock, at, report.bound, self.floor());
        let Verdict::Set { time, .. } = verdict else { return verdict };
        // What was typed holds also after the network has taken over, or small
        // steps would lead away from it.
        if let Some((offset, at)) = self.typed {
            let most = TYPED_STAYS.saturating_add(monotonic.saturating_sub(at) / REFILL);
            if time.abs_diff(offset.saturating_add(monotonic)) > most {
                return Verdict::TypedStays;
            }
        }
        if self.set {
            let now = match clock {
                Clock::None => time,
                Clock::Unproven(now) | Clock::Typed(now) | Clock::Network { now, .. } => now,
            };
            let Some(left) = self.left.checked_sub(now.abs_diff(time)) else { return Verdict::Walked };
            self.left = left;
        } else if time > self.build.saturating_add(AHEAD_MOST) {
            return Verdict::TooFar;
        }
        self.set = true;
        self.asked = false;
        verdict
    }
}

/// What `time` sends root: one message, which nothing answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// The time less the monotonic clock: it does not age on the way.
    offset: u64,
    bound: u64,
    /// One operator answered alone: it may only make a network clock surer.
    alone: bool,
}

/// The message's label and what its first word says.
pub const REPORT: u64 = 0x454d_4954;
const AGREED: u64 = 1;
const ALONE: u64 = 2;
/// Root takes one report in this long and drops the others.
pub const TAKEN_EVERY: u64 = 10 * NS;

impl Report {
    /// `None` for a bound over `BOUND_MOST`; one under a millisecond is taken
    /// as that.
    pub fn new(offset: u64, bound: u64) -> Option<Report> {
        Report::make(offset, bound, false)
    }

    /// What one operator says when the other did not answer.
    pub fn alone(offset: u64, bound: u64) -> Option<Report> {
        Report::make(offset, bound, true)
    }

    fn make(offset: u64, bound: u64, alone: bool) -> Option<Report> {
        (bound <= BOUND_MOST).then_some(Report { offset, bound: if bound < BOUND_LEAST { BOUND_LEAST } else { bound }, alone })
    }

    /// Whether one operator said it alone.
    pub fn is_alone(&self) -> bool {
        self.alone
    }

    pub fn pack(self) -> [u64; 4] {
        [if self.alone { ALONE } else { AGREED }, self.offset, self.bound, 0]
    }

    /// Every word is checked: the kind, the bound (above 0 and at most
    /// `BOUND_MOST`), that the time at `monotonic` is one the kernel takes,
    /// and the spare word.
    pub fn unpack(label: u64, words: [u64; 4], monotonic: u64, earliest: u64, latest: u64) -> Option<Report> {
        let [kind, offset, bound, spare] = words;
        let time = offset.checked_add(monotonic)?;
        let good = label == REPORT && matches!(kind, AGREED | ALONE) && spare == 0 && bound > 0 && (earliest..latest).contains(&time);
        if good { Report::make(offset, bound, kind == ALONE) } else { None }
    }
}

pub mod wire;

impl Verdict {
    /// A number for the shell to say what happened last: 0 set, 1 close
    /// enough, 2 a typed time stays, 3 too large, 4 below the floor, 5 too far
    /// past the build, 6 it has walked as far as it may.
    pub const fn code(&self) -> u64 {
        match self {
            Verdict::Set { .. } => 0,
            Verdict::Keep => 1,
            Verdict::TypedStays => 2,
            Verdict::TooLarge => 3,
            Verdict::BelowFloor => 4,
            Verdict::TooFar => 5,
            Verdict::Walked => 6,
        }
    }
}

/// The build's date, in nanoseconds since 1970 at 00:00 UTC, from the
/// `published=YYYY-MM-DD` line of `third_party/ROOTS_DATE`: the day of the
/// list of authorities in the build, before which no honest clock is.
pub fn published(text: &str) -> Option<u64> {
    let day = text.lines().find_map(|line| line.strip_prefix("published="))?.trim();
    let mut parts = day.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, date) = (parts.next()??, parts.next()??, parts.next()??);
    if !(2000..=2200).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&date) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (y.div_euclid(400), y.rem_euclid(400));
    let of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + date - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    u64::try_from(days).ok()?.checked_mul(86_400 * NS)
}
