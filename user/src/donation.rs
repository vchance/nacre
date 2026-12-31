//! The test of donation (`docs/realtime.md` section 9, step 6a),
//! which the `threads` program runs after the test of CPU budgets.
//!
//! A server takes a call that was waiting for it, so that it is moved to its
//! caller's context by the call it makes and goes on in its program, on a
//! core that had set its timer for the server's own budget. It then spins,
//! longer than the caller's budget, **with no system call**: any trap charges
//! the thread and sets the timer anew, so only a spin without one shows that
//! the call itself set it. It must be sent home when that budget is used up,
//! which what the caller's context has used says. The same is then done with
//! the loan taken back from another core, where there is one: the server must
//! then be held to its own budget, the smaller of the two. Its core must be
//! told so, as the server makes no system call that would tell it: the thread
//! that took the loan back watches, on its own clock, how long the server
//! still runs.
//!
//! The bounds are wide, several times what is owed: a host that runs the
//! machine late passes, and a timer left as it was does not.
//!
//! **What this does not show.** `REPLY_INFO`, and every other call that needs
//! the capability tables or the world lock, can wait while another core holds
//! them to print a kernel line, and the wait is charged to the caller of that
//! call, with a budget or without. It is open, not bounded by this test. In
//! QEMU (TCG) a domain's end held them for typically 13 to 17 ms, once for
//! 27 ms, and `REPLY_INFO` was seen to wait 11 to 16 ms. For that reason the
//! second round does not judge by what the server's context has used after
//! its calls, only by when the server stopped running.
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::mapping::Spot;
use crate::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, context_bind, context_info, context_set_reservation,
    create_context, create_notification, create_reply, delete, endpoint_donating, flags, map, println, receive, reply,
    reply_info, signal, thread_create, thread_exit, thread_start, wait, wait_until,
};

const MS: u64 = 1_000_000;
const PERIOD_NS: u64 = 400 * MS;
/// The budget that must end the server's run, and the one that must not.
const SMALL_NS: u64 = 5 * MS;
const LARGE_NS: u64 = 40 * MS;
/// How long the server may still run once its loan is taken back: three times
/// its own budget.
const BOUND_NS: u64 = 15 * MS;
/// Two looks at the server's count this close say when it ran. After a longer
/// pause of the watching thread itself, a count that moved says nothing of when.
const CLOSE_NS: u64 = 3 * MS;
/// A count that has not moved for this long: the server is stopped. Its next
/// period is far later.
const STILL_NS: u64 = 30 * MS;
/// The longest that the server is watched: past what the caller's budget lets it run.
const WATCH_NS: u64 = 200 * MS;
/// The first round's caller, and what it may use: less than the 10 ms time
/// slice, whose end sets a core's timer anew, so that a timer the call left
/// as it was is not put right in time by that.
const CALLER_NS: u64 = 2 * MS;
const CALLER_BOUND_NS: u64 = 8 * MS;
/// How long the server spins: past the large budget's end.
const SPIN_NS: u64 = 60 * MS;
/// The least that a budget of `SMALL_NS`, used up, shows as used.
const LEAST_NS: u64 = 4 * MS;
/// The same of `CALLER_NS`.
const CALLER_LEAST_NS: u64 = 3 * MS / 2;
/// How long a thread of a round is waited for: many periods, as one out of
/// budget goes on only in its next, and one whose budget was run far past, as
/// a timer left as it was lets happen, pays that back first: the test then
/// says what was used, not only that it waited.
const PATIENCE_NS: u64 = 40 * PERIOD_NS;
const STACKS: Spot = crate::spot!(0xae00_0000, 3 * STACK_PAGES * PAGE);
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;

