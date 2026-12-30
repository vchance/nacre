//! The measuring program of the report build `rt-report`
//! (`docs/realtime-measurement.md`). It runs alone, before any driver is
//! started, and measures on every core how late a thread of the driver band runs after
//! its due time, and how long it takes to run after a thread of another core
//! signals it: first with nothing else to do, then with a best-effort thread
//! on every core doing the kernel's long operations.
//!
//! The kernel records its own longest times meanwhile, as told by the lines
//! `rtr: phase ...`, `rtr: quiet` and `rtr: stop`.
#![no_std]
#![no_main]

use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::{Relaxed, SeqCst};

use nacre_report::hist;
use user::mapping::Spot;
use user::rights::{ALL, SIGNAL};
use user::{
    BUDGET, Error, Message, NEVER, allocate, allocate_from, call, clock, context_bind, context_info,
    context_set_budget, create_context, create_endpoint, create_notification, create_reply, delete, derive, destroy,
    domain_create, domain_give, map, map_into, println, receive, reply, revoke, signal, split,
    thread_create, thread_exit, thread_start, wait_until,
};

/// The most cores measured: what 64 capability slots and 64 threads leave
/// room for.
const MOST: usize = 16;
/// Timed wake-ups on each core, and wake-ups from another core of each, a
/// condition.
const TIMER_SAMPLES: u64 = 20_000;
const WAKE_SAMPLES: u64 = 10_000;
/// A part that takes longer than this is cut short; the counts say so.
const PART_NS: u64 = 60_000_000_000;
/// A timed thread sleeps at least this, and up to `SPREAD_NS` longer, so that
/// it wakes at different points of what runs meanwhile.
const SLEEP_NS: u64 = 200_000;
const SPREAD_NS: u64 = 300_000;
/// How long a thread sleeps before it signals the next core, so that the
/// thread there is waiting when it does.
const GAP_NS: u64 = 100_000;
/// The measured threads run at the top of the driver band, each with a budget
/// far above what it uses, so that none waits for its next period; the report
/// counts those that did.
const LEVEL: u64 = abi::sched::LEVELS;
const BUDGET_NS: u64 = 5_000_000;
const PERIOD_NS: u64 = 20_000_000;

const PAGE: usize = 4096;
const STACK_PAGES: usize = 8;
/// A measuring thread and a load thread a core, and the server.
const THREADS: usize = 2 * MOST + 1;
const STACKS: Spot = user::spot!(0xa000_0000, 16 << 20);
/// Where each load thread maps what it allocates.
const LOADS: Spot = user::spot!(0xb000_0000, MOST * LOAD_SPAN);
const LOAD_SPAN: usize = 2 << 20;
const LOAD_PAGES: usize = 512;
/// The most of the load threads that hold an allocation at once: each is a
/// capability slot.
const ALLOCATING: u64 = 4;
const COPIES: usize = 4;

/// The two conditions and the two measurements.
const CONDITIONS: [&str; 2] = ["idle", "load"];
const KINDS: [&str; 2] = ["timer", "wake"];
const TIMER: usize = 0;
const WAKE: usize = 1;

struct Samples {
    buckets: [AtomicU64; hist::BUCKETS],
    least: AtomicU64,
    most: AtomicU64,
}

/// One thread writes each: the measuring thread of its core.
static SAMPLES: [[[Samples; MOST]; 2]; 2] = [const {
    [const {
        [const {
            Samples {
                buckets: [const { AtomicU64::new(0) }; hist::BUCKETS],
                least: AtomicU64::new(u64::MAX),
                most: AtomicU64::new(0),
            }
        }; MOST]
    }; 2]
}; 2];

static CORES: AtomicU64 = AtomicU64::new(1);
/// The part the measuring threads may go on to, and how many have arrived.
static GO: AtomicU64 = AtomicU64::new(0);
static ARRIVED: AtomicU64 = AtomicU64::new(0);
/// The ring of wake-ups: the hop that has been signalled and when, the last
/// hop there is, and when this part must end.
static TURN: AtomicU64 = AtomicU64::new(0);
static STAMP: AtomicU64 = AtomicU64::new(0);
static LAST: AtomicU64 = AtomicU64::new(0);
static END: AtomicU64 = AtomicU64::new(0);
/// Wake-ups read as earlier than their signal: the two cores' clocks differ.
static SKEWED: AtomicU64 = AtomicU64::new(0);
/// Timed waits that ended before their time.
static EARLY: AtomicU64 = AtomicU64::new(0);
/// The measuring threads' scheduling contexts.
static CONTEXT: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];

