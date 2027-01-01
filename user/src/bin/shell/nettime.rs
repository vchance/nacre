//! Network time in the shell (`docs/design-time.md` 4 and 5).
//!
//! A thread of the shell starts the `time` program, one round at a time, in the place `tls` has for its fetch, takes what it reports and
//! decides by `nacre_timerule::Guard` whether the clock is set. `time` holds no right to the clock: it has the network for two operators,
//! the generator and the clock to read, and one endpoint to this thread. The shell's own thread, the one that reads the console, never waits for
//! it: `date`, `date set` and `date auto` use the same state behind a lock.
//!
//! A round is put off, not failed, when no place is free, and it is ended when a `fetch https://` wants the place. Nothing here prints to
//! the terminal: the first results go to the kernel's log, once each.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

use abi::time::{EARLIEST, source};
use console::date::{Local, Stamp};
use nacre_net::grant::{Prefix, Range, Spec, role};
use nacre_timerule::wire::{self, Status, Why, job, label, slot};
use nacre_timerule::{BOUND_MOST, Clock, Guard, Report, Verdict};
use user::mapping::Spot;
use user::net::{Child, Grant};
use user::rights::{GRANT, READ, SEND, SPEND};
use user::spawn::{Give, Program, spawn_with};
use user::sync::Mutex;
use user::time::{self, Time};
use user::{BUDGET, Error, NEVER, allocate, clock, create_endpoint, create_notification, create_reply, delete, derive, destroy, domain_info, fault_handler, map, println, receive, reply, split, thread_create, thread_start, wait_until};

const NS: u64 = 1_000_000_000;
/// How far off a time a person typed may be.
const TYPED_NS: u64 = 60 * NS;
/// A round may take this long.
const ROUND_NS: u64 = 60 * NS;
/// What is asked again when a place was not free or a round was ended for a fetch.
const PUT_OFF_NS: u64 = 60 * NS;
/// When a round went well: an hour, and up to a tenth more or less.
const EVERY_NS: u64 = 3600 * NS;
/// The first pause after a round that did not go well, doubled each time, to a day.
const BACK_OFF_NS: u64 = 60 * NS;
const BACK_OFF_MOST: u64 = 86_400 * NS;
/// How often the thread looks whether it is to end a round.
const LOOK_NS: u64 = 200_000_000;
/// What `time` may have the kernel use for it: as `tls`.
const PAGES: usize = 512;

const STACK_PAGES: usize = 8;
const STACK: Spot = user::spot!(0x8002_0000, STACK_PAGES * 4096);
pub const SPOTS: &[Spot] = &[STACK];

/// The build's date, before which no network time is taken.
fn build() -> u64 {
    nacre_timerule::published(include_str!("../../../../third_party/ROOTS_DATE")).unwrap_or(EARLIEST)
}

/// What the owner said, as `.nacre/time-network` keeps it, and what is left of it in memory.
pub struct Named {
    pub on: bool,
    pub names: [String; 2],
    pub last: u64,
}

