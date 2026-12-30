//! The test of the driver band (`docs/realtime.md`), which the `threads`
//! program runs (the root task has no capability slot for another image). The
//! root task gives that program a ceiling and a share of CPU; threads are
//! bound to scheduling contexts, while others, with none, spin best-effort.
//! Every band context has a budget, large beside what its thread uses here,
//! so that none is set aside while it is measured. The thread that spins
//! beside the higher one of the second test is a reservation, below the band.
//!
//! On one core, a higher thread waits for signals that a lower one sends: each
//! must have been handled by the time `signal` returns to the lower one. Then,
//! if there is a second core, a thread there waits, a lower one spins beside
//! it, and the signals come from the first core: the higher thread must run at
//! once, not when the spinner's slice ends. The best-effort spinners of the
//! first test have ended by then: the second measures the wake-up across
//! cores, and spinners on cores it does not use, each a core of its own on a
//! large machine, only load an emulator with what the test does not mean.
//!
//! How soon is "at once" depends on the host: under TCG on a slow or busy one
//! every wake-up across cores takes milliseconds, the interrupt delivered
//! promptly all the same. So before each wake-up the signaller times a round
//! trip to the spinner beside the higher thread through memory alone, which
//! the host slows the same way and no kernel path touches, and a wake-up is
//! prompt within `TRIPS` of those (their median), but never less than
//! `PROMPT_NS` nor more than `CEILING_NS`: one that waited for the slice is
//! never counted.
use crate::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::rights::SIGNAL;
use crate::{
    BUDGET, Error, allocate, clock, context_bind, context_set_budget, create_context,
    create_notification, delete, derive_at, map, println, signal, thread_create, thread_exit, thread_start,
    wait,
};

const SIGNALS: u64 = 50;
/// The period of every context here, and the budgets.
const PERIOD_NS: u64 = 1_000_000_000;
const BUDGET_NS: u64 = 30_000_000;
/// The two threads' of the first test. A signal there costs the higher one
/// about 0.5 ms under TCG, and 1.4 ms on a slow host of GitHub's, where 30 ms
/// ran out after 21 signals of the 50 and the rest waited for the next period.
/// A core admits about 255 ms of band budgets with periods of a second.
const PAIR_NS: u64 = 100_000_000;
/// The signaller's, which spins while it waits for a slow host.
const SIGNALLER_NS: u64 = 100_000_000;
/// The spinner's beside the higher thread: it spins for as long as the
/// wake-ups are measured.
const BESIDE_NS: u64 = 250_000_000;
const CROSS: u64 = 20;
/// A wake-up within this was prompt, on any host.
const PROMPT_NS: u64 = 2_000_000;
/// How many round trips between the two cores, through memory alone, a
/// prompt wake-up may take. Under TCG on GitHub's runners the median wake-up
/// took 1 to 3.5 of them, on fast hosts and on slow ones alike, and on a slow
/// Ubicloud runner 18 of 20 took fewer than 6.
const TRIPS: u64 = 6;
/// A wake-up later than this was not prompt, on any host: 7 ms of the
/// spinner's 10 ms slice (`TIME_SLICE_US` in `kernel/src/arch/mod.rs`). One
/// that waits for the slice to end instead of the interrupt takes about the
/// whole slice, and at most 2 of 20 came under 7 ms in the runs that broke
/// the interrupt on purpose.
const CEILING_NS: u64 = 7_000_000;
/// No thread spins longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 2_000_000_000;
const SPINNERS: usize = 4;
/// One region holds every stack, mapped once: a domain has few mappings.
const STACKS: Spot = crate::spot!(0x9000_0000, THREADS * STACK_PAGES * PAGE);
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
/// A round trip between the cores of the second test through memory alone:
/// the signaller writes `PING`, the spinner beside the higher thread copies
/// it to `PONG`.
static PING: AtomicU64 = AtomicU64::new(0);
static PONG: AtomicU64 = AtomicU64::new(0);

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
        if kind == 1 {
            PONG.store(PING.load(SeqCst), SeqCst);
        }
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

/// How long a round trip to the spinner takes; none if it is on this core
/// (`second` is 0), where it cannot run while this does.
fn round_trip(k: u64, second: usize) -> u64 {
    if second == 0 {
        return 0;
    }
    let from = clock();
    PING.store(k + 1, SeqCst);
    while PONG.load(SeqCst) != k + 1 && clock() < from + PATIENCE_NS / 4 {
        core::hint::spin_loop();
    }
    clock() - from
}

