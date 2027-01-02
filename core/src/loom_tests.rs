//! Model checks of the concurrent pieces: loom runs each test under every
//! interleaving the memory model allows. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p nacre-core --release loom`.

use loom::sync::Arc;
use loom::sync::atomic::AtomicUsize;
use loom::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use loom::thread;

use crate::ipc::{Notification, Reply, ReplyState, Threads};
use crate::queue::RunQueues;
use crate::shootdown::Shootdown;
use crate::slots::Slots;
use crate::sync::{SpinLock, blocking_locks, spin_hint};
use crate::timer::{Entry, Timers};
use crate::world::WorldLock;

/// Runs `body` under every interleaving with at most three forced preemptions,
/// which is where nearly all concurrency bugs are, and room for the lock's spin.
fn check(body: impl Fn() + Send + Sync + 'static) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.max_branches = 100_000;
    model.check(body);
}

/// A loom thread has a small stack, too small for a whole scheduler: threads
/// that make system calls get one of their own.
fn spawn_big<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> thread::JoinHandle<T> {
    thread::Builder::new()
        .stack_size(1 << 22)
        .spawn(f)
        .expect("a thread")
}

/// As `check`, with the body run on a big stack.
fn check_big(body: impl Fn() + Send + Sync + 'static) {
    let body = std::sync::Arc::new(body);
    check(move || {
        let body = body.clone();
        spawn_big(move || body()).join().unwrap();
    });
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

/// First come, first served: with the lock held, `b` asks for it and then
/// `c`; once it is released, `b` gets it before `c`, in every interleaving,
/// though `c`'s thread is started first and may well run first. Asking is
/// `join`, the first half of `lock`; `enter` is the other.
#[test]
fn loom_the_lock_is_taken_in_the_order_asked_for() {
    check(|| {
        let lock = Arc::new(SpinLock::new(Vec::new()));
        let held = lock.lock();
        let (b, c) = (lock.join(), lock.join());
        let wait = |ticket: u32, who: u32| {
            let lock = lock.clone();
            thread::spawn(move || lock.enter(ticket, 0).push(who))
        };
        drop(held);
        let c = wait(c, 2);
        let b = wait(b, 1);
        b.join().unwrap();
        c.join().unwrap();
        assert_eq!(*lock.lock(), [1, 2]);
    });
}

/// With nothing fixing who asks first, holders still come in ticket order, each
/// seeing what those before it wrote.
#[test]
fn loom_holders_come_in_ticket_order() {
    check(|| {
        let lock = Arc::new(SpinLock::new(Vec::new()));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let lock = lock.clone();
                thread::spawn(move || {
                    let mut guard = lock.lock();
                    let ticket = guard.ticket();
                    guard.push(ticket);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock(), [0, 1]);
    });
}

/// What a shared section and an exclusive hold reach, for loom to watch: a
/// word only exclusive holders write, and one a core that only its shared
/// section does.
struct Guarded {
    everyone: loom::cell::UnsafeCell<u32>,
    mine: [loom::cell::UnsafeCell<u32>; 2],
}

impl Guarded {
    fn new() -> Self {
        Guarded {
            everyone: loom::cell::UnsafeCell::new(0),
            mine: core::array::from_fn(|_| loom::cell::UnsafeCell::new(0)),
        }
    }

    /// A shared section of `core`: reads the one and writes its own.
    fn shared(&self, core: usize) {
        // SAFETY: only an exclusive holder writes it, and there is none:
        // which is what loom checks.
        self.everyone.with(|p| unsafe { p.read() });
        // SAFETY: as above, and only this core's section writes its own.
        self.mine[core].with_mut(|p| unsafe { p.write(p.read() + 1) });
    }

    /// An exclusive hold: writes the one and reads them all.
    fn exclusive(&self) {
        // SAFETY: nothing else is in, which is what loom checks.
        self.everyone.with_mut(|p| unsafe { p.write(p.read() + 1) });
        for mine in &self.mine {
            // SAFETY: as above.
            mine.with(|p| unsafe { p.read() });
        }
    }
}

/// As `check`, with the writers' queue as loom's mutex (the ticket lock has
/// models of its own, and its spins multiply those of the world lock's) and
/// `preemptions` forced preemptions.
fn check_world(preemptions: usize, body: impl Fn() + Send + Sync + 'static) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(preemptions);
    model.max_branches = 100_000;
    model.check(move || body());
}

/// `writers` exclusive entries, each on a thread, against a shared entry on
/// each of `readers` cores.
fn world_excludes(writers: usize, readers: usize) {
    let world = Arc::new(blocking_locks(|| WorldLock::new(())));
    let data = Arc::new(Guarded::new());
    let mut threads = Vec::new();
    for core in 0..readers {
        let (world, data) = (world.clone(), data.clone());
        threads.push(thread::spawn(move || {
            let _in = world.shared(core);
            data.shared(core);
        }));
    }
    for _ in 1..writers {
        let (world, data) = (world.clone(), data.clone());
        threads.push(thread::spawn(move || {
            let _held = world.exclusive();
            data.exclusive();
        }));
    }
    {
        let _held = world.exclusive();
        data.exclusive();
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn loom_the_world_lock_keeps_exclusive_and_shared_apart() {
    check_world(3, || world_excludes(1, 1));
}

/// With two readers, one forced preemption only: with two, the two spins and
/// the third thread make hundreds of thousands of interleavings.
#[test]
fn loom_the_world_lock_keeps_exclusive_apart_from_two_shared() {
    check_world(1, || world_excludes(1, 2));
}

/// The second exclusive holder waits for a shared entry that was waiting out
/// the first, whether or not it has noticed that it is in.
#[test]
fn loom_the_world_lock_keeps_apart_a_second_exclusive_and_a_waiter() {
    check_world(2, || world_excludes(2, 1));
}

/// A shared entry waits for at most one exclusive hold, however many queue.
#[test]
fn loom_a_shared_entry_waits_for_one_exclusive_hold() {
    check_world(2, || {
        let world = Arc::new(blocking_locks(|| WorldLock::new(())));
        let held = Arc::new(AtomicUsize::new(0));
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let (world, held) = (world.clone(), held.clone());
                thread::spawn(move || {
                    let _exclusive = world.exclusive();
                    held.fetch_add(1, SeqCst);
                })
            })
            .collect();
        let seen = world.announce(0);
        let before = held.load(SeqCst);
        let inside = world.admit(0, seen);
        assert!(held.load(SeqCst) - before <= 1, "overtaken");
        drop(inside);
        for writer in writers {
            writer.join().unwrap();
        }
    });
}

/// An exclusive entry waits for at most the section a core is in when it
/// raises the phase, however soon the core comes back.
#[test]
fn loom_an_exclusive_entry_waits_for_one_shared_section_a_core() {
    check_world(2, || {
        let world = Arc::new(WorldLock::new(()));
        let sections = Arc::new(AtomicUsize::new(0));
        let reader = {
            let (world, sections) = (world.clone(), sections.clone());
            thread::spawn(move || {
                for _ in 0..2 {
                    let _in = world.shared(0);
                    sections.fetch_add(1, SeqCst);
                }
            })
        };
        let phase = world.raise();
        let before = sections.load(SeqCst);
        world.drain(phase, || {});
        assert!(sections.load(SeqCst) - before <= 1, "starved");
        world.lower();
        reader.join().unwrap();
    });
}

/// Two cores take different slots, and a taker of a slot given back sees what
/// its last holder wrote.
#[test]
fn loom_slots_are_one_core_s_at_a_time() {
    check(|| {
        let pool = Arc::new(Slots::<2, 1>::new());
        let cells: Arc<[loom::cell::UnsafeCell<u32>; 2]> =
            Arc::new(core::array::from_fn(|_| loom::cell::UnsafeCell::new(0)));
        let user = |pool: Arc<Slots<2, 1>>, cells: Arc<[loom::cell::UnsafeCell<u32>; 2]>| {
            move || {
                for _ in 0..2 {
                    // Two users and two slots: there is always one.
                    let slot = pool.take().expect("a free slot");
                    // SAFETY: the slot is this thread's until given back,
                    // which is what loom checks.
                    cells[slot].with_mut(|p| unsafe { p.write(p.read() + 1) });
                    pool.give_back(slot);
                }
            }
        };
        let other = thread::spawn(user(pool.clone(), cells.clone()));
        user(pool.clone(), cells.clone())();
        other.join().unwrap();
    });
}

#[test]
fn loom_the_last_slot_goes_to_one_core() {
    check(|| {
        let pool = Arc::new(Slots::<2, 1>::new());
        assert_eq!(pool.take(), Some(0));
        let other = {
            let pool = pool.clone();
            thread::spawn(move || pool.take())
        };
        let mine = pool.take();
        let theirs = other.join().unwrap();
        assert!(matches!((mine, theirs), (Some(1), None) | (None, Some(1))));
    });
}

/// Work queued on two cores before they start is taken once and only once,
/// each item by its own core, and `quiescent` never says all is done while
/// some is not.
#[test]
fn loom_each_core_takes_its_own_item_once() {
    check(|| {
        let queues = Arc::new(RunQueues::<usize, 2>::leaked(2, |_| {}));
        let taken = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        queues.push(0, 0);
        queues.push(1, 1);
        let workers: Vec<_> = (0..2)
            .map(|core| {
                let (queues, taken) = (queues.clone(), taken.clone());
                thread::spawn(move || {
                    assert!(!queues.quiescent(), "this core's item is queued or held");
                    let item = queues.next(core).expect("its own item");
                    assert_eq!(item, core, "nothing is stolen");
                    taken[item].fetch_add(1, Relaxed);
                    queues.done();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(taken[0].load(SeqCst), 1);
        assert_eq!(taken[1].load(SeqCst), 1);
        assert!(queues.quiescent());
    });
}

/// One item moves from one core's queue to another's by being taken, queued
/// again and let go, as a thread whose context names another core is. It is
/// always in a queue or held, so a core checking for the end of all work
/// never finds it quiescent.
#[test]
fn loom_work_is_never_in_neither_place() {
    check(|| {
        let queues = Arc::new(RunQueues::<u8, 1>::leaked(2, |_| {}));
        queues.push(0, 7);
        let worker = {
            let queues = queues.clone();
            thread::spawn(move || {
                // Core 0 takes it and sends it to core 1.
                let item = queues.next(0).expect("it was queued before this began");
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

/// A core runs a program of a domain and caches a translation; another unmaps the page and
/// shoots down. Once the shootdown returns, the core must not be in the
/// program using the old translation: it left, or it will flush on entering.
fn shootdown_model(first_core_enters_twice: bool) {
    // The page table entry, and whether the unmapper has finished.
    let page = Arc::new(AtomicUsize::new(1));
    let finished = Arc::new(AtomicUsize::new(0));
    let kicked = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Shootdown::leaked(2, 1));
    state.reset(0);
    // Setting up leaves the flush bit set for every core, as spawning does;
    // the first entry clears it.
    state.enter(0, 0);
    state.leave(0);
    state.stopped(0, 0);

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
                state.stopped(0, 0);
            }
        })
    };

    // The unmapper, on another core: unmap, then make sure no core can use it.
    page.store(0, Relaxed);
    state.shootdown(0, 1, |_| kicked.store(1, Release));
    finished.store(1, Release);
    core.join().unwrap();
    assert!(!state.is_running(0, 0) && !state.is_running(1, 0));
}

/// Two threads of one process run on cores 0 and 1 and cache a translation
/// each; core 2 unmaps the page and shoots down. Once the shootdown returns,
/// neither core may be in the program using the old translation.
fn shootdown_two_cores_model() {
    shootdown_two_cores(false);
}

/// The same, with the interrupts gathered and all sent only once every target
/// has been named, as the kernel sends one write a group of cores
/// (`docs/design-shootdown-send.md`).
fn shootdown_two_cores_gathered_model() {
    shootdown_two_cores(true);
}

fn shootdown_two_cores(gathered: bool) {
    let page = Arc::new(AtomicUsize::new(1));
    let finished = Arc::new(AtomicUsize::new(0));
    // Per core: whether it has been interrupted.
    let kicked = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let state = Arc::new(Shootdown::leaked(3, 1));
    state.reset(0);
    // The first entry of each core clears its flush bit, as above.
    for core in 0..2 {
        state.enter(core, 0);
        state.leave(core);
        state.stopped(core, 0);
    }

    let cores: Vec<_> = (0..2)
        .map(|core| {
            let (page, finished, kicked, state) = (
                page.clone(),
                finished.clone(),
                kicked.clone(),
                state.clone(),
            );
            thread::spawn(move || {
                let mut cached: Option<usize> = Some(1);
                if state.enter(core, 0) {
                    cached = None;
                }
                let translation = *cached.get_or_insert_with(|| page.load(Relaxed));
                while kicked[core].load(Acquire) == 0 && finished.load(Acquire) == 0 {
                    spin_hint();
                }
                if finished.load(Acquire) == 1 {
                    assert_eq!(translation, 0, "stale translation used after the shootdown");
                }
                state.leave(core);
                state.stopped(core, 0);
            })
        })
        .collect();

    page.store(0, Relaxed);
    if gathered {
        let named = [AtomicUsize::new(0), AtomicUsize::new(0)];
        state.shootdown_gathered(
            0,
            2,
            |core| named[core].store(1, Relaxed),
            || {
                for core in 0..2 {
                    if named[core].load(Relaxed) == 1 {
                        kicked[core].store(1, Release);
                    }
                }
            },
        );
    } else {
        state.shootdown(0, 2, |core| kicked[core].store(1, Release));
    }
    finished.store(1, Release);
    for core in cores {
        core.join().unwrap();
    }
    assert!((0..3).all(|core| !state.is_running(core, 0)));
}

/// A core unmaps a frame from the kernel's half where the invalidation is its
/// own only (x86-64): it clears the entry, then counts. Another core, which
/// has the translation cached, comes into the kernel (catches up), may use
/// kernel memory, and catches up again. After a catch-up that began once the
/// count was made, it holds no translation of the frame: it flushed after the
/// entry was cleared, so what it walks again is not there.
#[test]
fn loom_a_core_that_catches_up_holds_no_translation_of_a_frame_unmapped_before() {
    use crate::shootdown::KernelUnmaps;
    loom::model(|| {
        // The entry (1: mapped), and whether the unmap has been counted.
        let entry = Arc::new(AtomicUsize::new(1));
        let counted = Arc::new(AtomicUsize::new(0));
        let unmaps = Arc::new(KernelUnmaps::new());
        let other = {
            let (entry, counted, unmaps) = (entry.clone(), counted.clone(), unmaps.clone());
            thread::spawn(move || {
                // What this core's TLB holds of the frame.
                let mut cached = Some(1);
                let mut seen = 0;
                for _ in 0..2 {
                    let after = counted.load(SeqCst) == 1;
                    unmaps.catch_up(&mut seen, || cached = None);
                    if after {
                        // Kernel code touches the address: a cached
                        // translation is used, a missing one is walked.
                        let used = *cached.get_or_insert_with(|| entry.load(SeqCst));
                        assert_eq!(used, 0, "a translation outlived a catch-up after the unmap");
                    }
                }
            })
        };
        entry.store(0, SeqCst);
        unmaps.unmapped();
        counted.store(1, SeqCst);
        other.join().unwrap();
    });
}

#[test]
fn loom_a_shootdown_reaches_every_core_running_a_process() {
    // Three threads that spin make a large space: one forced preemption is
    // enough to interleave the two cores' entries with the unmapper's steps.
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(1);
    model.max_branches = 400_000;
    model.check(shootdown_two_cores_model);
}

#[test]
fn loom_a_gathered_shootdown_reaches_every_core_running_a_process() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(1);
    model.max_branches = 400_000;
    model.check(shootdown_two_cores_gathered_model);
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
        let queues = Arc::new(RunQueues::<u8, 1>::leaked(2, |core| {
            KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }));
        let pusher = {
            let queues = queues.clone();
            thread::spawn(move || queues.push(1, 5))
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

/// A busy core sets no timer for a slice while its queue is empty
/// (`docs/realtime.md` 7a). A push racing the core's look at its queue:
/// either the core sees the entry, and starts a slice, or the push found the
/// queue empty and tells the core.
#[test]
fn loom_a_busy_core_learns_that_its_queue_is_no_longer_empty() {
    let _serial = KICKED_USERS.lock().unwrap_or_else(|e| e.into_inner());
    check(|| {
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let queues = Arc::new(
            RunQueues::<u8, 2>::leaked(1, |_| {}).nudging(|core| {
                KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        // The core holds work, and is about to run it.
        queues.push(0, 1);
        queues.next(0).unwrap();
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let pusher = {
            let queues = queues.clone();
            thread::spawn(move || queues.push(0, 2))
        };
        let slice = queues.waiting(0);
        pusher.join().unwrap();
        assert!(
            slice || KICKED.load(std::sync::atomic::Ordering::SeqCst) & 1 != 0,
            "it would run on with no slice beside work queued"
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
        let queues = Arc::new(RunQueues::<u8, 1>::leaked(2, |core| {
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

/// Work with a priority pushed to a core that is about to sleep: that core
/// finds it or is interrupted, and the other core never takes it.
#[test]
fn loom_priority_work_reaches_its_own_core() {
    let _serial = KICKED_USERS.lock().unwrap_or_else(|e| e.into_inner());
    check(|| {
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let queues = Arc::new(RunQueues::<u8, 1>::leaked(2, |core| {
            KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }));
        let pusher = {
            let queues = queues.clone();
            thread::spawn(move || queues.push_at(1, crate::queue::Rank::band(3), 5))
        };
        assert_eq!(queues.next(0), None, "another core's work");
        queues.idle_enter(1);
        let found = queues.next(1).is_some();
        pusher.join().unwrap();
        assert!(
            found || KICKED.load(std::sync::atomic::Ordering::SeqCst) & 2 != 0,
            "it would sleep with work only it can run"
        );
    });
}

/// A higher push racing a core that switches, without its queue, to lower
/// work: the core learns that it should be preempted or is interrupted.
#[test]
fn loom_a_switch_to_lower_work_sees_a_higher_push() {
    let _serial = KICKED_USERS.lock().unwrap_or_else(|e| e.into_inner());
    check(|| {
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let queues = Arc::new(RunQueues::<u8, 2>::leaked(1, |core| {
            KICKED.fetch_or(1 << core, std::sync::atomic::Ordering::SeqCst);
        }));
        queues.push_at(0, crate::queue::Rank::band(7), 1);
        queues.next(0).unwrap();
        KICKED.store(0, std::sync::atomic::Ordering::SeqCst);
        let pusher = {
            let queues = queues.clone();
            thread::spawn(move || queues.push_at(0, crate::queue::Rank::band(5), 2))
        };
        let preempt = queues.set_running(0, crate::queue::Rank::band(3));
        pusher.join().unwrap();
        assert!(
            preempt || KICKED.load(std::sync::atomic::Ordering::SeqCst) & 1 != 0,
            "lower work would run on beside higher work queued"
        );
    });
}

/// A queued entry moved to another core, as when its context is set, while its
/// core looks for work: it is taken exactly once.
#[test]
fn loom_moving_a_queued_entry_runs_it_once() {
    check(|| {
        let queues = Arc::new(RunQueues::<u8, 2>::leaked(2, |_| {}));
        queues.push_at(0, crate::queue::Rank::band(2), 5);
        let mover = {
            let queues = queues.clone();
            thread::spawn(move || {
                if queues.remove_where(|&run| run == 5).is_some() {
                    queues.push_at(1, crate::queue::Rank::band(4), 5);
                }
            })
        };
        let first = queues.next(0);
        mover.join().unwrap();
        let second = queues.next(1);
        assert_eq!(usize::from(first.is_some()) + usize::from(second.is_some()), 1);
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
            .queue_waiter(&waiting.threads, 0, 0);
        let timers = Arc::new(Timers::<1>::leaked(1));
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                generation: 0,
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
            .queue_waiter(&waiting.threads, 0, 0);
        let timers = Arc::new(Timers::<1>::leaked(1));
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                generation: 0,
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
        calling.reply.arm(1, crate::ipc::Window::NONE);
        let epoch = calling.threads.begin_hold(0, 0);
        calling.reply.bind(0, crate::ipc::Window::NONE);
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
        let timers = Arc::new(Timers::<1>::leaked(1));
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                generation: 0,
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
        let timers = Arc::new(Timers::<1>::leaked(1));
        timers.insert(
            0,
            Entry {
                deadline: 100,
                thread: 0,
                generation: 0,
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
                    calling.threads.begin_hold(0, 0);
                    calling.reply.arm(1, crate::ipc::Window::NONE);
                    calling.reply.bind(0, crate::ipc::Window::NONE);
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

// ---------------------------------------------------------------------------
// The scheduler itself, on a machine of statics: each model builds the real
// `Scheduler`, with real capability tables and objects, and runs system calls
// on loom threads standing for cores. What they check is what the locks must
// give: whichever way the calls interleave, a wait ends exactly once, no
// wake-up is lost, the order of locks holds (the lock ranks are checked in
// every acquisition here as in the host tests), and what is left agrees
// (`check_waits`).

mod machine {
    //! The machine the scheduler models run on. The statics are shared by the
    //! tests, which hold `SERIAL` for their duration.

    use std::sync::atomic::{AtomicBool as StdAtomicBool, AtomicU64 as StdAtomicU64, Ordering::SeqCst};
    use std::sync::{Mutex, OnceLock};
    use std::vec::Vec;

    use crate::arch::Arch;
    use crate::fake::{Fake, FakeContext};
    use crate::frames::{Class, Extents, FrameAllocator};
    use crate::mm::{Kind, PAGE};
    use crate::scheduler::{FaultReport, Host, Run, ThreadId, WORDS};
    use crate::sync::atomic::AtomicU64;

    pub static SERIAL: Mutex<()> = Mutex::new(());

    #[repr(C, align(4096))]
    struct Page([u8; PAGE]);

    const FRAMES: usize = 48;
    static MEMORY: OnceLock<usize> = OnceLock::new();
    static ALLOCATOR: Mutex<Option<&'static FrameAllocator>> = Mutex::new(None);

    // The core each loom thread is on: set by the models' helpers, so that
    // threads enter the world lock shared on marks of their own.
    loom::thread_local! {
        pub(super) static CORE: std::cell::Cell<usize> = std::cell::Cell::new(0);
    }
    static KERNEL: Mutex<Option<&'static FrameAllocator>> = Mutex::new(None);
    /// Sandbox frames the kernel has mapped (`kernel_map`).
    static MAPPED: Mutex<std::collections::BTreeSet<usize>> =
        Mutex::new(std::collections::BTreeSet::new());
    /// Frames in the kernel pool, after the sandbox ones.
    const POOL: usize = 128;
    /// Processes made runnable: (core, process, the results they run with).
    pub static RUNS: Mutex<Vec<(usize, usize, [u64; WORDS])>> = Mutex::new(Vec::new());
    /// Deadlines asked for: (core, process, epoch, time).
    pub static DEADLINES: Mutex<Vec<(usize, usize, u64, u64)>> = Mutex::new(Vec::new());
    static NOW: StdAtomicU64 = StdAtomicU64::new(1_000);
    /// What each was queued as: (thread, rank).
    pub static RANKS: Mutex<Vec<(usize, crate::queue::Rank)>> = Mutex::new(Vec::new());
    /// The models' interrupt controller: its one line, unmasked or not.
    pub static UNMASKED: StdAtomicBool = StdAtomicBool::new(false);

    /// Per core: how many slots the models have used of the range it makes
    /// capabilities in. Each core has a range of its own, so that two cores
    /// making capabilities in one table never name the same slot; the kernel
    /// chooses none, and the models were written when it did.
    static FRESH: [StdAtomicU64; 4] = [
        StdAtomicU64::new(0),
        StdAtomicU64::new(0),
        StdAtomicU64::new(0),
        StdAtomicU64::new(0),
    ];
    /// Slots of a table the models do not use for the first capabilities of a
    /// process, and how many each core has.
    pub const FRESH_FROM: u64 = 8;
    const FRESH_EACH: u64 = 6;

    /// `count` slots in a row, fresh for `core`.
    pub fn fresh_slots(core: usize, count: u64) -> u64 {
        let used = FRESH[core].fetch_add(count, SeqCst);
        assert!(used + count <= FRESH_EACH, "the models used all of a core's slots");
        FRESH_FROM + core as u64 * FRESH_EACH + used
    }

    /// Sandbox frames the kernel has taken and not given back.
    pub fn grown() -> usize {
        MAPPED.lock().unwrap().len()
    }

    /// Kicks asked for by `reschedule`.
    pub static KICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    pub fn advance(ns: u64) {
        NOW.fetch_add(ns, SeqCst);
    }

    pub fn now() -> u64 {
        NOW.load(SeqCst)
    }

    /// An allocator of `frames` frames from frame `first`, all free.
    fn allocator(class: Class, first: usize, frames: usize) -> &'static FrameAllocator {
        let mut extents = Extents::new();
        // The kernel's covers all memory, as the machine's does, to take
        // sandbox frames from when its pool is out.
        let from = if class == Class::Kernel { 0 } else { first };
        extents.add(from * PAGE, (first + frames) * PAGE);
        // The pool's tags are wanted only for the pool, and cost loom a word
        // each.
        let tags = if class == Class::Kernel { extents.tag_words() } else { 0 };
        let words: &'static [AtomicU64] = Box::leak(
            (0..extents.words() + tags)
                .map(|_| AtomicU64::new(0))
                .collect(),
        );
        let allocator = Box::leak(Box::new(FrameAllocator::new(class)));
        allocator.install(&extents, words);
        allocator.add(first * PAGE, (first + frames) * PAGE);
        allocator
    }

    /// A fresh machine: all its memory free, nothing queued or asked for.
    pub fn reset() {
        reset_with_pool(POOL);
    }

    /// As `reset`, the kernel pool being `pool` frames: when they are gone it
    /// takes sandbox frames.
    pub fn reset_with_pool(pool: usize) {
        let base = *MEMORY.get_or_init(|| {
            let pages: Vec<Page> = (0..FRAMES + POOL).map(|_| Page([0; PAGE])).collect();
            let base = pages.as_ptr() as usize;
            std::mem::forget(pages);
            base
        });
        let _ = base;
        *ALLOCATOR.lock().unwrap() = Some(allocator(Class::Sandbox, 0, FRAMES));
        *KERNEL.lock().unwrap() = Some(allocator(Class::Kernel, FRAMES, pool));
        MAPPED.lock().unwrap().clear();
        RUNS.lock().unwrap().clear();
        DEADLINES.lock().unwrap().clear();
        for used in &FRESH {
            used.store(0, SeqCst);
        }
        NOW.store(1_000, SeqCst);
        UNMASKED.store(false, SeqCst);
    }

    pub struct LoomHost;

    impl Arch for LoomHost {
        const ELF_MACHINE: u16 = 183;

        fn linear(physical: usize) -> usize {
            MEMORY.get().expect("no machine") + physical
        }
        fn with_window<R>(_: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
            f(Self::linear(physical) as *mut u8)
        }
        fn kernel_virt(physical: usize) -> usize {
            Self::linear(physical)
        }
        fn kernel_map(physical: usize) {
            MAPPED.lock().unwrap().insert(physical);
        }
        fn kernel_unmap(physical: usize) {
            assert!(MAPPED.lock().unwrap().remove(&physical), "unmapped but not mapped");
        }
        fn frames() -> &'static FrameAllocator {
            ALLOCATOR.lock().unwrap().expect("no machine")
        }
        fn kernel_frames() -> &'static FrameAllocator {
            KERNEL.lock().unwrap().expect("no machine")
        }
        fn clean_code(_: usize, _: usize) {}
        fn core() -> usize {
            CORE.with(|core| core.get())
        }
        fn table_entry(address: usize) -> u64 {
            Fake::table_entry(address)
        }
        fn table_address(entry: u64) -> usize {
            Fake::table_address(entry)
        }
        fn is_block(entry: u64) -> bool {
            Fake::is_block(entry)
        }
        fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
            Fake::leaf_entry(address, kind, block)
        }
        fn user_table_entry(address: usize) -> u64 {
            Fake::user_table_entry(address)
        }
        fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
            Fake::user_leaf_entry(address, kind)
        }
        fn user_frame(entry: u64) -> Option<usize> {
            Fake::user_frame(entry)
        }
        fn prepare_user_root(root: &mut [u64; 512]) {
            Fake::prepare_user_root(root)
        }
    }

    /// A machine with no PCI functions and no IOMMU.
impl crate::dma::DmaHost for LoomHost {}

impl Host for LoomHost {
        type Context = FakeContext;
        type Fault = &'static str;
        fn report_fault(fault: &&'static str, context: &FakeContext) -> FaultReport {
            Fake::report_fault(fault, context)
        }
        fn mapping_fault(_: &Self::Fault) -> bool {
        true
    }

    fn resume_at(context: &mut FakeContext, address: usize) {
            Fake::resume_at(context, address)
        }
        fn recover_at(context: &mut FakeContext, address: usize, unreached: u64, cause: u64) {
            Fake::recover_at(context, address, unreached, cause)
        }

        fn new_context(entry: usize, stack: usize, argument: usize) -> FakeContext {
            Fake::new_context(entry, stack, argument)
        }
        fn set_result(context: &mut FakeContext, values: [u64; WORDS]) {
            context.result = Some(values);
        }
        fn enqueue(core: usize, rank: crate::queue::Rank, run: Run<&FakeContext>) {
            RANKS.lock().unwrap().push((run.thread, rank));
            let result = run.context.result.unwrap_or([u64::MAX; WORDS]);
            RUNS.lock().unwrap().push((core, run.thread, result));
        }
        fn output(_: &[u8]) {}
        fn log(_: core::fmt::Arguments) {}
        fn deactivate_paging() {}
        fn unmapped(_: usize, _: Option<usize>, _: usize) {}
        fn started(_: usize) {}
        fn now() -> u64 {
            now()
        }
        fn deadline(core: usize, thread: ThreadId, epoch: u64, deadline: u64) {
            DEADLINES.lock().unwrap().push((core, thread.slot, epoch, deadline));
        }
        fn kick(_: usize) {}
        // The models keep a note of what was queued, not the entries.
        fn dequeue(_: ThreadId) -> bool {
            false
        }
        fn reschedule(_: usize) {
            super::machine::KICKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn device_memory_allowed(_: usize, _: usize) -> bool {
            false
        }
        fn interrupt_allowed(line: u32) -> bool {
            line < 64
        }
        fn has_ports() -> bool {
            false
        }
        fn ports_allowed(_: u16, _: u16) -> bool {
            false
        }
        fn mask_line(_: u32) {
            UNMASKED.store(false, SeqCst);
        }
        fn unmask_line(_: u32) {
            UNMASKED.store(true, SeqCst);
        }
        fn route_line(_: u32, _: usize) {}
        fn set_ports(_: usize, _: &[(u16, u16)]) {}
    }
}

use machine::{CORE, DEADLINES, FRESH_FROM, LoomHost, RUNS, SERIAL, UNMASKED, fresh_slots};

use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::object::Object;
use crate::scheduler::{After, BUDGET_SLOT, Event, NO_SLOT, NONE, Scheduler, State, WORDS, call, kind, status};
use crate::space::USER_BASE;
use crate::timer::NEVER;

type Sched = Scheduler<LoomHost>;

/// What a system call did, as the core that made it learns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Done {
    /// Answered at once.
    Ran([u64; WORDS]),
    /// Blocked, parked, and so woken later by whoever wakes it.
    Blocked,
    /// Blocked, and woken before its core had parked it: handed back, to run
    /// again, with these results.
    WokenFirst([u64; WORDS]),
    Ended,
}

/// Makes system call `number` for thread `p` on `core`, and stops it as the
/// kernel's run loop does if it blocked.
fn syscall(s: &Sched, p: usize, core: usize, number: u64, mut args: [u64; WORDS]) -> Done {
    // The slots the call makes capabilities in, and receives them in, are the
    // caller's to name: these are fresh ones.
    let placed = abi::destination_word(number).map(|word| {
        let slot = fresh_slots(core, 1);
        args[word] = slot;
        slot
    });
    if matches!(number, call::CALL | call::RECEIVE | call::REPLY_RECEIVE) {
        let accept = (args[0] >> abi::ACCEPT_SHIFT) & 0xffff;
        if accept > 0 && accept <= abi::MAX_ACCEPT {
            let base = fresh_slots(core, accept);
            args[0] = args[0] & !(0xffff << abi::RECEIVE_BASE_SHIFT) | base << abi::RECEIVE_BASE_SHIFT;
        }
    }
    match (placed, syscall_as_given(s, p, core, number, args)) {
        (Some(slot), Done::Ran([status::OK, 0, rest @ ..])) => {
            let mut result = [status::OK, slot, 0, 0, 0, 0, 0, 0];
            result[2..].copy_from_slice(&rest[..6]);
            Done::Ran(result)
        }
        (_, done) => done,
    }
}

/// `syscall` with the arguments exactly as given.
fn syscall_as_given(s: &Sched, p: usize, core: usize, number: u64, args: [u64; WORDS]) -> Done {
    CORE.with(|c| c.set(core));
    let event = Event::Syscall { number, args };
    match s.finish(s.id(p), FakeContext::default(), event, core) {
        After::Continue(context) => Done::Ran(context.result.expect("answered")),
        // The steps of a `DESTROY`, one after another, as its core takes them.
        After::Work(context, waiting) => {
            let (mut context, mut waiting) = (context, waiting);
            loop {
                // One that waits for another core lets it run.
                if waiting {
                    thread::yield_now();
                }
                let id = s.id(p);
                match s.finish(id, context, Event::Work, core) {
                    After::Continue(context) => break Done::Ran(context.result.expect("answered")),
                    After::Work(next, wait) => (context, waiting) = (next, wait),
                    // Ended between two steps (its domain's end reached it):
                    // its core lets it go.
                    After::Stop => {
                        assert!(s.park(id).is_none());
                        assert!(!s.alive(p) || s.id(p) != id, "stopped in its work, and alive");
                        break Done::Ended;
                    }
                    After::Switch(_) => panic!("a step switched"),
                }
            }
        }
        After::Stop if !s.alive(p) => Done::Ended,
        After::Stop => {
            // A thread that was stopped while it ran is ended by the `park`.
            let parked = s.park(s.id(p));
            if !s.alive(p) {
                return Done::Ended;
            }
            match parked {
                Some(run) => Done::WokenFirst(run.context.result.expect("woken with a result")),
                None => Done::Blocked,
            }
        }
        // The core runs the partner next, in place of the process, and parks
        // the process once the partner's tables have replaced its own. Noted
        // as queued, as a wake-up on the general path would have, so the
        // models can count wake-ups either way.
        After::Switch(run) => {
            let result = run.context.result.expect("handed over with a result");
            RUNS.lock().unwrap().push((core, run.thread, result));
            match s.park(s.id(p)) {
                Some(run) => Done::WokenFirst(run.context.result.expect("woken with a result")),
                None => Done::Blocked,
            }
        }
    }
}

fn args(a: [u64; 4]) -> [u64; WORDS] {
    [a[0], a[1], a[2], a[3], 0, 0, 0, 0]
}

/// A thread's `CALL` or `SEND` on its slot 0 with one data word, no capabilities.
fn message(label: u64, deadline: u64) -> [u64; WORDS] {
    [0, label, NONE, deadline, 11, 22, 33, 44]
}

/// A `RECEIVE` on endpoint slot `e` with the reply object in `r`.
fn receive(e: u64, r: u64, deadline: u64) -> [u64; WORDS] {
    args([e | r << 16, 0, NONE, deadline])
}

/// How often thread `p` was queued to run, by the wake-ups seen so far.
fn queued(p: usize) -> Vec<[u64; WORDS]> {
    RUNS.lock()
        .unwrap()
        .iter()
        .filter(|run| run.1 == p)
        .map(|run| run.2)
        .collect()
}

/// A scheduler on the machine, with a budget and an endpoint made by the kernel.
fn world() -> (Arc<Sched>, ObjectId, ObjectId) {
    world_with_pool(None)
}

/// As `world`, with a kernel pool of `pool` frames if given.
fn world_with_pool(pool: Option<usize>) -> (Arc<Sched>, ObjectId, ObjectId) {
    match pool {
        Some(pool) => machine::reset_with_pool(pool),
        None => machine::reset(),
    }
    // These models check what the kernel does under its locks, not the lock:
    // see `blocking_locks`.
    let s = blocking_locks(|| Arc::new(Sched::new()));
    let budget = s.create_unowned(Object::budget(1_000));
    let endpoint = s.create_unowned(Object::endpoint());
    (s, budget, endpoint)
}

/// A call racing the deletion of the endpoint it calls. A manager `m` made the
/// endpoint and gave the client `c` the right to send on it and the server `s`
/// the right to receive; `m` revokes everything it gave and deletes its own,
/// so the endpoint goes, while `c` calls. The server may be waiting to receive,
/// or not. Either the call comes first, and is delivered or waits, and the
/// revocation then finds what became of it; or the revocation does, and the call
/// finds no capability. Whichever: nothing waits on an endpoint that is gone,
/// every wait ends once, and the books agree.
fn call_against_deletion(server_waits: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let m = s.spawn_bare("m", &[(endpoint, rights::ALL)], budget).unwrap();
        let c = s.spawn_bare("c", &[], budget).unwrap();
        let srv = s.spawn_bare("s", &[(reply, 0)], budget).unwrap();
        assert_eq!(s.give(s.domain_of(m), 0, s.domain_of(c), rights::SEND | rights::GRANT), 0);
        assert_eq!(s.give(s.domain_of(m), 0, s.domain_of(srv), rights::RECEIVE), 1);
        RUNS.lock().unwrap().clear();
        if server_waits {
            assert_eq!(
                syscall(&s, srv, 1, call::RECEIVE, receive(1, 0, NEVER)),
                Done::Blocked
            );
        }
        let caller = {
            let s = s.clone();
            spawn_big(move || syscall(&s, c, 1, call::CALL, message(7, NEVER)))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([0, 0, 0, 0]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        let deleted = syscall(&s, m, 0, call::DELETE, args([0, 0, 0, 0]));
        assert_eq!(deleted, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        let called = caller.join().unwrap();

        // The endpoint is gone, with its slot, and nobody is left waiting on it.
        assert!(s.global().objects.get(endpoint).is_none());
        s.check_waits();
        let woken_c = queued(c);
        let woken_s = queued(srv);
        match called {
            // The revocation came first, or the endpoint was closed by it.
            Done::Ran([status::NO_CAPABILITY | status::GONE, ..]) => assert!(woken_c.is_empty()),
            // It was delivered, and waits for an answer nobody gives; or it
            // waited as a sender, and the revocation woke it.
            Done::Blocked => match woken_c.as_slice() {
                [] => assert_eq!(s.state(c), State::Calling(reply)),
                [one] => {
                    assert_eq!(one[0], status::GONE);
                    assert_eq!(s.state(c), State::Ready);
                }
                _ => panic!("woken twice: {woken_c:?}"),
            },
            Done::WokenFirst([status::GONE, ..]) => assert!(woken_c.is_empty()),
            other => panic!("the call ended as {other:?}"),
        }
        if server_waits {
            // The server is told exactly once, of the message or of the loss.
            assert_eq!(woken_s.len(), 1, "{woken_s:?}");
            assert!(
                [status::OK, status::GONE].contains(&woken_s[0][0]),
                "{woken_s:?}"
            );
            // It got the message only if the call was delivered.
            assert_eq!(
                woken_s[0][0] == status::OK,
                matches!(called, Done::Blocked) && woken_c.is_empty(),
                "{called:?} {woken_s:?} {woken_c:?}"
            );
        } else {
            assert!(woken_s.is_empty());
        }
    });
}

#[test]
fn loom_a_call_racing_the_deletion_of_the_servers_endpoint() {
    call_against_deletion(true);
}

#[test]
fn loom_a_call_racing_the_deletion_of_an_endpoint_nobody_receives_from() {
    call_against_deletion(false);
}

/// A client calls on one core while the server, which holds the only capability
/// to receive, ends on another. Whichever comes first, the client is told
/// `GONE` exactly once: at once if the endpoint was closed, by the close if it
/// had queued, and by the death of the reply object if the server had taken
/// the call. It is never left waiting, and later calls fail at once.
fn call_against_server_end(server_waits: bool, a_few_a_hold: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, endpoint) = world();
        if a_few_a_hold {
            s.global().drop_step = (1, 1);
        }
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        if server_waits {
            assert_eq!(
                syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER)),
                Done::Blocked
            );
            RUNS.lock().unwrap().clear();
        }
        let caller = {
            let s = s.clone();
            spawn_big(move || syscall(&s, c, 0, call::CALL, message(7, NEVER)))
        };
        s.end(srv, format_args!("killed"));
        // What one hold did not remove, by the thread made for it, while the
        // call goes on.
        if a_few_a_hold {
            assert_eq!(free_endings(&s, 1), 1);
        }
        let called = caller.join().unwrap();
        s.check_waits();
        let woken = queued(c);
        match called {
            Done::Ran([status::GONE, ..]) | Done::WokenFirst([status::GONE, ..]) => {
                assert!(woken.is_empty(), "{woken:?}")
            }
            Done::Blocked => {
                assert_eq!(woken.len(), 1, "told once: {woken:?}");
                assert_eq!(woken[0][0], status::GONE);
            }
            other => panic!("the call ended as {other:?}"),
        }
        assert_eq!(s.state(c), State::Ready);
        assert_eq!(
            syscall(&s, c, 0, call::SEND, message(8, NEVER)),
            Done::Ran([status::GONE, 0, 0, 0, 0, 0, 0, 0])
        );
    });
}

#[test]
fn loom_a_call_racing_the_end_of_a_server_that_waits() {
    call_against_server_end(true, false);
}

#[test]
fn loom_a_call_racing_the_end_of_a_server_that_does_not() {
    call_against_server_end(false, false);
}

/// The same, with the server's capabilities removed one a hold: the call may
/// find its endpoint still open in between, and is told `GONE` all the same.
#[test]
fn loom_a_call_racing_the_steps_of_a_servers_end() {
    call_against_server_end(false, true);
}

/// A caller queued with a deadline, whose deadline comes on one core while
/// the server ends on another: it is woken once, by whichever got there
/// first, and the other finds nothing.
#[test]
fn loom_a_deadline_racing_the_close_of_the_endpoint() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, c, 0, call::CALL, message(1, machine::now() + 100)),
            Done::Blocked
        );
        let (_, thread_id, epoch, _) = DEADLINES.lock().unwrap()[0];
        assert_eq!(thread_id, c);
        machine::advance(1_000);
        let timer = {
            let s = s.clone();
            spawn_big(move || s.timeout(s.id(c), epoch))
        };
        s.end(srv, format_args!("killed"));
        timer.join().unwrap();
        s.check_waits();
        let woken = queued(c);
        assert_eq!(woken.len(), 1, "woken once: {woken:?}");
        assert!([status::TIMED_OUT, status::GONE].contains(&woken[0][0]));
        assert_eq!(s.state(c), State::Ready);
    });
}

/// A server answers a call on one core while the caller's deadline comes on
/// another: whichever, the caller is woken once, the answer finds a caller
/// exactly when the deadline did not win, and the reply object is free.
#[test]
fn loom_a_reply_racing_the_callers_deadline_on_another_core() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER)),
            Done::Blocked
        );
        // The call is delivered at once; the server runs on with its message.
        assert_eq!(
            syscall(&s, c, 0, call::CALL, message(1, machine::now() + 100)),
            Done::Blocked
        );
        assert_eq!(queued(srv).len(), 1);
        let (core, thread, epoch, due) = DEADLINES.lock().unwrap()[0];
        assert_eq!((core, thread, due), (0, c, machine::now() + 100));
        machine::advance(1_000);

        let server = {
            let s = s.clone();
            spawn_big(move || {
                syscall(&s, srv, 1, call::REPLY, args([1, 5, NONE, 0]))
            })
        };
        // Core 0's timer interrupt.
        s.timeout(s.id(c), epoch);
        let answered = server.join().unwrap();

        s.check_waits();
        let woken = queued(c);
        assert_eq!(woken.len(), 1, "woken once: {woken:?}");
        assert_eq!(s.state(c), State::Ready);
        match woken[0][0] {
            status::OK => assert_eq!(answered, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0])),
            status::TIMED_OUT => assert_eq!(answered, Done::Ran([status::GONE, 0, 0, 0, 0, 0, 0, 0])),
            other => panic!("woken with {other}"),
        }
        assert_eq!(
            s.reply_state(reply),
            Some(crate::ipc::ReplyState::Idle),
            "the reply is free"
        );
    });
}

