//! The test of CPU budgets (`docs/realtime.md` 7a), which the `threads`
//! program runs after the test of priorities.
//!
//! A thread with a budget of 2 ms in every 20 ms spins and never waits, at a
//! band level above a second thread on the same core. The second can run only
//! while the first is out of budget and set aside, so that it ran at all
//! shows the first was. The first's context signals a notification at every
//! overrun: three of them, each waited for after the one before, show that
//! its budget came back twice. What is checked is that and the context's
//! counters, never how long anything took.
use crate::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::{
    BUDGET, Error, allocate, clock, context_bind, context_info, context_notify,
    context_set_budget, context_set_reservation, create_context, create_notification, delete, map, println, signal,
    thread_create, thread_exit, thread_start, wait,
};

const BUDGET_NS: u64 = 2_000_000;
const PERIOD_NS: u64 = 20_000_000;
const OVERRUNS: u64 = 3;
/// No thread spins longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 4_000_000_000;
const STACKS: Spot = crate::spot!(0xa800_0000, 2 * STACK_PAGES * PAGE);
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// Tells the thread with the budget to end.
static STOP: AtomicU64 = AtomicU64::new(0);
/// The notifications the two threads signal when they end.
static DONE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The thread with the budget: spins until told to stop, or for too long.
extern "C" fn spender(_: usize) -> ! {
    let give_up = clock() + PATIENCE_NS;
    let mut turns = 0u64;
    while STOP.load(SeqCst) == 0 {
        turns += 1;
        if turns % 4096 == 0 && clock() > give_up {
            break;
        }
        core::hint::spin_loop();
    }
    let _ = signal(DONE[0].load(SeqCst));
    thread_exit()
}

/// The thread below it: runs, says so, and ends.
extern "C" fn lower(_: usize) -> ! {
    let _ = signal(DONE[1].load(SeqCst));
    thread_exit()
}

fn test() -> Result<(), Error> {
    let stacks = allocate(2 * STACK_PAGES)?;
    map(stacks, STACKS.at(2 * STACK_PAGES * PAGE))?;
    let over = create_notification(BUDGET)?;
    let done = [create_notification(BUDGET)?, create_notification(BUDGET)?];
    for (slot, done) in DONE.iter().zip(done) {
        slot.store(done, SeqCst);
    }
    let context = create_context(BUDGET)?;
    // A budget longer than its period, a period too short, no budget at all
    // and a level above the band are refused.
    if context_set_budget(context, 2, 0, PERIOD_NS + 1, PERIOD_NS) != Err(Error::Invalid)
        || context_set_budget(context, 2, 0, 1, 2) != Err(Error::Invalid)
        || context_set_budget(context, 2, 0, 0, 0) != Err(Error::Invalid)
        || context_set_budget(context, abi::sched::LEVELS + 1, 0, BUDGET_NS, PERIOD_NS)
            != Err(Error::Invalid)
    {
        println!("reserve: WRONG, a budget that cannot be was not refused");
    }
    context_set_budget(context, 2, 0, BUDGET_NS, PERIOD_NS)?;
    // Admission (`docs/realtime.md` 7b). A second budget that the core
    // cannot keep beside the first is refused.
    let greedy = create_context(BUDGET)?;
    let refused = context_set_budget(greedy, 1, 0, 15 * PERIOD_NS / 20, PERIOD_NS);
    let spending = thread_create(BUDGET)?;
    context_bind(context, spending)?;
    // 9 ms in 20 ms fits the core as a reservation, and with the 2 ms set
    // above is more than this program's share of CPU, half a core.
    let beyond = context_set_reservation(greedy, 0, 9 * PERIOD_NS / 20, PERIOD_NS);
    let waiting = thread_create(BUDGET)?;
    delete(greedy)?;
    if (refused, beyond) == (Err(Error::NotAdmitted), Err(Error::NotAdmitted)) {
        println!("reserve: a budget its core cannot keep and one beyond the share were refused");
    } else {
        println!("reserve: WRONG, admission answered {refused:?} and {beyond:?}");
    }
    context_notify(context, over, 1)?;
    thread_start(spending, spender, STACKS.here() + STACK_PAGES * PAGE, 0)?;
    delete(spending)?;
    let below = create_context(BUDGET)?;
    context_set_budget(below, 1, 0, BUDGET_NS, PERIOD_NS)?;
    context_bind(below, waiting)?;
    thread_start(waiting, lower, STACKS.here() + 2 * STACK_PAGES * PAGE, 0)?;
    delete(waiting)?;
    // The lower thread runs only while the higher is set aside.
    wait(done[1])?;
    println!("reserve: a lower thread ran beside a higher one that never waits");
    for _ in 0..OVERRUNS {
        wait(over)?;
    }
    let info = context_info(context)?;
    if info.overruns >= OVERRUNS
        && info.periods >= info.overruns
        && info.used >= (OVERRUNS - 1) * BUDGET_NS
        && (info.budget, info.period) == (BUDGET_NS, PERIOD_NS)
    {
        println!("reserve: a budget of 2 ms in 20 ms ran out {OVERRUNS} times and came back");
    } else {
        println!("reserve: WRONG, the counters do not agree");
    }
    println!(
        "reserve: {} overruns in {} periods, {} us used, {} periods missed",
        info.overruns,
        info.periods,
        info.used / 1000,
        info.misses
    );
    // Unbound it has no budget, and no account to read.
    context_notify(context, abi::NONE, 0)?;
    context_bind(context, abi::NONE)?;
    let unbound = context_info(context)?;
    if (unbound.overruns, unbound.periods, unbound.budget) != (0, 0, BUDGET_NS) {
        println!("reserve: WRONG, an unbound context kept its counters");
    }
    STOP.store(1, SeqCst);
    wait(done[0])?;
    // The stacks stay mapped until the program ends. A thread signals that
    // it is done and only then calls `thread_exit`, on its stack: with the
    // stacks deleted here, one that was preempted between the two faulted
    // on its way out and the kernel ended the program (the hosted matrix,
    // 2026-12-16, five machines).
    let _ = stacks;
    for slot in [context, below, over, done[0], done[1]] {
        delete(slot)?;
    }
    crate::let_contexts_go(PERIOD_NS)?;
    println!("reserve: unbound, its thread ran on and ended");
    Ok(())
}

/// Runs the test and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        println!("reserve: WRONG, {error:?}");
        STOP.store(1, SeqCst);
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS];
