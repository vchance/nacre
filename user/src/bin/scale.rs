//! How much the kernel does on several cores at once against on one
//! (docs/locking.md, "Measuring, before and after"). Built into the kernel with
//! the `scale` feature, and started by the root task alone.
//!
//! Each case runs on 1, 2, 4 and 8 cores, as many as the machine has: a worker
//! thread pinned to each, at a real-time priority so that nothing else of this
//! program moves it, doing one operation over and over for a fixed time. Beside
//! every run an observer on core 0, above the workers, sleeps a millisecond at
//! a time, and notes how late it wakes and how long a round trip to a thread of
//! its own takes.
//!
//! With its parent's case 1 (a kernel built with the `bench` feature) it runs
//! the measurement cases instead (`bench.rs` beside this,
//! `docs/measurements-2026-12-19.md`).
//!
//! The same program is every part: its argument says which.
#![no_std]
#![no_main]

#[path = "scale/bench.rs"]
mod bench;

use user::mapping::{Addr, Spot};
use user::rights::{ALL, READ, SEND};
use user::spawn::{Give, Program, spawn_then};
use user::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, context_bind, context_set,
    create_context, create_endpoint, create_notification, create_reply, delete, derive, destroy,
    domain_ceiling, map, println, receive, reply, revoke, send, split, thread_create,
    thread_exit, thread_start, wait_until,
};

/// Slots the parent fills in a child.
const CONTROL: u64 = 0;
const IMAGE: u64 = 1;

/// The argument: the role, the case, how many threads, the core of the first
/// one, and the length of this image.
const PARENT: usize = 0;
const WORKER: usize = 1;
const OBSERVER: usize = 2;
const LEAF: usize = 3;
/// Of the measurement cases: a paging client, and a domain to be unmapped
/// from while its threads run.
const CLIENT: usize = 4;
const SPINNER: usize = 5;

const fn argument(role: usize, case: usize, threads: usize, core: usize, length: usize) -> usize {
    role | case << 4 | threads << 8 | core << 16 | length << 24
}

/// Cases.
const ALLOCATE_16: usize = 0;
const ALLOCATE_512: usize = 1;
const MAP: usize = 2;
const CHURN: usize = 3;
const SESSIONS: usize = 4;
const IPC: usize = 5;
/// The measurement cases.
const SPIN: usize = 6;
const NULL: usize = 7;
const PAGEIN: usize = 8;
const UNMAP: usize = 9;
const DELETE: usize = 10;

/// Loops of a `SPIN` step and calls of a `NULL` one: large enough that the
/// reading of the clock after each step is small beside them.
const SPINS: usize = 1000;
const NULLS: u64 = 256;

/// Messages between a child and the parent.
const READY: u32 = 1;
const GO: u32 = 2;
const DONE: u32 = 3;

/// The parent's is over both (`root.rs`), so that it lets every worker go
/// before any runs.
const WORKER_BADGE: u64 = 1;
const OBSERVER_BADGE: u64 = 2;
const WORKER_PRIORITY: u64 = 2;
const OBSERVER_PRIORITY: u64 = 5;
const CEILING: u64 = 10;

/// How long each run measures.
const DURATION: u64 = 200_000_000;
/// The most cores measured.
const MOST: usize = 8;
/// What a run's budget holds: each child's, and what they split from it.
const RUN_PAGES: usize = 14_000;
const WORKER_PAGES: usize = 1536;
const SHARED_PAGES: usize = 12_000;
const OBSERVER_PAGES: usize = 256;
const LEAF_PAGES: usize = 96;

const PAGE: usize = 4096;
/// Where things are mapped, one region a thread.
const IMAGE_AT: Spot = user::spot!(0x1_0000_0000, 4 << 30);
const STACKS: Spot = user::spot!(0x2_0000_0000, 4 << 30);
const WINDOWS: Spot = user::spot!(0x3_0000_0000, 4 << 30);
const SPACING: usize = 0x10_0000;
const STACK_PAGES: usize = 8;

user::program!(main);

