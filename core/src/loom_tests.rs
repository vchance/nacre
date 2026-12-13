//! Model checks of the concurrent pieces: loom runs each test under every
//! interleaving the memory model allows. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p nacre-core --release loom`.

use loom::sync::Arc;
use loom::sync::atomic::AtomicUsize;
use loom::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use loom::thread;

use crate::queue::RunQueues;
use crate::shootdown::{NOWHERE, Shootdown};
use crate::sync::{SpinLock, spin_hint};

/// Runs `body` under every interleaving with at most two forced preemptions,
/// which is where nearly all concurrency bugs are, and room for the lock's spin.
fn check(body: impl Fn() + Send + Sync + 'static) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(2);
    model.max_branches = 100_000;
    model.check(body);
}

#[test]
fn loom_the_lock_excludes() {
    check(|| {
        let lock = Arc::new(SpinLock::new(0u32));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let lock = lock.clone();
                thread::spawn(move || {
                    let mut guard = lock.lock();
                    let value = *guard;
                    *guard = value + 1;
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock(), 2);
    });
}

/// Work queued before two cores start is taken once and only once, whichever
/// way they steal, and `quiescent` never says all is done while some is not.
#[test]
fn loom_stealing_takes_each_item_once() {
    check(|| {
        let queues = Arc::new(RunQueues::<usize, 2, 2>::new(|_| {}));
        let taken = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        queues.push(0, 0);
        queues.push(0, 1);
        let workers: Vec<_> = (0..2)
            .map(|core| {
                let (queues, taken) = (queues.clone(), taken.clone());
                thread::spawn(move || {
                    if let Some(item) = queues.next(core) {
                        taken[item].fetch_add(1, Relaxed);
                        queues.done();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        // One each: a core takes one item, and the other takes the other from
        // its own queue or by stealing.
        assert_eq!(taken[0].load(SeqCst), 1);
        assert_eq!(taken[1].load(SeqCst), 1);
        assert!(queues.quiescent());
    });
}

/// One item moves from one core's queue to another's by being taken, queued
/// again and let go, as a preempted process is. It is always in a queue or
/// held, so a core checking for the end of all work never finds it quiescent.
#[test]
fn loom_work_is_never_in_neither_place() {
    check(|| {
        let queues = Arc::new(RunQueues::<u8, 2, 1>::new(|_| {}));
        queues.push(0, 7);
        let worker = {
            let queues = queues.clone();
            thread::spawn(move || {
                // Core 1 steals it from core 0's queue and keeps it on its own.
                let item = queues.next(1).expect("it was queued before this began");
                queues.push(1, item);
                queues.done();
            })
        };
        assert!(!queues.quiescent(), "the item exists the whole time");
        worker.join().unwrap();
        assert_eq!(queues.queued(0) + queues.queued(1), 1);
        assert_eq!(queues.busy(), 0);
    });
}

/// A core runs a process and caches a translation; another unmaps the page and
/// shoots down. Once the shootdown returns, the core must not be in the
/// program using the old translation: it left, or it will flush on entering.
fn shootdown_model(first_core_enters_twice: bool) {
    // The page table entry, and whether the unmapper has finished.
    let page = Arc::new(AtomicUsize::new(1));
    let finished = Arc::new(AtomicUsize::new(0));
    let kicked = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Shootdown::<2, 1>::new());
    state.reset(0);
    // Setting up leaves the flush bit set for every core, as spawning does;
    // the first entry clears it.
    state.enter(0, 0);
    state.leave(0);
    state.stopped(0);

    let core = {
        let (page, finished, kicked, state) = (
            page.clone(),
            finished.clone(),
            kicked.clone(),
            state.clone(),
        );
        thread::spawn(move || {
            // The core's cached translation of the page: what it read, if it has.
            let mut cached: Option<usize> = Some(1);
            let rounds = if first_core_enters_twice { 2 } else { 1 };
            for _ in 0..rounds {
                let stale = state.enter(0, 0);
                if stale {
                    cached = None;
                }
                let translation = *cached.get_or_insert_with(|| page.load(Relaxed));
                // In the program until interrupted, or until the unmapper is done.
                while kicked.load(Acquire) == 0 && finished.load(Acquire) == 0 {
                    spin_hint();
                }
                if finished.load(Acquire) == 1 {
                    // Done while this core is in the program: it must not use
                    // what was unmapped.
                    assert_eq!(translation, 0, "stale translation used after the shootdown");
                }
                state.leave(0);
                state.stopped(0);
            }
        })
    };

    // The unmapper, on another core: unmap, then make sure no core can use it.
    page.store(0, Relaxed);
    state.shootdown(0, None, |_| kicked.store(1, Release));
    finished.store(1, Release);
    core.join().unwrap();
    assert_eq!(state.running_on(0), NOWHERE);
}

#[test]
fn loom_a_shootdown_leaves_no_stale_translation() {
    check(|| shootdown_model(false));
}

#[test]
fn loom_a_core_that_comes_back_flushes() {
    check(|| shootdown_model(true));
}

static KICKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A core that announces it will sleep and then finds no work is woken by the
/// push that made the work: whichever way the two interleave, either the
/// sleeper sees the work or the pusher sees the sleeper.
#[test]
fn loom_a_sleeper_is_never_left_beside_work() {
    check(|| {
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let queues = Arc::new(RunQueues::<u8, 2, 1>::new(|core| {
            KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }));
        let pusher = {
            let queues = queues.clone();
            thread::spawn(move || queues.push(0, 5))
        };
        queues.idle_enter(1);
        let found = queues.next(1).is_some();
        pusher.join().unwrap();
        assert!(
            found || KICKED.load(std::sync::atomic::Ordering::SeqCst) & 2 != 0,
            "it would sleep with work queued and nobody to wake it"
        );
    });
}

/// The same for the end: the core that drops the busy count to zero wakes the
/// sleeper unless the sleeper saw the count already zero.
#[test]
fn loom_a_sleeper_is_woken_at_the_end() {
    check(|| {
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let queues = Arc::new(RunQueues::<u8, 2, 1>::new(|core| {
            KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }));
        queues.push(0, 5);
        queues.next(0).unwrap();
        let worker = {
            let queues = queues.clone();
            thread::spawn(move || queues.done())
        };
        queues.idle_enter(1);
        let ended = queues.busy() == 0;
        worker.join().unwrap();
        assert!(
            ended || KICKED.load(std::sync::atomic::Ordering::SeqCst) & 2 != 0,
            "it would sleep with nothing left to wake it"
        );
    });
}