/// A signal on one core and a wait on another: the waiter gets the bit once,
/// whether the wait came first and was woken, which may be before its own core
/// has finished stopping it, or the signal did and the wait finds it.
#[test]
fn loom_a_signal_racing_a_wait_on_two_cores() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        machine::reset();
        let s = blocking_locks(|| Arc::new(Sched::new()));
        let budget = s.create_unowned(Object::budget(1_000));
        let notification = s.create_unowned(Object::notification());
        let a = s.spawn_bare("a", &[(notification, rights::SIGNAL)], budget).unwrap();
        let b = s.spawn_bare("b", &[(notification, rights::WAIT)], budget).unwrap();
        RUNS.lock().unwrap().clear();

        let signaller = {
            let s = s.clone();
            spawn_big(move || syscall(&s, a, 0, call::SIGNAL, args([0, 0, 0, 0])))
        };
        let waited = syscall(&s, b, 1, call::WAIT, args([0, 0, 0, NEVER]));
        assert_eq!(
            signaller.join().unwrap(),
            Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0])
        );
        s.check_waits();
        let bits = [status::OK, 1, 0, 0, 0, 0, 0, 0];
        match waited {
            // The signal came first.
            Done::Ran(results) => {
                assert_eq!(results, bits);
                assert!(queued(b).is_empty());
            }
            // The wait came first, and the signal woke it after it was parked.
            Done::Blocked => assert_eq!(queued(b), [bits]),
            // And before: handed back, not queued.
            Done::WokenFirst(results) => {
                assert_eq!(results, bits);
                assert!(queued(b).is_empty());
            }
            Done::Ended => panic!("ended"),
        }
        assert_eq!(s.state(b), State::Ready);
        // The bit was collected, once.
        let after = syscall(&s, b, 1, call::WAIT, args([0, 0, 0, 1]));
        assert_eq!(after, Done::Ran([status::TIMED_OUT, 0, 0, 0, 0, 0, 0, 0]));
    });
}

/// Two senders on one endpoint, from two cores, with a receiver waiting: one
/// message is delivered and the other waits; neither is lost, and the receiver
/// is woken once and then gets the second.
#[test]
fn loom_two_senders_on_one_endpoint() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c1 = s.spawn_bare("c1", &[(endpoint, rights::SEND)], budget).unwrap();
        let c2 = s.spawn_bare("c2", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 2, call::RECEIVE, receive(0, 1, NEVER)),
            Done::Blocked
        );

        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, c2, 1, call::SEND, message(2, NEVER)))
        };
        let first = syscall(&s, c1, 0, call::SEND, message(1, NEVER));
        let second = other.join().unwrap();
        s.check_waits();

        // Exactly one of them found the receiver.
        let delivered = [first, second]
            .iter()
            .filter(|d| matches!(d, Done::Ran([status::OK, ..])))
            .count();
        assert_eq!(delivered, 1, "{first:?} {second:?}");
        let queued_one = [first, second]
            .iter()
            .filter(|d| matches!(d, Done::Blocked))
            .count();
        assert_eq!(queued_one, 1, "{first:?} {second:?}");
        let got = queued(srv);
        assert_eq!(got.len(), 1, "the receiver is woken once: {got:?}");
        let label = got[0][1];
        assert!(label == 1 || label == 2);
        // The sender whose message was delivered is the one that ran on.
        let (winner, loser) = if label == 1 { (first, second) } else { (second, first) };
        assert!(matches!(winner, Done::Ran(_)), "{winner:?}");
        assert_eq!(loser, Done::Blocked);
        // The receiver takes the other message now, and wakes its sender.
        let next = syscall(&s, srv, 2, call::RECEIVE, receive(0, 1, NEVER));
        let other_label = 3 - label;
        assert!(
            matches!(next, Done::Ran([status::OK, l, ..]) if l == other_label),
            "{next:?}"
        );
        let loser_process = if label == 1 { c2 } else { c1 };
        assert_eq!(queued(loser_process).len(), 1);
        s.check_waits();
    });
}