fn main(argument: usize) {
    let role = argument & 0xf;
    let case = argument >> 4 & 0xf;
    let threads = argument >> 8 & 0xff;
    let core = argument >> 16 & 0xff;
    // The root task gives the parent the length alone.
    let length = argument >> 24;
    let done = match role {
        PARENT if case == 0 => parent(length),
        PARENT => bench::parent(length),
        CLIENT => bench::client(),
        SPINNER => bench::spinner(threads),
        WORKER => worker(case, threads, core, length),
        OBSERVER => observer(),
        _ => return,
    };
    if let Err(error) = done {
        println!("scale: WRONG, role {role} case {case}: {error:?}");
    }
}

/// A context of `priority` on `core`, paid for by this program's budget.
fn context(priority: u64, core: usize) -> Result<u64, Error> {
    let context = create_context(BUDGET)?;
    context_set(context, priority, core as u64)?;
    Ok(context)
}

/// How many cores there are, up to `MOST`: a context can be set to no other.
fn cores() -> Result<usize, Error> {
    let probe = create_context(BUDGET)?;
    let mut count = 1;
    while count < MOST && context_set(probe, WORKER_PRIORITY, count as u64) != Err(Error::Invalid)
    {
        count += 1;
    }
    delete(probe)?;
    Ok(count)
}

/// A new thread of this program's, on `core` at `priority`, running `entry`
/// with the stack that ends at `stack`.
fn start_thread(
    stack: usize,
    core: usize,
    priority: u64,
    entry: extern "C" fn(usize) -> !,
    argument: usize,
) -> Result<(), Error> {
    let thread = thread_create(BUDGET)?;
    context_bind(context(priority, core)?, thread)?;
    thread_start(thread, entry, stack, argument)?;
    delete(thread)
}

/// Memory for `count` threads' stacks, in one object, so that it takes one
/// slot of the table: the top of stack `n` is at `n + 1` stacks from the start.
fn stacks(count: usize) -> Result<impl Fn(usize) -> usize, Error> {
    let memory = allocate(count * STACK_PAGES)?;
    map(memory, STACKS.at(count * STACK_PAGES * PAGE))?;
    Ok(|n| STACKS.here() + (n + 1) * STACK_PAGES * PAGE)
}

/// Says this thread is ready, and returns when to stop: it waits for the time
/// to start before it returns.
fn ready() -> Result<u64, Error> {
    let go = call(CONTROL, &Message::new(READY, [0; 4]), 0, NEVER)?;
    let [start, duration, ..] = go.words;
    while clock() < start {}
    Ok(start + duration)
}

fn report(words: [u64; 4]) -> Result<(), Error> {
    call(CONTROL, &Message::new(DONE, words), 0, NEVER).map(drop)
}

/// A server on the endpoint and reply object in the two halves of `slots`:
/// answers every call, and takes what a send carries.
extern "C" fn server(slots: usize) -> ! {
    let (endpoint, answer) = ((slots & 0xffff) as u64, ((slots >> 16) & 0xffff) as u64);
    // Room for one capability, if this server is to take what a send carries.
    let accept = (slots >> 32) as u64;
    while let Ok(got) = receive(endpoint, answer, accept, NEVER) {
        // What a send carried is not kept: give its slot back (the sender
        // revokes it, so this may find it gone).
        for &slot in got.message.slots.iter().filter(|&&slot| slot != user::NO_SLOT) {
            let _ = delete(u64::from(slot));
        }
        if got.message.called() && reply(answer, &Message::new(0, [0; 4])).is_err() {
            break;
        }
    }
    thread_exit()
}

/// The image, mapped, for a worker that starts programs from it.
fn image(length: usize) -> Result<&'static [u8], Error> {
    map(IMAGE, IMAGE_AT.at(length))?;
    // SAFETY: the object holds this program's image, of this length, and was
    // just mapped readable at `IMAGE_AT`, where it stays.
    Ok(unsafe { core::slice::from_raw_parts(IMAGE_AT.here() as *const u8, length) })
}

/// What one thread of a worker needs for its case.
struct Task {
    case: usize,
    /// `MAP`: the memory. `SESSIONS` and `IPC`: the server's endpoint.
    object: u64,
    at: Addr,
    image: &'static [u8],
}

