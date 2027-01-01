//! What is done before a change to a Pearl stick, from who wrote its newest root (`docs/design-pearl-sticks.md` 7.2, the writer of a stick): a stick
//! that travels is written, after being said; one older than this start has seen it is not.

use nacre_stick::pearl::{may_write, Writing};

#[test]
fn a_stick_last_written_by_another_start_is_said_and_written() {
    // Never seen by this start, or seen at a lower sequence: a stick that travelled.
    assert_eq!(may_write(None, 40, false, false, false), Writing::GoSaid);
    assert_eq!(may_write(Some(30), 40, false, false, false), Writing::GoSaid);
    // Seen at exactly this sequence: the same state again (plugged in again within one start).
    assert_eq!(may_write(Some(40), 40, false, false, false), Writing::GoSaid);
}

#[test]
fn this_starts_own_writes_and_this_openings_are_not_said() {
    assert_eq!(may_write(Some(40), 40, true, false, false), Writing::Go);
    assert_eq!(may_write(None, 40, false, true, false), Writing::Go);
    assert_eq!(may_write(Some(39), 40, true, true, false), Writing::Go);
}

#[test]
fn a_stick_older_than_what_was_seen_is_refused_whoever_wrote_it() {
    assert_eq!(may_write(Some(41), 40, false, false, false), Writing::Refuse);
    // Even one this start wrote: a copy of an earlier state of it, restored over the stick.
    assert_eq!(may_write(Some(41), 40, true, false, false), Writing::Refuse);
    assert_eq!(may_write(Some(41), 40, false, true, false), Writing::Refuse);
}

#[test]
fn a_pool_that_takes_no_writes_is_not_judged() {
    assert_eq!(may_write(Some(99), 1, false, false, true), Writing::Go);
}
