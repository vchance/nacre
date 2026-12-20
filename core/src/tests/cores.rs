//! Many cores: core sets of several words, and the run queues, shootdown and
//! counters sized for them.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use crate::cores::{BootCell, CoreSet, leaked, words};
use crate::metrics::{CoreCounters, LOCK_OTHER, LockTotals, Metrics, time_bucket};
use crate::queue::{Both, RunQueues};
use crate::shootdown::Shootdown;

#[test]
fn a_set_spans_as_many_words_as_there_are_cores() {
    assert_eq!([1, 64, 65, 128, 129, 1024].map(words), [1, 1, 2, 2, 3, 16]);
    let storage = leaked(words(200), |_| AtomicU64::new(0));
    let set = CoreSet(storage);
    assert!(set.is_empty());
    for core in [0, 63, 64, 130, 199] {
        set.insert(core);
    }
    assert_eq!(set.iter().collect::<Vec<_>>(), [0, 63, 64, 130, 199]);
    assert!(set.contains(64) && !set.contains(65));
    assert_eq!(set.first_from(130), Some(130));
    // None in the rest of this word: the next word with any.
    assert_eq!(set.first_from(100), Some(64));
    assert!(set.remove(64) && !set.remove(64));
    assert_eq!(set.drain().collect::<Vec<_>>(), [0, 63, 130, 199]);
    assert!(set.is_empty() && set.first_from(3).is_none());
}

#[test]
fn a_boot_cell_is_set_once() {
    let cell = BootCell::new();
    assert_eq!(cell.get(), None);
    cell.set(3);
    assert_eq!(cell.get(), Some(&3));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cell.set(4))).is_err());
}

#[test]
fn work_wakes_its_own_core_and_sleepers_are_woken_across_words() {
    static KICKED: AtomicUsize = AtomicUsize::new(0);
    fn kick(core: usize) {
        KICKED.store(core + 1, SeqCst);
    }
    let queues = RunQueues::<u32, 4>::leaked(200, kick);
    assert!(queues.quiescent());
    queues.idle_enter(150);
    queues.idle_enter(3);
    queues.push(150, 7);
    assert_eq!(KICKED.load(SeqCst), 151);
    assert!(!queues.is_idle(150) && queues.is_idle(3));
    assert!(!queues.quiescent());
    // No other core finds it: nothing is stolen.
    assert_eq!(queues.next(4), None);
    assert_eq!(queues.next(150), Some(7));
    assert!(!queues.quiescent(), "held");
    queues.done();
    assert!(queues.quiescent());
    queues.idle_enter(65);
    queues.idle_enter(199);
    queues.wake_all();
    assert!(!queues.is_idle(65) && !queues.is_idle(199));
}

#[test]
fn a_queue_holds_one_entry_a_thing() {
    // (thing, generation), of one thing the newest stays.
    fn same(queued: &(u8, u8), pushed: &(u8, u8)) -> Both<()> {
        match () {
            _ if queued.0 != pushed.0 => Both::Stay,
            _ if queued.1 <= pushed.1 => Both::Drop(()),
            _ => Both::Refuse,
        }
    }
    let queues = RunQueues::<(u8, u8), 2>::leaked(1, |_| {}).replacing(same);
    // Far more pushes than the queue has room for.
    for generation in 0..10 {
        queues.push(0, (1, generation));
        queues.push(0, (2, generation));
    }
    queues.push(0, (1, 3));
    assert_eq!(queues.queued(0), 2);
    assert_eq!(queues.next(0), Some((1, 9)));
    assert_eq!(queues.next(0), Some((2, 9)));
}

#[test]
fn a_gathered_shootdown_names_every_target_before_it_sends_and_waits() {
    use std::cell::RefCell;
    let state = Shootdown::leaked(200, 2);
    for core in [0, 3, 70, 199] {
        state.enter(core, 1);
    }
    let named = RefCell::new(Vec::new());
    let sends = RefCell::new(0);
    // The targets leave only when `sent` runs: were the wait first, it would
    // never end.
    let interrupted = state.shootdown_gathered(
        1,
        0,
        |core| {
            assert_eq!(*sends.borrow(), 0, "a target named after the send");
            named.borrow_mut().push(core);
        },
        || {
            *sends.borrow_mut() += 1;
            for &core in named.borrow().iter() {
                state.leave(core);
            }
        },
    );
    assert_eq!(interrupted, 3);
    assert_eq!(*named.borrow(), [3, 70, 199]);
    assert_eq!(*sends.borrow(), 1);
}

/// What `Gather` writes for `targets`, (group, bits) each.
fn gathered(targets: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut writes = Vec::new();
    let mut gather = crate::shootdown::Gather::new(|group, bits| writes.push((group, bits)));
    for &(group, bits) in targets {
        gather.add(group, bits);
    }
    gather.finish();
    gather.finish();
    drop(gather);
    writes
}