/// The signaller of the second test, on the first core; `second` is the core
/// of the higher thread, the first too if there is only one.
extern "C" fn signaller(second: usize) -> ! {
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
    let mut trips = [0u64; CROSS as usize];
    let mut wakes = [0u64; CROSS as usize];
    let mut worst = 0;
    for k in 0..CROSS {
        // Just before each wake-up, so that both see the host alike.
        trips[k as usize] = round_trip(k, second);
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
        wakes[k as usize] = took;
        worst = worst.max(took);
    }
    let trip = median(&mut trips);
    let within = (TRIPS * trip).clamp(PROMPT_NS, CEILING_NS);
    let prompt = wakes.iter().filter(|&&took| took < within).count();
    println!(
        "priority: {prompt} of {CROSS} wake-ups ran within {} us, the slowest in {} us; \
         a round trip between the cores through memory took {} us (median)",
        within / 1000,
        worst / 1000,
        trip / 1000
    );
    STOP[1].store(1, SeqCst);
    finish(1)
}

/// The median of `values`, which it sorts.
fn median(values: &mut [u64]) -> u64 {
    // By insertion: there are few.
    for k in 1..values.len() {
        let value = values[k];
        let at = values[..k].partition_point(|&other| other <= value);
        values.copy_within(at..k, at + 1);
        values[at] = value;
    }
    values[values.len() / 2]
}

/// A new stopped thread and the top of its stack, number `n`.
fn thread(n: usize) -> Result<(u64, usize), Error> {
    Ok((thread_create(BUDGET)?, STACKS.here() + (n + 1) * STACK_PAGES * PAGE))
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

/// Thread number `n`, bound at `level` (0: a reservation) on `core` with
/// `budget` a period, not started; the thread, its stack and its context.
fn bound(n: usize, level: u64, core: u64, budget: u64) -> Result<(u64, usize, u64), Error> {
    let (thread, stack) = thread(n)?;
    let context = held(create_context(BUDGET)?);
    context_set_budget(context, level, core, budget, PERIOD_NS)?;
    context_bind(context, thread)?;
    Ok((thread, stack, context))
}

/// Deletes a context noted by `held`, which unbinds its thread and takes it
/// off its core.
fn give_back(context: u64) {
    HELD.fetch_and(!(1 << context), SeqCst);
    let _ = delete(context);
}

fn test() -> Result<(), Error> {
    map(allocate(THREADS * STACK_PAGES)?, STACKS.at(THREADS * STACK_PAGES * PAGE))?;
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
    let set = |level, core| context_set_budget(context, level, core, BUDGET_NS, PERIOD_NS);
    if set(11, 0) != Err(Error::NotPermitted) {
        println!("priority: WRONG, a priority above the ceiling was not refused");
    }
    let second = match set(1, 1) {
        Ok(()) => 1,
        Err(Error::Invalid) => 0,
        Err(error) => return Err(error),
    };
    give_back(context);
    for n in 0..SPINNERS {
        let (spinning, stack) = thread(n)?;
        start(spinning, spinner, stack, 0)?;
    }

    // Higher first, so that it waits before the lower one signals.
    let (high, stack, high_context) = bound(SPINNERS, 3, 0, PAIR_NS)?;
    start(high, waiter, stack, 0)?;
    let (low, stack, low_context) = bound(SPINNERS + 1, 2, 0, PAIR_NS)?;
    start(low, lower, stack, 0)?;
    let mut seen = 0;
    while seen & 1 == 0 {
        seen |= wait(done)?;
    }
    // The first test's contexts would count against the second's.
    give_back(high_context);
    give_back(low_context);
    // The best-effort spinners end before the second test.
    STOP[0].store(1, SeqCst);
    let give_up = clock() + PATIENCE_NS;
    while ENDED.load(SeqCst) < SPINNERS as u64 && clock() < give_up {}
    if ENDED.load(SeqCst) < SPINNERS as u64 {
        println!("priority: WRONG, the best-effort spinners did not end");
    }
    crate::let_contexts_go(PERIOD_NS)?;

    let (high, stack, _) = bound(SPINNERS + 2, 3, second, BUDGET_NS)?;
    start(high, waiter, stack, 1)?;
    let (beside, stack, _) = bound(SPINNERS + 3, abi::sched::RESERVATION, second, BESIDE_NS)?;
    LATER[0].store(beside, SeqCst);
    LATER[1].store(stack as u64, SeqCst);
    let (from, stack, _) = bound(SPINNERS + 4, 2, 0, SIGNALLER_NS)?;
    start(from, signaller, stack, second as usize)?;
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
    if let Err(error) = crate::let_contexts_go(PERIOD_NS) {
        println!("priority: WRONG, {error:?}");
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS];
