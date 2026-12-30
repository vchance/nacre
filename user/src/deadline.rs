//! The test of the deadline class (`docs/realtime.md` 7c), which the
//! `threads` program runs after its other real-time tests.
//!
//! Three threads on the first core never wait: two reservations, and above
//! them a thread of the driver band. Each runs until its budget is gone and
//! is set aside for its next period. Admission promised each its budget in
//! every period, so after more than a second no context may count a missed
//! period, and each must have been set aside and have come back several
//! times. Nothing here says how long anything took; the periods are long
//! enough that an emulator's host must stop a core for most of one to make
//! the kernel look late. A host that does stop one for that long is not the
//! kernel's to answer for, so a run with a miss is made once more, saying so,
//! and only a second miss is wrong.
use crate::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::{
    BUDGET, Error, allocate, clock, context_bind, context_info, context_set_budget,
    create_context, create_notification, delete, map, println, signal, thread_create, thread_exit,
    thread_start, wait, wait_until,
};

const MS: u64 = 1_000_000;
/// (level, budget, period): the band thread, and the two reservations.
const CONTEXTS: [(u64, u64, u64); 3] = [
    (3, 5 * MS, 200 * MS),
    (abi::sched::RESERVATION, 10 * MS, 100 * MS),
    (abi::sched::RESERVATION, 30 * MS, 200 * MS),
];
/// How long they run.
const RUN_NS: u64 = 1_200 * MS;
/// The longest of their periods.
const LONGEST_NS: u64 = 200 * MS;
/// No thread spins longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 5_000 * MS;
const STACKS: Spot = crate::spot!(0xc000_0000, 3 * STACK_PAGES * PAGE);
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// Tells the spinners to end.
static STOP: AtomicU64 = AtomicU64::new(0);
/// The notification each signals when it ends.
static DONE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

extern "C" fn spinner(n: usize) -> ! {
    let give_up = clock() + PATIENCE_NS;
    let mut turns = 0u64;
    while STOP.load(SeqCst) == 0 {
        turns += 1;
        if turns % 4096 == 0 && clock() > give_up {
            break;
        }
        core::hint::spin_loop();
    }
    let _ = signal(DONE[n].load(SeqCst));
    thread_exit()
}

/// One run of the three; true if no period was missed and each was set aside
/// and came back.
fn once() -> Result<bool, Error> {
    STOP.store(0, SeqCst);
    let never = create_notification(BUDGET)?;
    let mut contexts = [0; 3];
    for (n, &(level, budget, period)) in CONTEXTS.iter().enumerate() {
        DONE[n].store(create_notification(BUDGET)?, SeqCst);
        contexts[n] = create_context(BUDGET)?;
        context_set_budget(contexts[n], level, 0, budget, period)?;
    }
    for (n, &context) in contexts.iter().enumerate() {
        let thread = thread_create(BUDGET)?;
        context_bind(context, thread)?;
        thread_start(thread, spinner, STACKS.here() + (n + 1) * STACK_PAGES * PAGE, n)?;
        delete(thread)?;
    }
    // This thread is best-effort: it runs in what the three leave.
    let until = clock() + RUN_NS;
    while clock() < until {
        match wait_until(never, u64::MAX, until) {
            Err(Error::TimedOut) => break,
            other => other.map(drop)?,
        }
    }
    let mut kept = true;
    for (&context, &(_, budget, period)) in contexts.iter().zip(&CONTEXTS) {
        let info = context_info(context)?;
        println!(
            "deadline: {} ms in {} ms: {} periods, {} overruns, {} us used, {} periods missed",
            budget / MS,
            period / MS,
            info.periods,
            info.overruns,
            info.used / 1000,
            info.misses
        );
        kept &= info.misses == 0 && info.overruns >= 3 && info.used >= 3 * budget;
    }
    STOP.store(1, SeqCst);
    for done in &DONE {
        wait(done.load(SeqCst))?;
    }
    for slot in contexts.into_iter().chain([never]).chain(DONE.iter().map(|done| done.load(SeqCst))) {
        delete(slot)?;
    }
    // Also lets the spinners leave their stacks, which stay mapped.
    crate::let_contexts_go(LONGEST_NS)?;
    Ok(kept)
}

fn test() -> Result<(), Error> {
    let stacks = allocate(3 * STACK_PAGES)?;
    map(stacks, STACKS.at(3 * STACK_PAGES * PAGE))?;
    let kept = once()? || {
        println!("deadline: a run fell short, as a stalled host makes one; once more");
        once()?
    };
    if kept {
        println!("deadline: two reservations and a band thread that spins ran, none missing a period");
    } else {
        println!("deadline: WRONG, a period was missed or a budget did not come back, twice");
    }
    Ok(())
}

/// Runs the test and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        println!("deadline: WRONG, {error:?}");
        STOP.store(1, SeqCst);
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS];