struct Shared {
    guard: Guard,
    given: bool,
    on: bool,
    names: [String; 2],
    /// Changes with the settings, so that a round already on knows.
    generation: u64,
    status: Option<Status>,
    /// The newest time two operators agreed on in this start, in seconds: the shell saves it as the floor of the next.
    agreed: u64,
    /// What the rule said of the last report that came, by `Verdict::code`.
    verdict: Option<u64>,
    /// Operators that asked us to stop, by bit.
    stopped: u8,
    /// How much less often each is asked, where it said `RATE`.
    rate: [u64; 2],
    /// When the next round is due, by the monotonic clock.
    next: u64,
    fails: u32,
    rounds: u64,
    said_asking: bool,
    said_set: bool,
    said_no: bool,
    /// The steps of the clock that this thread caused, so that `date` can say who moved it.
    agreed_set: bool,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
/// The notification the lock sleeps on, and the one the thread sleeps on (signalled when something changes).
static LOCK_NOTE: AtomicU64 = AtomicU64::new(0);
static SLEEP_NOTE: AtomicU64 = AtomicU64::new(0);
/// A round is on, and whether it is to end now.
static RUNNING: AtomicBool = AtomicBool::new(false);
static ABORT: AtomicBool = AtomicBool::new(false);
/// The clock's capability (`READ | WRITE`) and what `time` is started with.
static CLOCK: AtomicU64 = AtomicU64::new(0);
static FAULTS: AtomicU64 = AtomicU64::new(0);
static IMAGE: AtomicU64 = AtomicU64::new(0);
static IMAGE_LEN: AtomicU64 = AtomicU64::new(0);
static BADGE: AtomicU64 = AtomicU64::new(0);

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> Option<R> {
    let note = LOCK_NOTE.load(SeqCst);
    if note == 0 {
        return None;
    }
    SHARED.with(note, |shared| shared.as_mut().map(f))
}

/// Runs `f` with the lock that every setting of the clock takes (a round's report, `date set`, and the zone's correction), so that the
/// clock is read and set with nothing between. Where the thread of network time does not run, there is no one else to set it: `f` runs.
pub fn locked<R>(f: impl FnOnce() -> R) -> R {
    let mut f = Some(f);
    let mut got = None;
    let note = LOCK_NOTE.load(SeqCst);
    if note != 0 {
        SHARED.with(note, |_| {
            if let Some(f) = f.take() {
                got = Some(f());
            }
        });
    }
    match (got, f) {
        (Some(done), _) => done,
        (None, Some(f)) => f(),
        (None, None) => unreachable!(),
    }
}

fn wake() {
    let note = SLEEP_NOTE.load(SeqCst);
    if note != 0 {
        let _ = user::signal(note);
    }
}

/// Whether this shell can get the time from the network: the thread runs.
pub fn there() -> bool {
    LOCK_NOTE.load(SeqCst) != 0
}

/// Starts the thread. It asks nobody until [`give`] has the settings. `image` is the program, `faults` and `badge` say where its crash is
/// reported. Without it nothing is asked and all else is as it was.
pub fn start(image: &'static [u8], faults: u64, badge: u64) -> Result<(), Error> {
    let (lock, sleep) = (create_notification(BUDGET)?, create_notification(BUDGET)?);
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    IMAGE.store(image.as_ptr() as u64, SeqCst);
    IMAGE_LEN.store(image.len() as u64, SeqCst);
    FAULTS.store(faults, SeqCst);
    BADGE.store(badge, SeqCst);
    CLOCK.store(user::link::shell::CLOCK, SeqCst);
    SLEEP_NOTE.store(sleep, SeqCst);
    // The lock is there before the state is, and the state before anybody can ask for it.
    SHARED.with(lock, |shared| {
        *shared = Some(Shared {
            guard: Guard::new(build()),
            given: false,
            on: false,
            names: [String::new(), String::new()],
            generation: 0,
            status: None,
            agreed: 0,
            verdict: None,
            stopped: 0,
            rate: [1, 1],
            next: 0,
            fails: 0,
            rounds: 0,
            said_asking: false,
            said_set: false,
            said_no: false,
            agreed_set: false,
        })
    });
    LOCK_NOTE.store(lock, SeqCst);
    thread_start(thread, worker, STACK.here() + STACK_PAGES * 4096, sleep as usize)?;
    // It runs on; a slot is worth more than naming it.
    delete(thread)?;
    Ok(())
}

/// The settings are read (or there are none on the pool and the defaults hold): the thread may ask.
pub fn give(named: Named) {
    let now = clock();
    with(|shared| {
        shared.guard.saved(named.last.saturating_mul(NS));
        shared.given = true;
        shared.on = named.on && named.names.iter().all(|name| !name.is_empty());
        shared.names = named.names;
        shared.generation += 1;
        // What was said of another pair of servers, or before, is not said of these.
        shared.status = None;
        shared.verdict = None;
        shared.stopped = 0;
        shared.rate = [1, 1];
        shared.fails = 0;
        shared.next = now.saturating_add(2 * NS);
    });
    wake();
}

/// `date set`: the clock is set to `seconds` (UTC) as typed, and the rule starts again around it. `lower` says the person was told of
/// the saved floor and said yes. Where the time is below the floor and not `lower`: `Err(Some(floor seconds))`.
pub fn person_set(seconds: u64, zone: Option<i16>, lower: bool) -> Result<(), Option<u64>> {
    let clock_slot = CLOCK.load(SeqCst);
    with(|shared| {
        let wall = seconds.saturating_mul(NS);
        let floor = shared.guard.floor();
        if wall < floor && !lower {
            return Err(Some(floor / NS));
        }
        time::set_from(clock_slot, wall, source::SET, Some(TYPED_NS), zone).map_err(|_| None)?;
        shared.guard.person_set(wall, clock());
        shared.verdict = None;
        shared.agreed_set = false;
        if lower {
            // What was agreed before is no floor any more: `keep_last` must not write it back over the lowered one.
            shared.agreed = shared.agreed.min(seconds);
        }
        Ok(())
    })
    .unwrap_or(Err(None))
}

/// `date auto`: the network's time is taken next, whatever a person typed. False where this shell asks nobody.
pub fn auto() -> bool {
    let now = clock();
    let done = with(|shared| {
        shared.guard.auto();
        shared.verdict = None;
        shared.next = now;
        shared.fails = 0;
        shared.stopped = 0;
        true
    });
    wake();
    done.unwrap_or(false)
}

/// The floor in seconds, and the newest agreed time, if it is above `saved`: the shell saves it. `None` where the thread does not run.
pub fn floor_and_agreed(saved: u64) -> Option<(u64, Option<u64>)> {
    with(|shared| (shared.guard.floor() / NS, (shared.agreed > saved).then_some(shared.agreed)))
}

/// What `date` says of the network.
pub struct Snapshot {
    pub given: bool,
    pub on: bool,
    pub names: [String; 2],
    pub status: Option<Status>,
    pub verdict: Option<u64>,
    pub floor: u64,
    pub stopped: u8,
    pub rounds: u64,
    pub running: bool,
}

pub fn snapshot() -> Option<Snapshot> {
    with(|shared| Snapshot {
        given: shared.given,
        on: shared.on,
        names: shared.names.clone(),
        status: shared.status,
        verdict: shared.verdict,
        floor: shared.guard.floor() / NS,
        stopped: shared.stopped,
        rounds: shared.rounds,
        running: RUNNING.load(SeqCst),
    })
}

/// `fetch https://` wants the place: a round that is on is ended and done later. Waits for it to let go (it looks every 200 ms), for a
/// second at most.
pub fn make_room() {
    if !RUNNING.load(SeqCst) {
        return;
    }
    ABORT.store(true, SeqCst);
    let sleep = SLEEP_NOTE.load(SeqCst);
    let until = clock().saturating_add(NS);
    while RUNNING.load(SeqCst) && clock() < until {
        let _ = wait_until(sleep, 0, clock().saturating_add(20_000_000));
    }
}

/// The clock's nanoseconds, for the shell's own waits.
pub fn monotonic() -> u64 {
    clock()
}

/// Words for a status, with the operators' names.
fn say_who(out: &mut dyn Write, names: &[String; 2], which: u8) -> fmt::Result {
    write!(out, "{}", names[usize::from(which).min(1)])
}

fn why_words(why: Why) -> &'static str {
    match why {
        Why::Certificate => "its certificate is not one this system takes (the name, the dates, or who made it; check the time)",
        Why::OtherServer => "it named another server for the time, which is not followed",
        Why::OtherPort => "it named another port for the time, which is not followed",
        Why::NoNts => "it does not speak NTS",
        Why::Unreachable => "nothing came from it",
        Why::Protocol => "what it said cannot be",
    }
}

