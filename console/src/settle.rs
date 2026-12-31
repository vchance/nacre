//! When the console writes its line again after the kernel cut it (a prompt,
//! say, that a driver's line broke into). Written at once, it would come in
//! the middle of the driver's next piece and tear the line; so it waits a
//! short while, and a key ends the wait.
//!
//! The wait is 50 ms from the first cut. The kernel tells the console of a
//! cut once, when the console's own line was open, and a line that waits is
//! not open, so a later driver line is not reported and the wait cannot be
//! made longer: there is no limit to keep, and a driver that talks for longer
//! than the wait still has the prompt written into it. The log ring is what
//! keeps a line whole (`docs/design-write-capability.md`).

/// How long after the cut the line waits: a line of 100 characters in pieces
/// of 32 takes about 10 ms at 115200 baud.
pub const QUIET: u64 = 50_000_000;

/// The decision, with no clock of its own: times are nanoseconds as the caller
/// reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settle {
    due: Option<u64>,
    key: bool,
}

impl Settle {
    pub const fn new() -> Self {
        Settle { due: None, key: false }
    }

    /// The line was cut at `now`. A cut while one waits is the same wait.
    pub fn cut(&mut self, now: u64) {
        if self.due.is_none() {
            self.due = Some(now.saturating_add(QUIET));
        }
    }

    /// A key was pressed: a line that waits is written at once. With nothing
    /// waiting it changes nothing, so that it does not release a later cut.
    pub fn key(&mut self) {
        if self.due.is_some() {
            self.key = true;
        }
    }

    /// When the line is to be written, or `None` if no cut waits.
    pub fn due(&self) -> Option<u64> {
        self.due.map(|due| if self.key { 0 } else { due })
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
    fn a_cut_while_one_waits_is_the_same_wait() {
        let mut s = Settle::new();
        s.cut(100 * MS);
        s.cut(140 * MS);
        assert_eq!(s.due(), Some(150 * MS));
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
    fn after_it_was_written_the_next_cut_waits_again() {
        let mut s = Settle::new();
        s.cut(100 * MS);
        s.done();
        s.cut(400 * MS);
        assert_eq!(s.due(), Some(450 * MS));
    }
}