/// Capabilities: a notification of each measuring thread; one they say they
/// have arrived on; one nobody signals, to sleep on; what the load copies; and
/// its server's endpoint.
static NOTE: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];
static DONE: AtomicU64 = AtomicU64::new(0);
static QUIET: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static ENDPOINT: AtomicU64 = AtomicU64::new(0);
static REPLY: AtomicU64 = AtomicU64::new(0);

static STOP: AtomicU64 = AtomicU64::new(0);
static LOADS_GONE: AtomicU64 = AtomicU64::new(0);
static ROUNDS: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static HOLDING: AtomicU64 = AtomicU64::new(0);
/// Taken by the one load thread that is copying or tearing down.
static GATE: AtomicU64 = AtomicU64::new(0);

fn get(a: &AtomicU64) -> u64 {
    a.load(SeqCst)
}

fn record(condition: usize, kind: usize, core: usize, ns: u64) {
    let samples = &SAMPLES[condition][kind][core];
    samples.buckets[hist::bucket(ns)].fetch_add(1, Relaxed);
    samples.least.fetch_min(ns, Relaxed);
    samples.most.fetch_max(ns, Relaxed);
}

fn sleep(ns: u64) {
    let _ = wait_until(get(&QUIET), 0, clock().saturating_add(ns));
}

/// Waits until `ready`, woken by `note` or looking again after a while.
fn until(note: u64, ready: impl Fn() -> bool) {
    while !ready() {
        let _ = wait_until(note, 0, clock().saturating_add(100_000_000));
    }
}

/// A measuring thread says it is ready for `part` and waits for it.
fn arrive(core: usize, part: u64) {
    ARRIVED.fetch_add(1, SeqCst);
    let _ = signal(get(&DONE));
    until(get(&NOTE[core]), || get(&GO) >= part);
}

fn timer_part(core: usize, condition: usize) {
    let quiet = get(&QUIET);
    let end = clock() + PART_NS;
    for k in 0..TIMER_SAMPLES {
        let due = clock() + SLEEP_NS + (k * 37_003 + core as u64 * 11_000) % SPREAD_NS;
        let _ = wait_until(quiet, 0, due);
        let now = clock();
        if now < due {
            EARLY.fetch_add(1, Relaxed);
        }
        record(condition, TIMER, core, now.saturating_sub(due));
        if now >= end {
            break;
        }
    }
}

/// Signals the core after `core` that hop `hop` is its.
fn pass(core: usize, hop: u64) {
    let cores = get(&CORES) as usize;
    sleep(GAP_NS);
    TURN.store(hop, SeqCst);
    STAMP.store(clock(), SeqCst);
    let _ = signal(get(&NOTE[(core + 1) % cores]));
}

/// Hop `h` is received by core `h % cores` and sent by the one before it, one
/// at a time round the cores.
fn wake_part(core: usize, condition: usize) {
    let cores = get(&CORES);
    let note = get(&NOTE[core]);
    if core == 0 {
        pass(0, 1);
    }
    let mut hop = if core == 0 { cores } else { core as u64 };
    while hop <= get(&LAST) {
        while get(&TURN) != hop {
            if hop > get(&LAST) {
                return;
            }
            let _ = wait_until(note, 0, clock().saturating_add(100_000_000));
        }
        let now = clock();
        let sent = get(&STAMP);
        if now < sent {
            SKEWED.fetch_add(1, Relaxed);
        }
        record(condition, WAKE, core, now.saturating_sub(sent));
        // Out of time: one more round, so that every thread ends its wait.
        if now >= get(&END) && get(&LAST) > hop + cores {
            LAST.store(hop + cores, SeqCst);
        }
        if hop < get(&LAST) {
            pass(core, hop + 1);
        }
        hop += cores;
    }
}

extern "C" fn measurer(core: usize) -> ! {
    for condition in 0..CONDITIONS.len() {
        let part = 2 * condition as u64;
        arrive(core, part + 1);
        timer_part(core, condition);
        arrive(core, part + 2);
        if get(&CORES) > 1 {
            wake_part(core, condition);
        }
    }
    ARRIVED.fetch_add(1, SeqCst);
    let _ = signal(get(&DONE));
    thread_exit()
}

fn note(result: Result<(), Error>) {
    if result.is_err() {
        FAILED.fetch_add(1, SeqCst);
    }
}

/// A memory object of 2 MiB allocated, mapped and unmapped.
fn large(n: usize) -> Result<(), Error> {
    let memory = allocate(LOAD_PAGES)?;
    let mapped = map(memory, LOADS.part(n * LOAD_SPAN, LOAD_PAGES * PAGE));
    delete(memory)?;
    mapped
}