/// The slots the threads use.
static ENDPOINT: AtomicU64 = AtomicU64::new(0);
static REPLY: AtomicU64 = AtomicU64::new(0);
/// The turns of `spin` the server makes with no system call, or zero for it to
/// count until told to stop, with no system call either.
static TURNS: AtomicU64 = AtomicU64::new(0);
/// What the server counts, what tells it to stop, and for how long it was seen
/// to count after its loan was taken back.
static COUNT: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicU64 = AtomicU64::new(0);
static RAN: AtomicU64 = AtomicU64::new(0);
static CALLERS: AtomicU64 = AtomicU64::new(0);
static SERVERS: AtomicU64 = AtomicU64::new(0);
/// Signalled to the server once its call waits, and by the server once it holds
/// the call.
static GO: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
/// Signalled by each thread of a round as it ends, its own.
static DONE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const CALLER: usize = 0;
const SERVER: usize = 1;
const TAKER: usize = 2;
/// What the server saw: whether the call it took came on a loan, the reply
/// object's bits after it spun, and what the two contexts had used by then.
static SEEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Runs for `turns` turns, with no system call.
fn spin(turns: u64) {
    let mut n = 0;
    while n < turns {
        n = core::hint::black_box(n + 1);
    }
}

/// The turns of `spin` that take `SPIN_NS`, by the fastest of a few goes of at
/// least a millisecond each: a slow one only shows the machine running late.
fn turns() -> u64 {
    let timed = |turns| {
        let from = clock();
        spin(turns);
        clock().saturating_sub(from).max(1)
    };
    let mut goes = 1000;
    while timed(goes) < MS {
        goes *= 2;
    }
    let fastest = (0..5).map(|_| timed(goes)).min().unwrap_or(MS);
    (u128::from(goes) * u128::from(SPIN_NS) / u128::from(fastest)) as u64
}

extern "C" fn server(_: usize) -> ! {
    let _ = wait(GO.load(SeqCst));
    if let Ok(taken) = receive(ENDPOINT.load(SeqCst), REPLY.load(SeqCst), 0, NEVER) {
        SEEN[0].store(u64::from(taken.message.flags & flags::LENT), SeqCst);
        match TURNS.load(SeqCst) {
            0 => {
                let _ = signal(HELD.load(SeqCst));
                while STOP.load(SeqCst) == 0 {
                    COUNT.fetch_add(1, SeqCst);
                }
            }
            turns => spin(turns),
        }
        SEEN[1].store(reply_info(REPLY.load(SeqCst)).unwrap_or(0), SeqCst);
        for (seen, context) in [(2, &CALLERS), (3, &SERVERS)] {
            let used = context_info(context.load(SeqCst)).map_or(u64::MAX, |info| info.used);
            SEEN[seen].store(used, SeqCst);
        }
        // Gone, if the reply object was deleted meanwhile.
        let _ = reply(REPLY.load(SeqCst), &Message::new(0, [0; 4]));
    }
    let _ = signal(DONE[SERVER].load(SeqCst));
    thread_exit()
}

extern "C" fn caller(_: usize) -> ! {
    let _ = call(ENDPOINT.load(SeqCst), &Message::new(1, [0; 4]), 0, NEVER);
    let _ = signal(DONE[CALLER].load(SeqCst));
    thread_exit()
}

/// Watches the server's count until it stands still: how long after now the
/// server was seen to run. Only `clock` is called, which waits for no lock
/// that a printing core holds.
fn watch() -> u64 {
    let from = clock();
    let (mut at, mut count, mut moved, mut ran) = (from, COUNT.load(SeqCst), from, 0);
    loop {
        let (now, new) = (clock(), COUNT.load(SeqCst));
        if new != count {
            if now - at <= CLOSE_NS {
                ran = now - from;
            }
            moved = now;
        }
        (at, count) = (now, new);
        if now - moved >= STILL_NS || now - from >= WATCH_NS {
            return ran;
        }
    }
}

/// On another core: deletes the reply object while the server spins.
extern "C" fn taker(_: usize) -> ! {
    let held = HELD.load(SeqCst);
    let _ = wait(held);
    let _ = wait_until(held, u64::MAX, clock() + 2 * SMALL_NS);
    let _ = delete(REPLY.load(SeqCst));
    if TURNS.load(SeqCst) == 0 {
        RAN.store(watch(), SeqCst);
        STOP.store(1, SeqCst);
    }
    let _ = signal(DONE[TAKER].load(SeqCst));
    thread_exit()
}

