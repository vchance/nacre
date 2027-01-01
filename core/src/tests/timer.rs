//! The deadline queues: earliest first, one entry per thread, nothing lost.

use proptest::prelude::*;

use crate::timer::{Entry, NEVER, Queue, Timers, scale};

fn entry(deadline: u64, thread: usize, epoch: u64) -> Entry {
    Entry {
        deadline,
        thread,
        generation: 0,
        epoch,
    }
}

#[test]
fn entries_come_out_earliest_first_and_only_when_due() {
    let mut queue = Queue::<4>::new();
    assert_eq!(queue.earliest(), None);
    queue.insert(entry(30, 0, 1));
    queue.insert(entry(10, 1, 1));
    queue.insert(entry(20, 2, 1));
    assert_eq!(queue.earliest(), Some(10));
    assert_eq!(queue.pop_due(9), None);
    assert_eq!(queue.pop_due(10), Some(entry(10, 1, 1)));
    assert_eq!(queue.pop_due(10), None);
    assert_eq!(queue.pop_due(NEVER - 1), Some(entry(20, 2, 1)));
    assert_eq!(queue.pop_due(NEVER - 1), Some(entry(30, 0, 1)));
    assert!(queue.is_empty());
}

#[test]
fn equal_deadlines_keep_the_order_they_came_in() {
    let mut queue = Queue::<4>::new();
    for thread in [2, 0, 3, 1] {
        queue.insert(entry(5, thread, 1));
    }
    let order: Vec<_> = std::iter::from_fn(|| queue.pop_due(5))
        .map(|e| e.thread)
        .collect();
    assert_eq!(order, [2, 0, 3, 1]);
}

#[test]
fn a_thread_that_blocks_again_replaces_its_earlier_entry() {
    let mut queue = Queue::<2>::new();
    queue.insert(entry(10, 0, 1));
    queue.insert(entry(20, 1, 1));
    // Thread 0 woke early and waits again: the first wait is over.
    queue.insert(entry(50, 0, 2));
    assert_eq!(queue.len(), 2);
    assert_eq!(queue.pop_due(100), Some(entry(20, 1, 1)));
    assert_eq!(queue.pop_due(100), Some(entry(50, 0, 2)));
}

#[test]
fn each_core_has_its_own_queue_and_its_earliest_is_visible_without_the_lock() {
    let timers = Timers::<3>::leaked(2);
    assert_eq!(timers.earliest(0), None);
    timers.insert(0, entry(40, 1, 1));
    timers.insert(1, entry(10, 2, 1));
    timers.insert(0, entry(30, 0, 1));
    assert_eq!(timers.earliest(0), Some(30));
    assert_eq!(timers.earliest(1), Some(10));
    assert_eq!(timers.pop_due(0, 29), None);
    assert_eq!(timers.pop_due(1, 29), Some(entry(10, 2, 1)));
    assert_eq!(timers.earliest(1), None);
    assert_eq!(timers.pop_due(0, 35), Some(entry(30, 0, 1)));
    assert_eq!(timers.earliest(0), Some(40));
}

proptest! {
    /// Against a plain sorted vector: whatever is inserted and taken, what
    /// comes out is what the model says, and the queue never holds more than
    /// one entry for a thread.
    #[test]
    fn the_queue_behaves_like_a_sorted_vector(
        steps in proptest::collection::vec((any::<bool>(), 0usize..5, 0u64..40), 1..200),
    ) {
        let mut queue = Queue::<5>::new();
        let mut model: Vec<Entry> = Vec::new();
        let mut epoch = 0;
        for (insert, thread, time) in steps {
            if insert {
                epoch += 1;
                let new = entry(time, thread, epoch);
                queue.insert(new);
                model.retain(|e| e.thread != thread);
                let at = model.iter().position(|e| e.deadline > time).unwrap_or(model.len());
                model.insert(at, new);
            } else {
                let expected = (model.first().is_some_and(|e| e.deadline <= time))
                    .then(|| model.remove(0));
                prop_assert_eq!(queue.pop_due(time), expected);
            }
            prop_assert_eq!(queue.len(), model.len());
            prop_assert_eq!(queue.earliest(), model.first().map(|e| e.deadline));
        }
    }
}

#[test]
fn scale_converts_between_ticks_and_nanoseconds() {
    // 62.5 MHz, 24 MHz, 1 GHz.
    for frequency in [62_500_000u64, 24_000_000, 1_000_000_000, 3_579_545] {
        for ticks in [
            0,
            1,
            7,
            frequency - 1,
            frequency,
            3 * frequency + 5,
            1 << 50,
        ] {
            let ns = scale(ticks, 1_000_000_000, frequency);
            assert_eq!(
                ns as u128,
                ticks as u128 * 1_000_000_000 / frequency as u128
            );
            // Going back never overshoots, and loses less than a tick.
            let back = scale(ns, frequency, 1_000_000_000);
            assert!(back <= ticks && ticks - back <= frequency / 1_000_000_000 + 1);
        }
    }
    // Too big to fit.
    assert_eq!(scale(u64::MAX, 4_000_000_000, 1_000_000_000), u64::MAX);
}

proptest! {
    #[test]
    fn scale_is_exact_when_it_fits(
        value in any::<u64>(),
        numerator in 1u64..1 << 32,
        denominator in 1u64..1 << 32,
    ) {
        let exact = value as u128 * numerator as u128 / denominator as u128;
        let expected = exact.min(u64::MAX as u128) as u64;
        prop_assert_eq!(scale(value, numerator, denominator), expected);
    }
}

#[test]
fn scale_holds_for_counters_above_4_3_ghz() {
    // A counter of 4.5 GHz, 6 GHz and the largest the kernel accepts (16 GHz): the remainder times a billion, and a billion times the rate,
    // stay below 2^64, so the conversions are exact.
    for frequency in [4_294_967_296u64, 4_500_000_000, 6_000_000_000, 16_000_000_000] {
        for ticks in [0, 1, 7, frequency - 1, frequency, 3 * frequency + 5, 1 << 50, u64::MAX / 2] {
            let ns = scale(ticks, 1_000_000_000, frequency);
            assert_eq!(ns as u128, ticks as u128 * 1_000_000_000 / frequency as u128, "{ticks} ticks at {frequency} Hz");
            let back = scale(ns, frequency, 1_000_000_000);
            assert!(back <= ticks && ticks - back <= frequency / 1_000_000_000 + 1, "{ticks} ticks at {frequency} Hz came back as {back}");
        }
    }
}
