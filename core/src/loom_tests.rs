//! Model checks of the concurrent pieces: loom runs each test under every
//! interleaving the memory model allows. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p nacre-core --release loom`.

use loom::sync::Arc;
use loom::sync::atomic::AtomicUsize;
use loom::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use loom::thread;

use crate::ipc::{Notification, Reply, ReplyState, Threads};
use crate::queue::RunQueues;
use crate::shootdown::{NOWHERE, Shootdown};
use crate::sync::{SpinLock, spin_hint};
use crate::timer::{Entry, Timers};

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
/// The tests that use `KICKED` hold this, so the test harness's threads never
/// run two of them at once and clear each other's record.
static KICKED_USERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A core that announces it will sleep and then finds no work is woken by the
/// push that made the work: whichever way the two interleave, either the
/// sleeper sees the work or the pusher sees the sleeper.
#[test]
fn loom_a_sleeper_is_never_left_beside_work() {
    let _serial = KICKED_USERS.lock().unwrap_or_else(|e| e.into_inner());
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
    let _serial = KICKED_USERS.lock().unwrap_or_else(|e| e.into_inner());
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

/// What the scheduler's lock guards in the model of a deadline: one thread,
/// one notification, and how the thread was woken.
struct Waiting {
    threads: Threads<1>,
    notification: Notification,
    /// Wake-ups that reached the thread: by signal, by deadline.
    signalled: usize,
    timed_out: usize,
}

impl Waiting {
    /// What a signal does: sets the bit, and wakes the waiter if there is one.
    fn signal(&mut self) -> bool {
        self.notification.signal(1);
        let woken = self.notification.next_waiter(&mut self.threads).is_some();
        self.signalled += usize::from(woken);
        woken
    }

    /// What the scheduler does when an entry comes due.
    fn timeout(&mut self, thread: usize, epoch: u64) {
        if self.threads.is_waiting(thread, epoch) {
            self.notification.remove(&mut self.threads, thread);
            self.timed_out += 1;
        }
    }
}

/// A thread waits with a deadline on core 0. Core 1 signals the notification
/// while core 0's timer fires: whichever way they interleave, the thread is
/// woken once, by one of them, and the bit is collected if the signal did it
/// and left pending if the deadline did.
#[test]
fn loom_a_signal_racing_a_deadline_wakes_once() {
    check(|| {
        let mut waiting = Waiting {
            threads: Threads::new(),
            notification: Notification::new(),
            signalled: 0,
            timed_out: 0,
        };
        let epoch = waiting
            .notification
            .queue_waiter(&mut waiting.threads, 0, 0);
        let timers = Arc::new(Timers::<1, 1>::new());
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                epoch,
            },
        );
        let machine = Arc::new(SpinLock::new(waiting));
        let signaller = {
            let machine = machine.clone();
            thread::spawn(move || {
                machine.lock().signal();
            })
        };
        // Core 0's timer interrupt: takes the entry, lets go of the timer
        // queue, then wakes under the scheduler's lock.
        if let Some(entry) = timers.pop_due(0, 100) {
            machine.lock().timeout(entry.thread, entry.epoch);
        }
        signaller.join().unwrap();
        let waiting = machine.lock();
        assert_eq!(waiting.signalled + waiting.timed_out, 1, "woken once");
        assert!(!waiting.threads.is_queued(0));
        assert_eq!(
            waiting.notification.pending(),
            waiting.timed_out as u64,
            "the bit is taken exactly when the signal woke it"
        );
        assert_eq!(timers.earliest(0), None);
    });
}

/// The deadline of a wait that a signal ended, coming after the thread has
/// waited again, does not touch the new wait.
#[test]
fn loom_a_late_deadline_does_not_wake_the_next_wait() {
    check(|| {
        let mut waiting = Waiting {
            threads: Threads::new(),
            notification: Notification::new(),
            signalled: 0,
            timed_out: 0,
        };
        let first = waiting
            .notification
            .queue_waiter(&mut waiting.threads, 0, 0);
        let timers = Arc::new(Timers::<1, 1>::new());
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                epoch: first,
            },
        );
        let machine = Arc::new(SpinLock::new(waiting));
        let signaller = {
            let machine = machine.clone();
            thread::spawn(move || {
                let mut waiting = machine.lock();
                if waiting.signal() {
                    // Woken, it runs, and waits again with no deadline.
                    let Waiting {
                        threads,
                        notification,
                        ..
                    } = &mut *waiting;
                    notification.queue_waiter(threads, 0, 0);
                }
            })
        };
        if let Some(entry) = timers.pop_due(0, 100) {
            machine.lock().timeout(entry.thread, entry.epoch);
        }
        signaller.join().unwrap();
        let waiting = machine.lock();
        if waiting.signalled == 1 {
            // The signal won; the old deadline must have left it waiting.
            assert_eq!(waiting.timed_out, 0);
            assert!(waiting.threads.is_queued(0));
        } else {
            // The deadline won and the bit stays.
            assert_eq!(waiting.timed_out, 1);
            assert_eq!(waiting.notification.pending(), 1);
        }
    });
}

