//! When the console writes its line again after the kernel cut it (a prompt,
//! say, that a driver's line broke into). Written at once, it would come in
//! the middle of the driver's next piece and tear the line; so it waits until
//! nothing has cut for a short while, a key ends the wait, and a chatty log
//! cannot keep the line away for good.

/// How long after the last cut nothing may have cut again: a line of 100
/// characters in pieces of 32 takes about 10 ms at 115200 baud.
pub const QUIET: u64 = 50_000_000;
/// The most it waits in all, from the first cut, whatever follows.
pub const LIMIT: u64 = 500_000_000;

/// The decision, with no clock of its own: times are nanoseconds as the caller
/// reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settle {
    first: Option<u64>,
    last: u64,
    key: bool,
}

impl Settle {
    pub const fn new() -> Self {
        Settle { first: None, last: 0, key: false }
    }

    /// The line was cut at `now`.
    pub fn cut(&mut self, now: u64) {
        if self.first.is_none() {
            self.first = Some(now);
        }
        self.last = now;
    }

    /// A key was pressed: a line that waits is written at once. With nothing
    /// waiting it changes nothing, so that it does not release a later cut.
    pub fn key(&mut self) {
        if self.first.is_some() {
            self.key = true;
        }
    }

    /// When the line is to be written, or `None` if no cut waits.
    pub fn due(&self) -> Option<u64> {
        let first = self.first?;
        if self.key {
            return Some(0);
        }
        Some(self.last.saturating_add(QUIET).min(first.saturating_add(LIMIT)))
    }

    /// Whether the line is to be written at `now`.
    pub fn ready(&self, now: u64) -> bool {
        self.due().is_some_and(|due| now >= due)
    }

    /// The line was written: nothing waits.
    pub fn done(&mut self) {
        *self = Settle::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn nothing_waits_until_a_cut() {
        let s = Settle::new();
        assert_eq!(s.due(), None);
        assert!(!s.ready(u64::MAX));
    }

    #[test]
    fn a_cut_is_written_again_after_the_quiet() {
        let mut s = Settle::new();
        s.cut(100 * MS);
        assert_eq!(s.due(), Some(150 * MS));
        assert!(!s.ready(149 * MS));
        assert!(s.ready(150 * MS));
    }

    #[test]
    fn each_cut_starts_the_wait_again() {
        let mut s = Settle::new();
        s.cut(100 * MS);
        s.cut(130 * MS);
        s.cut(170 * MS);
        assert_eq!(s.due(), Some(220 * MS));
    }

    #[test]
    fn a_key_ends_the_wait_at_once() {
        let mut s = Settle::new();
        s.cut(100 * MS);
        s.key();
        assert!(s.ready(101 * MS));
        s.done();
        assert_eq!(s.due(), None);
    }

    #[test]
    fn a_key_with_nothing_waiting_does_not_release_a_later_cut() {
        let mut s = Settle::new();
        s.key();
        s.cut(100 * MS);
        assert_eq!(s.due(), Some(150 * MS));
    }

    #[test]
    fn a_chatty_log_cannot_keep_it_away_past_the_limit() {
        let mut s = Settle::new();
        let mut now = 0;
        // A cut every 10 ms for ever: never quiet.
        while now < 2_000 * MS {
            s.cut(now);
            if s.ready(now) {
                break;
            }
            now += 10 * MS;
        }
        assert_eq!(now, 500 * MS);
        // And later ones after it was written start a new wait.
        s.done();
        s.cut(now + 5 * MS);
        assert_eq!(s.due(), Some(now + 55 * MS));
    }
}
