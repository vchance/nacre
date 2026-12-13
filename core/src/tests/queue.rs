use std::collections::VecDeque;

use proptest::prelude::*;

use crate::queue::{Queue, RunQueues};

fn nobody(_: usize) {}

#[test]
fn a_queue_is_first_in_first_out_and_wraps() {
    let mut queue = Queue::<u32, 3>::new();
    for round in 0..10 {
        queue.push(round * 3);
        queue.push(round * 3 + 1);
        assert_eq!(queue.pop(), Some(round * 3));
        queue.push(round * 3 + 2);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop(), Some(round * 3 + 1));
        assert_eq!(queue.pop(), Some(round * 3 + 2));
        assert!(queue.is_empty());
        assert_eq!(queue.pop(), None);
    }
}

#[test]
#[should_panic(expected = "queue full")]
fn a_full_queue_is_a_bug() {
    let mut queue = Queue::<u32, 2>::new();
    for i in 0..3 {
        queue.push(i);
    }
}

#[test]
fn a_core_takes_its_own_work_before_stealing() {
    let queues = RunQueues::<u32, 3, 4>::new(nobody);
    queues.push(0, 10);
    queues.push(1, 11);
    queues.push(1, 12);
    assert_eq!(queues.next(1), Some(11));
    assert_eq!(queues.next(1), Some(12));
    // Core 1 is empty now; it steals from the next core round, which is 2
    // (empty), then 0.
    assert_eq!(queues.next(1), Some(10));
    assert_eq!(queues.next(1), None);
    assert_eq!(queues.busy(), 3);
}

#[test]
fn work_taken_counts_as_busy_until_done() {
    let queues = RunQueues::<u32, 2, 4>::new(nobody);
    assert!(queues.quiescent());
    queues.push(0, 1);
    assert!(!queues.quiescent(), "queued work");
    let work = queues.next(1).expect("stolen");
    assert_eq!(queues.queued(0), 0);
    assert!(!queues.quiescent(), "held work");
    // Put back first, then done: never in neither place.
    queues.push(1, work);
    queues.done();
    assert!(!queues.quiescent());
    queues.next(0).unwrap();
    queues.done();
    assert!(queues.quiescent());
}

#[test]
#[should_panic(expected = "done without work taken")]
fn done_without_work_is_a_bug() {
    RunQueues::<u32, 2, 4>::new(nobody).done();
}

#[derive(Debug, Clone)]
enum Op {
    Push(usize),
    Next(usize),
    Done,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..3usize).prop_map(Op::Push),
        (0..3usize).prop_map(Op::Next),
        Just(Op::Done),
    ]
}

proptest! {
    /// Against a model of three plain queues: each item comes out once, from
    /// the first non-empty queue at or after the asking core's, in order.
    #[test]
    fn stealing_matches_a_model(ops in prop::collection::vec(op(), 0..200)) {
        let queues = RunQueues::<u32, 3, 8>::new(nobody);
        let mut model: [VecDeque<u32>; 3] = Default::default();
        let (mut next_item, mut busy) = (0, 0);
        for op in ops {
            match op {
                Op::Push(core) if model[core].len() < 8 => {
                    queues.push(core, next_item);
                    model[core].push_back(next_item);
                    next_item += 1;
                }
                Op::Next(core) => {
                    let expect = (0..3).map(|k| (core + k) % 3)
                        .find(|&q| !model[q].is_empty())
                        .and_then(|q| model[q].pop_front());
                    prop_assert_eq!(queues.next(core), expect);
                    busy += usize::from(expect.is_some());
                }
                Op::Done if busy > 0 => { queues.done(); busy -= 1; }
                _ => {}
            }
            prop_assert_eq!(queues.busy(), busy);
            for (core, queue) in model.iter().enumerate() {
                prop_assert_eq!(queues.queued(core), queue.len());
            }
            prop_assert_eq!(queues.quiescent(), busy == 0 && model.iter().all(VecDeque::is_empty));
        }
    }
}

/// Records which cores were woken, one bit each, for a test of its own.
macro_rules! recorder {
    ($kicks:ident, $kick:ident) => {
        static $kicks: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        fn $kick(core: usize) {
            $kicks.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }
    };
}

#[test]
fn pushing_wakes_the_idle_core_it_is_for_else_the_lowest() {
    recorder!(KICKS, kick);
    let kicks = || KICKS.swap(0, std::sync::atomic::Ordering::SeqCst);
    let queues = RunQueues::<u32, 4, 4>::new(kick);
    queues.push(0, 1);
    assert_eq!(kicks(), 0, "nobody sleeps");
    queues.idle_enter(2);
    queues.idle_enter(3);
    queues.push(3, 2);
    assert_eq!(kicks(), 1 << 3, "the queue's own core first");
    assert_eq!(queues.idle_mask(), 1 << 2, "a woken core is no longer idle");
    queues.push(0, 3);
    assert_eq!(kicks(), 1 << 2);
    assert_eq!(queues.idle_mask(), 0);
    queues.push(0, 4);
    assert_eq!(kicks(), 0, "nobody left to wake");
}

#[test]
fn a_core_leaving_idle_cannot_be_woken() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 2, 4>::new(kick);
    queues.idle_enter(1);
    queues.idle_leave(1);
    queues.push(0, 1);
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn the_last_work_done_wakes_every_sleeper() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 4, 4>::new(kick);
    queues.push(0, 1);
    queues.next(0).unwrap();
    queues.push(0, 2);
    queues.next(0).unwrap();
    queues.idle_enter(1);
    queues.idle_enter(3);
    queues.done();
    assert_eq!(
        KICKS.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "work still held"
    );
    queues.done();
    assert_eq!(
        KICKS.load(std::sync::atomic::Ordering::SeqCst),
        1 << 1 | 1 << 3
    );
    assert_eq!(queues.idle_mask(), 0);
}

#[test]
fn requeueing_a_lone_process_wakes_nobody_and_returns_it() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 3, 4>::new(kick);
    queues.push(0, 1);
    let work = queues.next(0).unwrap();
    queues.idle_enter(2);
    assert_eq!(queues.requeue(0, work), Some(1));
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(queues.busy(), 1);
    assert_eq!(queues.idle_mask(), 1 << 2);
}

#[test]
fn requeueing_with_other_work_waiting_wakes_a_core_for_it() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 3, 4>::new(kick);
    queues.push(0, 1);
    queues.push(0, 2);
    let work = queues.next(0).unwrap();
    queues.idle_enter(2);
    // It takes 2, and 1 waits behind.
    assert_eq!(queues.requeue(0, work), Some(2));
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 1 << 2);
    assert_eq!(queues.queued(0), 1);
}