impl Task {
    /// Makes what thread `n`, on `core`, needs.
    fn new(
        case: usize,
        n: usize,
        core: usize,
        image: &'static [u8],
        mapped: u64,
        server_stack: usize,
    ) -> Result<Task, Error> {
        let object = match case {
            MAP => mapped,
            SESSIONS | IPC => {
                let endpoint = create_endpoint(BUDGET)?;
                let answer = create_reply(BUDGET)?;
                start_thread(
                    server_stack,
                    core,
                    WORKER_PRIORITY,
                    server,
                    (endpoint | answer << 16 | u64::from(case == SESSIONS) << 32) as usize,
                )?;
                endpoint
            }
            _ => 0,
        };
        Ok(Task {
            case,
            object,
            at: WINDOWS.part(n * SPACING, PAGE),
            image,
        })
    }

    fn step(&self) -> Result<(), Error> {
        match self.case {
            ALLOCATE_16 => delete(allocate(16)?),
            ALLOCATE_512 => delete(allocate(512)?),
            SPIN => {
                for n in 0..SPINS {
                    core::hint::black_box(n);
                }
                Ok(())
            }
            NULL => {
                for _ in 0..NULLS {
                    core::hint::black_box(user::version());
                }
                Ok(())
            }
            MAP => {
                // Mapped through a capability of its own, whose deletion
                // unmaps it.
                let through = derive(self.object, ALL, 0)?;
                map(through, self.at)?;
                delete(through)
            }
            CHURN => {
                user::spawn::quiet();
                let budget = split(BUDGET, LEAF_PAGES)?;
                let leaf = Program {
                    name: "leaf",
                    image: self.image,
                    argument: argument(LEAF, 0, 0, 0, 0) as u64,
                    capabilities: &[Give {
                        from: budget,
                        to: BUDGET,
                        rights: ALL,
                        badge: 0,
                    }],
                    starts_programs: false,
                };
                let started =
                    spawn_then(&leaf, budget, &mut |_| {}).map_err(|_| Error::Refused)?;
                destroy(budget)?;
                delete(started.thread)?;
                delete(started.child)?;
                delete(budget)
            }
            SESSIONS => {
                let session = derive(self.object, SEND, 1)?;
                let open = Message::new(0, [0; 4]).with_capabilities(&[session as u16], false);
                send(self.object, &open, NEVER)?;
                revoke(session)?;
                delete(session)
            }
            _ => call(self.object, &Message::new(0, [0; 4]), 0, NEVER).map(drop),
        }
    }

    /// Steps until the time to stop, and reports how many were made and how
    /// long they took.
    fn run(&self) -> Result<(), Error> {
        let stop = ready()?;
        let from = clock();
        let mut steps = 0;
        let each = if self.case == NULL { NULLS } else { 1 };
        loop {
            self.step()?;
            steps += each;
            let now = clock();
            if now >= stop {
                return report([steps, now - from, 0, 0]);
            }
        }
    }
}

/// What the other threads of a worker are given: the case, their number, core
/// and the length of the image.
extern "C" fn other(argument: usize) -> ! {
    let (case, n, core) = (argument >> 4 & 0xf, argument >> 8 & 0xff, argument >> 16 & 0xff);
    // The memory `MAP` maps is the first thread's, in a slot said here. The
    // cases that need a server run a thread a domain, so need no stack here.
    let mapped = (argument >> 24) as u64;
    let done = Task::new(case, n, core, &[], mapped, 0).and_then(|task| task.run());
    if let Err(error) = done {
        failed(case, n, error);
    }
    thread_exit()
}

/// Says that thread `n` could not go on, and tells the parent, which stops.
fn failed(case: usize, n: usize, error: Error) {
    println!("scale: WRONG, thread {n} case {case}: {error:?}");
    let _ = report([0, 0, FAILED, 0]);
}

/// The third word of a report that says nothing was measured.
const FAILED: u64 = 1;

