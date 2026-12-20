//! The test of fixed priorities (`docs/realtime.md`), which the `threads`
//! program runs (the root task has no capability slot for another image). The
//! root task gives that program a priority ceiling; threads are bound to
//! scheduling contexts, while others, with none, spin in the best-effort band.
//!
//! On one core, a higher thread waits for signals that a lower one sends: each
//! must have been handled by the time `signal` returns to the lower one. Then,
//! if there is a second core, a thread there waits, a lower one spins beside
//! it, and the signals come from the first core: the higher thread must run at
//! once, not when the spinner's slice ends. The best-effort spinners of the
//! first test have ended by then: the second measures the wake-up across
//! cores, and spinners on cores it does not use, each a core of its own on a
//! large machine, only load an emulator with what the test does not mean.
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::rights::SIGNAL;
use crate::{
    BUDGET, Error, allocate, clock, context_bind, context_set, create_context,
    create_notification, delete, derive_at, map, println, signal, thread_create, thread_exit, thread_start,
    wait,
};

const SIGNALS: u64 = 50;
const CROSS: u64 = 20;
/// A wake-up that takes longer than this waited for more than the interrupt.
const PROMPT_NS: u64 = 2_000_000;
/// No thread spins longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 2_000_000_000;
const SPINNERS: usize = 4;
/// One region holds every stack, mapped once: a domain has few mappings.
const STACKS: usize = 0x4000_9000_0000;
const THREADS: usize = SPINNERS + 5;
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// How many signals each higher thread has handled.
static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The notification each higher thread waits on.
static GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Tells the spinners to end: the best-effort ones, and the one beside the
/// higher thread of the second test.
static STOP: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Turns of the spinners of each kind, so that one is known to run.
static TURNS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// How many best-effort spinners have ended.
static ENDED: AtomicU64 = AtomicU64::new(0);
/// The notification the main thread waits on.
static DONE: AtomicU64 = AtomicU64::new(0);
/// The thread the signaller of the second test starts, and its stack.
static LATER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The capability slots to give back when done, a bit each.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Notes `slot` to be deleted at the end: the table has few, and the rest of
/// the program needs them.
fn held(slot: u64) -> u64 {
    HELD.fetch_or(1 << slot, SeqCst);
    slot
}

fn finish(bit: usize) -> ! {
    let _ = signal(DONE.load(SeqCst) + bit as u64);
    thread_exit()
}

extern "C" fn waiter(n: usize) -> ! {
    loop {
        if wait(GO[n].load(SeqCst)).is_err() {
            thread_exit();
        }
        SEEN[n].fetch_add(1, SeqCst);
    }
}

/// Spins until told to stop, or for too long: a best-effort spinner (0) or
/// the one beside the higher thread of the second test (1).
extern "C" fn spinner(kind: usize) -> ! {
    let give_up = clock() + PATIENCE_NS;
    while STOP[kind].load(SeqCst) == 0 && clock() < give_up {
        TURNS[kind].fetch_add(1, SeqCst);
    }
    if kind == 0 {
        ENDED.fetch_add(1, SeqCst);
    }
    thread_exit()
}

/// The lower thread of the first test.
extern "C" fn lower(_: usize) -> ! {
    let mut ran = 0;
    for k in 0..SIGNALS {
        let _ = signal(GO[0].load(SeqCst));
        // No system call and no wait between: the higher thread has run.
        ran += u64::from(SEEN[0].load(SeqCst) == k + 1);
    }
    if ran == SIGNALS {
        println!(
            "priority: the higher thread ran at every one of {SIGNALS} signals, \
             before the lower one went on"
        );
    } else {
        println!("priority: WRONG, the higher thread ran at {ran} of {SIGNALS} signals");
    }
    finish(0)
}

/// The signaller of the second test, on the first core.
extern "C" fn signaller(_: usize) -> ! {
    // The spinner, on the other thread's core, started from here: started by
    // the main thread on that core it would keep the main thread off it.
    let stack = LATER[1].load(SeqCst) as usize;
    if thread_start(LATER[0].load(SeqCst), spinner, stack, 1).is_err() {
        println!("priority: WRONG, could not start the spinner");
        finish(1)
    }
    let turns = TURNS[1].load(SeqCst);
    let give_up = clock() + PATIENCE_NS / 4;
    // On one core it cannot run while this does, and need not.
    while TURNS[1].load(SeqCst) == turns && clock() < give_up {}
    let (mut prompt, mut worst) = (0, 0);
    for k in 0..CROSS {
        let from = clock();
        let _ = signal(GO[1].load(SeqCst));
        while SEEN[1].load(SeqCst) == k && clock() < from + PATIENCE_NS / 4 {
            core::hint::spin_loop();
        }
        let took = clock() - from;
        if SEEN[1].load(SeqCst) == k {
            println!("priority: WRONG, a woken higher thread never ran");
            break;
        }
        prompt += u64::from(took < PROMPT_NS);
        worst = worst.max(took);
    }
    println!(
        "priority: {prompt} of {CROSS} wake-ups ran within 2 ms, the slowest in {} us",
        worst / 1000
    );
    STOP[1].store(1, SeqCst);
    finish(1)
}