/// What `date` says of the network's time, in words. `zone` is the owner's.
pub fn describe(snapshot: &Snapshot, zone: Option<i16>, out: &mut dyn Write) -> fmt::Result {
    if snapshot.given && snapshot.names.iter().any(String::is_empty) {
        return writeln!(out, "network time: no time servers are named (date server A B)");
    }
    if !snapshot.given || !snapshot.on {
        return writeln!(out, "network time: off (date network on)");
    }
    let names = &snapshot.names;
    let (a, b) = (&names[0], &names[1]);
    if snapshot.verdict == Some(Verdict::BelowFloor.code()) {
        writeln!(out, "network time: the network's time is before {}, the newest time this system saved, so it is not used; date set a time before that and answer yes to lower it", Stamp(snapshot.floor))?;
    }
    match snapshot.status {
        None | Some(Status::NotAsked) => {
            if snapshot.rounds == 0 {
                writeln!(out, "network time: not asked yet ({a}, {b})")
            } else {
                writeln!(out, "network time: no answer yet ({a}, {b})")
            }
        }
        Some(Status::Asking) => writeln!(out, "network time: asking {a} and {b}"),
        Some(Status::Agreed { bound, seconds }) if snapshot.verdict == Some(Verdict::TooFar.code()) || snapshot.verdict == Some(Verdict::Walked.code()) => {
            writeln!(out, "network time: {a} and {b} agree: {}, within {} ms", Local(seconds, zone), bound.div_ceil(1_000_000))?;
            if snapshot.verdict == Some(Verdict::TooFar.code()) {
                writeln!(out, "the network's time is too far from what this system can believe, and was not used")
            } else {
                writeln!(out, "the network has already moved the clock as far as it may for now, so this time was not used (the clock was not moved); date auto takes it")
            }
        }
        Some(Status::Agreed { bound, seconds }) => {
            writeln!(out, "network time: {a} and {b} agree: {}, within {} ms", Local(seconds, zone), bound.div_ceil(1_000_000))?;
            if snapshot.verdict == Some(Verdict::TypedStays.code()) {
                writeln!(out, "the time you typed stays, as it differs from the network's by more than a few minutes; date auto takes the network's")?;
            } else if snapshot.verdict == Some(Verdict::TooLarge.code()) {
                writeln!(out, "the network's time differs from the clock by more than 1000 s and was not applied; date auto takes it")?;
            }
            Ok(())
        }
        Some(Status::OnlyOne(who)) => {
            write!(out, "network time: only ")?;
            say_who(out, names, who)?;
            writeln!(out, " answered; the other did not, so the first time waits for both")
        }
        Some(Status::Disagree { a: first, b: second }) => writeln!(
            out,
            "network time: the two disagree, so nothing moves: {a} says {}, {b} says {}",
            Local(first, zone),
            Local(second, zone)
        ),
        Some(Status::Slow { who, millis }) => {
            write!(out, "network time: the round trip to ")?;
            say_who(out, names, who)?;
            writeln!(out, " took {millis} ms, over 2 s: not used")
        }
        Some(Status::Refused { who, why }) => {
            write!(out, "network time: ")?;
            say_who(out, names, who)?;
            writeln!(out, " refused: {}", why_words(why))
        }
        Some(Status::Stopped(who)) => {
            write!(out, "network time: ")?;
            say_who(out, names, who)?;
            writeln!(out, " asked us to stop, and is not asked again until date auto or the next start")
        }
        Some(Status::Rate(who)) => {
            write!(out, "network time: ")?;
            say_who(out, names, who)?;
            writeln!(out, " asked us to come less often")
        }
    }
}

