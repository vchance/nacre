//! The latency measurement (`docs/realtime.md`, section 7), which the
//! `threads` program runs after its test of priorities. A band thread on
//! the first core sleeps until a time and measures how late it ran, while a
//! reservation there does the operations that hold the kernel longest: a
//! memory object of the largest size allocated, mapped and unmapped, copies
//! of a capability revoked, and now and then a budget with a domain in it
//! destroyed.

use crate::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::rights::{ALL, SIGNAL};
use crate::{
    BUDGET, Error, allocate, allocate_from, clock, context_bind, context_set_budget, create_context,
    create_notification, delete, derive, destroy, domain_create, domain_give, map, map_into,
    println, revoke, split, thread_create, thread_exit, thread_start, wait, wait_until,
};

const SAMPLES: usize = 50;
/// The budgets, in every `CONTEXT_NS`: the higher thread's, of band level 5,
/// and the lower one's, a reservation.
const CONTEXT_NS: u64 = 100_000_000;
const HIGH_NS: u64 = 10_000_000;
const LOW_NS: u64 = 40_000_000;
/// How long the higher thread sleeps, and how much longer each time, so that
/// it wakes at different points of the lower one's work.
const PERIOD_NS: u64 = 2_000_000;
const STEP_NS: u64 = 37_000;
/// A wake-up later than this counts against the run: far above what a kernel
/// step takes, for an emulator on a loaded host stops a core for tens of
/// milliseconds by itself.
const LATE_NS: u64 = 100_000_000;
/// No thread works longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 5_000_000_000;
/// The most pages `ALLOCATE` gives at once.
const PAGES: usize = 512;
const COPIES: usize = 6;

const STACKS: Spot = crate::spot!(0xa000_0000, 16 << 20);
/// Where the lower thread maps what it allocates.
const AT: Spot = crate::spot!(0xb000_0000, 16 << 20);
const STACK_PAGES: usize = 8;
const PAGE: usize = 4096;

static LATE: [AtomicU64; SAMPLES] = [const { AtomicU64::new(0) }; SAMPLES];
/// Rounds of the lower thread, and how many of its calls failed.
static ROUNDS: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicU64 = AtomicU64::new(0);
/// Notifications: the one the higher thread's waits time out on, the one the
/// lower thread copies, and one each to say they are done.
static TIMER: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static DONE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The lower thread blocks here so it can be created, then released. It
/// signals `IN_WORK` after one round. The higher thread waits for that, so
/// its samples cannot finish before any work exists. A higher thread whose
/// sleeps return at once otherwise exits inside `thread_start`, and the
/// lower thread then sees `STOP` (`arm-virt-4-2G`, run 50300823461).
static GO: AtomicU64 = AtomicU64::new(0);
static IN_WORK: AtomicU64 = AtomicU64::new(0);

extern "C" fn sleeper(_: usize) -> ! {
    let _ = crate::wait(IN_WORK.load(SeqCst));
    let timer = TIMER.load(SeqCst);
    for (k, late) in LATE.iter().enumerate() {
        let due = clock() + PERIOD_NS + STEP_NS * k as u64;
        let _ = wait_until(timer, 0, due);
        late.store(clock().saturating_sub(due).max(1), SeqCst);
    }
    STOP.store(1, SeqCst);
    let _ = crate::signal(DONE[0].load(SeqCst));
    thread_exit()
}

fn note(what: &str, result: Result<(), Error>) {
    if let Err(error) = result {
        if FAILED.fetch_add(1, SeqCst) == 0 {
            println!("latency: first failure {what}: {error:?}");
        }
    }
}

fn large() -> Result<(), Error> {
    let memory = allocate(PAGES)?;
    let mapped = map(memory, AT.at(PAGES * 4096));
    delete(memory)?;
    mapped
}

fn copies() -> Result<(), Error> {
    let source = COPIED.load(SeqCst);
    let mut made = [0; COPIES];
    for slot in &mut made {
        *slot = derive(source, SIGNAL, 0)?;
    }
    let revoked = revoke(source).map(drop);
    // Revoking empties the slots; the library is told they are free again.
    for slot in made {
        let _ = delete(slot);
    }
    revoked
}