/// A caller waits as a sender with a deadline; a server takes its call, which
/// moves it from the endpoint's queue to waiting for the answer, in the same
/// wait; and its deadline comes on another core. Whichever comes first, the
/// deadline is never lost: the caller is woken once, with `TIMED_OUT`, since
/// nobody answers.
#[test]
fn loom_a_deadline_racing_the_receive_that_takes_the_call() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, c, 0, call::CALL, message(1, machine::now() + 100)),
            Done::Blocked
        );
        let (_, thread_id, epoch, _) = DEADLINES.lock().unwrap()[0];
        assert_eq!(thread_id, c);
        machine::advance(1_000);

        let timer = {
            let s = s.clone();
            spawn_big(move || s.timeout(s.id(c), epoch))
        };
        let received = syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER));
        timer.join().unwrap();

        s.check_waits();
        let woken = queued(c);
        assert_eq!(woken.len(), 1, "woken once: {woken:?}");
        assert_eq!(woken[0][0], status::TIMED_OUT);
        assert_eq!(s.state(c), State::Ready);
        // The server got the call, or found it gone and waits for the next.
        match received {
            Done::Ran([status::OK, ..]) => {
                // It has a call to answer that nobody waits for any more.
                assert_eq!(
                    syscall(&s, srv, 1, call::REPLY, args([1, 0, NONE, 0])),
                    Done::Ran([status::GONE, 0, 0, 0, 0, 0, 0, 0])
                );
            }
            Done::Blocked => {
                assert_eq!(s.state(srv), State::Receiving(endpoint));
            }
            other => panic!("{other:?}"),
        }
        // Nobody is armed or bound any more, unless the server waits with it.
        let expected = if matches!(received, Done::Blocked) {
            crate::ipc::ReplyState::Armed(srv)
        } else {
            crate::ipc::ReplyState::Idle
        };
        assert_eq!(s.reply_state(reply), Some(expected));
    });
}

/// A client `c1` on the server's core and a client `c2` on another both call a
/// server that waits, parked, on core 1. `c1`'s call may be handed straight
/// over; `c2`'s cannot, being on another core. Exactly one finds the receiver
/// and the other waits as a sender, whichever is first; the server is woken
/// once, with the call of the one that won, and answering takes the other.
#[test]
fn loom_a_same_core_call_racing_a_call_from_another_core() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c1 = s.spawn_bare("c1", &[(endpoint, rights::SEND)], budget).unwrap();
        let c2 = s.spawn_bare("c2", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER)),
            Done::Blocked
        );

        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, c2, 0, call::CALL, message(2, NEVER)))
        };
        let first = syscall(&s, c1, 1, call::CALL, message(1, NEVER));
        let second = other.join().unwrap();
        s.check_waits();
        assert_eq!((first, second), (Done::Blocked, Done::Blocked));

        let got = queued(srv);
        assert_eq!(got.len(), 1, "the server is woken once: {got:?}");
        let (winner, loser) = if got[0][1] & 0xffff == 1 { (c1, c2) } else { (c2, c1) };
        assert_eq!(s.state(winner), State::Calling(reply));
        assert_eq!(s.state(loser), State::Sending(endpoint));
        // Only the call on the server's core can have been handed over.
        assert_eq!(s.fast_calls(), u64::from(winner == c1));

        // The server answers the winner and takes the loser's call.
        let next = syscall(&s, srv, 1, call::REPLY_RECEIVE, args([1 << 16, 9, NONE, NEVER]));
        assert!(
            matches!(next, Done::Ran([status::OK, l, ..]) if l & 0xffff == if winner == c1 { 2 } else { 1 }),
            "{next:?}"
        );
        assert_eq!(queued(winner).len(), 1);
        assert_eq!(s.state(winner), State::Ready);
        assert_eq!(s.state(loser), State::Calling(reply));
        s.check_waits();
    });
}

/// A server answers the caller it was handed, on the caller's core, and goes
/// back to waiting; a second client on another core calls meanwhile. Either
/// the call came first and waits as a sender, and the server's call takes it
/// instead of waiting; or the server waits first and the call finds it. The
/// first caller is answered once, and the second call is delivered once.
#[test]
fn loom_a_same_core_reply_receive_racing_a_call_from_another_core() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c1 = s.spawn_bare("c1", &[(endpoint, rights::SEND)], budget).unwrap();
        let c2 = s.spawn_bare("c2", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER)),
            Done::Blocked
        );
        assert_eq!(syscall(&s, c1, 1, call::CALL, message(1, NEVER)), Done::Blocked);
        assert_eq!(s.fast_calls(), 1);
        RUNS.lock().unwrap().clear();

        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, c2, 0, call::CALL, message(2, NEVER)))
        };
        let answered = syscall(&s, srv, 1, call::REPLY_RECEIVE, args([1 << 16, 9, NONE, NEVER]));
        assert_eq!(other.join().unwrap(), Done::Blocked);
        s.check_waits();

        // The first caller was answered, once, with the answer.
        let woken = queued(c1);
        assert_eq!(woken.len(), 1, "{woken:?}");
        assert_eq!((woken[0][0], woken[0][1]), (status::OK, 9));
        assert_eq!(s.state(c1), State::Ready);
        // The second caller's message reached the server once, whichever way.
        assert_eq!(s.state(c2), State::Calling(reply));
        let delivered = match answered {
            Done::Ran([status::OK, label, ..]) => {
                assert_eq!(s.fast_replies(), 0, "it took what was queued");
                label
            }
            Done::WokenFirst([status::OK, label, ..]) => label,
            Done::Blocked => {
                let got = queued(srv);
                assert_eq!(got.len(), 1, "{got:?}");
                got[0][1]
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(delivered & 0xffff, 2);
        assert_eq!(s.state(srv), State::Ready);
        // The reply object is bound to the second caller, and only it.
        assert_eq!(s.reply_state(reply), Some(crate::ipc::ReplyState::Bound(c2)));
    });
}

/// The server's deadline to receive comes, as a call on its own core finds it:
/// whichever is first, it is woken once. If the deadline is, the call waits as
/// a sender and is not delivered; if the call, the deadline finds nothing.
#[test]
fn loom_a_same_core_call_racing_the_receivers_deadline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, machine::now() + 100)),
            Done::Blocked
        );
        let (_, thread_id, epoch, _) = DEADLINES.lock().unwrap()[0];
        assert_eq!(thread_id, srv);
        machine::advance(1_000);

        let timer = {
            let s = s.clone();
            spawn_big(move || s.timeout(s.id(srv), epoch))
        };
        let called = syscall(&s, c, 1, call::CALL, message(1, NEVER));
        timer.join().unwrap();
        s.check_waits();

        assert_eq!(called, Done::Blocked);
        let woken = queued(srv);
        assert_eq!(woken.len(), 1, "woken once: {woken:?}");
        assert_eq!(s.state(srv), State::Ready);
        match woken[0][0] {
            status::OK => {
                assert_eq!(s.fast_calls(), 1);
                assert_eq!(s.state(c), State::Calling(reply));
            }
            status::TIMED_OUT => {
                assert_eq!(s.fast_calls(), 0);
                assert_eq!(s.state(c), State::Sending(endpoint));
            }
            other => panic!("woken with {other}"),
        }
    });
}

/// The caller's deadline comes as the server, on its core, answers it and
/// goes back to waiting. Whichever is first, the caller is woken once, and the
/// server waits to receive with its reply object armed.
#[test]
fn loom_a_same_core_reply_receive_racing_the_callers_deadline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let c = s.spawn_bare("c", &[(endpoint, rights::SEND)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        RUNS.lock().unwrap().clear();
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(0, 1, NEVER)),
            Done::Blocked
        );
        assert_eq!(
            syscall(&s, c, 1, call::CALL, message(1, machine::now() + 100)),
            Done::Blocked
        );
        let (_, thread_id, epoch, _) = DEADLINES.lock().unwrap()[0];
        assert_eq!(thread_id, c);
        RUNS.lock().unwrap().clear();
        machine::advance(1_000);

        let timer = {
            let s = s.clone();
            spawn_big(move || s.timeout(s.id(c), epoch))
        };
        let answered = syscall(&s, srv, 1, call::REPLY_RECEIVE, args([1 << 16, 9, NONE, NEVER]));
        timer.join().unwrap();
        s.check_waits();

        assert_eq!(answered, Done::Blocked);
        let woken = queued(c);
        assert_eq!(woken.len(), 1, "woken once: {woken:?}");
        assert_eq!(s.state(c), State::Ready);
        match woken[0][0] {
            status::OK => assert_eq!(s.fast_replies(), 1),
            status::TIMED_OUT => assert_eq!(s.fast_replies(), 0),
            other => panic!("woken with {other}"),
        }
        assert_eq!(s.state(srv), State::Receiving(endpoint));
        assert_eq!(s.reply_state(reply), Some(crate::ipc::ReplyState::Armed(srv)));
    });
}

/// The server answers the caller it was handed and goes back to waiting on its
/// core, while another core revokes and deletes the endpoint. Either the
/// server's call comes first, and then waits and is woken, once, by the
/// deletion; or the deletion does, and the call finds no endpoint, and
/// answers nobody. The caller is answered or still waits, never woken twice.
#[test]
fn loom_a_same_core_reply_receive_racing_the_deletion_of_its_endpoint() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let m = s.spawn_bare("m", &[(endpoint, rights::ALL)], budget).unwrap();
        let c = s.spawn_bare("c", &[], budget).unwrap();
        let srv = s.spawn_bare("s", &[(reply, 0)], budget).unwrap();
        assert_eq!(s.give(s.domain_of(m), 0, s.domain_of(c), rights::SEND | rights::GRANT), 0);
        assert_eq!(s.give(s.domain_of(m), 0, s.domain_of(srv), rights::RECEIVE), 1);
        RUNS.lock().unwrap().clear();
        // Slot 0 of the server is the reply object, slot 1 the endpoint.
        assert_eq!(
            syscall(&s, srv, 1, call::RECEIVE, receive(1, 0, NEVER)),
            Done::Blocked
        );
        assert_eq!(syscall(&s, c, 1, call::CALL, message(1, NEVER)), Done::Blocked);
        assert_eq!(s.fast_calls(), 1);
        RUNS.lock().unwrap().clear();

        let manager = {
            let s = s.clone();
            spawn_big(move || {
                let revoked = syscall(&s, m, 0, call::REVOKE, args([0, 0, 0, 0]));
                assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
                syscall(&s, m, 0, call::DELETE, args([0, 0, 0, 0]))
            })
        };
        let answered = syscall(&s, srv, 1, call::REPLY_RECEIVE, args([1 | 0 << 16, 9, NONE, NEVER]));
        manager.join().unwrap();
        s.check_waits();

        assert!(s.global().objects.get(endpoint).is_none());
        let woken_c = queued(c);
        let woken_s = queued(srv);
        match answered {
            // The endpoint was gone: nothing was answered.
            Done::Ran([status::NO_CAPABILITY, ..]) => {
                assert!(woken_c.is_empty() && woken_s.is_empty());
                assert_eq!(s.state(c), State::Calling(reply));
            }
            // It answered, waited, and was woken by the deletion, once.
            Done::Blocked => {
                assert_eq!(woken_c.len(), 1, "{woken_c:?}");
                assert_eq!(woken_c[0][0], status::OK);
                assert_eq!(woken_s.len(), 1, "{woken_s:?}");
                assert_eq!(woken_s[0][0], status::GONE);
            }
            Done::WokenFirst([status::GONE, ..]) => {
                assert_eq!(woken_c.len(), 1, "{woken_c:?}");
                assert!(woken_s.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.reply_state(reply).map(|r| matches!(r, crate::ipc::ReplyState::Armed(_))), Some(false));
    });
}

/// A domain `m` with a second thread, `t`, started and held by core 1 as a
/// core would hold it after taking it from its queue. `m` holds a notification
/// in slot 0 and a capability to `t` in the slot returned. Thread slots are
/// taken from the top, so the main thread is 3 and `t` is 2.
fn two_threads(s: &Arc<Sched>, budget: ObjectId, notification: ObjectId) -> (usize, usize, u64) {
    let m = s
        .spawn_bare("m", &[(notification, rights::ALL)], budget)
        .unwrap();
    RUNS.lock().unwrap().clear();
    let Done::Ran([status::OK, cap, ..]) =
        syscall(s, m, 0, call::THREAD_CREATE, args([crate::scheduler::BUDGET_SLOT as u64, crate::scheduler::NO_SLOT, 0, 0]))
    else {
        panic!("no thread");
    };
    let base = crate::space::USER_BASE as u64;
    let started = syscall(s, m, 0, call::THREAD_START, args([cap, base + 0x40, base + 0x1000, 0]));
    assert_eq!(started, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
    let t = RUNS.lock().unwrap().pop().expect("queued by the start").1;
    assert!(s.admit(s.id(t), 1).is_some());
    (m, t, cap)
}

/// A thread of a domain is stopped by another while it makes its own call on
/// another core, a call that blocks it. Whichever comes first: the stop finds
/// the thread held and waits for its core, or finds it parked and ends it; the
/// thread's core finds the mark, or its call is already in a wait that the stop
/// takes it out of. The stopper is woken exactly once if it waited, the
/// thread ends exactly once, and nothing is left in a queue.
#[test]
fn loom_a_stop_racing_the_targets_own_call_on_another_core() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, cap) = two_threads(&s, budget, notification);
        let target = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::WAIT, args([0, 0, 0, NEVER])))
        };
        let stopped = syscall(&s, m, 0, call::THREAD_STOP, args([cap, 0, 0, 0]));
        let waited = target.join().unwrap();
        s.check_waits();
        assert!(!s.alive(t), "stopped: {stopped:?}, its call: {waited:?}");
        assert!(s.alive(m));
        assert!(matches!(waited, Done::Ended | Done::Blocked | Done::WokenFirst(_)));
        let woken = queued(m);
        match stopped {
            Done::Ran([status::OK, ..]) => assert!(woken.is_empty(), "{woken:?}"),
            Done::Blocked => {
                assert_eq!(woken.len(), 1, "woken once: {woken:?}");
                assert_eq!(woken[0][0], status::OK);
            }
            Done::WokenFirst([status::OK, ..]) => assert!(woken.is_empty(), "{woken:?}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.state(m), State::Ready);
        // Nobody is left in the notification: the signal is kept.
        assert_eq!(
            syscall(&s, m, 0, call::SIGNAL, args([0, 0, 0, 0])),
            Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0])
        );
        assert!(queued(t).is_empty(), "the stopped thread was woken: {:?}", queued(t));
        s.check_waits();
    });
}

/// A domain ends (`EXIT` on one core) while its other thread, held by another
/// core, makes a call. The domain's address space must exist for as long as
/// that thread is held: it is freed only by the thread's own core stopping it,
/// or by the exit if the thread had stopped already. Afterwards both threads
/// and the domain are gone.
#[test]
fn loom_the_end_of_a_domain_racing_a_thread_that_finishes_on_another_core() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let d = s.domain_of(m);
        let other = {
            let s = s.clone();
            spawn_big(move || {
                let done = syscall(&s, t, 1, call::WAIT, args([0, 0, 0, NEVER]));
                // Its core has not let go yet if the call let it run on: the
                // space is there, ending or not.
                if let Done::Ran(_) = done {
                    assert!(s.global().domains[d].is_some(), "freed under a running thread");
                    // The core is interrupted: it ends the thread if it is
                    // marked, and goes on if it is not.
                    s.interrupted(s.id(t));
                }
                done
            })
        };
        let exited = syscall(&s, m, 0, call::EXIT, args([0; 4]));
        assert_eq!(exited, Done::Ended);
        // Freed only once the other thread is out of it.
        if s.global().domains[d].is_none() {
            assert!(!s.alive(t), "freed while its thread was held");
        }
        other.join().unwrap();
        // The kick reaches its core if the thread was not ended by then.
        if s.alive(t) {
            assert!(!s.interrupted(s.id(t)));
        }
        s.check_waits();
        assert!(!s.alive(t) && !s.alive(m));
        assert!(s.global().domains[d].is_none(), "freed with its last thread");
    });
}

/// A call by thread `p` that must be answered at once with success; the word
/// after the status.
fn made(s: &Sched, p: usize, number: u64, a: [u64; 4]) -> u64 {
    match syscall(s, p, 0, number, args(a)) {
        Done::Ran([status::OK, word, ..]) => word,
        other => panic!("call {number} gave {other:?}"),
    }
}

/// Core `core` takes from its queue each thread the kernel made to free an
/// ending domain, and runs its steps to the end, as a core does: a domain's
/// tables are freed a few a step (one, under loom), by such a thread when the
/// hold that ended the domain did not finish. How many it ran.
fn free_endings(s: &Sched, core: usize) -> usize {
    CORE.with(|c| c.set(core));
    let queued: Vec<usize> = RUNS.lock().unwrap().iter().map(|run| run.1).collect();
    let mut ran = 0;
    for t in queued {
        let id = s.id(t);
        if !s.alive(t) || !s.is_working(id) {
            continue;
        }
        // One a `DESTROY` ended meanwhile is no longer there to take.
        let Some(run) = s.admit(id, core) else {
            continue;
        };
        assert_eq!(run.root, 0, "it runs on no program's tables");
        ran += 1;
        let mut context = run.context;
        loop {
            match s.finish(id, context, Event::Work, core) {
                After::Work(next, waiting) => {
                    if waiting {
                        thread::yield_now();
                    }
                    context = next;
                }
                After::Stop => {
                    assert!(s.park(id).is_none());
                    break;
                }
                _ => panic!("a thread with no program was given an answer"),
            }
        }
    }
    ran
}

/// A domain's end takes several steps, by a thread of its own on one core,
/// while another core destroys the budget that pays for it: the `DESTROY`
/// takes steps of the same walk, never frees the domain's slot under the
/// thread while a core holds it, and waits for it; the thread finds less to
/// do, or nothing, and ends. Either way the domain, its tables, its thread
/// and the budget are gone, and everything is given back, once.
#[test]
fn loom_the_steps_of_a_domains_end_racing_a_destroy_of_its_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let left = s.global().objects.left(budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let child = made(&s, m, call::DOMAIN_CREATE, [sub, 0, 0, 0]);
        let memory = made(&s, m, call::ALLOCATE, [sub, 1, 0, 0]);
        let at = crate::space::USER_BASE as u64;
        made(&s, m, call::MAP_INTO, [child, memory, at, abi::access::READ_ONLY]);
        RUNS.lock().unwrap().clear();
        let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
        assert_eq!(ended, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(s.global().domains.iter().flatten().count(), 2, "four tables are several steps");
        let other = {
            let s = s.clone();
            spawn_big(move || free_endings(&s, 1))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        other.join().unwrap();
        s.check_waits();
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        assert_eq!((0..crate::scheduler::MAX_THREADS).filter(|&i| s.alive(i)).count(), 1);
        assert_eq!(s.global().objects.left(budget), left, "all of it given back, once");
    });
}

/// A `DOMAIN_END` in steps, of a child that holds three capabilities, one a
/// hold: the caller's steps race those of the thread made to free the child,
/// or a `DESTROY` of its budget. The caller is answered, the domain goes once,
/// and everything is given back.
fn strip_against(destroy: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let left = s.global().objects.left(budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let child = made(&s, m, call::DOMAIN_CREATE, [sub, 0, 0, 0]);
        let d = s.domain_of(m);
        let e = (0..crate::scheduler::MAX_DOMAINS)
            .find(|&e| e != d && s.global().domains[e].is_some())
            .expect("the child");
        for _ in 0..3 {
            s.give(d, 0, e, rights::SIGNAL);
        }
        s.global().drop_step = (1, 1);
        RUNS.lock().unwrap().clear();
        // The first hold, and no step yet.
        CORE.with(|c| c.set(0));
        let event = Event::Syscall { number: call::DOMAIN_END, args: args([child, 0, 0, 0]) };
        let After::Work(mut context, _) = s.finish(s.id(m), FakeContext::default(), event, 0) else {
            panic!("an end in one hold");
        };
        let other = {
            let s = s.clone();
            spawn_big(move || {
                if destroy {
                    let destroyed = syscall(&s, t, 1, call::DESTROY, args([sub, 0, 0, 0]));
                    assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
                } else {
                    free_endings(&s, 1);
                }
            })
        };
        loop {
            match s.finish(s.id(m), context, Event::Work, 0) {
                After::Work(next, _) => context = next,
                After::Continue(context) => {
                    assert_eq!(context.result.expect("answered")[0], status::OK);
                    break;
                }
                _ => panic!("the caller was not answered"),
            }
        }
        other.join().unwrap();
        // What the other had not got to when the caller was done.
        free_endings(&s, 0);
        s.check_waits();
        assert!(s.global().domains[e].is_none());
        if destroy {
            assert_eq!(s.global().objects.left(budget), left, "all of it given back, once");
        }
    });
}

#[test]
fn loom_the_steps_of_a_domain_end_call_racing_the_domains_own() {
    strip_against(false);
}

#[test]
fn loom_the_steps_of_a_domain_end_call_racing_a_destroy() {
    strip_against(true);
}

/// `DOMAIN_END` of a child on one core racing a second call into the child on
/// another: the call comes wholly first, and what it did is undone by the end,
/// or finds the domain gone. Either way nothing of the child is left. `into` is
/// that second call, made from the capabilities to the child, to a memory
/// object and to a stopped thread of the child.
fn end_against(into: fn(u64, u64, u64) -> (u64, [u64; 4])) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let memory = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let thread = made(&s, m, call::THREAD_CREATE, [b, child, 0, 0]);
        let d = s.domain_of(m);
        let object = s.capability_of(d, memory).expect("memory").object;
        let (number, a) = into(child, memory, thread);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, number, args(a)))
        };
        let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
        assert_eq!(ended, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        let done = other.join().unwrap();
        assert!(
            matches!(done, Done::Ran([status::OK | status::GONE, ..])),
            "{done:?}"
        );
        // What the end left of the child's tables, a thread of its own frees.
        free_endings(&s, 0);
        s.check_waits();
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        // No mapping keeps the memory, and no thread of the child is left.
        assert_eq!(s.global().objects.references(object), 1);
        assert_eq!((0..crate::scheduler::MAX_THREADS).filter(|&i| s.alive(i)).count(), 2);
    });
}

#[test]
fn loom_the_end_of_a_domain_racing_a_map_into_it() {
    end_against(|child, memory, _| {
        let address = crate::space::USER_BASE as u64;
        (
            call::MAP_INTO,
            [child, memory, address, abi::access::READ_WRITE],
        )
    });
}

#[test]
fn loom_the_end_of_a_domain_racing_a_thread_start_into_it() {
    end_against(|_, _, thread| {
        let base = crate::space::USER_BASE as u64;
        (call::THREAD_START, [thread, base + 0x40, base + 0x1000, 0])
    });
}

/// `DESTROY` of a budget on one core racing a call on another by a thread the
/// budget does not pay for: the call comes wholly first, and what it did is
/// undone, or finds what it names gone. Either way nothing the budget paid for
/// is left, and nothing waits on it. `into` is the racing call, made from the
/// capabilities to an endpoint, a memory object and a stopped thread of a
/// child domain, all paid for by the budget.
fn destroy_against(into: fn(u64, u64, u64) -> (u64, [u64; 4])) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let endpoint = made(&s, m, call::CREATE, [sub, abi::kind::ENDPOINT, 0, 0]);
        let memory = made(&s, m, call::ALLOCATE, [sub, 1, 0, 0]);
        let child = made(&s, m, call::DOMAIN_CREATE, [sub, 0, 0, 0]);
        let thread = made(&s, m, call::THREAD_CREATE, [sub, child, 0, 0]);
        let d = s.domain_of(m);
        let object = s.capability_of(d, sub).expect("the budget").object;
        let (number, a) = into(endpoint, memory, thread);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, number, args(a)))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        let done = other.join().unwrap();
        match done {
            Done::Ran([status::OK | status::GONE, ..]) => {}
            Done::WokenFirst([status::GONE, ..]) => {}
            Done::Blocked => {
                let woken = queued(t);
                assert_eq!(woken.len(), 1, "woken once: {woken:?}");
                assert_eq!(woken[0][0], status::GONE);
            }
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert!(s.global().objects.get(object).is_none());
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        assert_eq!((0..crate::scheduler::MAX_THREADS).filter(|&i| s.alive(i)).count(), 2);
        assert!(s.mappings(d).is_empty());
    });
}