fn copies() -> Result<(), Error> {
    let source = get(&COPIED);
    let mut made = [0; COPIES];
    for slot in &mut made {
        *slot = derive(source, SIGNAL, 0)?;
    }
    let revoked = revoke(source).map(drop);
    for slot in made {
        let _ = delete(slot);
    }
    revoked
}

/// A budget, a domain in it with capabilities and memory mapped, and all of it
/// destroyed.
fn teardown() -> Result<(), Error> {
    let budget = split(BUDGET, 64)?;
    let child = domain_create(budget, "rtload")?;
    for there in 0..8 {
        domain_give(child, get(&COPIED), there, ALL, 0)?;
    }
    let memory = allocate_from(budget, 32)?;
    map_into(child, memory, LOADS.part(0, 32 * PAGE), abi::access::READ_WRITE)?;
    let destroyed = destroy(budget);
    let (a, b, c) = (delete(child), delete(memory), delete(budget));
    destroyed.map(drop).and(a).and(b).and(c)
}

/// A best-effort thread: the long operations, again and again.
extern "C" fn load(n: usize) -> ! {
    let mut round = 0u64;
    while get(&STOP) == 0 {
        if HOLDING.fetch_add(1, SeqCst) < ALLOCATING {
            note(large(n));
        }
        HOLDING.fetch_sub(1, SeqCst);
        if GATE.compare_exchange(0, 1, SeqCst, SeqCst).is_ok() {
            note(copies());
            if round.is_multiple_of(16) {
                note(teardown());
            }
            GATE.store(0, SeqCst);
        }
        for _ in 0..8 {
            note(call(get(&ENDPOINT), &Message::new(1, [0; 4]), 0, NEVER).map(drop));
        }
        if round.is_multiple_of(64) {
            println!("rtload: thread {n}, round {round}: a line of console output as a part of the load");
        }
        round += 1;
        ROUNDS.fetch_add(1, SeqCst);
    }
    LOADS_GONE.fetch_add(1, SeqCst);
    let _ = signal(get(&DONE));
    thread_exit()
}

extern "C" fn server(_: usize) -> ! {
    while receive(get(&ENDPOINT), get(&REPLY), 0, NEVER).is_ok() {
        if reply(get(&REPLY), &Message::new(0, [0; 4])).is_err() {
            break;
        }
    }
    thread_exit()
}

/// How many cores there are, counting no further than one past `MOST`: a
/// context can be set to no core that is not there.
fn cores() -> Result<usize, Error> {
    let probe = create_context(BUDGET)?;
    let mut count = 1;
    let there = |core| context_set_budget(probe, LEVEL, core, abi::sched::BUDGET_MIN_NS, PERIOD_NS);
    while count <= MOST && there(count as u64) != Err(Error::Invalid) {
        count += 1;
    }
    delete(probe)?;
    Ok(count)
}

/// Starts thread `n` of this program, on `core` at `LEVEL` if one is given,
/// else best effort on whichever core the kernel takes next. The context's
/// slot is kept: the level lasts as long as it does.
fn start(n: usize, core: Option<usize>, entry: extern "C" fn(usize) -> !, argument: usize) -> Result<(), Error> {
    let thread = thread_create(BUDGET)?;
    if let Some(core) = core {
        let context = create_context(BUDGET)?;
        context_set_budget(context, LEVEL, core as u64, BUDGET_NS, PERIOD_NS)?;
        CONTEXT[core].store(context, SeqCst);
        context_bind(context, thread)?;
    }
    thread_start(thread, entry, STACKS.here() + (n + 1) * STACK_PAGES * PAGE, argument)?;
    delete(thread)
}

/// Waits for every measuring thread to arrive for the `part`th time, then lets
/// them go on.
fn part(part: u64) {
    let wanted = part * get(&CORES);
    until(get(&DONE), || get(&ARRIVED) >= wanted);
    let cores = get(&CORES);
    // The ring of this part, if it is one.
    TURN.store(0, SeqCst);
    LAST.store(cores * WAKE_SAMPLES, SeqCst);
    END.store(clock() + PART_NS, SeqCst);
    GO.store(part, SeqCst);
    for note in NOTE.iter().take(cores as usize) {
        let _ = signal(note.load(SeqCst));
    }
}

/// Microseconds, to a tenth.
struct Us(u64);

impl core::fmt::Display for Us {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.0 / 1000, self.0 / 100 % 10)
    }
}