/// What the log says when nothing could be had: a few words, once.
fn reason(status: Option<Status>, names: &[String; 2]) -> String {
    let mut text = String::new();
    let _ = match status {
        None | Some(Status::NotAsked | Status::Asking) => write!(text, "no answer"),
        Some(Status::Agreed { .. }) => write!(text, "the clock was not moved"),
        Some(Status::OnlyOne(who)) => write!(text, "only {} answered", names[usize::from(who).min(1)]),
        Some(Status::Disagree { .. }) => write!(text, "the two operators disagree"),
        Some(Status::Slow { who, .. }) => write!(text, "{} was too slow", names[usize::from(who).min(1)]),
        Some(Status::Refused { who, why }) => write!(text, "{} refused: {}", names[usize::from(who).min(1)], why_words(why)),
        Some(Status::Stopped(who) | Status::Rate(who)) => write!(text, "{} asked us to stop or slow down", names[usize::from(who).min(1)]),
    };
    text
}

extern "C" fn worker(sleep: usize) -> ! {
    let sleep = sleep as u64;
    loop {
        let now = clock();
        let due = with(|shared| if shared.given && shared.on && shared.stopped != 3 { Some(shared.next) } else { None }).flatten();
        match due {
            Some(at) if at <= now => {
                ABORT.store(false, SeqCst);
                round();
            }
            Some(at) => {
                let _ = wait_until(sleep, 0, at.min(now.saturating_add(60 * NS)));
            }
            None => {
                let _ = wait_until(sleep, 0, NEVER);
            }
        }
    }
}