#[test]
fn loom_destroy_racing_a_call() {
    destroy_against(|endpoint, _, _| (call::SEND, [endpoint, 1, NONE, NEVER]));
}

#[test]
fn loom_destroy_racing_a_map() {
    destroy_against(|_, memory, _| {
        let address = crate::space::USER_BASE as u64 + 0x10_0000;
        (call::MAP, [memory, address, 0, 0])
    });
}

#[test]
fn loom_destroy_racing_a_thread_start() {
    destroy_against(|_, _, thread| {
        let base = crate::space::USER_BASE as u64;
        (call::THREAD_START, [thread, base + 0x40, base + 0x1000, 0])
    });
}

/// A `DELETE` that takes several holds of the lock (a mapping a hold, under
/// loom) by `m` on core 0, racing a call by another thread `t` of the same
/// domain on core 1. `m` holds memory and a capability `through` derived from
/// it, through which two mappings are made; `other` is the racing call, made
/// from those two slots. Whichever way they interleave: the deleted
/// capability is gone, nothing stays mapped through it, the memory is held by
/// its one capability, and the records and rings agree.
fn delete_against(other: fn(u64, u64) -> (u64, [u64; 4]), answers: &'static [u64]) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let memory = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let through = made(&s, m, call::DERIVE, [memory, rights::ALL, 0, 0]);
        let object = s.capability_of(d, memory).expect("memory").object;
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        for k in 0..2 {
            made(&s, m, call::MAP, [through, at + k * 4096, 0, 0]);
        }
        let (number, a) = other(memory, through);
        let racing = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, number, args(a)))
        };
        let deleted = syscall(&s, m, 0, call::DELETE, args([through, 0, 0, 0]));
        // Gone by its own steps, or found gone already.
        assert!(
            matches!(deleted, Done::Ran([status::OK | status::NO_CAPABILITY, ..])),
            "{deleted:?}"
        );
        let done = racing.join().unwrap();
        match done {
            Done::Ran([status, ..]) if answers.contains(&status) => {}
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert!(s.capability_of(d, through).is_none());
        assert!(s.mappings(d).is_empty(), "{:?}", s.mappings(d));
        assert_eq!(s.global().objects.references(object), 1);
    });
}

/// A mapping with an unmap notice is revoked by `m` on core 0 while another
/// thread `t` of the domain, on core 1, waits for the notice (`docs/ipc.md`
/// 4.15). The notice is set under the world lock held exclusively and the
/// wait takes only its table and the notification, so they meet at the
/// notification's lock: the waiter finds the bits, or is queued and woken
/// with them, once, whichever comes first. A notice is never lost.
#[test]
fn loom_an_unmap_notice_racing_a_wait_for_it() {
    const BITS: u64 = 0b100;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        // The notification is in slot 0 of their domain.
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let memory = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let through = made(&s, m, call::DERIVE, [memory, rights::ALL, 0, 0]);
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        made(&s, m, call::MAP, [through, at, 0, BITS]);
        let waiting = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::WAIT, args([0, 0, 0, NEVER])))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([memory, 0, 0, 0]));
        assert!(matches!(revoked, Done::Ran([status::OK, 1, ..])), "{revoked:?}");
        match waiting.join().unwrap() {
            Done::Ran([status::OK, BITS, ..]) | Done::WokenFirst([status::OK, BITS, ..]) => {}
            Done::Blocked => {
                let woken = queued(t);
                assert_eq!(woken.len(), 1, "woken once: {woken:?}");
                assert_eq!(woken[0][..2], [status::OK, BITS]);
            }
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert!(s.mappings(d).is_empty(), "{:?}", s.mappings(d));
        assert_eq!(s.notification_bits(notification), 0, "taken by the one waiter");
    });
}

/// Finding R-1 of `docs/review-recover-3-6.md`. Two mappings with unmap
/// notices, made through one capability, go by the mapper's `DELETE` in
/// steps on core 0 and by a `REVOKE` of the capability's parent from
/// another thread on core 1, a mapping a hold each. Whoever takes a
/// mapping's last page out, its notice is given, once: both bits are
/// pending at the end, whichever call removed which.
#[test]
fn loom_unmap_notices_when_a_delete_and_a_revoke_share_the_removal() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        // The notification is in slot 0 of their domain.
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let memory = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let through = made(&s, m, call::DERIVE, [memory, rights::ALL, 0, 0]);
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        for k in 0..2 {
            made(&s, m, call::MAP, [through, at + k * 4096, 0, 1 << k]);
        }
        let revoking = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::REVOKE, args([memory, 0, 0, 0])))
        };
        let deleted = syscall(&s, m, 0, call::DELETE, args([through, 0, 0, 0]));
        assert!(
            matches!(deleted, Done::Ran([status::OK | status::NO_CAPABILITY, ..])),
            "{deleted:?}"
        );
        let revoked = revoking.join().unwrap();
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        s.check_waits();
        assert!(s.mappings(d).is_empty(), "{:?}", s.mappings(d));
        assert_eq!(s.notification_bits(notification), 0b11, "each notice, whoever removed it");
    });
}

/// A `MAP` through a capability while it is being deleted: it comes wholly
/// before, and what it mapped goes with the rest, or it is refused, `GONE`
/// while the capability is being deleted and `NO_CAPABILITY` once it is not
/// there.
#[test]
fn loom_a_delete_in_steps_racing_a_map_through_the_capability() {
    delete_against(
        |_, through| {
            let address = crate::space::USER_BASE as u64 + 0x20_0000;
            (call::MAP, [through, address, 0, 0])
        },
        &[status::OK, status::GONE, status::NO_CAPABILITY],
    );
}

/// A `REVOKE` of the capability the deleted one was derived from: the walk
/// reaches the capability while it is being deleted, takes a step of the
/// same work, and removes it; the `DELETE` finds less to do, or nothing.
#[test]
fn loom_a_delete_in_steps_racing_a_revocation_that_reaches_the_capability() {
    delete_against(|memory, _| (call::REVOKE, [memory, 0, 0, 0]), &[status::OK]);
}

/// A `DELETE` by `m` on core 0 of a capability with two derived from it, which
/// it hands to its parent one a hold, racing a call by another thread `t` of
/// the same domain on core 1: made from the budget that paid for the endpoint
/// they all name, the parent, and one of the two. Whichever way they
/// interleave, both are answered, the deleted capability is gone, and a
/// `REVOKE` of the parent then takes what is left, if the endpoint is there.
fn hand_up_against(other: fn(u64, u64, u64) -> (u64, [u64; 4])) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        s.global().drop_step = (1, 1);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let parent = made(&s, m, call::CREATE, [sub, abi::kind::ENDPOINT, 0, 0]);
        let object = s.capability_of(d, parent).expect("made").object;
        let middle = made(&s, m, call::DERIVE, [parent, rights::ALL, 0, 0]);
        let below = [0; 2].map(|_| made(&s, m, call::DERIVE, [middle, rights::ALL, 0, 0]));
        let (number, a) = other(sub, parent, below[0]);
        let racing = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, number, args(a)))
        };
        let deleted = syscall(&s, m, 0, call::DELETE, args([middle, 0, 0, 0]));
        // Gone by its own steps, or found gone already.
        assert!(
            matches!(deleted, Done::Ran([status::OK | status::NO_CAPABILITY, ..])),
            "{deleted:?}"
        );
        let done = racing.join().unwrap();
        assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        s.check_waits();
        assert!(s.capability_of(d, middle).is_none());
        if number == call::DESTROY {
            assert!(s.global().objects.get(object).is_none());
            return;
        }
        let revoked = syscall(&s, m, 0, call::REVOKE, args([parent, 0, 0, 0]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        assert!(below.iter().all(|&slot| s.capability_of(d, slot).is_none()));
        assert_eq!(s.global().objects.references(object), 1);
    });
}

/// The same of the last capability that receives from an endpoint, racing a
/// `SEND` through one of the two: the endpoint closes in the first hold, and
/// the sender is refused or woken with `GONE`, never left.
#[test]
fn loom_a_delete_of_the_last_receiver_in_steps_racing_a_send() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        s.global().drop_step = (1, 1);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let endpoint = made(&s, m, call::CREATE, [b, abi::kind::ENDPOINT, 0, 0]);
        let below = [0; 2].map(|_| made(&s, m, call::DERIVE, [endpoint, rights::SEND, 0, 0]));
        let sending = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::SEND, args([below[0], 1, NONE, NEVER])))
        };
        let deleted = syscall(&s, m, 0, call::DELETE, args([endpoint, 0, 0, 0]));
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        match sending.join().unwrap() {
            Done::Ran([status::GONE, ..]) | Done::WokenFirst([status::GONE, ..]) => {}
            Done::Blocked => {
                let woken = queued(t);
                assert_eq!(woken.len(), 1, "woken once: {woken:?}");
                assert_eq!(woken[0][0], status::GONE);
            }
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert!(s.capability_of(d, endpoint).is_none());
    });
}

#[test]
fn loom_a_delete_that_hands_up_in_steps_racing_a_revoke_of_the_parent() {
    hand_up_against(|_, parent, _| (call::REVOKE, [parent, 0, 0, 0]));
}

#[test]
fn loom_a_delete_that_hands_up_in_steps_racing_a_destroy() {
    hand_up_against(|sub, _, _| (call::DESTROY, [sub, 0, 0, 0]));
}

#[test]
fn loom_a_delete_that_hands_up_in_steps_racing_a_delete_of_one_it_hands_up() {
    hand_up_against(|_, _, below| (call::DELETE, [below, 0, 0, 0]));
}

/// A `DELETE` in steps by a thread of a child domain on core 1, racing the
/// end of that domain by its parent on core 0. The end marks the capability
/// being deleted (it is already) and the steps that free the domain remove
/// what is left; the thread is ended at a step, never within one, or
/// finishes first. Nothing of the child is left, and the memory is held by
/// the parent's capability alone.
#[test]
fn loom_a_delete_in_steps_racing_the_end_of_its_domain() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let memory = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let object = s.capability_of(s.domain_of(m), memory).expect("memory").object;
        let given = [child, memory, 3, rights::ALL, 0, 0, 0, 0];
        assert!(matches!(syscall(&s, m, 0, call::DOMAIN_GIVE, given), Done::Ran([status::OK, ..])));
        let thread = made(&s, m, call::THREAD_CREATE, [b, child, 0, 0]);
        RUNS.lock().unwrap().clear();
        let base = crate::space::USER_BASE as u64;
        made(&s, m, call::THREAD_START, [thread, base + 0x40, base + 0x1000, 0]);
        let x = RUNS.lock().unwrap().pop().expect("queued by the start").1;
        let id = s.id(x);
        assert!(s.admit(id, 1).is_some());
        for k in 0..2 {
            let mapped = syscall(&s, x, 1, call::MAP, args([3, base + 0x10_0000 + k * 4096, 0, 0]));
            assert!(matches!(mapped, Done::Ran([status::OK, ..])), "{mapped:?}");
        }
        RUNS.lock().unwrap().clear();
        let deleter = {
            let s = s.clone();
            spawn_big(move || {
                let done = syscall(&s, x, 1, call::DELETE, args([3, 0, 0, 0]));
                // Answered: its core is interrupted, and ends it if the
                // domain's end has marked it meanwhile.
                if let Done::Ran(_) = done {
                    s.interrupted(id);
                }
                // Ended, and its slot taken at once by the thread that frees
                // the domain: `syscall` sees a thread alive in the slot.
                if s.id(x) != id { Done::Ended } else { done }
            })
        };
        let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
        assert_eq!(ended, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        let done = deleter.join().unwrap();
        assert!(
            matches!(done, Done::Ran([status::OK, ..]) | Done::Ended),
            "{done:?}"
        );
        // The kick reaches its core if the thread was not ended by then.
        if s.alive(x) && s.id(x) == id {
            assert!(!s.interrupted(id));
        }
        // What the end left, a thread of the child's own frees.
        free_endings(&s, 0);
        s.check_waits();
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        assert_eq!(s.global().objects.references(object), 1);
        assert_eq!((0..crate::scheduler::MAX_THREADS).filter(|&i| s.alive(i)).count(), 1);
    });
}

/// The steps of a `DELETE` by `t` on core 1 racing a `DESTROY`, by `m` on
/// core 0, of the budget that paid for the memory: the `DESTROY` removes the
/// object's mappings by the object's own ring, a step each, and makes the
/// capability dead where it is, still being deleted; the `DELETE` removes
/// what it finds and then the capability, dead or not. Both are answered,
/// the memory and the budget are gone, and the slot is free.
#[test]
fn loom_the_steps_of_a_delete_racing_a_destroy_of_the_memorys_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let left = s.global().objects.left(budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let memory = made(&s, m, call::ALLOCATE, [sub, 1, 0, 0]);
        let object = s.capability_of(d, memory).expect("memory").object;
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        for k in 0..2 {
            made(&s, m, call::MAP, [memory, at + k * 4096, 0, 0]);
        }
        let tables = s.inspect(d, |m| m.charged).unwrap();
        let deleter = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::DELETE, args([memory, 0, 0, 0])))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        let deleted = deleter.join().unwrap();
        assert_eq!(deleted, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        s.check_waits();
        assert!(s.global().objects.get(object).is_none());
        assert!(s.capability_of(d, memory).is_none());
        assert!(s.mappings(d).is_empty());
        // The budget has all of it back but the tables the mappings needed,
        // which stay the domain's, and the dead capability to the sub-budget
        // costs nothing.
        let kept = s.inspect(d, |m| m.charged).unwrap();
        assert!(kept <= tables);
        assert_eq!(s.global().objects.left(budget), left - (kept - 1));
    });
}

/// Memory objects whose trees have more than one level with nine pages, as
/// one of a gigabyte has (frames of 8 entries), mapped, unmapped and freed
/// four pages a hold: three holds each, with other cores between them
/// (`docs/limits.md` 4.4 step 3).
const LARGE: u64 = 9;

/// The answers a model's racing call was given, over all its interleavings:
/// a model that means to show a call cut half way checks that it was.
/// `two_threads`, with `t` bound to a scheduling context of budget `Q_NS`
/// every `T_NS` on core 1 (a band context of `level`, or at level 0 a
/// reservation), which has run it until the budget is spent. The context's
/// slot, and when its period ends.
fn spent_thread(s: &Arc<Sched>, budget: ObjectId, notification: ObjectId, level: u64) -> Spent {
    s.set_cores(2);
    let (m, t, cap) = two_threads(s, budget, notification);
    let Done::Ran([status::OK, sc, ..]) = syscall(
        s,
        m,
        0,
        call::CREATE,
        args([crate::scheduler::BUDGET_SLOT as u64, crate::scheduler::kind::CONTEXT, 0, 0]),
    ) else {
        panic!("no context");
    };
    let ok = Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(syscall(s, m, 0, call::CONTEXT_SET, [sc, level, 1, Q_NS, T_NS, 0, 0, 0]), ok);
    assert_eq!(syscall(s, m, 0, call::CONTEXT_BIND, args([sc, cap, 0, 0])), ok);
    let deadline = machine::now() + T_NS;
    machine::advance(Q_NS);
    assert_eq!(s.charge(s.id(t), machine::now(), Q_NS), machine::now());
    Spent { m, t, cap, sc, deadline }
}

/// What `spent_thread` leaves: the domain's first thread, the one with the
/// context, its capability and the context's, and when the period ends.
struct Spent {
    m: usize,
    t: usize,
    cap: u64,
    sc: u64,
    deadline: u64,
}

const Q_NS: u64 = 2_000_000;
const T_NS: u64 = 10_000_000;

/// Core 1 gives up thread `t`, which it holds, as at a timer interrupt.
fn give_up(s: &Sched, t: usize) -> crate::scheduler::Yielded {
    let id = s.id(t);
    CORE.with(|c| c.set(1));
    assert!(s.let_go(crate::scheduler::Run {
        thread: t,
        generation: id.generation,
        domain: s.domain_of(t),
        root: 0,
        context: FakeContext::default(),
    }));
    s.yielded(id, 1)
}

/// A thread set aside out of budget, whose period has ended: its core's
/// replenishment races an unbind of its context from another core. Whichever
/// is first releases it; it is queued exactly once, and is set aside no
/// longer.
#[test]
fn loom_a_replenishment_racing_an_unbind_queues_the_thread_once() {
    replenishment_racing_an_unbind(1);
}

#[test]
fn loom_a_reservations_replenishment_racing_an_unbind_queues_the_thread_once() {
    replenishment_racing_an_unbind(0);
}

fn replenishment_racing_an_unbind(level: u64) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let Spent { m, t, sc, deadline, .. } = spent_thread(&s, budget, notification, level);
        assert_eq!(give_up(&s, t), crate::scheduler::Yielded::Throttled);
        assert!(s.has_throttled());
        machine::advance(deadline - machine::now());
        RUNS.lock().unwrap().clear();
        let core = {
            let s = s.clone();
            spawn_big(move || {
                CORE.with(|c| c.set(1));
                s.replenish(1, machine::now())
            })
        };
        let unbound = syscall(&s, m, 0, call::CONTEXT_BIND, args([sc, NONE, 0, 0]));
        assert_eq!(unbound, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        core.join().unwrap();
        assert_eq!(queued(t).len(), 1, "queued once, by one of the two");
        assert!(!s.has_throttled());
        assert_eq!(s.placement(t), crate::scheduler::Placement::default());
        assert!(!s.replenish(1, machine::now()), "nothing left to put back");
        assert_eq!(queued(t).len(), 1);
    });
}

/// A thread that used up its budget in the call it waits in is woken from
/// another core, and so set aside, while its own core looks for threads to
/// put back (its note of the next one is out of date and early). However the
/// two interleave, the thread is not queued, and its core is left knowing
/// when it is due.
#[test]
fn loom_a_wake_out_of_budget_racing_a_replenishment_is_not_forgotten() {
    wake_out_of_budget_racing_a_replenishment(1);
}

/// The same for a reservation, whose wake goes by the wake rule.
#[test]
fn loom_a_reservations_wake_out_of_budget_racing_a_replenishment_is_not_forgotten() {
    wake_out_of_budget_racing_a_replenishment(0);
}

fn wake_out_of_budget_racing_a_replenishment(level: u64) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let Spent { m, t, cap, sc, deadline } = spent_thread(&s, budget, notification, level);
        // Set aside once and released by an unbind, which leaves core 1's
        // note of its first replenishment behind, at the old period's end.
        assert_eq!(give_up(&s, t), crate::scheduler::Yielded::Throttled);
        let ok = Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(syscall(&s, m, 0, call::CONTEXT_BIND, args([sc, NONE, 0, 0])), ok);
        assert_eq!(s.next_replenishment(1), Some(deadline));
        machine::advance(deadline - machine::now());
        assert_eq!(syscall(&s, m, 0, call::CONTEXT_BIND, args([sc, cap, 0, 0])), ok);
        let due = machine::now() + T_NS;
        // Core 1 takes it up again, and it spends its budget in a call that
        // blocks.
        assert!(s.admit(s.id(t), 1).is_some());
        machine::advance(Q_NS);
        s.charge(s.id(t), machine::now(), Q_NS);
        assert_eq!(syscall(&s, t, 1, call::WAIT, args([0, 0, 0, NEVER])), Done::Blocked);
        RUNS.lock().unwrap().clear();
        let core = {
            let s = s.clone();
            spawn_big(move || {
                CORE.with(|c| c.set(1));
                s.replenish(1, machine::now())
            })
        };
        assert_eq!(syscall(&s, m, 0, call::SIGNAL, args([0, 0, 0, 0])), ok);
        assert!(!core.join().unwrap(), "nothing was due");
        assert!(queued(t).is_empty(), "out of budget: not queued");
        assert!(s.has_throttled());
        assert_eq!(s.next_replenishment(1), Some(due));
        machine::advance(T_NS);
        CORE.with(|c| c.set(1));
        assert!(s.replenish(1, machine::now()));
        assert_eq!(queued(t).len(), 1);
    });
}

static SEEN: std::sync::Mutex<std::collections::BTreeSet<u64>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn saw(done: Done) {
    if let Done::Ran([status, ..]) = done {
        SEEN.lock().unwrap().insert(status);
    }
}

/// Whether some interleaving since the last call gave each of `answers`.
fn seen(answers: &[u64]) -> bool {
    let mut seen = SEEN.lock().unwrap();
    let all = answers.iter().all(|answer| seen.contains(answer));
    seen.clear();
    all
}

fn small_steps(s: &Sched) {
    let mut global = s.global();
    global.tree_fan = 3;
    global.map_step = 4;
    global.unmap_step = (1, 4);
}

/// What races a `MAP` in steps.
#[derive(Clone, Copy, PartialEq)]
enum Against {
    /// `DELETE` of the capability it maps through.
    Delete,
    /// `REVOKE` of the capability that one was derived from.
    Revoke,
    /// `DOMAIN_END` of the domain it maps into.
    End,
    /// `DESTROY` of the budget that paid for the memory.
    Destroy,
}

/// A `MAP` (or `MAP_INTO` a child domain) of a large object by `t` on core 1,
/// three holds of the lock, racing a call by `m` on core 0 that takes away
/// what it maps through or into, in steps of its own. The `MAP` comes wholly
/// first and is undone, or is refused, or loses its mapping half way: then
/// it answers `GONE` and whoever took the mapping removes the rest of it.
/// Whichever: no page of it stays mapped, the record and the rings agree
/// (`check_waits`), and when everything is deleted every page is back.
fn map_in_steps_against(into_child: bool, against: Against) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    seen(&[]);
    check_big(move || {
        let (s, budget, _) = world();
        small_steps(&s);
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let left = s.global().objects.left(budget);
        let sub = made(&s, m, call::SPLIT, [b, 30, 0, 0]);
        let paying = s.capability_of(d, sub).expect("the budget").object;
        let memory = made(&s, m, call::ALLOCATE, [sub, LARGE, 0, 0]);
        let through = made(&s, m, call::DERIVE, [memory, rights::ALL, 0, 0]);
        let object = s.capability_of(d, memory).expect("memory").object;
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        let (number, a) = if into_child {
            (call::MAP_INTO, [child, through, at, rights::READ | rights::WRITE])
        } else {
            (call::MAP, [through, at, 0, 0])
        };
        let mapper = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, number, args(a)))
        };
        let (number, a) = match against {
            Against::Delete => (call::DELETE, [through, 0, 0, 0]),
            Against::Revoke => (call::REVOKE, [memory, 0, 0, 0]),
            Against::End => (call::DOMAIN_END, [child, 0, 0, 0]),
            Against::Destroy => (call::DESTROY, [sub, 0, 0, 0]),
        };
        let done = syscall(&s, m, 0, number, args(a));
        assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        let mapped = mapper.join().unwrap();
        saw(mapped);
        match mapped {
            // Wholly first (or, for the end of the domain, wholly after: the
            // domain's capability is then `GONE`).
            Done::Ran([status::OK | status::GONE | status::NO_CAPABILITY, ..]) => {}
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        match against {
            Against::Delete | Against::Revoke => {
                assert!(s.capability_of(d, through).is_none());
                // What `MAP_INTO` put in the child from a capability that
                // was deleted is left to the one it was derived from; a
                // revocation takes it.
                if !(into_child && against == Against::Delete) {
                    assert!(s.mappings(d).is_empty(), "{:?}", s.mappings(d));
                    assert_eq!(s.global().objects.references(object), 1);
                }
            }
            Against::End => {}
            Against::Destroy => {
                assert!(s.global().objects.get(object).is_none());
                assert!(s.global().objects.get(paying).is_none());
                assert!(s.mappings(d).is_empty(), "{:?}", s.mappings(d));
            }
        }
        // Everything goes, and every page is back where it came from: the
        // domain keeps the page tables it made, and nothing is being freed.
        for slot in [through, memory, sub] {
            let deleted = syscall(&s, m, 0, call::DELETE, args([slot, 0, 0, 0]));
            assert!(
                matches!(deleted, Done::Ran([status::OK | status::NO_CAPABILITY, ..])),
                "{deleted:?}"
            );
        }
        if against != Against::End {
            let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
            assert!(matches!(ended, Done::Ran([status::OK, ..])), "{ended:?}");
        }
        free_endings(&s, 0);
        s.check_waits();
        assert!(s.global().objects.get(object).is_none());
        assert!(s.mappings(d).is_empty());
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        assert_eq!(s.freeing_frames(Some(budget)), 0);
        let tables = s.inspect(d, |m| m.charged).unwrap();
        let spent = left - s.global().objects.left(budget);
        assert!(spent <= tables + 1, "{spent} pages not back, {tables} of them tables");
    });
    assert!(seen(&[status::OK, status::GONE]), "the model never cut the MAP, or always did");
}

