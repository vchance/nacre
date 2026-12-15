use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::SeqCst;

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
    let queues = RunQueues::<u32, 4>::leaked(3, nobody);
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
    let queues = RunQueues::<u32, 4>::leaked(2, nobody);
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
    RunQueues::<u32, 4>::leaked(2, nobody).done();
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
        let queues = RunQueues::<u32, 8>::leaked(3, nobody);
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
    let queues = RunQueues::<u32, 4>::leaked(4, kick);
    queues.push(0, 1);
    assert_eq!(kicks(), 0, "nobody sleeps");
    queues.idle_enter(2);
    queues.idle_enter(3);
    queues.push(3, 2);
    assert_eq!(kicks(), 1 << 3, "the queue's own core first");
    assert_eq!(idle_mask(&queues), 1 << 2, "a woken core is no longer idle");
    queues.push(0, 3);
    assert_eq!(kicks(), 1 << 2);
    assert_eq!(idle_mask(&queues), 0);
    queues.push(0, 4);
    assert_eq!(kicks(), 0, "nobody left to wake");
}

#[test]
fn a_core_leaving_idle_cannot_be_woken() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 4>::leaked(2, kick);
    queues.idle_enter(1);
    queues.idle_leave(1);
    queues.push(0, 1);
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn the_last_work_done_wakes_every_sleeper() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 4>::leaked(4, kick);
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
    assert_eq!(idle_mask(&queues), 0);
}

#[test]
fn requeueing_a_lone_process_wakes_nobody_and_returns_it() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 4>::leaked(3, kick);
    queues.push(0, 1);
    let work = queues.next(0).unwrap();
    queues.idle_enter(2);
    assert_eq!(queues.requeue(0, work), Some(1));
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(queues.busy(), 1);
    assert_eq!(idle_mask(&queues), 1 << 2);
}

#[test]
fn requeueing_with_other_work_waiting_wakes_a_core_for_it() {
    recorder!(KICKS, kick);
    let queues = RunQueues::<u32, 4>::leaked(3, kick);
    queues.push(0, 1);
    queues.push(0, 2);
    let work = queues.next(0).unwrap();
    queues.idle_enter(2);
    // It takes 2, and 1 waits behind.
    assert_eq!(queues.requeue(0, work), Some(2));
    assert_eq!(KICKS.load(std::sync::atomic::Ordering::SeqCst), 1 << 2);
    assert_eq!(queues.queued(0), 1);
}

#[test]
fn higher_priorities_come_first_and_equals_in_the_order_they_came() {
    let mut queue = Queue::<u32, 6>::new();
    // Past the end of the ring as well.
    queue.push(0);
    assert_eq!(queue.pop(), Some(0));
    queue.push(1);
    queue.push_at(2, 20);
    queue.push_at(9, 90);
    queue.push(2);
    queue.push_at(2, 21);
    assert_eq!(queue.highest(), 9);
    assert_eq!(queue.remove_where(|&run| run == 20), Some(20));
    queue.push_at(2, 22);
    let order: std::vec::Vec<_> = core::iter::from_fn(|| queue.pop_at()).collect();
    assert_eq!(order, [(9, 90), (2, 21), (2, 22), (0, 1), (0, 2)]);
    assert_eq!(queue.highest(), 0);
}

#[test]
fn work_with_a_priority_is_never_stolen() {
    let queues = RunQueues::<u32, 4>::leaked(2, nobody);
    queues.push_at(0, 3, 30);
    queues.push(0, 1);
    assert_eq!(queues.next(1), Some(1), "the best-effort work behind it");
    assert_eq!(queues.next(1), None);
    assert_eq!(queues.running(1), 0);
    assert_eq!(queues.next(0), Some(30));
    assert_eq!(queues.running(0), 3);
}

#[test]
fn a_higher_push_interrupts_its_own_core_and_no_other() {
    static KICKS: AtomicU64 = AtomicU64::new(0);
    fn kick(core: usize) {
        KICKS.fetch_or(1 << (8 * core), SeqCst);
    }
    let queues = RunQueues::<u32, 8>::leaked(2, kick);
    let kicked = || KICKS.swap(0, SeqCst);
    queues.push_at(0, 5, 1);
    assert_eq!(kicked(), 1, "it ran nothing");
    assert_eq!(queues.next(0), Some(1));
    queues.push_at(0, 5, 2);
    queues.push_at(0, 4, 3);
    assert_eq!(kicked(), 0, "not higher than what runs");
    assert!(!queues.preempts(0) && !queues.waiting_above(0));
    queues.push_at(0, 6, 4);
    assert_eq!(kicked(), 1);
    assert!(queues.preempts(0) && queues.waiting_above(0));
    // Core 1 sleeps: best-effort work for a busy core 0 wakes it, and work
    // with a priority does not.
    queues.idle_enter(1);
    queues.push_at(0, 7, 5);
    assert_eq!(idle_mask(&queues), 2);
    assert_eq!(kicked(), 1);
    queues.push(0, 6);
    assert_eq!(kicked(), 1 << 8);
    // Running something switched to directly, and lower than what waits.
    assert!(queues.set_running(0, 0));
    assert!(!queues.set_running(0, 7));
}

#[test]
fn a_preempted_thread_gives_way_to_the_higher_one_and_keeps_its_peers_in_turn() {
    let queues = RunQueues::<u32, 8>::leaked(1, nobody);
    queues.push_at(0, 2, 20);
    queues.push_at(0, 2, 21);
    let held = queues.next(0).unwrap();
    queues.push_at(0, 9, 90);
    assert_eq!(queues.requeue_at(0, 2, held), Some(90));
    assert_eq!(queues.next(0), Some(21));
    assert_eq!(queues.next(0), Some(20));
}

/// The idle cores among the first 64, a bit for each.
fn idle_mask<const N: usize>(queues: &RunQueues<u32, N>) -> u64 {
    (0..4).filter(|&core| queues.is_idle(core)).fold(0, |mask, core| mask | 1 << core)
}