/// Everything a round holds, let go when it is dropped: the program's budget first (so it ends and the service resets what it had open),
/// then the grants it was given.
struct Round {
    root: Grant,
    children: Vec<Child>,
    budget: Option<u64>,
    domain: Option<u64>,
    held: Vec<u64>,
}

impl Drop for Round {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take() {
            let _ = destroy(budget);
            let _ = delete(budget);
        }
        for slot in self.held.drain(..).chain(self.domain.take()) {
            let _ = delete(slot);
        }
        for child in self.children.drain(..) {
            let _ = self.root.revoke(&child);
            let _ = delete(child.grant.endpoint);
        }
    }
}

enum Ended {
    /// `time` said it was done.
    Done,
    /// No place, no memory, no network: put off.
    PutOff,
    /// A fetch wanted the place, or the settings changed.
    Aborted,
    /// It ended, or said what makes no sense, or took too long.
    Failed,
}

/// One start at a time in the shell (`user/src/spawn.rs`: two threads of a program must not spawn at once: one window, one base and one
/// slide for the child started last). Held by the thread that spawns, from before the call to after it; the one of network time and the
/// shell's own (`run`, the helper of `tls`) take it by turns.
static STARTING: AtomicBool = AtomicBool::new(false);

pub struct Starting;

pub fn starting() -> Starting {
    while STARTING.compare_exchange(false, true, SeqCst, SeqCst).is_err() {
        core::hint::spin_loop();
    }
    Starting
}

impl Drop for Starting {
    fn drop(&mut self) {
        STARTING.store(false, SeqCst);
    }
}

fn round() {
    RUNNING.store(true, SeqCst);
    let ended = run_round();
    RUNNING.store(false, SeqCst);
    let now = clock();
    with(|shared| {
        shared.rounds += 1;
        // A round that ended with nothing said is not still asking.
        if matches!(shared.status, Some(Status::Asking)) {
            shared.status = None;
        }
        let good = matches!(shared.status, Some(Status::Agreed { .. }));
        match (ended, good) {
            (Ended::PutOff | Ended::Aborted, _) => shared.next = now.saturating_add(PUT_OFF_NS),
            (Ended::Done, true) => {
                shared.fails = 0;
                let slower = shared.rate[0].max(shared.rate[1]);
                let every = EVERY_NS.saturating_mul(slower);
                // Up to a tenth either way, from the low bits of the clock.
                let jitter = (now % (every / 5 + 1)).saturating_sub(every / 10);
                shared.next = now.saturating_add(every).saturating_add(jitter);
            }
            _ if matches!(shared.status, Some(Status::Rate(_))) => {
                // Asked to come less often: not sooner than the hourly pace, times what the operator said.
                shared.fails = 0;
                let slower = shared.rate[0].max(shared.rate[1]);
                shared.next = now.saturating_add(EVERY_NS.saturating_mul(slower));
            }
            _ => {
                shared.fails = shared.fails.saturating_add(1);
                let pause = BACK_OFF_NS.saturating_mul(1 << shared.fails.min(12).saturating_sub(1)).min(BACK_OFF_MOST);
                shared.next = now.saturating_add(pause);
                if !shared.said_no && !shared.said_set {
                    shared.said_no = true;
                    let why = reason(shared.status, &shared.names);
                    println!("time: no network time: {why}");
                }
            }
        }
    });
    wake();
}