#[test]
fn loom_a_map_in_steps_racing_the_delete_of_its_capability() {
    map_in_steps_against(false, Against::Delete);
}

#[test]
fn loom_a_map_in_steps_racing_a_revocation_that_reaches_its_capability() {
    map_in_steps_against(false, Against::Revoke);
}

#[test]
fn loom_a_map_into_in_steps_racing_a_revocation_that_reaches_its_capability() {
    map_in_steps_against(true, Against::Revoke);
}

#[test]
fn loom_a_map_into_in_steps_racing_the_end_of_the_domain() {
    map_in_steps_against(true, Against::End);
}

#[test]
fn loom_a_map_in_steps_racing_a_destroy_of_the_memorys_budget() {
    map_in_steps_against(false, Against::Destroy);
}

/// The last capability to a large object is deleted by `m` on core 0 (the
/// object is gone at once and its pages are being freed, three holds) while
/// `t` on core 1 maps it into a child domain through that capability, three
/// holds. The `MAP_INTO` comes first, and its mapping keeps the object until
/// the child ends, so that nothing is freed under it; or it finds no
/// capability; or the capability goes between its holds and it answers
/// `GONE`, after which the pages are freed, by one of the two. No page is
/// free while it is mapped (the kernel's own checks: a frame freed twice or
/// a mapped page cleared would be caught by the allocator), and all are back
/// when the child has ended.
#[test]
fn loom_the_steps_that_free_an_object_racing_a_map_into_of_it() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    seen(&[]);
    check_big(|| {
        let (s, budget, _) = world();
        small_steps(&s);
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let left = s.global().objects.left(budget);
        let memory = made(&s, m, call::ALLOCATE, [b, LARGE, 0, 0]);
        let object = s.capability_of(d, memory).expect("memory").object;
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let at = crate::space::USER_BASE as u64 + 0x10_0000;
        let mapper = {
            let s = s.clone();
            let a = [child, memory, at, rights::READ];
            spawn_big(move || syscall(&s, t, 1, call::MAP_INTO, args(a)))
        };
        let deleted = syscall(&s, m, 0, call::DELETE, args([memory, 0, 0, 0]));
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        let mapped = mapper.join().unwrap();
        saw(mapped);
        match mapped {
            Done::Ran([status::OK | status::GONE | status::NO_CAPABILITY, ..]) => {}
            other => panic!("{other:?}"),
        }
        s.check_waits();
        assert!(s.capability_of(d, memory).is_none());
        let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
        assert!(matches!(ended, Done::Ran([status::OK, ..])), "{ended:?}");
        free_endings(&s, 0);
        s.check_waits();
        assert!(s.global().objects.get(object).is_none());
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        assert_eq!(s.freeing_frames(Some(budget)), 0);
        let tables = s.inspect(d, |m| m.charged).unwrap();
        let spent = left - s.global().objects.left(budget);
        assert!(spent <= tables + 1, "{spent} pages not back, {tables} of them tables");
    });
    assert!(
        seen(&[status::OK, status::GONE, status::NO_CAPABILITY]),
        "the model never cut the MAP_INTO, or always did"
    );
}

/// Memory that is being freed, and two who free it. `t` on core 1 deletes
/// the last capability to a large object (three holds, a refund each); `m`
/// on core 0, meanwhile, either destroys the budget that paid for it, whose
/// steps free what the budget has being freed, or asks the budget for more
/// than it has left without those pages, and frees them itself before it
/// tries again. Every step takes pages from the end of the tree under the
/// budget's lock, so no page is freed twice and none is left: both calls
/// answer, and the budget has exactly what the answers say.
fn freeing_against(destroy: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    seen(&[]);
    check_big(move || {
        let (s, budget, _) = world();
        small_steps(&s);
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let d = s.domain_of(m);
        let left = s.global().objects.left(budget);
        // A budget that pays for the object (12 pages and a chunk) and has
        // two pages over: three more pages, which cost four, need the
        // object's.
        let sub = made(&s, m, call::SPLIT, [b, 15, 0, 0]);
        let paying = s.capability_of(d, sub).expect("the budget").object;
        let memory = made(&s, m, call::ALLOCATE, [sub, LARGE, 0, 0]);
        let object = s.capability_of(d, memory).expect("memory").object;
        assert_eq!(s.global().objects.left(paying), 2);
        let deleter = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::DELETE, args([memory, 0, 0, 0])))
        };
        let done = if destroy {
            syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]))
        } else {
            allocating(&s, m, 0, sub)
        };
        let deleted = deleter.join().unwrap();
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        saw(done);
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        assert!(s.global().objects.get(object).is_none());
        if destroy {
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
            assert!(s.global().objects.get(paying).is_none());
            assert_eq!(s.freeing_frames(Some(budget)), 0);
            assert_eq!(s.global().objects.left(budget), left);
        } else {
            assert_eq!(s.freeing_frames(Some(paying)), 0);
            match done {
                // Before the `DELETE` began there was nothing to free.
                Done::Ran([status::NO_MEMORY, ..]) => {
                    assert_eq!(s.global().objects.left(paying), 15);
                }
                Done::Ran([status::OK, ..]) => {
                    assert_eq!(s.global().objects.left(paying), 15 - 4 - 1);
                }
                other => panic!("{other:?}"),
            }
        }
    });
    if !destroy {
        assert!(seen(&[status::OK, status::NO_MEMORY]), "the model never found memory being freed");
    }
}

#[test]
fn loom_the_steps_that_free_an_object_racing_a_destroy_of_its_budget() {
    freeing_against(true);
}

#[test]
fn loom_the_steps_that_free_an_object_racing_an_allocation_that_needs_its_pages() {
    freeing_against(false);
}

/// As `check_big`, with one forced preemption: a counter slot is dozens of
/// words, each a point loom must interleave, so the models of the counters keep
/// to what one preemption can show (a reader cut in the middle of a writer, or
/// a writer in the middle of a reset). Also two `ALLOCATE`s at once, whose
/// holds of the lock are too many to interleave further.
fn check_big_shallow(body: impl Fn() + Send + Sync + 'static) {
    let body = std::sync::Arc::new(body);
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(1);
    model.max_branches = 100_000;
    model.check(move || {
        let body = body.clone();
        spawn_big(move || body()).join().unwrap();
    });
}

/// Counters (`metrics`): each core is the only writer of its own slots, and a
/// reader that sums them sees a value that never goes down and never exceeds
/// what was written.
#[test]
fn a_reader_summing_one_writer_per_core_sees_a_value_that_only_grows() {
    use crate::metrics::Metrics;
    use crate::scheduler::ThreadId;
    check_big_shallow(|| {
        let metrics = Arc::new(Metrics::new());
        let id = ThreadId { slot: 1, generation: 1 };
        metrics.thread_started(1, 1);
        let writers: Vec<_> = (0..2)
            .map(|core| {
                let metrics = metrics.clone();
                spawn_big(move || {
                    metrics.cpu(core, id, 0, 10);
                    metrics.cpu(core, id, 0, 10);
                })
            })
            .collect();
        let first = metrics.thread_cpu_ns(1);
        let second = metrics.thread_cpu_ns(1);
        assert!(first <= second, "the sum went down");
        assert!(second <= 40);
        assert_eq!(first % 10, 0, "a slot was read half written");
        for writer in writers {
            writer.join().unwrap();
        }
        assert_eq!(metrics.thread_cpu_ns(1), 40);
    });
}

/// A slot reused while a reader sums: the reader sees the old thread's whole
/// count, none of it, or the new thread's, never a mixture.
#[test]
fn a_reader_never_sees_a_mixture_of_two_threads_in_a_reused_slot() {
    use crate::metrics::Metrics;
    use crate::scheduler::ThreadId;
    check_big_shallow(|| {
        let metrics = Arc::new(Metrics::new());
        let old = ThreadId { slot: 1, generation: 1 };
        let new = ThreadId { slot: 1, generation: 2 };
        metrics.thread_started(1, 1);
        metrics.cpu(0, old, 0, 7);
        metrics.cpu(0, old, 0, 7);
        let writer = {
            let metrics = metrics.clone();
            spawn_big(move || {
                metrics.thread_started(1, 2);
                metrics.cpu(0, new, 0, 100);
            })
        };
        let seen = metrics.thread_cpu_ns(1);
        assert!([0, 14, 100].contains(&seen), "saw {seen}");
        writer.join().unwrap();
        assert_eq!(metrics.thread_cpu_ns(1), 100);
    });
}

// ---------------------------------------------------------------------------
// Interrupts (`docs/devices.md`): a line firing while its binding goes away.

const LINE: u64 = 33;
/// Where the manager's first capability goes: the first fresh slot of core 0.
const LINE_SLOT: u64 = FRESH_FROM;

/// A manager `m` with the device control, which makes an interrupt and lends
/// it to a driver `d`, which binds it to its notification.
fn bound_line() -> (Arc<Sched>, usize, usize) {
    let (s, budget, _) = world();
    let control = s.create_unowned(Object::DeviceControl);
    let notification = s.create_unowned(Object::notification());
    let m = s.spawn_bare("m", &[(control, rights::CONTROL)], budget).unwrap();
    let d = s
        .spawn_bare("d", &[(notification, rights::SIGNAL | rights::WAIT)], budget)
        .unwrap();
    let Done::Ran([status::OK, line, ..]) =
        syscall(&s, m, 0, call::INTERRUPT_CREATE, args([0, LINE, 0, 0]))
    else {
        panic!("no interrupt");
    };
    assert_eq!(line, LINE_SLOT);
    assert_eq!(s.give(s.domain_of(m), line, s.domain_of(d), rights::CONTROL), 1);
    assert!(matches!(
        syscall(&s, d, 1, call::INTERRUPT_BIND, args([1, 0, 1, 0])),
        Done::Ran([status::OK, ..])
    ));
    assert!(UNMASKED.load(SeqCst));
    RUNS.lock().unwrap().clear();
    (s, m, d)
}

/// The driver waits; the line fires on one core while the manager revokes the
/// loan on another. The driver is woken at most once, with the bits, and the
/// line is masked in the end either way.
#[test]
fn loom_an_interrupt_racing_the_revocation_of_its_capability() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, m, d) = bound_line();
        assert_eq!(
            syscall(&s, d, 1, call::WAIT, args([0, 0, 0, NEVER])),
            Done::Blocked
        );
        let fire = {
            let s = s.clone();
            spawn_big(move || s.interrupt(LINE as u32))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([LINE_SLOT, 0, 0, 0]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        fire.join().unwrap();
        assert!(!UNMASKED.load(SeqCst), "the line stays masked");
        s.check_waits();
        match queued(d).as_slice() {
            [] => assert!(matches!(s.state(d), State::Waiting(_))),
            [one] => assert_eq!((one[0], one[1]), (status::OK, 1)),
            more => panic!("woken twice: {more:?}"),
        }
    });
}

/// The line has fired and the driver acknowledges it while the manager
/// revokes the loan: whichever comes first, the line ends masked.
#[test]
fn loom_an_ack_racing_the_revocation_of_the_interrupt() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, m, d) = bound_line();
        s.interrupt(LINE as u32);
        assert!(!UNMASKED.load(SeqCst));
        let ack = {
            let s = s.clone();
            spawn_big(move || syscall(&s, d, 1, call::INTERRUPT_ACK, args([1, 0, 0, 0])))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([LINE_SLOT, 0, 0, 0]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        let acked = ack.join().unwrap();
        assert!(
            matches!(acked, Done::Ran([status::OK | status::NO_CAPABILITY, ..])),
            "{acked:?}"
        );
        assert!(!UNMASKED.load(SeqCst), "the line stays masked");
        s.check_waits();
    });
}


/// Manager `m` with a child of one thread `t`, held by core 1, whose
/// faults go to an endpoint only `srv` can receive on.
fn handled(s: &Arc<Sched>, budget: ObjectId, endpoint: ObjectId, reply: ObjectId) -> (usize, usize, usize, u64) {
    let m = s.spawn_bare("m", &[(endpoint, rights::ALL)], budget).unwrap();
    let srv = s.spawn_bare("s", &[(reply, 0)], budget).unwrap();
    assert_eq!(s.give(s.domain_of(m), 0, s.domain_of(srv), rights::RECEIVE), 1);
    RUNS.lock().unwrap().clear();
    let b = crate::scheduler::BUDGET_SLOT as u64;
    let base = crate::space::USER_BASE as u64;
    let child = made(s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
    let thread = made(s, m, call::THREAD_CREATE, [b, child, 0, 0]);
    let start = [thread, base + 0x40, base + 0x1000, 0];
    assert!(matches!(syscall(s, m, 0, call::THREAD_START, args(start)), Done::Ran([status::OK, ..])));
    let t = RUNS.lock().unwrap().pop().expect("queued by the start").1;
    assert!(s.admit(s.id(t), 1).is_some());
    let set = [child, 0, 0, 0];
    assert!(matches!(syscall(s, m, 0, call::FAULT_HANDLER, args(set)), Done::Ran([status::OK, ..])));
    let deleted = syscall(s, m, 0, call::DELETE, args([0, 0, 0, 0]));
    assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
    (m, t, srv, child)
}

/// Thread `t` faults on core 1 and is stopped as the run loop does it.
fn faults(s: &Sched, t: usize) {
    match s.finish(s.id(t), FakeContext::default(), Event::Fault("write"), 1) {
        After::Stop if s.alive(t) => assert!(s.park(s.id(t)).is_none() || !s.alive(t)),
        After::Stop => {}
        other => panic!("a faulted thread went on: {}", matches!(other, After::Continue(_))),
    }
}

/// The handler answers a fault while the faulted thread's domain ends:
/// the answer comes first and takes effect, or finds nobody. Either way
/// the domain goes, the thread is queued at most once, and nothing waits.
fn answer_against_domain_end(label: u32) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let (m, t, srv, child) = handled(&s, budget, endpoint, reply);
        faults(&s, t);
        let got = syscall(&s, srv, 1, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(got, Done::Ran([status::OK, ..])), "{got:?}");
        RUNS.lock().unwrap().clear();
        let answer = {
            let s = s.clone();
            spawn_big(move || {
                syscall(&s, srv, 1, call::REPLY, args([0, u64::from(label), NONE, 0]))
            })
        };
        let ended = syscall(&s, m, 0, call::DOMAIN_END, args([child, 0, 0, 0]));
        // `GONE` if the answer ended the domain's last thread first.
        assert!(matches!(ended, Done::Ran([status::OK | status::GONE, ..])), "{ended:?}");
        let answered = answer.join().unwrap();
        assert!(
            matches!(answered, Done::Ran([status::OK | status::GONE, ..])),
            "{answered:?}"
        );
        // A core that took the resumed thread's entry is interrupted.
        if s.alive(t) {
            assert!(!s.interrupted(s.id(t)));
        }
        assert!(!s.alive(t));
        assert!(queued(t).len() <= 1);
        assert_eq!(s.global().domains.iter().flatten().count(), 2);
        s.check_waits();
    });
}

/// The budget that paid for a pager's endpoint is destroyed while the pager
/// answers a region fault. Two regions name the endpoint and a step closes one
/// (`HANDLER_BATCH` is 1 under loom), so the answer can come before, between
/// or after them: it resumes the thread, or finds the wait gone, the fault
/// fails, and the domain, which has no handler, ends. Either way no handler or
/// pager is left naming the endpoint, and nothing waits.
#[test]
fn loom_the_end_of_an_endpoint_racing_the_answer_to_a_region_fault() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        assert_eq!(crate::scheduler::HANDLER_BATCH, 1, "the walk is cut");
        let (s, budget, _) = world();
        let reply = s.create_unowned(Object::reply());
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let srv = s.spawn_bare("s", &[(reply, 0)], budget).unwrap();
        RUNS.lock().unwrap().clear();
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let base = crate::space::USER_BASE as u64;
        let sub = made(&s, m, call::SPLIT, [b, 8, 0, 0]);
        let endpoint = made(&s, m, call::CREATE, [sub, abi::kind::ENDPOINT, 0, 0]);
        let dm = s.domain_of(m);
        assert_eq!(s.give(dm, endpoint, s.domain_of(srv), rights::RECEIVE), 1);
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let thread = made(&s, m, call::THREAD_CREATE, [b, child, 0, 0]);
        let start = [thread, base + 0x40, base + 0x1000, 0];
        assert!(matches!(syscall(&s, m, 0, call::THREAD_START, args(start)), Done::Ran([status::OK, ..])));
        let t = RUNS.lock().unwrap().pop().expect("queued by the start").1;
        assert!(s.admit(s.id(t), 1).is_some());
        let source = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let at = base + (1 << 24);
        for k in 0..2 {
            let address = at + k * crate::mm::PAGE as u64;
            let region = [child, address, 1, abi::access::READ_WRITE, NEVER, 0, 0, 0];
            let Done::Ran([status::OK, region, ..]) = syscall(&s, m, 2, call::REGION_CREATE, region) else {
                panic!("region create")
            };
            let attach = [region, source, crate::scheduler::NO_SLOT, endpoint, 1, 0, 0, 0];
            let done = syscall(&s, m, 0, call::REGION_ATTACH, attach);
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        let context = FakeContext {
            argument: at as usize,
            ..FakeContext::default()
        };
        assert!(matches!(s.finish(s.id(t), context, Event::Fault("write"), 1), After::Stop));
        assert!(s.park(s.id(t)).is_none());
        let got = syscall(&s, srv, 1, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(got, Done::Ran([status::OK, ..])), "{got:?}");
        RUNS.lock().unwrap().clear();
        let answer = {
            let s = s.clone();
            let resume = u64::from(abi::fault::reply::RESUME);
            spawn_big(move || syscall(&s, srv, 1, call::REPLY, args([0, resume, NONE, 0])))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert!(matches!(destroyed, Done::Ran([status::OK, ..])), "{destroyed:?}");
        let answered = answer.join().unwrap();
        free_endings(&s, 0);
        match answered {
            Done::Ran([status::OK, ..]) => assert!(s.alive(t), "resumed"),
            Done::Ran([status::GONE, ..]) => {
                // A core that still had the thread is interrupted, and finds
                // it ended.
                if s.alive(t) {
                    assert!(!s.interrupted(s.id(t)));
                }
                assert!(!s.alive(t), "nobody handles its fault");
            }
            other => panic!("{other:?}"),
        }
        free_endings(&s, 0);
        s.check_waits();
    });
}

#[test]
fn loom_a_resume_racing_the_end_of_the_domain() {
    answer_against_domain_end(abi::fault::reply::RESUME);
}

#[test]
fn loom_an_end_thread_answer_racing_the_end_of_the_domain() {
    answer_against_domain_end(abi::fault::reply::END_THREAD);
}

/// The only receiver of the handler endpoint ends, which closes it, while
/// the thread faults. The fault finds no handler, or is queued and then
/// loses it, or reaches a waiting receiver whose reply object then dies.
/// In every case the thread ends, and its domain with it.
fn delivery_against_closure(server_waits: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let (_, t, srv, _) = handled(&s, budget, endpoint, reply);
        if server_waits {
            let waiting = syscall(&s, srv, 0, call::RECEIVE, receive(1, 0, NEVER));
            assert_eq!(waiting, Done::Blocked);
        }
        let faulting = {
            let s = s.clone();
            spawn_big(move || faults(&s, t))
        };
        s.end(srv, format_args!("killed"));
        faulting.join().unwrap();
        if s.alive(t) {
            assert!(!s.interrupted(s.id(t)));
        }
        assert!(!s.alive(t), "left waiting for a handler that is gone");
        assert!(queued(t).is_empty(), "it was run: {:?}", queued(t));
        assert_eq!(s.global().domains.iter().flatten().count(), 1);
        s.check_waits();
    });
}

#[test]
fn loom_the_closing_of_a_handler_endpoint_racing_a_delivery_to_a_receiver() {
    delivery_against_closure(true);
}

#[test]
fn loom_the_closing_of_a_handler_endpoint_racing_a_fault_that_queues() {
    delivery_against_closure(false);
}

/// The only other receiver of the handler endpoint gives its right up while
/// the thread faults. The endpoint stays open, as the faulting domain may
/// receive there itself, but that answers nothing: whichever comes first, a
/// search finds the fault lost, by what is kept of who receives
/// (`scheduler::answerers`), and the domain ends.
#[test]
fn loom_the_last_receiver_that_can_answer_going_racing_a_fault_that_queues() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let (_, t, srv, _) = handled(&s, budget, endpoint, reply);
        s.give(s.domain_of(srv), 1, s.domain_of(t), rights::RECEIVE);
        let faulting = {
            let s = s.clone();
            spawn_big(move || faults(&s, t))
        };
        let deleted = syscall(&s, srv, 0, call::DELETE, args([1, 0, 0, 0]));
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        faulting.join().unwrap();
        if s.alive(t) {
            assert!(!s.interrupted(s.id(t)));
        }
        assert!(!s.alive(t), "left waiting for itself");
        assert!(queued(t).is_empty(), "it was run: {:?}", queued(t));
        free_endings(&s, 0);
        // The manager and the server.
        assert_eq!(s.global().domains.iter().flatten().count(), 2);
        s.check_waits();
    });
}

/// A `CREATE`, which notes who receives at the new endpoint with the world
/// held shared, while a fault is queued and searched for. Neither disturbs
/// the other: the endpoint is made, and the fault waits and is received.
#[test]
fn loom_a_create_racing_a_fault_that_is_searched_for() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, endpoint) = world();
        let reply = s.create_unowned(Object::reply());
        let (m, t, srv, _) = handled(&s, budget, endpoint, reply);
        let faulting = {
            let s = s.clone();
            spawn_big(move || faults(&s, t))
        };
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let created = syscall(&s, m, 0, call::CREATE, args([b, kind::ENDPOINT, 0, 0]));
        assert!(matches!(created, Done::Ran([status::OK, ..])), "{created:?}");
        faulting.join().unwrap();
        assert!(s.alive(t), "the server can answer it");
        s.check_waits();
        let got = syscall(&s, srv, 0, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(got, Done::Ran([status::OK, ..])), "{got:?}");
        s.check_waits();
    });
}

/// Whether anything is derived from the capability with id `root`.
fn anything_below(s: &Sched, root: u64) -> bool {
    s.derivations().iter().any(|&(_, _, parent)| parent == Some(root))
}

/// The id of the capability in `slot` of thread `p`'s domain.
fn id_of(s: &Sched, p: usize, slot: u64) -> Option<u64> {
    s.capability_of(s.domain_of(p), slot).map(|c| c.id)
}