/// A waiting call, taken, on a caller's context of `callers` in each period,
/// by a server whose own has `servers`; with `elsewhere`, the two are on core 1
/// and the loan is taken back by a thread on core 0. What `SEEN` then holds.
fn round(callers: u64, servers: u64, elsewhere: bool) -> Result<[u64; 4], Error> {
    for seen in &SEEN {
        seen.store(0, SeqCst);
    }
    for word in [&COUNT, &STOP, &RAN] {
        word.store(0, SeqCst);
    }
    TURNS.store(if elsewhere { 0 } else { turns() }, SeqCst);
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
        create_notification(BUDGET)?,
        create_notification(BUDGET)?,
    ];
    let [go, held, never, done @ ..] = notifications;
    GO.store(go, SeqCst);
    HELD.store(held, SeqCst);
    for (to, slot) in DONE.iter().zip(done) {
        to.store(slot, SeqCst);
    }
    let contexts = [create_context(BUDGET)?, create_context(BUDGET)?, create_context(BUDGET)?];
    CALLERS.store(contexts[0], SeqCst);
    SERVERS.store(contexts[1], SeqCst);
    // With `elsewhere` the server runs on core 1, where nothing else waits to
    // run: on core 0 a time slice ends every 10 ms and would tell a core that
    // nobody else had.
    let (home, away) = if elsewhere { (1, 0) } else { (0, 1) };
    context_set_reservation(contexts[0], home, callers, PERIOD_NS)?;
    context_set_reservation(contexts[1], home, servers, PERIOD_NS)?;
    let threads = [thread_create(BUDGET)?, thread_create(BUDGET)?];
    context_bind(contexts[0], threads[0])?;
    context_bind(contexts[1], threads[1])?;
    thread_start(threads[1], server, top(2), 0)?;
    thread_start(threads[0], caller, top(1), 0)?;
    let mut ending = 2;
    if elsewhere {
        context_set_reservation(contexts[2], away, LARGE_NS, PERIOD_NS)?;
        let third = thread_create(BUDGET)?;
        context_bind(contexts[2], third)?;
        thread_start(third, taker, top(3), 0)?;
        delete(third)?;
        ending = 3;
    }
    // Time for the caller to be waiting at the endpoint.
    let _ = wait_until(never, u64::MAX, clock() + 5 * MS);
    signal(go)?;
    for &ended in &done[..ending] {
        wait_until(ended, u64::MAX, clock() + PATIENCE_NS)?;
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
    let there = match context_set_reservation(context, 1, SMALL_NS, PERIOD_NS) {
        Ok(()) => true,
        // No such core.
        Err(Error::Invalid) => false,
        Err(error) => return Err(error),
    };
    delete(context)?;
    crate::let_contexts_go(PERIOD_NS)?;
    Ok(there)
}

fn test() -> Result<(), Error> {
    use abi::reply::WITHDRAWN;
    let [lent, after, used, _] = round(CALLER_NS, LARGE_NS, false)?;
    if lent != 0 && after & WITHDRAWN != 0 && (CALLER_LEAST_NS..=CALLER_BOUND_NS).contains(&used) {
        println!("donation: a server was sent home when its caller's budget ran out");
    } else {
        println!(
            "donation: WRONG, lent {lent}, the reply object then said {after}, the caller used {} us",
            used / 1000
        );
    }
    if !second_core()? {
        println!("donation: one core, no other to take a loan back from");
        return Ok(());
    }
    // The reply object is deleted by then, so it says nothing of itself; what
    // the server's home used says it went on there, and how long it still ran
    // that it was held to it.
    let [lent, after, _, used] = round(LARGE_NS, SMALL_NS, true)?;
    let ran = RAN.load(SeqCst);
    println!("donation: the server ran {} us after its loan was taken back", ran / 1000);
    if lent != 0 && after == 0 && used >= LEAST_NS && ran <= BOUND_NS {
        println!("donation: a loan taken back from another core left the server on its own budget");
    } else {
        println!(
            "donation: WRONG, lent {lent}, the reply object then said {after}, the server ran {} us more and used {} us",
            ran / 1000,
            used / 1000
        );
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