fn worker(case: usize, threads: usize, core: usize, length: usize) -> Result<(), Error> {
    // For these `core` is not where the worker runs, which is core 0 or, for
    // page-ins, its own: `bench` says what they are given.
    match case {
        PAGEIN => return bench::pager(core, length),
        UNMAP => return bench::unmapper(threads, core, length),
        DELETE => return bench::deleter(threads),
        _ => {}
    }
    let image = if case == CHURN { image(length)? } else { &[] };
    let mapped = if case == MAP { allocate(1)? } else { 0 };
    // One stack for a server, then one for each thread but this.
    let stack = stacks(threads)?;
    let task = Task::new(case, 0, core, image, mapped, stack(0))?;
    for n in 1..threads {
        let what = argument(0, case, 0, core + n, mapped as usize) | n << 8;
        start_thread(stack(n), core + n, WORKER_PRIORITY, other, what)?;
    }
    if let Err(error) = task.run() {
        failed(case, 0, error);
    }
    // The parent destroys the budget, and this with it: the other threads may
    // still be running.
    thread_exit()
}

fn observer() -> Result<(), Error> {
    let endpoint = create_endpoint(BUDGET)?;
    let answer = create_reply(BUDGET)?;
    let never = create_notification(BUDGET)?;
    start_thread(
        stacks(1)?(0),
        0,
        OBSERVER_PRIORITY + 1,
        server,
        (endpoint | answer << 16) as usize,
    )?;
    let stop = ready()?;
    let (mut samples, mut late_total, mut late_most, mut trip_total) = (0, 0, 0, 0);
    while clock() < stop {
        let due = clock() + 1_000_000;
        match wait_until(never, u64::MAX, due) {
            Err(Error::TimedOut) => {}
            other => return other.map(drop),
        }
        let woke = clock();
        late_total += woke - due;
        late_most = late_most.max(woke - due);
        for _ in 0..4 {
            call(endpoint, &Message::new(0, [0; 4]), 0, NEVER)?;
        }
        trip_total += (clock() - woke) / 4;
        samples += 1;
    }
    let samples = samples.max(1);
    report([late_total / samples, late_most, trip_total / samples, samples])
}

/// What one run measured.
struct Measured {
    /// Operations a second, on all cores together.
    rate: u64,
    late: u64,
    worst: u64,
    trip: u64,
}

struct Parent {
    control: u64,
    image: &'static [u8],
    answers: [u64; MOST + 1],
    /// Contexts for the workers, one a core, and one for the observer, which
    /// each run's threads are bound to in turn.
    workers: [u64; MOST],
    observer: u64,
}

impl Parent {
    /// Starts a part of this program with `pages` of `run`'s budget, on the
    /// context `context`, calling this one with `badge`.
    fn start(
        &self,
        run: u64,
        pages: usize,
        what: usize,
        context: u64,
        badge: u64,
    ) -> Result<(), Error> {
        let budget = split(run, pages)?;
        let capabilities = [
            Give {
                from: self.control,
                to: CONTROL,
                rights: SEND,
                badge,
            },
            Give {
                from: IMAGE,
                to: IMAGE,
                rights: READ,
                badge: 0,
            },
            Give {
                from: budget,
                to: BUDGET,
                rights: ALL,
                badge: 0,
            },
        ];
        let program = Program {
            name: "scale",
            image: self.image,
            argument: what as u64,
            capabilities: &capabilities,
            // The workers of the churn case start their leaves.
            starts_programs: what & 0xf == WORKER && what >> 4 & 0xf == CHURN,
        };
        let mut ceiling = Ok(());
        let started = spawn_then(&program, budget, &mut |child| {
            ceiling = domain_ceiling(child, CEILING);
        })
        .map_err(|_| Error::Refused)?;
        ceiling?;
        context_bind(context, started.thread)?;
        delete(started.thread)?;
        delete(started.child)?;
        delete(budget)
    }