/// `REVOKE` of the manager's notification capability, one action a hold of the
/// lock, racing a sender that hands a capability below it to a third program,
/// copied or moved. Whichever way they interleave, once the revocation has
/// returned nothing derived from the manager's capability is anywhere.
fn revocation_against_transfer(moving: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, endpoint) = world();
        let notification = s.create_unowned(Object::notification());
        let reply = s.create_unowned(Object::reply());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let from = s.spawn_bare("x", &[(endpoint, rights::SEND | rights::GRANT)], budget).unwrap();
        let to = s
            .spawn_bare("y", &[(endpoint, rights::RECEIVE), (reply, 0)], budget)
            .unwrap();
        let lent = s.give(s.domain_of(m), 0, s.domain_of(from), rights::ALL);
        let root = id_of(&s, m, 0).unwrap();
        assert_eq!(
            syscall(&s, to, 1, call::RECEIVE, args([1 << 16 | 1 << 32, 0, NONE, NEVER])),
            Done::Blocked
        );
        let sender = {
            let s = s.clone();
            let flag = if moving { abi::info::MOVE } else { 0 };
            let message = [0, flag, lent | !0xffff, NEVER, 0, 0, 0, 0];
            spawn_big(move || syscall(&s, from, 1, call::SEND, message))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([0; 4]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        let sent = sender.join().unwrap();
        assert!(
            matches!(sent, Done::Ran([status::OK | status::NO_CAPABILITY | status::GONE, ..])),
            "{sent:?}"
        );
        assert!(!anything_below(&s, root), "{:?}", s.derivations());
        assert_eq!(id_of(&s, m, 0), Some(root));
        s.check_waits();
    });
}

#[test]
fn loom_a_revocation_racing_a_copy_of_what_it_revokes() {
    revocation_against_transfer(false);
}

#[test]
fn loom_a_revocation_racing_a_move_of_what_it_revokes() {
    revocation_against_transfer(true);
}

/// `REVOKE` racing a holder that uses what it was lent and derives more from
/// it. The capability works until the walk reaches it and never after, and
/// what the holder derived meanwhile goes too.
#[test]
fn loom_a_revocation_racing_the_use_of_what_it_revokes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let lent = s.give(s.domain_of(m), 0, s.domain_of(x), rights::ALL);
        let root = id_of(&s, m, 0).unwrap();
        let holder = {
            let s = s.clone();
            spawn_big(move || {
                let used = syscall(&s, x, 1, call::SIGNAL, args([lent, 0, 0, 0]));
                let derived = syscall(&s, x, 1, call::DERIVE, args([lent, rights::ALL, 0, 0]));
                let again = syscall(&s, x, 1, call::SIGNAL, args([lent, 0, 0, 0]));
                (used, derived, again)
            })
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([0; 4]));
        let (used, derived, again) = holder.join().unwrap();
        let worked = |done: &Done| match done {
            Done::Ran([status::OK, ..]) => true,
            Done::Ran([status::NO_CAPABILITY, ..]) => false,
            other => panic!("{other:?}"),
        };
        // Once gone it stays gone.
        assert!(worked(&used) || !worked(&derived));
        assert!(worked(&derived) || !worked(&again));
        let deleted = if worked(&derived) { 2 } else { 1 };
        assert_eq!(revoked, Done::Ran([status::OK, deleted, 0, 0, 0, 0, 0, 0]));
        assert!(!anything_below(&s, root));
        s.check_waits();
    });
}

/// `REVOKE` of two capabilities, one below the other, racing the holder of the
/// upper one, who derives from it twice. The first hold takes the lower, the
/// second closes the upper: from then on deriving answers `GONE`, until it is
/// taken and there is no capability. What was derived in time goes too.
#[test]
fn loom_a_revocation_racing_derives_from_what_it_has_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    seen(&[]);
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let lent = s.give(s.domain_of(m), 0, s.domain_of(x), rights::ALL);
        s.give(s.domain_of(x), lent, s.domain_of(x), rights::ALL);
        let root = id_of(&s, m, 0).unwrap();
        let holder = {
            let s = s.clone();
            spawn_big(move || {
                [(); 2].map(|()| syscall(&s, x, 1, call::DERIVE, args([lent, rights::ALL, 0, 0])))
            })
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([0; 4]));
        let derived = holder.join().unwrap();
        let mut made = 0;
        let mut before = status::OK;
        for done in derived {
            saw(done);
            let Done::Ran([now, ..]) = done else { panic!("{done:?}") };
            // It works, then is closed, then is not there, and never back.
            let order = [status::OK, status::GONE, status::NO_CAPABILITY];
            let rank = |status| order.iter().position(|&s| s == status).expect("one of the three");
            assert!(rank(now) >= rank(before), "{derived:?}");
            before = now;
            made += u64::from(now == status::OK);
        }
        assert_eq!(revoked, Done::Ran([status::OK, 2 + made, 0, 0, 0, 0, 0, 0]));
        assert!(!anything_below(&s, root));
        s.check_waits();
    });
    assert!(seen(&[status::OK, status::GONE, status::NO_CAPABILITY]), "an answer never came");
}

/// Two `REVOKE`s, one of a capability below the other's. Whichever closes what
/// first, and whichever takes the inner one's root, both end, and nothing is
/// left below the outer one's.
#[test]
fn loom_two_revocations_one_below_the_other() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let lent = s.give(s.domain_of(m), 0, s.domain_of(x), rights::ALL);
        for _ in 0..2 {
            s.give(s.domain_of(x), lent, s.domain_of(x), rights::ALL);
        }
        let root = id_of(&s, m, 0).unwrap();
        let inner = {
            let s = s.clone();
            spawn_big(move || syscall(&s, x, 1, call::REVOKE, args([lent, 0, 0, 0])))
        };
        let outer = syscall(&s, m, 0, call::REVOKE, args([0; 4]));
        let inner = inner.join().unwrap();
        let Done::Ran([status::OK, taken, ..]) = outer else { panic!("{outer:?}") };
        match inner {
            Done::Ran([status::OK, its, ..]) => assert_eq!(taken + its, 3),
            Done::Ran([status::GONE | status::NO_CAPABILITY, ..]) => assert!(taken >= 1),
            other => panic!("{other:?}"),
        }
        assert!(!anything_below(&s, root));
        s.check_waits();
    });
}

/// A revoker whose domain is ended on another core, between any two of its
/// holds or while it waits for one: what it had closed and not taken can be
/// derived from as soon as the end has returned.
#[test]
fn loom_the_end_of_a_revoker_opens_what_it_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let lent = s.give(s.domain_of(m), 0, s.domain_of(x), rights::ALL);
        for _ in 0..2 {
            s.give(s.domain_of(x), lent, s.domain_of(x), rights::ALL);
        }
        let revoker = {
            let s = s.clone();
            spawn_big(move || syscall(&s, m, 1, call::REVOKE, args([0; 4])))
        };
        s.end(m, format_args!("ended by the model"));
        // Its core may not have let it go yet.
        let derived = syscall(&s, x, 0, call::DERIVE, args([lent, rights::ALL, 0, 0]));
        match derived {
            Done::Ran([status::OK | status::NO_CAPABILITY, ..]) => {}
            other => panic!("{other:?}"),
        }
        revoker.join().unwrap();
        if s.alive(m) {
            assert!(s.park(s.id(m)).is_none());
        }
        assert!(!s.alive(m));
        s.check_waits();
    });
}

/// `REVOKE` racing the teardown of a budget whose domain holds some of what is
/// revoked: each takes capabilities out of the tree, between the other's steps.
#[test]
fn loom_a_revocation_racing_the_teardown_of_a_holders_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let m = s.spawn_bare("m", &[(notification, rights::ALL)], budget).unwrap();
        let other = s.spawn_bare("o", &[], budget).unwrap();
        let slot = made(&s, other, call::SPLIT, [abi::BUDGET_SLOT as u64, 100, 0, 0]);
        let sub = s.capability_of(s.domain_of(other), slot).unwrap().object;
        let holder = s.spawn_bare("h", &[], sub).unwrap();
        // Above and below what the holder has.
        let held = s.give(s.domain_of(m), 0, s.domain_of(holder), rights::ALL);
        s.give(s.domain_of(holder), held, s.domain_of(other), rights::ALL);
        let root = id_of(&s, m, 0).unwrap();
        let destroyer = {
            let s = s.clone();
            spawn_big(move || syscall(&s, other, 1, call::DESTROY, args([slot, 0, 0, 0])))
        };
        let revoked = syscall(&s, m, 0, call::REVOKE, args([0; 4]));
        assert!(matches!(revoked, Done::Ran([status::OK, ..])), "{revoked:?}");
        let destroyed = destroyer.join().unwrap();
        assert!(matches!(destroyed, Done::Ran([status::OK, ..])), "{destroyed:?}");
        assert!(s.global().objects.get(sub).is_none());
        assert!(!anything_below(&s, root));
        s.check_waits();
    });
}

/// Thread `p`'s `ALLOCATE` of three pages (a chunk is one under loom) from the
/// budget in `slot`, its steps taken one after another. Unlike `syscall`, a
/// thread that is ended between two steps is `Done::Ended`.
fn allocating(s: &Sched, p: usize, core: usize, slot: u64) -> Done {
    CORE.with(|c| c.set(core));
    let destination = fresh_slots(core, 1);
    let event = Event::Syscall {
        number: call::ALLOCATE,
        args: args([slot, 3, destination, 0]),
    };
    let mut after = s.finish(s.id(p), FakeContext::default(), event, core);
    loop {
        after = match after {
            After::Continue(context) => {
                let mut result = context.result.expect("answered");
                if result[0] == status::OK {
                    result[1] = destination;
                }
                return Done::Ran(result);
            }
            After::Work(context, _) => s.finish(s.id(p), context, Event::Work, core),
            After::Stop => {
                assert!(s.park(s.id(p)).is_none());
                assert!(!s.alive(p), "an ALLOCATE that did not come back");
                return Done::Ended;
            }
            After::Switch(_) => panic!("an ALLOCATE that switched"),
        };
    }
}

/// An `ALLOCATE` in chunks by a thread on a budget lent to it, racing what its
/// lender does to the budget: `what` is the call, on the lender's own slot for
/// it. Whichever way they interleave, the allocation is made or answered
/// `GONE` or `NO_CAPABILITY`, and nothing half made stays charged.
fn allocation_against(what: u64) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, budget, _) = world();
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let sub = made(&s, m, call::SPLIT, [abi::BUDGET_SLOT as u64, 40, 0, 0]);
        let object = s.capability_of(s.domain_of(m), sub).unwrap().object;
        let lent = s.give(s.domain_of(m), sub, s.domain_of(x), rights::ALL);
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, x, 1, lent))
        };
        let done = syscall(&s, m, 0, what, args([sub, 0, 0, 0]));
        assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        let allocated = other.join().unwrap();
        let failed = match allocated {
            Done::Ran([status::OK, ..]) => false,
            Done::Ran([status::GONE | status::NO_CAPABILITY, ..]) => true,
            other => panic!("{other:?}"),
        };
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        if what == call::DESTROY {
            assert!(s.global().objects.get(object).is_none());
        } else if failed {
            assert_eq!(s.global().objects.left(object), 40);
        }
    });
}

#[test]
fn loom_a_destroy_racing_an_allocation_from_the_budget() {
    allocation_against(call::DESTROY);
}

#[test]
fn loom_a_revocation_racing_an_allocation_from_the_budget() {
    allocation_against(call::REVOKE);
}

/// The domain of a thread in the middle of an `ALLOCATE` ended under it: the
/// thread goes, and what it had of the object with it.
#[test]
fn loom_the_end_of_a_domain_racing_its_allocation() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let sub = made(&s, m, call::SPLIT, [abi::BUDGET_SLOT as u64, 40, 0, 0]);
        let object = s.capability_of(s.domain_of(m), sub).unwrap().object;
        let lent = s.give(s.domain_of(m), sub, s.domain_of(x), rights::ALL);
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, x, 1, lent))
        };
        s.end(x, format_args!("ended by the model"));
        let allocated = other.join().unwrap();
        // One that had its answer before the end is still with its core.
        if s.alive(x) {
            assert!(s.park(s.id(x)).is_none());
        }
        assert!(!s.alive(x));
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        // All of it back, unless the object was made first and its capability
        // went with the domain.
        assert_eq!(s.global().objects.left(object), 40, "{allocated:?}");
    });
}

/// As `loom_two_allocations_from_one_budget`, with the kernel's pool so small
/// that the page lists and the chunk are frames the kernel takes from sandbox
/// memory, as two cores do at once: both are made, each frame is one core's,
/// and the budget is charged for exactly what it holds.
#[test]
fn loom_two_allocations_when_the_pool_is_empty_take_sandbox_frames() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world_with_pool(Some(3));
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let sub = made(&s, m, call::SPLIT, [abi::BUDGET_SLOT as u64, 40, 0, 0]);
        let object = s.capability_of(s.domain_of(m), sub).unwrap().object;
        let lent = s.give(s.domain_of(m), sub, s.domain_of(x), rights::ALL);
        let before = machine::grown();
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, x, 1, lent))
        };
        let mine = allocating(&s, m, 0, sub);
        let theirs = other.join().unwrap();
        for done in [mine, theirs] {
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        assert!(machine::grown() > before, "the pool was not empty");
        assert_eq!(s.global().objects.left(object), 40 - 2 * 4 - 1);
    });
}

/// Two threads of two domains allocate from one budget at once, their frames
/// taken and zeroed with no lock held: nothing is lost or charged twice.
#[test]
fn loom_two_allocations_from_one_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let x = s.spawn_bare("x", &[], budget).unwrap();
        let sub = made(&s, m, call::SPLIT, [abi::BUDGET_SLOT as u64, 40, 0, 0]);
        let object = s.capability_of(s.domain_of(m), sub).unwrap().object;
        let lent = s.give(s.domain_of(m), sub, s.domain_of(x), rights::ALL);
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, x, 1, lent))
        };
        let mine = allocating(&s, m, 0, sub);
        let theirs = other.join().unwrap();
        for done in [mine, theirs] {
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        // Three pages and a page list each, and the chunk the two objects
        // share.
        assert_eq!(s.global().objects.left(object), 40 - 2 * 4 - 1);
    });
}

/// Calls that hold the world lock only shared (`ALLOCATE`, `CREATE`, `SPLIT`:
/// stage 3), each on a core of its own, against each other and against the
/// exclusive calls that must not overlap them. `lent` is a budget of 40 pages
/// that `m` made and lent to `x`.
fn lent_budget(s: &Arc<Sched>, budget: ObjectId) -> (usize, usize, u64, u64, ObjectId) {
    let m = s.spawn_bare("m", &[], budget).unwrap();
    let x = s.spawn_bare("x", &[], budget).unwrap();
    let sub = made(s, m, call::SPLIT, [abi::BUDGET_SLOT as u64, 40, 0, 0]);
    let object = s.capability_of(s.domain_of(m), sub).unwrap().object;
    let lent = s.give(s.domain_of(m), sub, s.domain_of(x), rights::ALL);
    (m, x, sub, lent, object)
}

/// Charge against charge: two `SPLIT`s of one budget on two cores, each taking
/// pages and a place for its budget in a chunk of the one budget's lock. Both
/// are made, and what is left is exact.
#[test]
fn loom_two_splits_from_one_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let (m, x, sub, lent, object) = lent_budget(&s, budget);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, x, 1, call::SPLIT, args([lent, 10, 0, 0])))
        };
        let mine = syscall(&s, m, 0, call::SPLIT, args([sub, 10, 0, 0]));
        let theirs = other.join().unwrap();
        for done in [mine, theirs] {
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        s.check_waits();
        let chunks = s.global().objects.chunks_paid_by(object);
        assert_eq!(s.global().objects.left(object), 40 - 2 * 10 - chunks);
    });
}

/// Charge against the marking of a `DESTROY`: a `SPLIT` or a `CREATE` from a
/// lent budget on one core, the owner's `DESTROY` of it on another. Either the
/// call is wholly before the `DESTROY`, which then gives back what it made, or
/// it finds the budget doomed or gone. Nothing made is left.
fn shared_call_against_destroy(call_number: u64, argument: u64) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(move || {
        let (s, budget, _) = world();
        let (m, x, sub, lent, object) = lent_budget(&s, budget);
        let before = s.global().objects.left(budget);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, x, 1, call_number, args([lent, argument, 0, 0])))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert!(matches!(destroyed, Done::Ran([status::OK, ..])), "{destroyed:?}");
        let made = other.join().unwrap();
        assert!(
            matches!(
                made,
                Done::Ran([status::OK | status::GONE | status::NO_CAPABILITY, ..])
            ),
            "{made:?}"
        );
        s.check_waits();
        assert!(s.global().objects.get(object).is_none());
        // The parent has what it gave back.
        assert_eq!(s.global().objects.left(budget), before + 40 + 1);
    });
}

#[test]
fn loom_a_split_racing_the_destroy_of_its_budget() {
    shared_call_against_destroy(call::SPLIT, 10);
}

#[test]
fn loom_a_create_racing_the_destroy_of_its_budget() {
    shared_call_against_destroy(call::CREATE, kind::ENDPOINT);
}

/// Reference count against lookup: an `ALLOCATE` of the lent budget's, whose
/// last step lets go of the budget it held, on one core; a `CREATE` from the
/// same budget on another, which looks it up and takes a reference to it.
#[test]
fn loom_an_allocation_racing_a_create_from_one_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let (m, x, sub, lent, object) = lent_budget(&s, budget);
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, x, 1, lent))
        };
        let created = syscall(&s, m, 0, call::CREATE, args([sub, kind::ENDPOINT, 0, 0]));
        let allocated = other.join().unwrap();
        for done in [created, allocated] {
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        // The two capabilities to it, and the one the chunk of both objects
        // holds. None is left over by the allocation's own.
        assert_eq!(s.global().objects.references(object), 3);
        let chunks = s.global().objects.chunks_paid_by(object);
        assert_eq!(s.global().objects.left(object), 40 - 4 - chunks);
    });
}

/// Two `ALLOCATE`s of one domain on two cores, from the one budget: both are
/// made, in slots of their own of the one table.
#[test]
fn loom_two_allocations_into_one_domain() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let before = s.global().objects.left(budget);
        let chunks = s.global().objects.chunks_paid_by(budget);
        let other = {
            let s = s.clone();
            spawn_big(move || allocating(&s, t, 1, b))
        };
        let mine = allocating(&s, m, 0, b);
        let theirs = other.join().unwrap();
        let (Done::Ran([status::OK, one, ..]), Done::Ran([status::OK, two, ..])) = (mine, theirs)
        else {
            panic!("not both made");
        };
        assert_ne!(one, two, "one slot for two capabilities");
        s.check_waits();
        assert_eq!(s.charged_ahead(), 0);
        let extra = s.global().objects.chunks_paid_by(budget) - chunks;
        assert_eq!(s.global().objects.left(budget), before - 2 * (3 + 1) - extra);
    });
}

/// The last reference to an object dropped (its entry taken out of the chunk
/// under the budget's lock, its charge refunded) against another core's lookup
/// of a sibling in the same chunk and its reference counting: the sibling is
/// always found whole, and what was charged is exactly what is left.
#[test]
fn loom_the_last_reference_dropped_racing_a_lookup_of_a_sibling() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        machine::reset();
        let objects = blocking_locks(|| {
            Arc::new(crate::object::Objects::<LoomHost>::new())
        });
        let budget = objects.create_unowned(Object::budget(20)).unwrap();
        objects.acquire_id(budget);
        let make = || {
            let id = objects
                .create_charged_unowned(budget, 0, |_| Some(Object::endpoint()))
                .unwrap();
            objects.acquire_id(id);
            id
        };
        let (a, b) = (make(), make());
        let other = {
            let objects = objects.clone();
            spawn_big(move || {
                CORE.with(|c| c.set(1));
                assert!(objects.get(b).is_some(), "a sibling that is not being dropped");
                objects.acquire_id(b);
                assert!(!objects.release_counted_id(None, b));
                assert!(objects.get(b).is_some());
            })
        };
        assert!(objects.release_counted_id(None, a));
        other.join().unwrap();
        assert!(objects.get(a).is_none());
        assert_eq!(objects.references(b), 1);
        // The chunk still has b: one page for it, and the budget's reference.
        assert_eq!(objects.left(budget), 19);
        assert!(objects.release_counted_id(None, b));
        assert_eq!(objects.left(budget), 20);
        assert_eq!(objects.chunks_paid_by(budget), 0);
    });
}

/// An id whose object is gone, looked up on one core while another makes an
/// object in the place it had: the old id finds nothing in whatever order the
/// two run (the generation is written before the place is seen), and the
/// newcomer is found whole through its own.
#[test]
fn loom_a_stale_id_finds_nothing_while_its_place_is_filled_again() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        machine::reset();
        let objects = blocking_locks(|| {
            Arc::new(crate::object::Objects::<LoomHost>::new())
        });
        let budget = objects.create_unowned(Object::budget(20)).unwrap();
        objects.acquire_id(budget);
        let first = objects
            .create_charged(budget, 0, |_| Some(Object::endpoint()))
            .unwrap();
        let stale = first.id();
        assert!(objects.release_counted(None, first));
        let other = {
            let objects = objects.clone();
            spawn_big(move || {
                CORE.with(|c| c.set(1));
                assert!(objects.get(stale).is_none(), "a stale id found an object");
                assert_eq!(objects.references(stale), 0);
            })
        };
        let new = objects
            .create_charged(budget, 0, |_| Some(Object::notification()))
            .unwrap();
        assert_ne!(new.id(), stale);
        assert!(matches!(objects.view(&new), Object::Notification(_)));
        other.join().unwrap();
        assert!(objects.release_counted(None, new));
        assert_eq!(objects.left(budget), 20);
    });
}

// The frame allocator. Under loom a count covers two words (`FAN`), so frames
// `group` apart are under different counts, and five words make three levels.
// Nothing backs these addresses: frames are claimed, not zeroed.
mod frames {
    use loom::sync::Arc;

    use crate::frames::{Class, Cursor, Extents, FAN, FrameAllocator};
    use crate::mm::PAGE;
    use crate::sync::atomic::AtomicU64;

    /// Frames under one count of the first level.
    const GROUP: usize = 64 * FAN;

    /// An allocator over frames 1 and up, of which only `free` are free.
    fn with_free(free: &[usize]) -> Arc<FrameAllocator> {
        let mut extents = Extents::new();
        extents.add(PAGE, (2 * GROUP + 65) * PAGE);
        let words: &'static [AtomicU64] =
            Box::leak((0..extents.words()).map(|_| AtomicU64::new(0)).collect());
        let allocator = Arc::new(FrameAllocator::new(Class::Sandbox));
        allocator.install(&extents, words);
        for &frame in free {
            allocator.add(address(frame), address(frame + 1));
        }
        allocator
    }

    /// The address of frame `index` of the bitmap.
    fn address(index: usize) -> usize {
        (index + 1) * PAGE
    }

    /// Everything still free, lowest first.
    fn drain(allocator: &FrameAllocator) -> std::vec::Vec<usize> {
        let count = allocator.free_count();
        let all: std::vec::Vec<_> = std::iter::from_fn(|| allocator.claim(false)).collect();
        assert_eq!(all.len(), count);
        all
    }

    fn model(f: impl Fn() + Send + Sync + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    #[test]
    fn loom_frames_two_allocations_get_two_frames_and_a_third_none() {
        model(|| {
            let allocator = with_free(&[0, GROUP]);
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || other.claim(false));
            let mine = allocator.claim(false).expect("two frames, two takers");
            let theirs = thread.join().unwrap().expect("two frames, two takers");
            assert_ne!(mine, theirs);
            assert_eq!(allocator.claim(false), None);
        });
    }

