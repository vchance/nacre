//! The test of donation (`docs/realtime.md` section 9, step 6a; proposed),
//! which the `threads` program runs after the test of CPU budgets.
//!
//! A server takes a call that was waiting for it, so that it is moved to its
//! caller's context by the call it makes and goes on in its program, on a
//! core that had set its timer for the server's own budget. It then spins,
//! longer than the caller's budget. It must be sent home when that is used up:
//! what the caller's context has used says whether the core's timer was set
//! again. The same is then done with the loan taken back from another core,
//! where there is one: the server must then be held to its own budget, the
//! smaller of the two.
//!
//! The bounds are wide, several times what is owed: a host that runs the
//! machine late passes, and a timer left as it was does not.
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::mapping::Spot;
use crate::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, context_bind, context_info,
    context_set_reservation, create_context, create_notification, create_reply, delete,
    endpoint_donating, map, println, receive, reply, reply_info, signal, thread_create, thread_exit,
    thread_start, wait, wait_until,
};

const MS: u64 = 1_000_000;
const PERIOD_NS: u64 = 400 * MS;
/// The budget that must end the server's run, and the one that must not.
const SMALL_NS: u64 = 5 * MS;
const LARGE_NS: u64 = 40 * MS;
/// What may have been used by whoever the small budget is: three times it.
const BOUND_NS: u64 = 15 * MS;
/// How long the server spins: past the large budget's end.
const SPIN_NS: u64 = 60 * MS;
const STACKS: Spot = crate::spot!(0xae00_0000, 3 * STACK_PAGES * PAGE);
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// The slots the threads use.
static ENDPOINT: AtomicU64 = AtomicU64::new(0);
static REPLY: AtomicU64 = AtomicU64::new(0);
static CALLERS: AtomicU64 = AtomicU64::new(0);
static SERVERS: AtomicU64 = AtomicU64::new(0);
/// Signalled to the server once its call waits, by the server once it holds
/// the call, and by each thread as it ends.
static GO: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
/// What the server saw: the reply object's bits as it took the call and after
/// it spun, and what the two contexts had used by then.
static SEEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

extern "C" fn server(_: usize) -> ! {
    let _ = wait(GO.load(SeqCst));
    let taken = receive(ENDPOINT.load(SeqCst), REPLY.load(SeqCst), 0, NEVER);
    if taken.is_ok() {
        SEEN[0].store(reply_info(REPLY.load(SeqCst)).unwrap_or(0), SeqCst);
        let _ = signal(HELD.load(SeqCst));
        // No system call but the clock's while it spins.
        let until = clock() + SPIN_NS;
        while clock() < until {
            core::hint::spin_loop();
        }
        SEEN[1].store(reply_info(REPLY.load(SeqCst)).unwrap_or(0), SeqCst);
        for (seen, context) in [(2, &CALLERS), (3, &SERVERS)] {
            let used = context_info(context.load(SeqCst)).map_or(u64::MAX, |info| info.used);
            SEEN[seen].store(used, SeqCst);
        }
        // Gone, if the reply object was deleted meanwhile.
        let _ = reply(REPLY.load(SeqCst), &Message::new(0, [0; 4]));
    }
    let _ = signal(DONE.load(SeqCst));
    thread_exit()
}

extern "C" fn caller(_: usize) -> ! {
    let _ = call(ENDPOINT.load(SeqCst), &Message::new(1, [0; 4]), 0, NEVER);
    let _ = signal(DONE.load(SeqCst));
    thread_exit()
}

/// On another core: deletes the reply object while the server spins.
extern "C" fn taker(_: usize) -> ! {
    let held = HELD.load(SeqCst);
    let _ = wait(held);
    let _ = wait_until(held, u64::MAX, clock() + 2 * SMALL_NS);
    let _ = delete(REPLY.load(SeqCst));
    let _ = signal(DONE.load(SeqCst));
    thread_exit()
}

