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
//! **This boot does not prove that the core is told.** The loan puts the server
//! on its caller's core, and waking the caller there interrupts that core
//! anyway: boots pass with the kick to it removed. The kick is proved by the
//! Loom model `loom_a_loan_taken_back_reaches_the_servers_timer` alone. What
//! the boot shows is that the server is then held to its own budget.
//!
//! The bounds are wide, several times what is owed, so that a host that runs
//! the machine late passes. A server that runs on for less than `BOUND_NS`
//! after the loan is taken back is not caught, nor one that does so within a
//! `DELETE` of up to `DELETE_NS`.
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
/// A count read between two readings of the clock this close to the one before
/// says when the server ran. Over a longer one the watching thread was not
/// running all the time, and a count that moved says nothing of when.
const CLOSE_NS: u64 = 3 * MS;
/// How long the server is watched after `DELETE`: past `BOUND_NS`, by which a
/// server still on the loan is told from one on its own budget.
const WATCH_NS: u64 = 25 * MS;
/// A pause of the watcher that ends sooner than this after the loan is taken
/// back hides nothing: the server may run then.
const SETTLE_NS: u64 = 5 * MS;
/// A `DELETE` that takes longer leaves too little seen of what the server did
/// right after the loan was taken back.
const DELETE_NS: u64 = 10 * MS;
/// A take-back that ends later than this after the server began leaves too
/// little of the loan to tell a server that stays on it from one sent home.
const LATE_NS: u64 = 20 * MS;
/// The rounds of a kind that must be judged, and how many are tried for them.
const JUDGED: u32 = 2;
const TRIES: u32 = 10;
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
/// The watcher's pauses that could hide the server, and how long the `DELETE`
/// took.
static HOLES: AtomicU64 = AtomicU64::new(0);
static TOOK: AtomicU64 = AtomicU64::new(0);
/// When the server began on its caller's context, and how long after that the
/// `DELETE` ended.
static BEGAN: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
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
                BEGAN.store(clock(), SeqCst);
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

/// Watches the server's count: how long after now the server was last seen to
/// run, and how many pauses of this thread could have hidden it. Only `clock`
/// is called, which waits for no lock that a printing core holds.
fn watch() -> (u64, u64) {
    let from = clock();
    let (mut before, mut count, mut ran, mut holes) = (from, COUNT.load(SeqCst), 0, 0);
    loop {
        // The clock on both sides of the count: a pause of this thread between
        // any two of them is inside the time looked at.
        let asked = clock();
        let new = COUNT.load(SeqCst);
        let after = clock();
        if after - before > CLOSE_NS {
            if after - from >= SETTLE_NS {
                holes += 1;
            }
        } else if new != count {
            ran = after - from;
        }
        (before, count) = (asked, new);
        if after - from >= WATCH_NS {
            return (ran, holes);
        }
    }
}

/// On another core: deletes the reply object while the server spins.
extern "C" fn taker(_: usize) -> ! {
    let held = HELD.load(SeqCst);
    let _ = wait(held);
    let _ = wait_until(held, u64::MAX, clock() + 2 * SMALL_NS);
    let began = clock();
    let _ = delete(REPLY.load(SeqCst));
    if TURNS.load(SeqCst) == 0 {
        let ended = clock();
        TOOK.store(ended - began, SeqCst);
        LATE.store(ended - BEGAN.load(SeqCst), SeqCst);
        let (ran, holes) = watch();
        RAN.store(ran, SeqCst);
        HOLES.store(holes, SeqCst);
        STOP.store(1, SeqCst);
    }
    let _ = signal(DONE[TAKER].load(SeqCst));
    thread_exit()
}

/// A waiting call, taken, on a caller's context of `callers` in each period,
/// by a server whose own has `servers`; with `elsewhere`, the loan is taken
/// back by a thread on core 1. What `SEEN` then holds.
fn round(callers: u64, servers: u64, elsewhere: bool) -> Result<[u64; 4], Error> {
    for seen in &SEEN {
        seen.store(0, SeqCst);
    }
    for word in [&COUNT, &STOP, &RAN, &HOLES, &TOOK, &BEGAN, &LATE] {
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

/// Rounds in which the loan is taken back from another core, by a server with
/// `servers` of its own in each period, until `wanted` of them are judged: whether
/// each says what `runs_on` does, that the server ran on for longer than
/// `BOUND_NS` or did not. A round that saw it do so is
/// judged whatever else; one that did not is judged only if the watcher had no
/// pause that could have hidden it and the take-back was soon enough. False, and said why, if not.
fn taken_back(servers: u64, runs_on: bool, wanted: u32) -> Result<bool, Error> {
    let mut judged = 0;
    for _ in 0..TRIES {
        let [lent, after, _, used] = round(LARGE_NS, servers, true)?;
        let ran = RAN.load(SeqCst);
        let (holes, took) = (HOLES.load(SeqCst), TOOK.load(SeqCst));
        let late = LATE.load(SeqCst);
        let long = ran > BOUND_NS;
        let seen = long || holes == 0 && took <= DELETE_NS && late <= LATE_NS;
        // `u64::MAX`: the server could not read what it had used.
        let sound = lent != 0 && after == 0 && used >= LEAST_NS && used != u64::MAX;
        println!(
            "donation: the server was seen to run {} us after its loan was taken back; the watcher paused {holes} times, DELETE took {} us and ended {} us after the server began{}",
            ran / 1000,
            took / 1000,
            late / 1000,
            if seen { "" } else { ": not judged" }
        );
        if !sound || seen && long != runs_on {
            println!(
                "donation: WRONG, lent {lent}, the reply object then said {after}, the server ran {} us more and used {} us",
                ran / 1000,
                used / 1000
            );
            return Ok(false);
        }
        judged += u32::from(seen);
        if judged == wanted {
            return Ok(true);
        }
    }
    println!("donation: WRONG, only {judged} of {TRIES} rounds could be judged");
    Ok(false)
}

fn test() -> Result<(), Error> {
    use abi::reply::WITHDRAWN;
    // PROBE: both rounds, many times.
    for n in 0..40 {
        let [lent, after, used, _] = round(CALLER_NS, LARGE_NS, false)?;
        println!("donation: PROBE {n}: lent {lent}, said {after}, the caller used {} us", used / 1000);
        let [lent, after, _, used] = round(LARGE_NS, SMALL_NS, true)?;
        println!(
            "donation: PROBE {n}: taken back, lent {lent}, said {after}, ran {} us more, used {} us, {} pauses, DELETE {} us",
            RAN.load(SeqCst) / 1000, used / 1000, HOLES.load(SeqCst), TOOK.load(SeqCst) / 1000
        );
    }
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
    // the server's home used says it went on there, and how long it was still
    // seen to run that it was held to it.
    //
    // First the other way round: a server whose own budget is large runs on,
    // rightly, and must be seen to, or the rounds after it show nothing.
    if !taken_back(LARGE_NS, true, 1)? {
        return Ok(());
    }
    println!("donation: a server that runs on after its loan is taken back is seen to");
    if taken_back(SMALL_NS, false, JUDGED)? {
        println!("donation: a loan taken back from another core left the server on its own budget");
    }
    Ok(())
}

/// Runs the test and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        // The server of the round that failed may still be spinning.
        STOP.store(1, SeqCst);
        println!("donation: WRONG, {error:?}");
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS];