/// The line of the samples of `cores`, which `what` names.
fn line(what: core::fmt::Arguments<'_>, samples: &[Samples]) {
    let count: u64 = samples.iter().flat_map(|s| &s.buckets).map(|b| b.load(Relaxed)).sum();
    if count == 0 {
        println!("rtr: {what}: n=0");
        return;
    }
    let least = samples.iter().map(|s| s.least.load(Relaxed)).min().unwrap_or(0);
    let most = samples.iter().map(|s| s.most.load(Relaxed)).max().unwrap_or(0);
    let at = |per_mille| {
        let buckets = (0..hist::BUCKETS).map(|b| samples.iter().map(|s| s.buckets[b].load(Relaxed)).sum());
        Us(hist::quantile(buckets, count, per_mille, most))
    };
    println!(
        "rtr: {what}: n={count} min={} med={} p99={} p99.9={} max={}",
        Us(least),
        at(500),
        at(990),
        at(999),
        Us(most)
    );
}

/// The smallest difference of two readings of the clock, one after the other:
/// every figure holds one reading's cost.
fn clock_step() -> u64 {
    (0..1000)
        .map(|_| {
            let a = clock();
            clock() - a
        })
        .min()
        .unwrap_or(0)
}

fn measure() -> Result<(), Error> {
    let found = cores()?;
    let cores = found.min(MOST);
    CORES.store(cores as u64, SeqCst);
    let stacks = allocate(THREADS * STACK_PAGES)?;
    map(stacks, STACKS.at(THREADS * STACK_PAGES * PAGE))?;
    for note in NOTE.iter().take(cores) {
        note.store(create_notification(BUDGET)?, SeqCst);
    }
    for slot in [&DONE, &QUIET, &COPIED] {
        slot.store(create_notification(BUDGET)?, SeqCst);
    }
    ENDPOINT.store(create_endpoint(BUDGET)?, SeqCst);
    REPLY.store(create_reply(BUDGET)?, SeqCst);
    if found > MOST {
        println!("rtr: cores measured: the first {MOST}; there are more");
    } else {
        println!("rtr: cores measured: {cores} of {cores}");
    }
    println!(
        "rtr: threads measured: band level {LEVEL}, {} ms in {} ms; a clock reading costs at least {} us",
        BUDGET_NS / 1_000_000,
        PERIOD_NS / 1_000_000,
        Us(clock_step())
    );
    for core in 0..cores {
        start(core, Some(core), measurer, core)?;
    }
    println!("rtr: phase idle");
    part(1);
    part(2);
    // The measuring threads are done with the idle parts.
    until(get(&DONE), || get(&ARRIVED) >= 3 * cores as u64);
    println!("rtr: phase load");
    for n in 0..cores {
        start(MOST + n, None, load, n)?;
    }
    start(2 * MOST, None, server, 0)?;
    sleep(200_000_000);
    part(3);
    part(4);
    until(get(&DONE), || get(&ARRIVED) >= 5 * cores as u64);
    STOP.store(1, SeqCst);
    until(get(&DONE), || get(&LOADS_GONE) >= cores as u64);
    println!("rtr: quiet");
    for (kind, name) in KINDS.iter().enumerate() {
        if kind == TIMER {
            println!("rtr: == timer wake latency, us: from a thread's due time to its running ==");
        } else {
            println!("rtr: == wake on another core, us: from a signal on one core to the waiter running on another ==");
        }
        if kind == WAKE && cores == 1 {
            println!("rtr: wake: one core, not measured");
            continue;
        }
        for (condition, state) in CONDITIONS.iter().enumerate() {
            let samples = &SAMPLES[condition][kind][..cores];
            line(format_args!("{name} {state} all"), samples);
            for (core, one) in samples.chunks(1).enumerate() {
                line(format_args!("{name} {state} core {core}"), one);
            }
        }
    }
    // Zero, or the figures hold waits for a next period.
    let mut overruns = 0;
    for context in CONTEXT.iter().take(cores) {
        overruns += context_info(context.load(SeqCst))?.overruns;
    }
    println!("rtr: budgets the measured threads ran out of: {overruns}");
    println!("rtr: timed waits that ended early: {}", get(&EARLY));
    println!("rtr: wake-ups read as earlier than their signal: {}", get(&SKEWED));
    println!("rtr: load: {} rounds, {} calls failed", get(&ROUNDS), get(&FAILED));
    println!("rtr: program end");
    Ok(())
}

user::program!(main);

fn main(_: usize) {
    if let Err(error) = measure() {
        println!("rtr: the measurement stopped: {error:?}");
    }
    // The kernel now says what it recorded; then this program, and every
    // thread of it, ends.
    println!("rtr: stop");
    let never = create_notification(BUDGET).unwrap_or(0);
    let _ = wait_until(never, 0, clock().saturating_add(2_000_000_000));
}

const _: () = assert!(user::mapping::apart(&[&[STACKS, LOADS]]));