fn run_round() -> Ended {
    let (image, faults, badge, clock_slot) = (IMAGE.load(SeqCst), FAULTS.load(SeqCst), BADGE.load(SeqCst), CLOCK.load(SeqCst));
    // SAFETY: `start` was given a `'static` slice and stored its address and length.
    let image: &'static [u8] = unsafe { core::slice::from_raw_parts(image as *const u8, IMAGE_LEN.load(SeqCst) as usize) };
    let Some((generation, names, stopped)) = with(|shared| (shared.generation, shared.names.clone(), shared.stopped)) else { return Ended::Failed };
    let mut round = Round { root: Grant::new(user::link::shell::NETWORK), children: Vec::new(), budget: None, domain: None, held: Vec::new() };
    let keys = Spec {
        roles: role::RESOLVE | role::CONNECT,
        remote: Prefix::ANY,
        remote_ports: Range { lo: 4460, hi: 4460 },
        local_ports: Range { lo: 1, hi: u16::MAX },
        sockets: 1,
        backlog: 0,
    };
    let packets = Spec {
        roles: role::UDP,
        remote: Prefix::ANY,
        remote_ports: Range { lo: 123, hi: 123 },
        local_ports: Range { lo: 1, hi: u16::MAX },
        sockets: 1,
        backlog: 0,
    };
    for spec in [keys, packets] {
        match round.root.derive(&spec) {
            Ok(child) => round.children.push(child),
            Err(_) => return Ended::PutOff,
        }
    }
    let Ok(wire_ep) = create_endpoint(BUDGET) else { return Ended::PutOff };
    round.held.push(wire_ep);
    let Ok(answer) = create_reply(BUDGET) else { return Ended::PutOff };
    round.held.push(answer);
    let Ok(call_wire) = derive(wire_ep, SEND, 0) else { return Ended::PutOff };
    round.held.push(call_wire);
    let Ok(budget) = split(BUDGET, PAGES) else { return Ended::PutOff };
    round.budget = Some(budget);
    let capabilities = [
        Give { from: budget, to: abi::BUDGET_SLOT as u64, rights: SPEND, badge: 0 },
        Give { from: call_wire, to: slot::WIRE, rights: SEND, badge: 0 },
        Give { from: user::link::shell::TLS_ENTROPY, to: slot::ENTROPY, rights: READ, badge: 0 },
        Give { from: clock_slot, to: slot::CLOCK, rights: READ, badge: 0 },
        Give { from: round.children[0].grant.endpoint, to: slot::KEY_GRANT, rights: SEND | GRANT, badge: 0 },
        Give { from: round.children[1].grant.endpoint, to: slot::TIME_GRANT, rights: SEND | GRANT, badge: 0 },
    ];
    let program = Program { name: "time", image, argument: 1, capabilities: &capabilities, starts_programs: false };
    let only = starting();
    let started = spawn_with(&program, budget, nacre_tlswire::STACK_PAGES, &mut |child| {
        if let Err(error) = fault_handler(child, faults, badge) {
            println!("shell: WRONG, could not handle the faults of time: {error:?}");
        }
    });
    drop(only);
    match started {
        Ok(spawned) => {
            let _ = delete(spawned.thread);
            round.domain = Some(spawned.child);
        }
        Err(user::spawn::Failure::Call(e)) if matches!(e.error, Error::OutOfMemory | Error::Full) => return Ended::PutOff,
        Err(_) => return Ended::Failed,
    }
    with(|shared| {
        shared.status = Some(Status::Asking);
        if !shared.said_asking {
            shared.said_asking = true;
            println!("time: asking {}, {}", shared.names[0], shared.names[1]);
        }
    });
    serve(&round, wire_ep, answer, generation, &names, stopped)
}

fn ended(domain: u64) -> bool {
    domain_info(domain).map_or(true, |info| info.state == abi::domain::state::ENDED)
}

