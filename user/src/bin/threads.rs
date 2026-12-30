//! Several threads of one program. Four threads each call the echo server and
//! add to one shared counter with atomic increments; the main thread waits for
//! them, and checks every answer and the sum. Then it starts a thread that
//! spins, stops it with `THREAD_STOP` (which, with several cores, is
//! usually running on another core), and checks that it stayed stopped and
//! that its capability now reads as gone. Last, it starts another spinner and
//! exits with it still running: the program, and with it that thread, must be
//! ended, and its memory freed only once the thread has stopped.
//!
//! In between it runs the tests of priorities (`user::priority`), of CPU
//! budgets (`user::reserve`) and of unmap notices and recoverable faults
//! (`user::recover`).
//!
//! It does not use the heap, whose lock a thread preempted inside would keep
//! the others waiting for.
#![no_std]
#![no_main]

use user::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::{Relaxed, SeqCst};

use user::link::echo::{DONE, DONE_REPLY, ECHO, ECHO_REPLY, MAGIC};
use user::rights::SIGNAL;
use user::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, create_notification, derive, map,
    println, signal, syscall, thread_exit, thread_start, thread_stop, wait, wait_until,
};

/// The capability slot the root task fills in; it must match `root.rs`.
const SERVICE: u64 = 0;
/// What the server must see: the root task's badge for this program.
const BADGE: u64 = 0xc11e_0004;
/// Threads that call the server.
const THREADS: usize = 4;
const CALLS: u64 = 250;
/// Increments each thread adds to the shared counter, for each call.
const PER_CALL: u64 = 4;
/// Where the threads' stacks go: one region each, with room between.
const STACKS: Spot = user::spot!(0x8000_0000, 16 << 20);
const STACK_SPACING: usize = 0x10_0000;
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// The sum all threads add to.
static COUNTER: AtomicU64 = AtomicU64::new(0);
/// Answers that were not what the server must give.
static WRONG: AtomicU64 = AtomicU64::new(0);
/// The slot of each worker's capability to signal the main thread.
static SIGNALS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// Counts of the two spinners; nonzero once started.
static SPIN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Times `TPIDR_EL0` held what it must not (`user::userreg`).
#[cfg(target_arch = "aarch64")]
static REGISTER: AtomicU64 = AtomicU64::new(0);

user::program!(main);

/// A stack of `STACK_PAGES` pages for thread `n`: returns its top.
fn stack(n: usize) -> Result<usize, Error> {
    let memory = allocate(STACK_PAGES)?;
    let base = STACKS.part(n * STACK_SPACING, STACK_PAGES * PAGE);
    map(memory, base)?;
    Ok(base.get() + STACK_PAGES * PAGE)
}

/// A worker: calls the server and adds to the counter, then tells the main
/// thread and ends.
extern "C" fn worker(n: usize) -> ! {
    // Before anything that enters the kernel: a new thread starts with zero.
    #[cfg(target_arch = "aarch64")]
    if !user::userreg::fresh() {
        REGISTER.fetch_add(1, Relaxed);
    }
    for k in 0..CALLS {
        for _ in 0..PER_CALL {
            COUNTER.fetch_add(1, Relaxed);
        }
        let (a, b, c, d) = (k, !k, k * 3, k ^ n as u64);
        #[cfg(target_arch = "aarch64")]
        user::userreg::write(user::userreg::THREADS);
        let answered = call(SERVICE, &Message::new(ECHO, [a, b, c, d]), 0, NEVER);
        #[cfg(target_arch = "aarch64")]
        if !user::userreg::clean(user::userreg::THREADS) {
            REGISTER.fetch_add(1, Relaxed);
        }
        let expected = [a, BADGE, b ^ MAGIC, c.wrapping_add(d)];
        match answered {
            Ok(m) if m.label == ECHO_REPLY && m.words == expected => {}
            _ => {
                WRONG.fetch_add(1, Relaxed);
            }
        }
    }
    let _ = signal(SIGNALS[n].load(Relaxed));
    thread_exit()
}

/// Counts for ever, in `SPIN[n - THREADS]`, which says it has started.
extern "C" fn spinner(n: usize) -> ! {
    let count = &SPIN[n - THREADS];
    loop {
        count.fetch_add(1, Relaxed);
    }
}

/// Waits `nanoseconds` on a notification nobody signals.
fn pause(never: u64, nanoseconds: u64) {
    let _ = wait_until(never, 0, clock() + nanoseconds);
}

/// A new, stopped thread of this program's own domain: `THREAD_CREATE` with
/// `NO_SLOT` as its domain.
fn thread_create(budget: u64) -> Result<u64, Error> {
    user::thread_create(budget)
}