#[test]
fn gathering_puts_each_target_in_exactly_one_write() {
    assert_eq!(gathered(&[]), []);
    // x2APIC: clusters 0 and 1, then 0 again (not consecutive: its own write).
    let x2 = |id: u64| (id >> 4, 1 << (id & 15));
    let ids = [0, 2, 4, 14, 16, 18, 6];
    assert_eq!(
        gathered(&ids.map(x2)),
        [(0, 1 | 4 | 16 | 1 << 14), (1, 1 | 4), (0, 1 << 6)]
    );
    // Flat xAPIC for cores below 8, a physical send each for the rest.
    let flat = |core: u64| if core < 8 { (0, 1 << core) } else { (1 << 63 | core, 0) };
    assert_eq!(
        gathered(&[1, 2, 7, 8, 9].map(flat)),
        [(0, 0b1000_0110), (1 << 63 | 8, 0), (1 << 63 | 9, 0)]
    );
    // Every target's bit is in exactly one write of its group.
    for writes in [gathered(&ids.map(x2)), gathered(&[1, 2, 7].map(flat))] {
        let total: u32 = writes.iter().map(|w| w.1.count_ones()).sum();
        assert!(total == 7 || total == 3);
    }
}

#[test]
fn a_shootdown_reaches_the_cores_of_every_word() {
    let state = Shootdown::leaked(200, 2);
    for core in [0, 70, 199] {
        assert!(!state.enter(core, 1));
    }
    state.enter(5, 0);
    let mut kicked = Vec::new();
    // Each leaves when interrupted, as the real one does before the wait.
    state.shootdown(1, 0, |core| {
        kicked.push(core);
        state.leave(core);
    });
    assert_eq!(kicked, [70, 199]);
    assert!(state.is_running(5, 0));
    // Every core of the domain flushes before it runs it again.
    for core in [0, 1, 64, 199] {
        assert!(state.enter(core, 1), "core {core}");
        assert!(!state.enter(core, 1));
    }
    state.stopped(199, 1);
    assert!(!state.is_running(199, 1));
}

/// Threads standing in for cores: a shootdown returns only once no core is in
/// a program it entered before the flush was asked for.
#[test]
fn a_shootdown_waits_for_every_running_core() {
    const CORES: usize = 70;
    let state = Shootdown::leaked(CORES, 1);
    let version = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let rounds = if cfg!(miri) { 2 } else { 50 };
    std::thread::scope(|scope| {
        for core in [1, 33, 64, 69] {
            let (state, version, stop) = (&state, &version, &stop);
            scope.spawn(move || {
                let mut seen = 0;
                while !stop.load(SeqCst) {
                    let flushed = state.enter(core, 0);
                    let now = version.load(SeqCst);
                    if flushed {
                        seen = now;
                    }
                    assert!(now >= seen);
                    std::thread::yield_now();
                    state.leave(core);
                }
            });
        }
        for _ in 0..rounds {
            version.fetch_add(1, SeqCst);
            state.shootdown(0, 0, |_| {});
        }
        stop.store(true, SeqCst);
    });
}

#[test]
fn counters_are_for_as_many_cores_as_installed() {
    let metrics = Box::leak(Box::new(Metrics::new()));
    let storage: &'static [CoreCounters] = Box::leak(
        (0..100)
            .map(|_| CoreCounters::default())
            .collect::<Box<[_]>>(),
    );
    metrics.install(storage);
    metrics.global_lock(0, LOCK_OTHER, None, 100);
    metrics.global_lock(99, LOCK_OTHER, Some(5_000), 3_000);
    // A core there are no counters for is not counted.
    metrics.global_lock(100, LOCK_OTHER, None, 1);
    let totals = metrics.global_lock_totals(LOCK_OTHER);
    assert_eq!(
        (totals.acquisitions, totals.contended, totals.wait_ns, totals.hold_ns),
        (2, 1, 5_000, 3_100)
    );
    assert_eq!(totals.wait[0], 1);
    assert_eq!(totals.wait[time_bucket(5_000)], 1);
    assert_eq!(LockTotals::percentile(&totals.hold, 50), 127);
    assert_eq!(LockTotals::percentile(&totals.hold, 99), 4095);
    assert_eq!(time_bucket(0), 0);
    assert_eq!(time_bucket(u64::MAX), crate::metrics::BUCKETS - 1);
}

/// A core catches up with the frames unmapped from the kernel's half once
/// for each change of the count, and not when there is none.
#[test]
fn a_core_catches_up_with_kernel_unmaps_once() {
    use crate::shootdown::KernelUnmaps;
    let unmaps = KernelUnmaps::new();
    let (mut seen, mut flushes) = (0, 0);
    assert!(!unmaps.catch_up(&mut seen, || flushes += 1), "nothing was unmapped");
    unmaps.unmapped();
    unmaps.unmapped();
    assert!(unmaps.catch_up(&mut seen, || flushes += 1));
    assert_eq!((seen, flushes), (2, 1), "one flush covers every unmap before it");
    assert!(!unmaps.catch_up(&mut seen, || flushes += 1));
    unmaps.unmapped();
    assert!(unmaps.catch_up(&mut seen, || flushes += 1));
    assert_eq!((seen, unmaps.count(), flushes), (3, 3, 2));
}