    /// Runs `case` on `cores` cores, with a domain and budget a core, or, if
    /// `shared`, one of each for a thread a core.
    fn run(&self, case: usize, cores: usize, shared: bool) -> Result<Measured, Error> {
        let run = split(BUDGET, RUN_PAGES)?;
        let length = self.image.len();
        let observer = argument(OBSERVER, 0, 0, 0, length);
        self.start(run, OBSERVER_PAGES, observer, self.observer, OBSERVER_BADGE)?;
        if shared {
            let what = argument(WORKER, case, cores, 0, length);
            self.start(run, SHARED_PAGES, what, self.workers[0], WORKER_BADGE)?;
        } else {
            for core in 0..cores {
                let what = argument(WORKER, case, 1, core, length);
                self.start(run, WORKER_PAGES, what, self.workers[core], WORKER_BADGE)?;
            }
        }
        let threads = cores + 1;
        // Every thread is ready before any is let go.
        for &answer in &self.answers[..threads] {
            let got = receive(self.control, answer, 0, NEVER)?;
            if got.message.label != READY {
                return Err(Error::Invalid);
            }
        }
        let start = clock() + 5_000_000;
        for &answer in &self.answers[..threads] {
            reply(answer, &Message::new(GO, [start, DURATION, 0, 0]))?;
        }
        let mut measured = Measured {
            rate: 0,
            late: 0,
            worst: 0,
            trip: 0,
        };
        let mut workers = 0;
        for _ in 0..threads {
            let got = receive(self.control, self.answers[0], 0, NEVER)?;
            let [a, b, c, _] = got.message.words;
            if got.badge != OBSERVER_BADGE && c == FAILED {
                return Err(Error::Invalid);
            }
            if got.badge == OBSERVER_BADGE {
                (measured.late, measured.worst, measured.trip) = (a, b, c);
            } else {
                measured.rate += a * 1_000_000_000 / b.max(1);
                workers += 1;
            }
            reply(self.answers[0], &Message::new(0, [0; 4]))?;
        }
        destroy(run)?;
        delete(run)?;
        if workers != cores {
            return Err(Error::Invalid);
        }
        Ok(measured)
    }
}

/// What the parent measures with, on a machine of the returned cores.
fn prepare(length: usize) -> Result<(Parent, usize), Error> {
    let image = image(length)?;
    let cores = cores()?;
    let mut workers = [0; MOST];
    for (core, slot) in workers.iter_mut().enumerate().take(cores) {
        *slot = context(WORKER_PRIORITY, core)?;
    }
    let mut answers = [0; MOST + 1];
    for answer in answers.iter_mut().take(cores + 1) {
        *answer = create_reply(BUDGET)?;
    }
    let parent = Parent {
        control: create_endpoint(BUDGET)?,
        image,
        answers,
        workers,
        observer: context(OBSERVER_PRIORITY, 0)?,
    };
    Ok((parent, cores))
}

fn parent(length: usize) -> Result<(), Error> {
    let (parent, cores) = prepare(length)?;
    println!("scale: {cores} cores measured, {} ms a run", DURATION / 1_000_000);
    let cases = [
        (ALLOCATE_16, "allocate 16 pages, own domain", false),
        (ALLOCATE_512, "allocate 512 pages, own domain", false),
        (MAP, "map and delete, own domain", false),
        (ALLOCATE_16, "allocate 16 pages, one domain", true),
        (ALLOCATE_512, "allocate 512 pages, one domain", true),
        (MAP, "map and delete, one domain", true),
        (CHURN, "create, start and destroy a domain", false),
        (SESSIONS, "derive, send and revoke a session", false),
        (IPC, "ipc round trip", false),
    ];
    for (case, name, shared) in cases {
        let mut one = 0;
        for count in [1, 2, 4, 8] {
            // Churn takes two domains a core, of the sixteen there are.
            let count = if case == CHURN { count.min(6) } else { count };
            if count > cores {
                break;
            }
            let m = parent.run(case, count, shared)?;
            let each = m.rate / count as u64;
            if count == 1 {
                one = each;
            }
            println!(
                "scale: {name}: {count} cores: {each} ops/s a core, {}% of one core; \
                 woke {} us late, at most {}; round trip {} ns",
                each * 100 / one.max(1),
                m.late / 1000,
                m.worst / 1000,
                m.trip
            );
        }
    }
    println!("scale: done");
    Ok(())
}

const _: () = assert!(user::mapping::apart(&[
    &[IMAGE_AT, STACKS, WINDOWS],
    bench::SPOTS,
    user::spawn::SPOTS,
]));