/// A new stopped thread and the top of its stack, number `n`.
fn thread(n: usize) -> Result<(u64, usize), Error> {
    Ok((thread_create(BUDGET)?, STACKS + (n + 1) * STACK_PAGES * PAGE))
}

/// Starts a thread and gives up the capability to it, for the table has few
/// slots; it runs on.
fn start(
    thread: u64,
    entry: extern "C" fn(usize) -> !,
    stack: usize,
    argument: usize,
) -> Result<(), Error> {
    thread_start(thread, entry, stack, argument)?;
    delete(thread)
}

/// Thread number `n`, bound at `priority` on `core`, not started.
fn bound(n: usize, priority: u64, core: u64) -> Result<(u64, usize), Error> {
    let (thread, stack) = thread(n)?;
    let context = held(create_context(BUDGET)?);
    context_set(context, priority, core)?;
    context_bind(context, thread)?;
    Ok((thread, stack))
}

fn test() -> Result<(), Error> {
    map(allocate(THREADS * STACK_PAGES)?, STACKS)?;
    let done = held(create_notification(BUDGET)?);
    DONE.store(done, SeqCst);
    // Two slots one after the other, one bit each: `finish` adds its number.
    let first = crate::slots::take_run(2)?;
    derive_at(done, SIGNAL, 1, first)?;
    derive_at(done, SIGNAL, 2, first + 1)?;
    let bits = [held(first), held(first + 1)];
    DONE.store(bits[0], SeqCst);
    for go in &GO {
        go.store(held(create_notification(BUDGET)?), SeqCst);
    }
    // Above the ceiling.
    let context = held(create_context(BUDGET)?);
    if context_set(context, 11, 0) != Err(Error::NotPermitted) {
        println!("priority: WRONG, a priority above the ceiling was not refused");
    }
    let second = match context_set(context, 1, 1) {
        Ok(()) => 1,
        Err(Error::Invalid) => 0,
        Err(error) => return Err(error),
    };
    for n in 0..SPINNERS {
        let (spinning, stack) = thread(n)?;
        start(spinning, spinner, stack, 0)?;
    }

    // Higher first, so that it waits before the lower one signals.
    let (high, stack) = bound(SPINNERS, 3, 0)?;
    start(high, waiter, stack, 0)?;
    let (low, stack) = bound(SPINNERS + 1, 2, 0)?;
    start(low, lower, stack, 0)?;
    let mut seen = 0;
    while seen & 1 == 0 {
        seen |= wait(done)?;
    }
    // The best-effort spinners end before the second test.
    STOP[0].store(1, SeqCst);
    let give_up = clock() + PATIENCE_NS;
    while ENDED.load(SeqCst) < SPINNERS as u64 && clock() < give_up {}
    if ENDED.load(SeqCst) < SPINNERS as u64 {
        println!("priority: WRONG, the best-effort spinners did not end");
    }

    let (high, stack) = bound(SPINNERS + 2, 3, second)?;
    start(high, waiter, stack, 1)?;
    let (beside, stack) = bound(SPINNERS + 3, 1, second)?;
    LATER[0].store(beside, SeqCst);
    LATER[1].store(stack as u64, SeqCst);
    let (from, stack) = bound(SPINNERS + 4, 2, 0)?;
    start(from, signaller, stack, 0)?;
    while seen & 2 == 0 {
        seen |= wait(done)?;
    }
    Ok(())
}

/// Runs the test and prints what it saw, and gives back the capability slots
/// it used. The threads that wait for signals end when their notifications go.
pub fn run() {
    if let Err(error) = test() {
        println!("priority: WRONG, {error:?}");
    }
    for stop in &STOP {
        stop.store(1, SeqCst);
    }
    let slots = HELD.load(SeqCst);
    for slot in (0..64).filter(|slot| slots & 1 << slot != 0) {
        let _ = delete(slot);
    }
}
