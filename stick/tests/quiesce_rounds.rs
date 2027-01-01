//! The rounds of root's quiesce (`docs/design-pearl-sticks.md` 7.1): an unanswered round is asked again at the next pass, with a word said once
//! in the first, and given up 20 s after the first ask, never before; a clock that stands still or goes back never gives up.

use nacre_stick::pearl::{after_busy, AfterBusy, QUIESCE_NS, QUIESCE_ROUND_NS};

#[test]
fn a_busy_round_is_asked_again_and_said_once() {
    let start = 5_000_000_000;
    assert_eq!(after_busy(start, start + QUIESCE_ROUND_NS, true), AfterBusy::Again { say: true });
    let mut now = start + QUIESCE_ROUND_NS;
    let mut said = 1;
    // Passes at most half a second apart, as the supervisor's look is.
    while now - start < QUIESCE_NS {
        match after_busy(start, now, false) {
            AfterBusy::Again { say } => said += usize::from(say),
            AfterBusy::GiveUp => panic!("gave up at {} ms", (now - start) / 1_000_000),
        }
        now += 500_000_000;
    }
    assert_eq!(said, 1);
    assert_eq!(after_busy(start, start + QUIESCE_NS, false), AfterBusy::GiveUp);
    assert_eq!(after_busy(start, start + QUIESCE_NS - 1, false), AfterBusy::Again { say: false });
}

#[test]
fn a_clock_that_goes_back_does_not_give_up() {
    assert_eq!(after_busy(10_000_000_000, 1, false), AfterBusy::Again { say: false });
}