    /// The last free frame of a count is taken while another of the same word
    /// comes back: neither is lost.
    #[test]
    fn loom_frames_freeing_into_the_word_whose_last_frame_is_taken_loses_neither() {
        model(|| {
            let allocator = with_free(&[0, 1]);
            assert_eq!(allocator.claim(false), Some(address(0)));
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || other.give_back(address(0)));
            let mine = allocator.claim(false).expect("one was free throughout");
            thread.join().unwrap();
            let rest = if mine == address(0) { 1 } else { 0 };
            assert_eq!(drain(&allocator), [address(rest)]);
        });
    }

    /// A taker reads the levels while frames move behind it: it has one,
    /// though not one it could have found in a single pass.
    #[test]
    fn loom_frames_a_reservation_finds_its_frame_while_others_move() {
        model(|| {
            let allocator = with_free(&[GROUP]);
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || {
                // Puts one behind the other taker, and takes one, perhaps the
                // one it was making for.
                other.give_back(address(0));
                let theirs = other.claim(true).expect("two free, two takers");
                theirs
            });
            let mine = allocator.claim(false).expect("one was free throughout");
            let theirs = thread.join().unwrap();
            assert_ne!(mine, theirs);
            assert_eq!(allocator.free_count(), 0);
            assert_eq!(allocator.claim(false), None);
        });
    }

    /// A frame whose `free` has returned is never reported as out of memory.
    #[test]
    fn loom_frames_a_completed_free_can_be_allocated() {
        model(|| {
            let allocator = with_free(&[0]);
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || {
                let got = other.claim(false);
                if let Some(address) = got {
                    other.give_back(address);
                }
            });
            allocator.give_back(address(2 * GROUP));
            // One of the two is free, or both.
            let mine = allocator.claim(false).expect("a free frame was hidden");
            thread.join().unwrap();
            allocator.give_back(mine);
            assert_eq!(drain(&allocator), [address(0), address(2 * GROUP)]);
        });
    }

    /// Two batches, each from a cursor of its own: no frame twice, and none
    /// left while either wanted more.
    #[test]
    fn loom_frames_two_batches_share_nothing() {
        model(|| {
            let allocator = with_free(&[0, 1, 64, GROUP]);
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || batch(&other, 3));
            let mine = batch(&allocator, 3);
            let theirs = thread.join().unwrap();
            let mut all = [mine, theirs].concat();
            all.sort_unstable();
            assert_eq!(all, [0, 1, 64, GROUP].map(address));
            assert_eq!(allocator.claim(false), None);
        });
    }

    /// A batch given back as one, word by word, while a batch is taken: the
    /// taker has no less than was free all along, and nothing is lost.
    #[test]
    fn loom_frames_a_batch_racing_a_batch_free_loses_nothing() {
        model(|| {
            let allocator = with_free(&[0, 1, 64]);
            let held = batch(&allocator, 2);
            let other = allocator.clone();
            let thread = loom::thread::spawn(move || other.give_back_all(held.into_iter()));
            let mine = batch(&allocator, 3);
            thread.join().unwrap();
            assert!(!mine.is_empty(), "one was free throughout");
            let mut all = [mine, drain(&allocator)].concat();
            all.sort_unstable();
            assert_eq!(all, [0, 1, 64].map(address));
        });
    }

    /// Up to `want` frames, from a cursor that starts past them.
    fn batch(allocator: &FrameAllocator, want: usize) -> std::vec::Vec<usize> {
        let cursor = Cursor::new();
        let mut got = std::vec::Vec::new();
        allocator.claim_for(Some(&cursor), want, |address| got.push(address));
        got
    }
}

/// A pager reply competes with both the timer and teardown. Once any
/// path releases the hold, neither a late timer nor a stale reply may
/// change the outcome. The reply slot must be reusable on every path.
#[test]
fn loom_pager_reply_deadline_and_teardown() {
    let mut p = crate::ipc::Parcel::EMPTY;
    p.info = abi::fault::reply::RESUME.into();
    pager_race(p, crate::pager::Outcome::Retry);
}

#[test]
fn loom_pager_bad_reply_deadline_and_teardown() {
    use crate::pager;
    use abi::fault::reply;
    let gone = pager::Outcome::Recover(pager::GONE);
    for label in [reply::END_THREAD, reply::END_DOMAIN] {
        let mut p = crate::ipc::Parcel::EMPTY;
        p.info = label.into();
        pager_race(p, gone);
    }
    for cause in [0, pager::TIMEOUT] {
        let mut p = crate::ipc::Parcel::EMPTY;
        p.info = pager::FAIL.into();
        p.words[0] = cause;
        pager_race(p, gone);
    }
    let mut p = crate::ipc::Parcel::EMPTY;
    p.info = reply::RESUME.into();
    p.transfers[0] = Some(crate::ipc::Transfer { slot: 1, id: 1, rights: 0 });
    pager_race(p, gone);
}

fn pager_race(p: crate::ipc::Parcel, expected: crate::pager::Outcome) {
    use crate::pager::{self, Outcome};
    use abi::fault::access;
    check(move || {
        let (calling, epoch) = Calling::new();
        let state = blocking_locks(|| Arc::new(SpinLock::new((calling, None))));
        let server = {
            let state = state.clone();
            thread::spawn(move || {
                let mut guard = state.lock();
                if guard.0.answer() {
                    assert!(guard.1.replace(pager::answer(&p, access::READ, true)).is_none());
                }
            })
        };
        let deadline = {
            let state = state.clone();
            thread::spawn(move || {
                let mut guard = state.lock();
                if guard.0.threads.is_waiting(0, epoch) {
                    guard.0.timeout(0, epoch);
                    assert!(guard.1.replace(pager::failed(pager::TIMEOUT, access::READ, true)).is_none());
                }
            })
        };
        {
            let mut guard = state.lock();
            if guard.0.threads.is_waiting(0, epoch) {
                guard.0.threads.release_hold(0);
                guard.0.reply.clear();
                assert!(guard.1.replace(pager::failed(pager::GONE, access::READ, true)).is_none());
            }
        }
        server.join().unwrap();
        deadline.join().unwrap();
        let guard = state.lock();
        assert_eq!(guard.0.reply.state(), ReplyState::Idle);
        assert!(!guard.0.threads.is_waiting(0, epoch));
        let winner = match (guard.0.answered, guard.0.timed_out, guard.0.lost) {
            (1, 0, 0) => expected,
            (0, 1, 1) => Outcome::Recover(pager::TIMEOUT),
            (0, 0, 1) => Outcome::Recover(pager::GONE),
            counts => panic!("unexpected pager counts {counts:?}"),
        };
        assert_eq!(guard.1, Some(winner));
    });
}

/// A client domain with one thread `t`, held by core 1, and a region of
/// `REGION_PAGES` pages that the pager `srv` serves. The pager's slot 0 is its
/// reply object, slot 1 the endpoint.
struct Paged {
    s: Arc<Sched>,
    m: usize,
    srv: usize,
    t: usize,
    child: u64,
    /// The manager's capability to the region, and the memory it is mapped from.
    region: u64,
    budget: ObjectId,
    /// The manager's capability to the pager's endpoint.
    endpoint: u64,
}

const REGION_AT: u64 = crate::space::USER_BASE as u64 + (1 << 24);
const REGION_PAGES: u64 = 2;

impl Paged {
    fn new(deadline: u64) -> Paged {
        let (s, budget, _) = world();
        let reply = s.create_unowned(Object::reply());
        // The manager can be a second receiver, for the models that need one.
        let second = s.create_unowned(Object::reply());
        let m = s.spawn_bare("m", &[(second, 0)], budget).unwrap();
        let srv = s.spawn_bare("s", &[(reply, 0)], budget).unwrap();
        RUNS.lock().unwrap().clear();
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let base = crate::space::USER_BASE as u64;
        let endpoint = made(&s, m, call::CREATE, [b, abi::kind::ENDPOINT, 0, 0]);
        let dm = s.domain_of(m);
        assert_eq!(s.give(dm, endpoint, s.domain_of(srv), rights::RECEIVE), 1);
        let child = made(&s, m, call::DOMAIN_CREATE, [b, 0, 0, 0]);
        let thread = made(&s, m, call::THREAD_CREATE, [b, child, 0, 0]);
        let start = [thread, base + 0x40, base + 0x1000, 0];
        assert!(matches!(syscall(&s, m, 0, call::THREAD_START, args(start)), Done::Ran([status::OK, ..])));
        let t = RUNS.lock().unwrap().pop().expect("queued by the start").1;
        assert!(s.admit(s.id(t), 1).is_some());
        let source = made(&s, m, call::ALLOCATE, [b, 1, 0, 0]);
        let region = [child, REGION_AT, REGION_PAGES, abi::access::READ_WRITE, deadline, 0, 0, 0];
        let Done::Ran([status::OK, region, ..]) = syscall(&s, m, 2, call::REGION_CREATE, region) else {
            panic!("region create")
        };
        let attach = [region, source, crate::scheduler::NO_SLOT, endpoint, 1, 0, 0, 0];
        let done = syscall(&s, m, 0, call::REGION_ATTACH, attach);
        assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        Paged { s, m, srv, t, child, region, budget, endpoint }
    }

    /// Thread `t` faults writing page `page` of the region, on core 1, and is
    /// stopped as the run loop does it.
    fn fault(s: &Sched, t: usize, page: u64) {
        Paged::fault_on(s, t, page, 1);
    }

    /// As `fault`, on core `core`, which holds it. True if `core` still holds
    /// it after: it runs on, as it found the page mapped or was woken before
    /// the core let it go.
    fn fault_on(s: &Sched, t: usize, page: u64, core: usize) -> bool {
        let context = FakeContext {
            argument: (REGION_AT + page * crate::mm::PAGE as u64) as usize,
            ..FakeContext::default()
        };
        CORE.with(|c| c.set(core));
        match s.finish(s.id(t), context, Event::Fault("write"), core) {
            // A retry may have queued it again already.
            After::Stop => s.park(s.id(t)).is_some(),
            After::Continue(_) => true,
            other => panic!("{}", matches!(other, After::Work(..))),
        }
    }

    /// A second thread of the client, held by core 0.
    fn thread(&self) -> usize {
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let base = crate::space::USER_BASE as u64;
        let thread = made(&self.s, self.m, call::THREAD_CREATE, [b, self.child, 0, 0]);
        let start = args([thread, base + 0x40, base + 0x1000, 0]);
        let started = syscall(&self.s, self.m, 0, call::THREAD_START, start);
        assert!(matches!(started, Done::Ran([status::OK, ..])), "{started:?}");
        let t = RUNS.lock().unwrap().pop().expect("queued by the start").1;
        assert!(self.s.admit(self.s.id(t), 0).is_some());
        t
    }

    /// The pager waits for a message.
    fn wait(&self) {
        let got = syscall(&self.s, self.srv, 3, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(got, Done::Blocked), "{got:?}");
    }

    fn receive(&self) {
        let got = syscall(&self.s, self.srv, 3, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(got, Done::Ran([status::OK, ..])), "{got:?}");
    }

    fn resume(s: &Sched, srv: usize) -> Done {
        let resume = u64::from(abi::fault::reply::RESUME);
        syscall(s, srv, 2, call::REPLY, args([0, resume, NONE, 0]))
    }

    /// The deadline the last fault armed, as the timer holds it.
    fn armed() -> (usize, u64) {
        let (_, t, epoch, _) = *DEADLINES.lock().unwrap().last().expect("armed");
        (t, epoch)
    }

    /// The reply object serves again: nothing is bound to it, and the pager can
    /// wait with it.
    fn reply_is_reusable(&self) {
        let done = syscall(&self.s, self.srv, 3, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(done, Done::Blocked), "{done:?}");
        self.s.check_waits();
    }
}

/// A pager's retry, on the IPC path, against its deadline: exactly one of them
/// ends the wait. The retry resumes the thread once and leaves no timer that
/// could end its next wait; the deadline fails the fault, which ends the
/// domain, and the retry finds nobody.
#[test]
fn loom_a_pager_retry_racing_its_deadline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(100);
        Paged::fault(&p.s, p.t, 0);
        p.receive();
        let (t, epoch) = Paged::armed();
        assert_eq!(t, p.t);
        let id = p.s.id(p.t);
        RUNS.lock().unwrap().clear();
        let answer = {
            let (s, srv) = (p.s.clone(), p.srv);
            spawn_big(move || Paged::resume(&s, srv))
        };
        machine::advance(200);
        CORE.with(|c| c.set(0));
        p.s.timeout(id, epoch);
        let answered = answer.join().unwrap();
        free_endings(&p.s, 0);
        match answered {
            Done::Ran([status::OK, ..]) => {
                assert!(p.s.alive(p.t), "resumed");
                assert_eq!(p.s.state(p.t), State::Ready);
                assert_eq!(queued(p.t).len(), 1, "resumed once");
                p.s.check_waits();
                // It faults again; the old timer does nothing to the new wait.
                p.reply_is_reusable();
                assert!(p.s.admit(p.s.id(p.t), 1).is_some());
                Paged::fault(&p.s, p.t, 1);
                p.s.timeout(id, epoch);
                assert!(p.s.alive(p.t), "a stale timer");
                assert!(matches!(p.s.state(p.t), State::Calling(_)), "{:?}", p.s.state(p.t));
                p.s.check_waits();
            }
            Done::Ran([status::GONE, ..]) => {
                assert!(!p.s.alive(p.t), "no handler for a failed page");
                p.reply_is_reusable();
            }
            other => panic!("{other:?}"),
        }
    });
}

/// A pager's retry, on the IPC path, against the exclusive end of the client's
/// domain: the thread ends either way, is queued at most once, and the reply
/// object serves again.
#[test]
fn loom_a_pager_retry_racing_the_end_of_the_client() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        Paged::fault(&p.s, p.t, 0);
        p.receive();
        RUNS.lock().unwrap().clear();
        let answer = {
            let (s, srv) = (p.s.clone(), p.srv);
            spawn_big(move || Paged::resume(&s, srv))
        };
        let ended = syscall(&p.s, p.m, 0, call::DOMAIN_END, args([p.child, 0, 0, 0]));
        assert!(matches!(ended, Done::Ran([status::OK, ..])), "{ended:?}");
        let answered = answer.join().unwrap();
        assert!(matches!(answered, Done::Ran([status::OK | status::GONE, ..])), "{answered:?}");
        if p.s.alive(p.t) {
            assert!(!p.s.interrupted(p.s.id(p.t)));
        }
        assert!(!p.s.alive(p.t));
        assert!(queued(p.t).len() <= 1);
        free_endings(&p.s, 0);
        p.reply_is_reusable();
    });
}

/// `REGION_MAP` into a client by its pager's manager and `ALLOCATE` by the
/// pager, both holding the world shared and charging one budget: each page is
/// charged once, to the frames taken.
#[test]
fn loom_a_region_map_racing_an_allocation_on_one_budget() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        let left = |s: &Sched| {
            s.global()
                .objects
                .get(p.budget)
                .and_then(Object::account)
                .unwrap()
                .left
        };
        let dc = p.s.domain_of(p.t);
        let charged = |s: &Sched| s.inspect(dc, |m| m.charged).unwrap();
        let before = (left(&p.s), charged(&p.s));
        let allocate = {
            let (s, srv) = (p.s.clone(), p.srv);
            let b = crate::scheduler::BUDGET_SLOT as u64;
            spawn_big(move || syscall(&s, srv, 1, call::ALLOCATE, args([b, 1, 0, 0])))
        };
        let map = [p.region, 0, 0, 0, 1, abi::access::READ_ONLY, 0, 0];
        let mapped = syscall(&p.s, p.m, 2, call::REGION_MAP, map);
        assert!(matches!(mapped, Done::Ran([status::OK, ..])), "{mapped:?}");
        let allocated = allocate.join().unwrap();
        assert!(
            matches!(allocated, Done::Ran([status::OK, ..])),
            "{allocated:?}"
        );
        let tables = charged(&p.s) - before.1;
        // The tables, the page, and the frame the pager's table grows by for
        // the capability to it.
        assert_eq!((tables, before.0 - left(&p.s)), (3, tables + 2));
        p.s.check_waits();
    });
}

/// Two `REGION_MAP`s into one domain, of neighbouring pages, both holding the
/// world shared: the domain's memory lock takes them one at a time, and the
/// tables they share are linked and charged once.
#[test]
fn loom_two_region_maps_into_one_domain() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        let dm = p.s.domain_of(p.m);
        let slot = p.s.give(dm, p.region, p.s.domain_of(p.srv), rights::ALL);
        // The pager needs a source of its own: it maps the manager's.
        let map = move |s: &Sched, who: usize, core: usize, region: u64, page: u64| {
            let map = [region, page, 0, 0, 1, abi::access::READ_ONLY, 0, 0];
            let done = syscall(s, who, core, call::REGION_MAP, map);
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        };
        let dc = p.s.domain_of(p.t);
        let charged = |s: &Sched| {
            s.inspect(dc, |m| (m.charged, m.space.table_count()))
                .unwrap()
        };
        let before = charged(&p.s);
        let other = {
            let (s, srv) = (p.s.clone(), p.srv);
            spawn_big(move || map(&s, srv, 1, slot, 1))
        };
        map(&p.s, p.m, 2, p.region, 0);
        other.join().unwrap();
        let after = charged(&p.s);
        assert_eq!(after.0 - before.0, after.1 - before.1);
        assert_eq!(after.1 - before.1, 3, "three levels, once");
        p.s.check_waits();
    });
}

/// Two threads of a client that could answer for its own pager's endpoint fault
/// at once, with a receiver waiting for each: the last of them to wait for no
/// handler must not fault with the world shared, so that the search for stuck
/// faults runs.
#[test]
fn loom_two_sibling_faults_in_a_domain_that_receives() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        let other = p.thread();
        let dm = p.s.domain_of(p.m);
        p.s.give(dm, p.endpoint, p.s.domain_of(p.t), rights::RECEIVE);
        p.wait();
        // Slot 0 of the manager is its reply object.
        let got = syscall(&p.s, p.m, 2, call::RECEIVE, receive(p.endpoint, 0, NEVER));
        assert!(matches!(got, Done::Blocked), "{got:?}");
        let faulted = {
            let (s, t) = (p.s.clone(), other);
            spawn_big(move || Paged::fault_on(&s, t, 1, 0))
        };
        Paged::fault(&p.s, p.t, 0);
        faulted.join().unwrap();
        let why = crate::metrics::RegionFallback::LastThread;
        assert_eq!(p.s.metrics().region_fallbacks(why), 1);
        assert!(p.s.alive(p.t) && p.s.alive(other), "both are answerable");
        p.s.check_waits();
    });
}

/// A region fault against its pager's manager mapping the page, both with the
/// world shared: the thread runs on, or the pager is told and its retry resumes
/// it.
#[test]
fn loom_a_region_fault_racing_the_map_of_its_page() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        p.wait();
        let faulted = {
            let (s, t) = (p.s.clone(), p.t);
            spawn_big(move || Paged::fault(&s, t, 0))
        };
        let map = [p.region, 0, 0, 0, 1, abi::access::READ_WRITE, 0, 0];
        let mapped = syscall(&p.s, p.m, 2, call::REGION_MAP, map);
        assert!(matches!(mapped, Done::Ran([status::OK, ..])), "{mapped:?}");
        faulted.join().unwrap();
        if matches!(p.s.state(p.t), State::Calling(_)) {
            let done = Paged::resume(&p.s, p.srv);
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        }
        assert!(matches!(p.s.state(p.t), State::Ready), "{:?}", p.s.state(p.t));
        p.s.check_waits();
    });
}

/// A region fault delivered with the world shared, against the pager's retry on
/// another core: the deadline is armed with the wait, so nothing of it is left
/// to end the thread's next one.
#[test]
fn loom_a_shared_delivery_racing_the_pager_retry() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(100);
        p.wait();
        let answer = {
            let (s, srv) = (p.s.clone(), p.srv);
            spawn_big(move || {
                // Until the fault is handed to it, bound to its reply object.
                while s.state(srv) != State::Ready {
                    thread::yield_now();
                }
                let done = Paged::resume(&s, srv);
                assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
            })
        };
        let held = Paged::fault_on(&p.s, p.t, 0, 1);
        answer.join().unwrap();
        let (t, epoch) = Paged::armed();
        assert_eq!(t, p.t);
        assert_eq!(p.s.state(p.t), State::Ready);
        assert!(!p.s.has_deadlines(), "no timer left on a running thread");
        p.s.check_waits();
        assert!(held || p.s.admit(p.s.id(p.t), 1).is_some());
        p.reply_is_reusable();
        Paged::fault(&p.s, p.t, 1);
        machine::advance(200);
        p.s.timeout(p.s.id(p.t), epoch);
        assert!(p.s.alive(p.t), "a stale timer");
        p.s.check_waits();
    });
}

/// A region fault, with the world shared, against the exclusive removal of its
/// region or of its pager's endpoint: the fault is delivered and then
/// cancelled, or finds nothing to deliver to. Either way the thread ends, on no
/// list, and nothing waits.
fn region_fault_against_removal(close: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let p = Paged::new(NEVER);
        p.wait();
        let faulted = {
            let (s, t) = (p.s.clone(), p.t);
            spawn_big(move || Paged::fault(&s, t, 0))
        };
        let removed = |number, slot| {
            let done = syscall(&p.s, p.m, 2, number, args([slot, 0, 0, 0]));
            assert!(matches!(done, Done::Ran([status::OK, ..])), "{done:?}");
        };
        if close {
            removed(call::REVOKE, p.endpoint);
            removed(call::DELETE, p.endpoint);
        } else {
            removed(call::DELETE, p.region);
        }
        faulted.join().unwrap();
        free_endings(&p.s, 0);
        assert!(!p.s.alive(p.t), "nobody handles its fault");
        // Delivered and cancelled, the pager's wait is over; else it goes on.
        if !close && p.s.state(p.srv) == State::Ready {
            p.reply_is_reusable();
        }
        p.s.check_waits();
    });
}

#[test]
fn loom_a_region_fault_racing_the_close_of_its_endpoint() {
    region_fault_against_removal(true);
}

#[test]
fn loom_a_region_fault_racing_the_removal_of_its_region() {
    region_fault_against_removal(false);
}

/// A region fault, with the world shared, against the end of the domain whose
/// thread waits for it. The endpoint stays, as the manager receives there too.
/// The fault was handed over, and is lost with the reply object; or it finds
/// nobody waiting, is queued, and the manager takes it.
#[test]
fn loom_a_region_fault_racing_the_end_of_its_pager() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let p = Paged::new(NEVER);
        p.wait();
        let faulted = {
            let (s, t) = (p.s.clone(), p.t);
            spawn_big(move || Paged::fault(&s, t, 0))
        };
        p.s.end(p.srv, format_args!("killed"));
        faulted.join().unwrap();
        free_endings(&p.s, 0);
        p.s.check_waits();
        // Slot 0 of the manager is its reply object.
        let got = syscall(&p.s, p.m, 2, call::RECEIVE, receive(p.endpoint, 0, NEVER));
        if p.s.alive(p.t) {
            assert!(matches!(got, Done::Ran([status::OK, ..])), "{got:?}");
        } else {
            assert!(matches!(got, Done::Blocked), "{got:?}");
        }
        p.s.check_waits();
    });
}

/// A donating call in the models (`docs/realtime.md` 9): a manager `m`, a
/// client `c` with a context, and a server `v` with one of its own, waiting or
/// not. Contexts are on core 1; the manager is on core 0.
#[derive(Clone, Copy)]
struct Donation {
    m: usize,
    c: usize,
    v: usize,
    /// In `m`'s table: the client's context.
    context: u64,
    /// A third thread with a context of its own, if asked for: else `m`.
    w: usize,
}

fn donation(server_waits: bool) -> (Arc<Sched>, Donation) {
    donation_with(server_waits, false)
}

fn donation_with(server_waits: bool, third: bool) -> (Arc<Sched>, Donation) {
    let (s, budget, _) = world();
    s.set_cores(2);
    let reply = s.create_unowned(Object::reply());
    let c = s.spawn_bare("c", &[], budget).unwrap();
    let v = s.spawn_bare("v", &[(reply, 0)], budget).unwrap();
    let w = third.then(|| {
        let reply = s.create_unowned(Object::reply());
        s.spawn_bare("w", &[(reply, 0)], budget).unwrap()
    });
    let held: Vec<_> = [Some(c), Some(v), w]
        .into_iter()
        .flatten()
        .map(|t| (s.create_unowned(Object::thread(t, s.id(t).generation)), rights::ALL))
        .collect();
    let m = s.spawn_bare("m", &held, budget).unwrap();
    let ran = |p: usize, core, number, a: [u64; WORDS]| match syscall(&s, p, core, number, a) {
        Done::Ran(result) => {
            assert_eq!(result[0], status::OK, "call {number}");
            result[1]
        }
        other => panic!("call {number} ended as {other:?}"),
    };
    let b = abi::BUDGET_SLOT as u64;
    let endpoint = ran(m, 0, call::CREATE, args([b, kind::ENDPOINT, 0, abi::endpoint::DONATING]));
    assert_eq!(s.give(s.domain_of(m), endpoint, s.domain_of(c), rights::SEND), 0);
    assert_eq!(s.give(s.domain_of(m), endpoint, s.domain_of(v), rights::RECEIVE), 1);
    let ms = 1_000_000;
    let mut context = 0;
    // The capabilities to the threads are the manager's first ones; the
    // client's context is made last.
    let third = w.is_some().then_some((2, 2, ms / 2));
    for (thread, level, q) in third.into_iter().chain([(1, 2, ms / 2), (0, 5, 2 * ms)]) {
        context = ran(m, 0, call::CREATE, args([b, kind::CONTEXT, 0, 0]));
        ran(m, 0, call::CONTEXT_SET, [context, level, 1, q, 100 * ms, 0, 0, 0]);
        ran(m, 0, call::CONTEXT_BIND, args([context, thread, 0, 0]));
    }
    RUNS.lock().unwrap().clear();
    DEADLINES.lock().unwrap().clear();
    if server_waits {
        assert_eq!(syscall(&s, v, 1, call::RECEIVE, receive(1, 0, NEVER)), Done::Blocked);
    }
    (s, Donation { m, c, v, context, w: w.unwrap_or(m) })
}