/// Starts a thread at `entry` with stack number `n` and argument `n`.
fn start(n: usize, entry: extern "C" fn(usize) -> !) -> Result<u64, Error> {
    let thread = thread_create(BUDGET)?;
    thread_start(thread, entry, stack(n)?, n)?;
    Ok(thread)
}

fn main(_: usize) {
    // The first thread of the domain, before its first system call.
    #[cfg(target_arch = "aarch64")]
    if !user::userreg::fresh() {
        REGISTER.fetch_add(1, Relaxed);
    }
    let Ok(done) = create_notification(BUDGET) else {
        println!("threads: WRONG, could not make a notification");
        return;
    };
    let mut workers = [0u64; THREADS];
    for n in 0..THREADS {
        // One bit each, so that signals from several threads do not merge.
        let Ok(slot) = derive(done, SIGNAL, 1 << n) else {
            println!("threads: WRONG, could not derive a signal");
            return;
        };
        SIGNALS[n].store(slot, Relaxed);
        match start(n, worker) {
            Ok(thread) => workers[n] = thread,
            Err(error) => {
                println!("threads: WRONG, could not start thread {n}: {error:?}");
                return;
            }
        }
    }
    let mut seen = 0;
    while seen != (1 << THREADS) - 1 {
        match wait(done) {
            Ok(bits) => seen |= bits,
            Err(error) => {
                println!("threads: WRONG, waiting for the threads gave {error:?}");
                return;
            }
        }
    }
    let counter = COUNTER.load(SeqCst);
    let wrong = WRONG.load(Relaxed);
    // A worker signals just before it exits, so it may be stopped here while
    // it ends itself: either way it has ended once `thread_stop` returns, and
    // its capability is gone, not a new thread's.
    let gone = workers.iter().all(|&w| {
        let _ = thread_stop(w);
        thread_stop(w) == Err(Error::Gone)
    });
    let unstartable = workers.iter().all(|&w| thread_start(w, spinner, 0, 0) == Err(Error::Gone));
    // The workers are done: their thread capabilities (dead, but still in
    // their slots), their signalling capabilities and the notification go
    // back, for the table has few slots.
    for &worker in &workers {
        let _ = user::delete(worker);
    }
    for signal in &SIGNALS {
        let _ = user::delete(signal.load(Relaxed));
    }
    let _ = user::delete(done);
    #[cfg(target_arch = "aarch64")]
    user::userreg::report("threads", REGISTER.load(SeqCst) == 0);
    let expected = THREADS as u64 * CALLS * PER_CALL;
    if counter == expected && wrong == 0 && gone && unstartable {
        println!("threads: {THREADS} threads, counter {counter}, all answered");
    } else {
        println!(
            "threads: WRONG, counter {counter} of {expected}, {wrong} wrong answers, \
             capabilities gone: {gone} {unstartable}"
        );
    }
    // The server is told this client has finished.
    let finished = call(SERVICE, &Message::new(DONE, [0; 4]), 0, NEVER);
    if finished.map(|m| m.label) != Ok(DONE_REPLY) {
        println!("threads: WRONG, the server did not answer the end");
    }

    user::priority::run();
    user::reserve::run();
    user::latency::run();
    user::deadline::run();
    user::recover::run();

    let Ok(never) = create_notification(BUDGET) else {
        println!("threads: WRONG, could not make a notification");
        return;
    };
    // A thread that never stops by itself.
    let spinning = match start(THREADS, spinner) {
        Ok(thread) => thread,
        Err(error) => {
            println!("threads: WRONG, could not start a spinner: {error:?}");
            return;
        }
    };
    while SPIN[0].load(Relaxed) == 0 {
        core::hint::spin_loop();
    }
    pause(never, 2_000_000);
    let stopped = thread_stop(spinning);
    let before = SPIN[0].load(Relaxed);
    pause(never, 2_000_000);
    let after = SPIN[0].load(Relaxed);
    let again = thread_stop(spinning);
    let _ = user::delete(spinning);
    if stopped == Ok(()) && before == after && again == Err(Error::Gone) {
        println!("threads: stopped a spinning thread; it stayed stopped, and its capability is gone");
    } else {
        println!("threads: WRONG, stop gave {stopped:?}, count {before} then {after}, again {again:?}");
    }

    // Leave one running: the program ends with it still on some core.
    if start(THREADS + 1, spinner).is_err() {
        println!("threads: WRONG, could not start the second spinner");
        return;
    }
    while SPIN[1].load(Relaxed) == 0 {
        core::hint::spin_loop();
    }
    println!("threads: exiting with a thread still running");
}

const _: () = assert!(user::mapping::apart(&[
    &[STACKS],
    user::latency::SPOTS,
    user::deadline::SPOTS,
    user::priority::SPOTS,
    user::recover::SPOTS,
    user::reserve::SPOTS,
]));
