//! When the screen is drawn after output (docs/terminal.md): not after every
//! message, but once the output pauses, and while it does not pause once a
//! frame. Times are nanoseconds of one monotonic clock.

/// Output that has paused this long is drawn.
pub const QUIET: u64 = 2_000_000;
/// What has changed waits no longer than this for output to pause, and from
/// the end of one picture to the start of the next there is at least this.
pub const FRAME: u64 = 16_000_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Pace {
    /// When the first and the last change that is not drawn were made.
    waiting: Option<(u64, u64)>,
    /// When the last picture ended.
    ended: u64,
}

impl Pace {
    pub const fn new() -> Pace {
        Pace { waiting: None, ended: 0 }
    }

    /// The screen's text changed at `now`.
    pub fn changed(&mut self, now: u64) {
        let first = self.waiting.map_or(now, |(first, _)| first);
        self.waiting = Some((first, now));
    }

    /// When the next picture is to be drawn: `None` while nothing waits.
    pub fn due(&self) -> Option<u64> {
        let (first, last) = self.waiting?;
        let ready = last.saturating_add(QUIET).min(first.saturating_add(FRAME));
        Some(ready.max(self.ended.saturating_add(FRAME)))
    }

    /// All that had changed was drawn, ending at `now`.
    pub fn drawn(&mut self, now: u64) {
        self.waiting = None;
        self.ended = now;
    }
}