/// Everybody is on their own context, and the client was woken once, with
/// `answer`.
fn loans_are_over(s: &Sched, d: Donation, answer: u64) {
    assert_eq!(s.runs_on(d.c), d.c);
    assert_eq!(s.runs_on(d.v), d.v);
    assert_eq!(s.placement(d.v).priority, 2);
    // A client whose context changed may wait for its new numbers' first
    // period before it runs.
    s.replenish(1, 1 << 40);
    let woken = queued(d.c);
    assert_eq!(woken.len(), 1, "{woken:?}");
    assert_eq!(woken[0][0], answer);
    s.check_waits();
}

/// The call is handed over while the manager takes the client's context away.
/// Whichever comes first, the server ends on its own, and the answer arrives.
fn donating_call_against(unbind: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(move || {
        let (s, d) = donation(true);
        let caller = {
            let s = s.clone();
            spawn_big(move || syscall(&s, d.c, 1, call::CALL, message(7, NEVER)))
        };
        let changed = if unbind {
            syscall(&s, d.m, 0, call::CONTEXT_BIND, args([d.context, NONE, 0, 0]))
        } else {
            // To the other class.
            let words = [d.context, 0, 1, 2_000_000, 100_000_000, 0, 0, 0];
            syscall(&s, d.m, 0, call::CONTEXT_SET, words)
        };
        assert!(matches!(changed, Done::Ran([status::OK, ..])), "{changed:?}");
        assert_eq!(caller.join().unwrap(), Done::Blocked);
        // Nothing is left lent of what was changed.
        if s.runs_on(d.v) != d.v {
            // Lent after the change: only a context still there.
            assert!(!unbind);
        }
        let replied = syscall(&s, d.v, 1, call::REPLY, args([0, 9, NONE, 0]));
        assert!(matches!(replied, Done::Ran([status::OK, ..])), "{replied:?}");
        loans_are_over(&s, d, status::OK);
    });
}

#[test]
fn loom_a_donating_call_racing_the_unbinding_of_the_callers_context() {
    donating_call_against(true);
}

#[test]
fn loom_a_donating_call_racing_new_numbers_for_the_callers_context() {
    donating_call_against(false);
}

/// The server takes a queued call on one core while its deadline comes on
/// another: the client is told one thing once, and nothing stays lent.
#[test]
fn loom_a_loan_racing_the_callers_deadline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation(false);
        assert_eq!(syscall(&s, d.c, 1, call::CALL, message(7, 1 << 40)), Done::Blocked);
        let (_, thread, epoch, _) = DEADLINES.lock().unwrap()[0];
        assert_eq!(thread, d.c);
        let timer = {
            let s = s.clone();
            let id = s.id(d.c);
            spawn_big(move || {
                CORE.with(|core| core.set(0));
                s.timeout(id, epoch);
            })
        };
        let received = syscall(&s, d.v, 1, call::RECEIVE, receive(1, 0, NEVER));
        timer.join().unwrap();
        // Either the server has the call, or it found nothing and waits.
        assert!(matches!(received, Done::Ran(_) | Done::Blocked), "{received:?}");
        loans_are_over(&s, d, status::TIMED_OUT);
    });
}

/// The server's core charges what it ran while another takes the loan back.
#[test]
fn loom_a_charge_racing_the_withdrawal_of_a_loan() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation(true);
        assert_eq!(syscall(&s, d.c, 1, call::CALL, message(7, NEVER)), Done::Blocked);
        assert_eq!(s.runs_on(d.v), d.c);
        let core = {
            let s = s.clone();
            let id = s.id(d.v);
            spawn_big(move || {
                CORE.with(|core| core.set(1));
                s.charge(id, 2_000, 1_000);
            })
        };
        let unbound = syscall(&s, d.m, 0, call::CONTEXT_BIND, args([d.context, NONE, 0, 0]));
        assert!(matches!(unbound, Done::Ran([status::OK, ..])), "{unbound:?}");
        core.join().unwrap();
        assert_eq!(s.runs_on(d.v), d.v);
        // The home pays at most what was run, and once.
        assert!(s.account_of(d.v).totals().used <= 1_000);
        let replied = syscall(&s, d.v, 1, call::REPLY, args([0, 9, NONE, 0]));
        assert!(matches!(replied, Done::Ran([status::OK, ..])), "{replied:?}");
        loans_are_over(&s, d, status::OK);
    });
}

/// A caller with no context gives up while the core its server runs on, as
/// best effort, charges what it has run: the server goes home, and its home
/// is charged nothing of that.
#[test]
fn loom_a_charge_racing_the_deadline_that_sends_an_unhomed_server_home() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation(false);
        let unbound = syscall(&s, d.m, 0, call::CONTEXT_BIND, args([d.context, NONE, 0, 0]));
        assert!(matches!(unbound, Done::Ran([status::OK, ..])), "{unbound:?}");
        assert_eq!(syscall(&s, d.c, 1, call::CALL, message(7, 1 << 40)), Done::Blocked);
        let (_, _, epoch, _) = DEADLINES.lock().unwrap()[0];
        let received = syscall(&s, d.v, 1, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(received, Done::Ran([status::OK, ..])), "{received:?}");
        assert!(s.is_unhomed(d.v));
        let timer = {
            let s = s.clone();
            let id = s.id(d.c);
            spawn_big(move || {
                CORE.with(|core| core.set(0));
                s.timeout(id, epoch);
            })
        };
        CORE.with(|core| core.set(1));
        s.charge(s.id(d.v), machine::now(), 1_000);
        timer.join().unwrap();
        assert!(!s.is_unhomed(d.v));
        assert_eq!(s.account_of(d.v).totals().used, 0);
        s.check_waits();
    });
}

/// The server's core charges what it has run while the caller's deadline, on
/// another core, takes the loan back: once that is done, nothing more lands on
/// the caller's account. (The charge is of a time after the withdrawal, so all
/// of it is the server's own.)
#[test]
fn loom_a_late_charge_racing_the_callers_deadline_stays_off_its_account() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation(false);
        assert_eq!(syscall(&s, d.c, 1, call::CALL, message(7, 1 << 40)), Done::Blocked);
        let (_, _, epoch, _) = DEADLINES.lock().unwrap()[0];
        // The server takes it, and its core has it.
        let received = syscall(&s, d.v, 1, call::RECEIVE, receive(1, 0, NEVER));
        assert!(matches!(received, Done::Ran([status::OK, ..])), "{received:?}");
        assert_eq!(s.runs_on(d.v), d.c);
        let at_the_end = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let timer = {
            let (s, at_the_end) = (s.clone(), at_the_end.clone());
            let id = s.id(d.c);
            spawn_big(move || {
                CORE.with(|core| core.set(0));
                s.timeout(id, epoch);
                let used = s.account_of(d.c).totals().used;
                at_the_end.store(used, std::sync::atomic::Ordering::SeqCst);
            })
        };
        CORE.with(|core| core.set(1));
        s.charge(s.id(d.v), machine::now() + 1_000, 1_000);
        timer.join().unwrap();
        let used = s.account_of(d.c).totals().used;
        // Charged before the withdrawal, or not to the caller at all.
        assert_eq!(used, at_the_end.load(std::sync::atomic::Ordering::SeqCst));
        // (What is charged between the two halves of the withdrawal is
        // nobody's.)
        assert!(used + s.account_of(d.v).totals().used <= 1_000);
    });
}

/// A call is taken by a server on one core while the caller's core parks it:
/// the caller's account, which the server now runs on, is not left blocked.
#[test]
fn loom_a_loan_made_as_the_callers_core_parks_it() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation(false);
        let caller = {
            let s = s.clone();
            spawn_big(move || syscall(&s, d.c, 1, call::CALL, message(7, NEVER)))
        };
        let received = syscall(&s, d.v, 0, call::RECEIVE, receive(1, 0, NEVER));
        assert!(!matches!(received, Done::Ended), "{received:?}");
        assert_eq!(caller.join().unwrap(), Done::Blocked);
        assert_eq!(s.runs_on(d.v), d.c);
        assert!(!s.account_of(d.c).is_blocked());
    });
}

/// A loan two servers deep runs out of budget on the last one's core while the
/// middle one's own deadline comes on another: the middle one is queued once
/// at most, and at its own level.
#[test]
fn loom_a_budget_running_out_racing_a_middle_callers_deadline() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, d) = donation_with(true, true);
        let w = d.w;
        let b = abi::BUDGET_SLOT as u64;
        let made = syscall(&s, d.m, 0, call::CREATE, args([b, kind::ENDPOINT, 0, abi::endpoint::DONATING]));
        let Done::Ran([status::OK, endpoint, ..]) = made else {
            panic!("{made:?}");
        };
        let send = s.give(s.domain_of(d.m), endpoint, s.domain_of(d.v), rights::SEND);
        let take = s.give(s.domain_of(d.m), endpoint, s.domain_of(w), rights::RECEIVE);
        assert_eq!(syscall(&s, w, 1, call::RECEIVE, receive(take, 0, NEVER)), Done::Blocked);
        assert_eq!(syscall(&s, d.c, 1, call::CALL, message(7, NEVER)), Done::Blocked);
        let mut onward = message(7, 1 << 40);
        onward[0] = send;
        assert_eq!(syscall(&s, d.v, 1, call::CALL, onward), Done::Blocked);
        assert_eq!((s.runs_on(d.v), s.runs_on(w)), (d.c, d.c));
        let (_, thread, epoch, _) = *DEADLINES.lock().unwrap().last().unwrap();
        assert_eq!(thread, d.v);
        RUNS.lock().unwrap().clear();
        machine::RANKS.lock().unwrap().clear();
        let timer = {
            let s = s.clone();
            let id = s.id(d.v);
            spawn_big(move || {
                CORE.with(|core| core.set(0));
                s.timeout(id, epoch);
            })
        };
        CORE.with(|core| core.set(1));
        s.charge(s.id(w), machine::now() + 3_000_000, 3_000_000);
        give_up(&s, w);
        timer.join().unwrap();
        assert_eq!(s.runs_on(w), w);
        // Its deadline first: the last server goes home and it keeps the loan,
        // at the level lent. The budget first: both are home.
        let level = if s.runs_on(d.v) == d.v { 2 } else { 5 };
        let ranks: Vec<_> = machine::RANKS.lock().unwrap().iter().filter(|r| r.0 == d.v).map(|r| r.1).collect();
        assert_eq!(ranks, [crate::queue::Rank::band(level)]);
        assert_eq!(queued(d.v)[0][0], status::TIMED_OUT);
        s.check_waits();
    });
}

/// What the core of a thread does when an interrupt takes it from its program
/// (`kernel/src/process.rs`, `run` and `interrupted`): charges it, and once
/// more if it was moved meanwhile. Answers what the timer is then set for.
fn interrupt_of(s: &Sched, id: crate::scheduler::ThreadId, since: &mut u64) -> u64 {
    CORE.with(|c| c.set(0));
    let now = machine::now();
    let mut budget = s.charge(id, now, now - *since);
    *since = now;
    if s.retimed(id.slot) {
        budget = s.charge(id, machine::now(), 0);
    }
    assert!(s.interrupted(id));
    budget
}

/// A loan is taken back on core 1 while the server runs on it on core 0, with
/// an interrupt of core 0's own at the same time. When core 0 has taken every
/// kick sent to it, its timer is set no later than the end of what the server
/// may still use.
#[test]
fn loom_a_loan_taken_back_reaches_the_servers_timer() {
    const MS: u64 = 1_000_000;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, _) = world();
        s.set_cores(2);
        let m = s.spawn_bare("m", &[], budget).unwrap();
        let b = BUDGET_SLOT as u64;
        let made = |number: u64, args4: [u64; 4]| match syscall(&s, m, 1, number, args(args4)) {
            Done::Ran([status::OK, value, ..]) => value,
            other => panic!("call {number}: {other:?}"),
        };
        let reply = made(call::CREATE, [b, kind::REPLY, 0, 0]);
        let endpoint = made(call::CREATE, [b, kind::ENDPOINT, 0, abi::endpoint::DONATING]);
        let worker = |ns: u64| {
            let context = made(call::CREATE, [b, kind::CONTEXT, 0, 0]);
            let set = syscall(&s, m, 1, call::CONTEXT_SET, [context, 0, 0, ns, 400 * MS, 0, 0, 0]);
            assert!(matches!(set, Done::Ran([status::OK, ..])), "{set:?}");
            RUNS.lock().unwrap().clear();
            let thread = made(call::THREAD_CREATE, [b, NO_SLOT, 0, 0]);
            let started = syscall(&s, m, 1, call::THREAD_START, [thread, USER_BASE as u64, USER_BASE as u64 + 0x1000, 0, 0, 0, 0, 0]);
            assert!(matches!(started, Done::Ran([status::OK, ..])), "{started:?}");
            let t = RUNS.lock().unwrap().last().expect("queued").1;
            let bound = syscall(&s, m, 1, call::CONTEXT_BIND, args([context, thread, 0, 0]));
            assert!(matches!(bound, Done::Ran([status::OK, ..])), "{bound:?}");
            t
        };
        let server = worker(5 * MS);
        let client = worker(40 * MS);
        s.admit(s.id(server), 0).expect("the server");
        assert_eq!(syscall(&s, server, 0, call::RECEIVE, receive(endpoint, reply, NEVER)), Done::Blocked);
        s.admit(s.id(client), 0).expect("the client");
        let called = [endpoint, 7, NONE, NEVER, 1, 0, 0, 0];
        assert_eq!(syscall(&s, client, 0, call::CALL, called), Done::Blocked);
        let id = s.id(server);
        CORE.with(|c| c.set(0));
        s.admit(id, 0).expect("woken by the call");
        let mut since = machine::now();
        s.retimed(id.slot);
        let armed = s.charge(id, since, 0);
        assert_eq!(armed, since + 40 * MS, "on the client's budget");
        machine::advance(10 * MS);
        machine::KICKS.store(0, std::sync::atomic::Ordering::SeqCst);

        let core = {
            let s = s.clone();
            spawn_big(move || {
                let armed = interrupt_of(&s, id, &mut since);
                (armed, since)
            })
        };
        let deleted = syscall(&s, m, 1, call::DELETE, args([reply, 0, 0, 0]));
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        let (mut armed, mut since) = core.join().unwrap();
        if machine::KICKS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            armed = interrupt_of(&s, id, &mut since);
        }
        let now = machine::now();
        assert!(armed <= now + 5 * MS, "the timer is set {} us ahead", (armed.wrapping_sub(now)) / 1000);
    });
}

/// The counts of the fixed tables that `budget` has left, as `slots::pack` words.
fn slots_left(s: &Sched, budget: ObjectId) -> u32 {
    s.global().objects.get(budget).and_then(Object::account).expect("a budget").slots_left & crate::object::slots::MASK
}

/// Two cores make a thread each, paid by a budget that has one thread left:
/// one is made and the other is refused with `NO_MEMORY`, in every order,
/// and the count is taken once. Both cores ask with the capability to the same budget.
#[test]
fn loom_two_cores_take_the_last_thread_of_a_share() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        s.set_default_share(Some(crate::object::slots::pack(2, 1, 0)));
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let sub_id = s.capability_of(s.domain_of(m), sub).expect("the budget").object;
        assert_eq!(slots_left(&s, sub_id), crate::object::slots::pack(2, 1, 0));
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::THREAD_CREATE, args([sub, crate::scheduler::NO_SLOT, 0, 0])))
        };
        let mine = syscall(&s, m, 0, call::THREAD_CREATE, args([sub, crate::scheduler::NO_SLOT, 0, 0]));
        let theirs = other.join().unwrap();
        let ok = |done: &Done| matches!(done, Done::Ran([status::OK, ..]));
        let refused = |done: &Done| matches!(done, Done::Ran([status::NO_MEMORY, ..]));
        assert!(ok(&mine) && refused(&theirs) || refused(&mine) && ok(&theirs), "{mine:?} {theirs:?}");
        assert_eq!(slots_left(&s, sub_id), crate::object::slots::pack(2, 0, 0));
        s.check_waits();
    });
}

/// A `SPLIT` of a budget on one core races the `DESTROY` of that budget on
/// another: the split is made and goes with the destroy, or is refused, and
/// either way the counts that were cut are all back in the budget they came
/// from, once.
#[test]
fn loom_a_split_of_a_budget_racing_its_destroy_loses_no_count() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        s.set_default_share(Some(crate::object::slots::pack(2, 3, 0)));
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let before = slots_left(&s, budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::SPLIT, args([sub, 10, 0, 0])))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        other.join().unwrap();
        free_endings(&s, 0);
        s.check_waits();
        assert_eq!(slots_left(&s, budget), before, "every count is back, once");
    });
}

/// `LIMITS` sets a budget's share on one core while another core splits it or
/// destroys it: the set is made, or finds the budget gone, and either way every
/// count is back in the budget the share was cut from, once.
fn limits_against(destroy: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(move || {
        let (s, budget, _) = world();
        s.set_default_share(Some(crate::object::slots::pack(2, 3, 0)));
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let before = slots_left(&s, budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let other = {
            let s = s.clone();
            spawn_big(move || {
                if destroy {
                    syscall(&s, t, 1, call::DESTROY, args([sub, 0, 0, 0]))
                } else {
                    syscall(&s, t, 1, call::SPLIT, args([sub, 10, 0, 0]))
                }
            })
        };
        let set = syscall(&s, m, 0, call::LIMITS, [sub, 1, 1, 2, 0, 0, 0, 0]);
        assert!(
            matches!(set, Done::Ran([status::OK | status::GONE | status::NO_CAPABILITY | status::NO_MEMORY, ..])),
            "{set:?}"
        );
        other.join().unwrap();
        if !destroy {
            let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
            assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        }
        free_endings(&s, 0);
        s.check_waits();
        assert_eq!(slots_left(&s, budget), before, "every count is back, once");
    });
}

#[test]
fn loom_a_limits_set_racing_a_split_of_the_budget() {
    limits_against(false);
}

#[test]
fn loom_a_limits_set_racing_the_destroy_of_the_budget() {
    limits_against(true);
}

/// `LIMITS` on a budget on one core while another core splits its parent (and
/// gives the new budget back): `set_slots` writes the parent's counts with no
/// budget lock, and the split cuts from them under one. The world lock keeps
/// them apart: every count is back in the parent at the end.
#[test]
fn loom_a_limits_set_racing_a_split_of_the_parent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        s.set_default_share(Some(crate::object::slots::pack(2, 3, 0)));
        let notification = s.create_unowned(Object::notification());
        let (m, t, _) = two_threads(&s, budget, notification);
        let b = crate::scheduler::BUDGET_SLOT as u64;
        let before = slots_left(&s, budget);
        let sub = made(&s, m, call::SPLIT, [b, 40, 0, 0]);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::SPLIT, args([b, 40, 0, 0])))
        };
        let set = syscall(&s, m, 0, call::LIMITS, [sub, 1, 1, 2, 0, 0, 0, 0]);
        assert!(matches!(set, Done::Ran([status::OK, ..])), "{set:?}");
        let Done::Ran([status::OK, second, ..]) = other.join().unwrap() else {
            panic!("the second split");
        };
        for budget_slot in [sub, second] {
            let destroyed = syscall(&s, m, 0, call::DESTROY, args([budget_slot, 0, 0, 0]));
            assert_eq!(destroyed, Done::Ran([status::OK, 0, 0, 0, 0, 0, 0, 0]));
        }
        free_endings(&s, 0);
        s.check_waits();
        assert_eq!(slots_left(&s, budget), before, "every count is back, once");
    });
}

/// A holder copies its capability to an object on one core while the budget
/// that paid for the object is destroyed on another, a capability a hold: the
/// copy is made before, between two holds, or not at all. Whichever, when the
/// `DESTROY` has returned no capability names the object, and its list of
/// holders and the tables agreed after every hold (`make_dead`).
#[test]
fn loom_a_copy_racing_the_destroy_of_what_it_copies() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big_shallow(|| {
        let (s, budget, _) = world();
        let (m, x, sub, _, object) = lent_budget(&s, budget);
        let made = made(&s, m, call::CREATE, [sub, kind::NOTIFICATION, 0, 0]);
        let notification = s.capability_of(s.domain_of(m), made).unwrap().object;
        let held = s.give(s.domain_of(m), made, s.domain_of(x), rights::ALL);
        let other = {
            let s = s.clone();
            spawn_big(move || syscall(&s, x, 1, call::DERIVE, args([held, rights::ALL, 0, 0])))
        };
        let destroyed = syscall(&s, m, 0, call::DESTROY, args([sub, 0, 0, 0]));
        assert!(matches!(destroyed, Done::Ran([status::OK, ..])), "{destroyed:?}");
        let copied = other.join().unwrap();
        assert!(matches!(copied, Done::Ran([status::OK | status::GONE, ..])), "{copied:?}");
        assert!(s.global().objects.get(notification).is_none());
        assert!(s.global().objects.get(object).is_none());
        for slot in 0..crate::cap::SLOTS as u64 {
            let named = s.capability_of(s.domain_of(x), slot);
            assert!(named.is_none_or(|c| c.object != notification), "slot {slot}");
        }
        s.check_waits();
    });
}

/// A thread begins to wait on a notification on one core while another thread
/// of its domain moves the domain's only capability to it away on another, and
/// the new holder deletes it. Either the wait comes first and is ended with
/// `GONE`, or the move does and the call finds no capability. Nobody waits on
/// what is gone.
#[test]
fn loom_a_move_racing_a_wait_on_what_is_moved() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    check_big(|| {
        let (s, budget, endpoint) = world();
        let notification = s.create_unowned(Object::notification());
        let reply = s.create_unowned(Object::reply());
        let (m, t, _) = two_threads(&s, budget, notification);
        let r = s.spawn_bare("r", &[(endpoint, rights::ALL), (reply, 0)], budget).unwrap();
        let way = s.give(s.domain_of(r), 0, s.domain_of(m), rights::SEND | rights::GRANT);
        assert_eq!(
            syscall(&s, r, 0, call::RECEIVE, args([1 << 16 | 1 << 32, 0, NONE, NEVER])),
            Done::Blocked
        );
        RUNS.lock().unwrap().clear();
        let waiter = {
            let s = s.clone();
            spawn_big(move || syscall(&s, t, 1, call::WAIT, args([0, 0, 0, NEVER])))
        };
        // The notification is in slot 0.
        let message = [way, abi::info::MOVE, !0xffff, NEVER, 0, 0, 0, 0];
        let sent = syscall(&s, m, 0, call::SEND, message);
        assert!(matches!(sent, Done::Ran([status::OK, ..])), "{sent:?}");
        let waited = waiter.join().unwrap();
        let gone = [status::GONE, 0, 0, 0, 0, 0, 0, 0];
        match waited {
            Done::Ran(results) => assert_eq!(results[0], status::NO_CAPABILITY),
            Done::Blocked => assert_eq!(queued(t), [gone]),
            Done::WokenFirst(results) => assert_eq!(results, gone),
            Done::Ended => panic!("ended"),
        }
        assert_eq!(s.state(t), State::Ready);
        s.check_waits();
        let landed = queued(r)[0][2] & 0xffff;
        let deleted = syscall(&s, r, 0, call::DELETE, args([landed, 0, 0, 0]));
        assert!(matches!(deleted, Done::Ran([status::OK, ..])), "{deleted:?}");
        assert!(s.global().objects.get(notification).is_none());
        s.check_waits();
    });
}