/// A waiting call, taken, on a caller's context of `callers` in each period,
/// by a server whose own has `servers`; with `elsewhere`, the loan is taken
/// back by a thread on core 1. What `SEEN` then holds.
fn round(callers: u64, servers: u64, elsewhere: bool) -> Result<[u64; 4], Error> {
    let stacks = allocate(3 * STACK_PAGES)?;
    let at = STACKS.at(3 * STACK_PAGES * PAGE);
    map(stacks, at)?;
    let top = |n: usize| STACKS.here() + n * STACK_PAGES * PAGE;
    let slots = [endpoint_donating(BUDGET)?, create_reply(BUDGET)?];
    ENDPOINT.store(slots[0], SeqCst);
    REPLY.store(slots[1], SeqCst);
    let notifications = [
        create_notification(BUDGET)?,
        create_notification(BUDGET)?,
        create_notification(BUDGET)?,
        create_notification(BUDGET)?,
    ];
    let [go, held, done, never] = notifications;
    GO.store(go, SeqCst);
    HELD.store(held, SeqCst);
    DONE.store(done, SeqCst);
    let contexts = [create_context(BUDGET)?, create_context(BUDGET)?, create_context(BUDGET)?];
    CALLERS.store(contexts[0], SeqCst);
    SERVERS.store(contexts[1], SeqCst);
    context_set_reservation(contexts[0], 0, callers, PERIOD_NS)?;
    context_set_reservation(contexts[1], 0, servers, PERIOD_NS)?;
    let threads = [thread_create(BUDGET)?, thread_create(BUDGET)?];
    context_bind(contexts[0], threads[0])?;
    context_bind(contexts[1], threads[1])?;
    thread_start(threads[1], server, top(2), 0)?;
    thread_start(threads[0], caller, top(1), 0)?;
    let mut ending = 2;
    if elsewhere {
        context_set_reservation(contexts[2], 1, LARGE_NS, PERIOD_NS)?;
        let third = thread_create(BUDGET)?;
        context_bind(contexts[2], third)?;
        thread_start(third, taker, top(3), 0)?;
        delete(third)?;
        ending = 3;
    }
    // Time for the caller to be waiting at the endpoint.
    let _ = wait_until(never, u64::MAX, clock() + 5 * MS);
    signal(go)?;
    let mut ended = 0;
    while ended < ending {
        // Each signals the same bit: a second may be lost in the first.
        let _ = wait_until(done, u64::MAX, clock() + PERIOD_NS);
        ended += 1;
    }
    let seen = core::array::from_fn(|n| SEEN[n].load(SeqCst));
    for slot in threads.into_iter().chain(contexts).chain(notifications).chain([slots[0]]) {
        delete(slot)?;
    }
    if !elsewhere {
        delete(slots[1])?;
    }
    crate::let_contexts_go(PERIOD_NS)?;
    delete(stacks)?;
    Ok(seen)
}

/// Whether there is a second core to set a budget on.
fn second_core() -> Result<bool, Error> {
    let context = create_context(BUDGET)?;
    let there = context_set_reservation(context, 1, SMALL_NS, PERIOD_NS).is_ok();
    delete(context)?;
    crate::let_contexts_go(PERIOD_NS)?;
    Ok(there)
}

fn test() -> Result<(), Error> {
    use abi::reply::{LENT, WITHDRAWN};
    let [taken, after, used, _] = round(SMALL_NS, LARGE_NS, false)?;
    if taken & LENT != 0 && after & WITHDRAWN != 0 && used <= BOUND_NS {
        println!("donation: a server was sent home when its caller's budget ran out");
    } else {
        println!(
            "donation: WRONG, the reply object said {taken} then {after}, the caller used {} us",
            used / 1000
        );
    }
    if !second_core()? {
        println!("donation: one core, no other to take a loan back from");
        return Ok(());
    }
    let [taken, _, _, used] = round(LARGE_NS, SMALL_NS, true)?;
    if taken & LENT != 0 && used <= BOUND_NS {
        println!("donation: a loan taken back from another core left the server on its own budget");
    } else {
        println!("donation: WRONG, the reply object said {taken}, the server used {} us", used / 1000);
    }
    Ok(())
}

/// Runs the test and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        println!("donation: WRONG, {error:?}");
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS];
