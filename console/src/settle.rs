//! When the console writes its line again after the kernel cut it (a prompt,
//! or the shell's line of output), the decision, with no clock of its own.
//! Written at once, it would come in the middle of a driver's next piece and
//! tear that line, and be cut again (`files: timing: ...` after "made the
//! folder "); so a cut line waits 50 ms from the cut, and a key ends the wait.
//! Output that comes while it waits waits with it: that is the rule.
//!
//! The kernel tells the console of a cut once, when the console's own line
//! was open, and a line that waits is not open, so a later driver line is not
//! reported: the wait is 50 ms from the *first* cut and cannot be made longer.
//! A driver that talks for longer than that still has the line written into
//! it; the log ring is what keeps a line whole.
//!
//! A line that was held with output behind it (at the cut, or came during the
//! hold) costs that output 50 ms. So
//! that a driver which prints often cannot make a long listing crawl, the next
//! 500 ms hold no such line again; a line with nothing behind it (a prompt) is
//! always held. That is at most a tenth more time (50 of every 550 ms).

/// How long after the cut the line waits: a line of 100 characters takes
/// about 10 ms at 115200 baud, and a driver's longest, 256 bytes with its tag and the
/// end of another's open line, about 24 ms.
pub const QUIET: u64 = 50_000_000;
/// After a line held with output behind it was let go, how long no such line
/// is held again.
pub const SPARE: u64 = 500_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settle {
    due: Option<u64>,
    key: bool,
    /// The wait that is on began with output waiting.
    with_output: bool,
    /// No line is held with output behind it before this.
    spared_until: u64,
}

impl Settle {
    pub const fn new() -> Self {
        Settle { due: None, key: false, with_output: false, spared_until: 0 }
    }

    /// The line was cut at `now`, with or without output waiting behind it.
    /// Whether it is held: false only for a line with output behind it in the
    /// 500 ms after one like it was let go, which is written at once. A cut
    /// while one waits is the same wait.
    pub fn cut(&mut self, now: u64, output_waiting: bool) -> bool {
        if self.due.is_some() {
            return true;
        }
        if output_waiting && now < self.spared_until {
            return false;
        }
        self.due = Some(now.saturating_add(QUIET));
        self.with_output = output_waiting;
        true
    }

    /// A key was pressed: a line that waits is written at once. With nothing
    /// waiting it changes nothing, so that it does not release a later cut.
    pub fn key(&mut self) {
        if self.due.is_some() {
            self.key = true;
        }
    }

    /// When the line is to be written, or `None` if none waits.
    pub fn due(&self) -> Option<u64> {
        self.due.map(|due| if self.key { 0 } else { due })
    }

    /// Whether the line is to be written at `now`.
    pub fn ready(&self, now: u64) -> bool {
        self.due().is_some_and(|due| now >= due)
    }

    /// The line was let go at `now`: nothing waits. `output_waiting` is whether
    /// output is waiting now: output that came while the line was held counts
    /// as behind it, as if it had been there at the cut.
    pub fn done(&mut self, now: u64, output_waiting: bool) {
        if self.due.is_some() && (self.with_output || output_waiting) {
            self.spared_until = now.saturating_add(SPARE);
        }
        (self.due, self.key, self.with_output) = (None, false, false);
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
        assert!(s.cut(100 * MS, false));
        assert_eq!(s.due(), Some(150 * MS));
        assert!(!s.ready(149 * MS));
        assert!(s.ready(150 * MS));
    }

    #[test]
    fn the_order_of_the_log_that_tore_the_shells_line() {
        // The shell's "made the folder " is cut by a driver's line, with the
        // shell's next output waiting behind it.
        let mut s = Settle::new();
        assert!(s.cut(0, true));
        // Three driver lines in pieces come, and the console is told of no
        // more cuts, or of the same wait again.
        for at in [10, 20, 30] {
            assert!(s.cut(at * MS, true));
            assert!(!s.ready(at * MS));
        }
        assert!(!s.ready(49 * MS));
        // Then the shell's line goes whole.
        assert!(s.ready(50 * MS));
        s.done(50 * MS, true);
        assert_eq!(s.due(), None);
        // And another such cut within 500 ms is not held.
        assert!(!s.cut(60 * MS, true));
        assert!(!s.cut(549 * MS, true));
        assert!(s.cut(550 * MS, true));
    }

    #[test]
    fn a_prompt_alone_is_always_held() {
        let mut s = Settle::new();
        assert!(s.cut(0, true));
        s.done(50 * MS, true);
        assert!(s.cut(60 * MS, false));
        assert_eq!(s.due(), Some(110 * MS));
        // Let go with nothing behind it: nothing is spared by it.
        s.done(110 * MS, false);
        assert!(s.cut(120 * MS, false));
    }

    #[test]
    fn output_that_came_while_a_prompt_was_held_counts_as_behind_it() {
        let mut s = Settle::new();
        // A prompt is cut with nothing waiting; the shell's output comes during the hold.
        assert!(s.cut(0, false));
        s.done(50 * MS, true);
        // So it cost that output 50 ms, and the next such line within 500 ms is not held.
        assert!(!s.cut(60 * MS, true));
        assert!(s.cut(550 * MS, true));
        // Nothing came during a hold of a prompt: nothing is spared.
        let mut s = Settle::new();
        assert!(s.cut(0, false));
        s.done(50 * MS, false);
        assert!(s.cut(60 * MS, true));
    }

    #[test]
    fn a_key_ends_the_wait_at_once() {
        let mut s = Settle::new();
        s.cut(100 * MS, true);
        s.key();
        assert!(s.ready(101 * MS));
        s.done(101 * MS, true);
        assert_eq!(s.due(), None);
        // A line let go by a key counts as let go.
        assert!(!s.cut(200 * MS, true));
    }

    #[test]
    fn a_key_with_nothing_waiting_does_not_release_a_later_cut() {
        let mut s = Settle::new();
        s.key();
        s.cut(100 * MS, false);
        assert_eq!(s.due(), Some(150 * MS));
    }

    #[test]
    fn a_driver_that_cuts_every_60_ms_slows_a_listing_by_a_tenth_at_most() {
        let mut s = Settle::new();
        let mut held = 0;
        let mut now = 0;
        // Output is always waiting; the driver cuts the line every 60 ms.
        while now < 2_000 * MS {
            if s.cut(now, true) {
                // Written when its time comes: the wait is the loss.
                let due = s.due().unwrap();
                held += due - now;
                now = due;
                s.done(now, true);
            }
            now += 60 * MS;
        }
        assert!(held <= 2_000 * MS / 10 + 50 * MS, "held {} ms of 2000", held / MS);
        assert!(held >= 4 * 50 * MS - 50 * MS);
    }
}