/// Answers the program's calls until it says it is done. What it says is checked; a word that is not one ends the round.
fn serve(round: &Round, endpoint: u64, answer: u64, generation: u64, names: &[String; 2], stopped: u8) -> Ended {
    let until = clock().saturating_add(ROUND_NS);
    let ok = |words: [u64; 4]| reply(answer, &user::Message::new(wire::answer::OK, words));
    let refuse = || {
        let _ = reply(answer, &user::Message::new(wire::answer::REFUSED, [0; 4]));
        Ended::Failed
    };
    loop {
        if ABORT.load(SeqCst) || with(|shared| shared.generation != generation).unwrap_or(true) {
            return Ended::Aborted;
        }
        let now = clock();
        if now >= until {
            return Ended::Failed;
        }
        let received = match receive(endpoint, answer, 0, now.saturating_add(LOOK_NS).min(until)) {
            Ok(received) => received,
            Err(Error::TimedOut) => {
                if round.domain.is_none_or(ended) {
                    return Ended::Failed;
                }
                continue;
            }
            Err(_) => return Ended::Failed,
        };
        let message = received.message;
        if !message.called() {
            continue;
        }
        let sent = match message.label {
            job::INFO => ok(wire::pack_info([names[0].len(), names[1].len()], stopped)),
            job::NAME => {
                let [which, index, ..] = message.words;
                let Some(name) = names.get(which as usize) else { return refuse() };
                let Ok(index) = usize::try_from(index) else { return refuse() };
                let [a, b, c] = wire::pack_chunk(name.as_bytes(), index);
                ok([a, b, c, 0])
            }
            job::STATUS => {
                let Some(status) = Status::unpack(message.words) else { return refuse() };
                note_status(status);
                ok([0; 4])
            }
            job::REPORT => {
                let Some(now) = time::now(CLOCK.load(SeqCst)).ok() else { return refuse() };
                let Some(report) = Report::unpack(u64::from(job::REPORT), message.words, now.monotonic, EARLIEST, 1 << 63) else { return refuse() };
                apply(report);
                ok([0; 4])
            }
            job::DONE => {
                let _ = ok([0; 4]);
                return Ended::Done;
            }
            _ => return refuse(),
        };
        if sent.is_err() {
            return Ended::Failed;
        }
    }
}

fn note_status(status: Status) {
    with(|shared| {
        match status {
            Status::Stopped(who) => shared.stopped |= 1 << who,
            Status::Rate(who) => {
                let slot = &mut shared.rate[usize::from(who)];
                *slot = (*slot * 2).min(24);
            }
            _ => {}
        }
        // What is said last about the round holds; an agreed time is not overwritten by the operators' words of the same round.
        if !matches!(shared.status, Some(Status::Agreed { .. })) || matches!(status, Status::Agreed { .. }) || shared.rounds > 0 {
            shared.status = Some(status);
        }
    });
}

fn the_clock(now: Option<Time>) -> Clock {
    match now {
        None => Clock::None,
        Some(t) if t.source == source::NETWORK => Clock::Network { now: t.wall, bound: t.bound.unwrap_or(BOUND_MOST) },
        Some(t) if t.source == source::SET => Clock::Typed(t.wall),
        Some(t) => Clock::Unproven(t.wall),
    }
}

/// What the rule says of a report, and the clock set if it says so. The rule's memory is changed only by a report it took, or
/// that it did not take for the rule's own reasons: a clock that could not be set uses up nothing.
fn apply(report: Report) {
    let clock_slot = CLOCK.load(SeqCst);
    with(|shared| {
        let before = time::now(clock_slot).ok();
        let steps = before.map(|t| t.steps);
        let mut trial = shared.guard;
        let verdict = trial.report(the_clock(before), report, before.map_or_else(clock, |t| t.monotonic));
        shared.verdict = Some(verdict.code());
        if let Verdict::Set { time: wall, bound } = verdict {
            // Something else set the clock since it was read: the decision was made on another clock.
            if time::now(clock_slot).ok().map(|t| t.steps) != steps {
                return;
            }
            if time::set_from(clock_slot, wall, source::NETWORK, Some(bound), None).is_err() {
                return;
            }
            shared.agreed_set = true;
            if !report.is_alone() {
                shared.agreed = shared.agreed.max(wall / NS);
                shared.guard.saved(wall);
            }
            if !shared.said_set {
                shared.said_set = true;
                println!("time: set from the network, within {} ms", bound.div_ceil(1_000_000));
            }
        }
        shared.guard = trial;
    });
}