/// What the scheduler's lock guards in the model of a call: one caller, which
/// waits for the answer through a reply object, and what became of it.
struct Calling {
    threads: Threads<1>,
    reply: Reply,
    answered: usize,
    timed_out: usize,
    /// Answers that found no caller.
    lost: usize,
}

impl Calling {
    /// The caller has been taken by a server, and waits for the answer: the
    /// reply is bound to it. Returns the wait's epoch.
    fn new() -> (Self, u64) {
        let mut calling = Calling {
            threads: Threads::new(),
            reply: Reply::new(),
            answered: 0,
            timed_out: 0,
            lost: 0,
        };
        calling.reply.arm(1, 0);
        let epoch = calling.threads.begin_hold(0);
        calling.reply.bind(0, 0);
        (calling, epoch)
    }

    /// What `REPLY` does: answers the bound caller, if there is one.
    fn answer(&mut self) -> bool {
        match self.reply.state() {
            ReplyState::Bound(caller) => {
                self.threads.release_hold(caller);
                self.reply.clear();
                self.answered += 1;
                true
            }
            _ => {
                self.lost += 1;
                false
            }
        }
    }

    /// What the scheduler does when an entry comes due.
    fn timeout(&mut self, thread: usize, epoch: u64) {
        if self.threads.is_waiting(thread, epoch) {
            self.threads.release_hold(thread);
            if self.reply.state() == ReplyState::Bound(thread) {
                self.reply.clear();
            }
            self.timed_out += 1;
        }
    }
}

/// A caller waits for its answer with a deadline on core 0. Core 1's server
/// answers while core 0's timer fires: whichever way they interleave, the
/// caller is woken once, by one of them; the answer finds no caller exactly
/// when the deadline won; and the reply object is free in the end.
#[test]
fn loom_a_reply_racing_a_deadline_wakes_once() {
    check(|| {
        let (calling, epoch) = Calling::new();
        let timers = Arc::new(Timers::<1, 1>::new());
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                epoch,
            },
        );
        let machine = Arc::new(SpinLock::new(calling));
        let server = {
            let machine = machine.clone();
            thread::spawn(move || {
                machine.lock().answer();
            })
        };
        if let Some(entry) = timers.pop_due(0, 100) {
            machine.lock().timeout(entry.thread, entry.epoch);
        }
        server.join().unwrap();
        let calling = machine.lock();
        assert_eq!(calling.answered + calling.timed_out, 1, "woken once");
        assert_eq!(
            calling.lost, calling.timed_out,
            "lost exactly when it timed out"
        );
        assert!(!calling.threads.is_queued(0));
        assert_eq!(calling.reply.state(), ReplyState::Idle);
        assert_eq!(timers.earliest(0), None);
    });
}

/// The deadline of a call that was answered, coming after the caller has
/// called again, does not touch the new call, and the new call stays bound.
#[test]
fn loom_a_late_deadline_does_not_time_out_the_next_call() {
    check(|| {
        let (calling, first) = Calling::new();
        let timers = Arc::new(Timers::<1, 1>::new());
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                epoch: first,
            },
        );
        let machine = Arc::new(SpinLock::new(calling));
        let server = {
            let machine = machine.clone();
            thread::spawn(move || {
                let mut calling = machine.lock();
                if calling.answer() {
                    // Woken, it runs, and calls again with no deadline.
                    calling.threads.begin_hold(0);
                    calling.reply.arm(1, 0);
                    calling.reply.bind(0, 0);
                }
            })
        };
        if let Some(entry) = timers.pop_due(0, 100) {
            machine.lock().timeout(entry.thread, entry.epoch);
        }
        server.join().unwrap();
        let calling = machine.lock();
        if calling.answered == 1 {
            assert_eq!(calling.timed_out, 0);
            assert!(calling.threads.is_queued(0));
            assert_eq!(calling.reply.state(), ReplyState::Bound(0));
        } else {
            assert_eq!(calling.timed_out, 1);
            assert_eq!(calling.reply.state(), ReplyState::Idle);
            assert_eq!(calling.lost, 1);
        }
    });
}