/// A budget, a domain in it with capabilities and memory mapped, and all of it
/// destroyed.
fn teardown() -> Result<(), Error> {
    let budget = split(BUDGET, 64)?;
    let child = domain_create(budget, "latency")?;
    for there in 0..16 {
        domain_give(child, COPIED.load(SeqCst), there, ALL, 0)?;
    }
    let memory = allocate_from(budget, 32)?;
    map_into(child, memory, AT.at(32 * 4096), abi::access::READ_WRITE)?;
    let destroyed = destroy(budget);
    // What destruction took leaves its slot empty: each is given back whether
    // or not the capability was still there.
    let (a, b, c) = (delete(child), delete(memory), delete(budget));
    destroyed.map(drop).and(a).and(b).and(c)
}

extern "C" fn worker(_: usize) -> ! {
    let _ = crate::wait(GO.load(SeqCst));
    let give_up = clock() + PATIENCE_NS;
    while STOP.load(SeqCst) == 0 && clock() < give_up {
        note("large", large());
        note("copies", copies());
        let n = ROUNDS.fetch_add(1, SeqCst);
        if n == 0 {
            let _ = crate::signal(IN_WORK.load(SeqCst));
        }
        if n % 64 == 0 {
            note("teardown", teardown());
        }
    }
    let _ = crate::signal(DONE[1].load(SeqCst));
    thread_exit()
}

fn start(n: usize, level: u64, budget: u64, entry: extern "C" fn(usize) -> !) -> Result<u64, Error> {
    let thread = thread_create(BUDGET)?;
    let context = create_context(BUDGET)?;
    context_set_budget(context, level, 0, budget, CONTEXT_NS)?;
    context_bind(context, thread)?;
    thread_start(thread, entry, STACKS.here() + (n + 1) * STACK_PAGES * PAGE, 0)?;
    delete(thread)?;
    Ok(context)
}

fn test() -> Result<(), Error> {
    let stacks = allocate(2 * STACK_PAGES)?;
    map(stacks, STACKS.at(2 * STACK_PAGES * PAGE))?;
    let timer = create_notification(BUDGET)?;
    TIMER.store(timer, SeqCst);
    let copied = create_notification(BUDGET)?;
    COPIED.store(copied, SeqCst);
    let done = [create_notification(BUDGET)?, create_notification(BUDGET)?];
    for (slot, done) in DONE.iter().zip(done) {
        slot.store(done, SeqCst);
    }
    let go = create_notification(BUDGET)?;
    let in_work = create_notification(BUDGET)?;
    GO.store(go, SeqCst);
    IN_WORK.store(in_work, SeqCst);
    // The higher thread blocks until the first round has happened. Releasing
    // the lower one runs that round, which wakes the higher one.
    let high = start(0, 5, HIGH_NS, sleeper)?;
    let low = start(1, abi::sched::RESERVATION, LOW_NS, worker)?;
    crate::signal(go)?;
    for done in done {
        // Signalled through the capability that has every right.
        wait(done)?;
    }
    // Not the stacks: a thread that has signalled it is done is still on
    // its stack until `thread_exit` (see `reserve`).
    let _ = stacks;
    for slot in [high, low, timer, copied, done[0], done[1], go, in_work] {
        delete(slot)?;
    }
    crate::let_contexts_go(CONTEXT_NS)?;
    Ok(())
}

/// Runs the measurement and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        println!("latency: WRONG, {error:?}");
        return;
    }
    // Sorted here, by insertion: there are few.
    let mut late = [0u64; SAMPLES];
    for (k, sample) in LATE.iter().enumerate() {
        let value = sample.load(SeqCst);
        let at = late[..k].partition_point(|&other| other < value);
        late.copy_within(at..k, at + 1);
        late[at] = value;
    }
    let (rounds, failed) = (ROUNDS.load(SeqCst), FAILED.load(SeqCst));
    if late[0] == 0 || rounds == 0 || failed != 0 {
        println!("latency: WRONG, {rounds} rounds of work, {failed} calls failed");
        return;
    }
    let prompt = late.iter().filter(|&&ns| ns < LATE_NS).count();
    println!(
        "latency: {prompt} of {SAMPLES} timed wake-ups ran within 100 ms under {rounds} rounds \
         of long calls; late by: median {} us, 90th percentile {} us, at most {} us",
        late[SAMPLES / 2] / 1000,
        late[SAMPLES * 9 / 10] / 1000,
        late[SAMPLES - 1] / 1000
    );
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS, AT];
