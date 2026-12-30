//! The measurement cases (`docs/measurements-2026-12-19.md`): null calls and a
//! loop of user code beside them, page-ins through a pager, and unmapping
//! under threads that run on other cores. Each run is bracketed by marks, for
//! which the kernel prints its counters.

use user::mapping::Spot;
use super::*;
use user::pager::{self, Request};
use user::{map as map_memory, reply_receive, syscall, version};

/// Where samples, a region and a source of many mappings go.
const SAMPLES_AT: Spot = user::spot!(0x5_0000_0000, SAMPLE_PAGES * PAGE);
const REGION_AT: Spot = user::spot!(0x4_0000_0000, REGION_PAGES as usize * PAGE);
const MAPPINGS_AT: Spot = user::spot!(0x6_0000_0000, MAPPINGS * PAGE);
pub(super) const SPOTS: &[Spot] = &[SAMPLES_AT, REGION_AT, MAPPINGS_AT];
const SAMPLE_PAGES: usize = 16;
const SAMPLES: usize = SAMPLE_PAGES * PAGE / 8;
const REGION_PAGES: u64 = 512;
/// Pages a case of `UNMAP` maps and unmaps, by its number.
const SIZES: [u64; 3] = [1, 16, 512];
/// Mappings a `DELETE` removes at once: one hold's (`UNMAP_BATCH`).
const MAPPINGS: usize = 16;
/// Times the whole suite runs, the cases in turn, so that drift in the machine
/// falls on all alike. Under a hypervisor the runner alternates whole boots.
const ROUNDS: usize = if cfg!(target_arch = "x86_64") { 5 } else { 1 };
/// The pager's deadline for a fault, so that one is armed as in use.
const DEADLINE: u64 = 1_000_000_000;
/// What a client's plain calls ask.
const RESET: u32 = 4;
const SPINNER_PAGES: usize = 256;
const CLIENT_PAGES: usize = 256;

fn mark() {
    let _ = syscall(abi::bench::CALL, [abi::bench::MARK, 0, 0, 0]);
}

/// Times kept, to take percentiles of: the first `SAMPLES` of a run.
struct Samples {
    at: &'static mut [u64],
    used: usize,
}

impl Samples {
    fn new() -> Result<Samples, Error> {
        map_memory(allocate(SAMPLE_PAGES)?, SAMPLES_AT.at(SAMPLE_PAGES * PAGE))?;
        // SAFETY: the object of `SAMPLE_PAGES` pages was just mapped writable
        // at `SAMPLES_AT`, where nothing else is, and stays; this is the one
        // reference to it, and a program makes one `Samples`.
        let at = unsafe { core::slice::from_raw_parts_mut(SAMPLES_AT.here() as *mut u64, SAMPLES) };
        Ok(Samples { at, used: 0 })
    }

    fn add(&mut self, time: u64) {
        if let Some(slot) = self.at.get_mut(self.used) {
            *slot = time;
            self.used += 1;
        }
    }

    /// The median and the 99th percentile.
    fn percentiles(&mut self) -> (u64, u64) {
        let taken = &mut self.at[..self.used];
        taken.sort_unstable();
        let at = |percent: usize| taken.get(taken.len() * percent / 100).copied().unwrap_or(0);
        (at(50), at(99))
    }
}

/// A program of this image started from a worker on `core`, with `pages` of
/// its own and `endpoint` to call this one on: its domain, and the budget to
/// destroy before this worker ends. A domain that ends after the one that
/// gave it its share leaves that share lost (`docs/realtime.md` 7b).
fn start_child(
    what: usize,
    pages: usize,
    endpoint: u64,
    core: usize,
    case: usize,
    share: u64,
    length: usize,
) -> Result<(u64, u64), Error> {
    let budget = split(BUDGET, pages)?;
    let capabilities = [
        Give {
            from: endpoint,
            to: CONTROL,
            rights: SEND,
            badge: 3,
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
        image: image(length)?,
        argument: what as u64,
        capabilities: &capabilities,
        starts_programs: false,
    };
    let mut ceiling = Ok(());
    let started = spawn_then(&program, budget, &mut |child| {
        // This program sets, and pays for, the child's first context.
        let own = if core == usize::MAX { 0 } else { share_of(worker_time(case, core)) };
        ceiling = domain_share(child, CEILING, share.saturating_sub(own));
    })
    .map_err(|_| Error::Refused)?;
    ceiling?;
    // A child with no core is made and never runs. The context stays bound
    // while its capability is held.
    if core != usize::MAX {
        context_bind(context(BUDGET, worker_time(case, core))?, started.thread)?;
    }
    Ok((started.child, budget))
}

/// A region of `REGION_PAGES` pages in `child`, served from `source` through
/// `endpoint`.
fn region(child: u64, source: u64, endpoint: u64) -> Result<u64, Error> {
    let region = pager::create(
        child,
        REGION_AT.in_child(user::spawn::child_base(), REGION_PAGES as usize * PAGE),
        REGION_PAGES,
        abi::access::READ_WRITE,
        DEADLINE,
    )?;
    let through = derive(endpoint, SEND, 0)?;
    pager::attach(region, [Some(source), None], through, 1)?;
    Ok(region)
}

fn unmap_all(region: u64, pages: u64) -> Result<(), Error> {
    while !pager::unmap_step(region, 0, pages)? {}
    Ok(())
}

/// The worker of a page-in case, and the pager of its one client, both on
/// `core`: maps each page asked for, and unmaps them all when the client has
/// had every one.
pub fn pager(core: usize, length: usize) -> Result<(), Error> {
    let source = allocate(REGION_PAGES as usize)?;
    let endpoint = create_endpoint(BUDGET)?;
    let answer = create_reply(BUDGET)?;
    let what = argument(CLIENT, 0, 0, 0, 0);
    let share = abi::sched::SHARE_WHOLE / 3;
    let (child, paid) = start_child(what, CLIENT_PAGES, endpoint, core, PAGEIN, share, length)?;
    let region = region(child, source, endpoint)?;
    // The client's first call: it is ready to fault.
    let mut got = receive(endpoint, answer, 0, NEVER)?;
    let stop = ready()?;
    let mut next = Message::new(0, [stop, 0, 0, 0]);
    loop {
        got = reply_receive(endpoint, answer, &next, 0, NEVER)?;
        if let Some(request) = Request::of(&got.message) {
            pager::map(
                region,
                request.page,
                0,
                request.page,
                1,
                abi::access::READ_WRITE,
            )?;
            next = pager::retry();
            continue;
        }
        next = Message::new(0, [0; 4]);
        match got.message.label {
            RESET => unmap_all(region, REGION_PAGES)?,
            DONE => {
                reply(answer, &next)?;
                destroy(paid)?;
                report(got.message.words)?;
                thread_exit()
            }
            _ => return Err(Error::Invalid),
        }
    }
}

/// Faults on every page of the region in turn, timing each from the fault to
/// the resume (with one reading of the clock in it).
pub fn client() -> Result<(), Error> {
    let mut samples = Samples::new()?;
    let stop = call(CONTROL, &Message::new(READY, [0; 4]), 0, NEVER)?.words[0];
    let from = clock();
    let mut count = 0;
    loop {
        for page in 0..REGION_PAGES as usize {
            let at = (REGION_AT.here() + page * PAGE) as *mut u64;
            let before = clock();
            // SAFETY: the address is in the region the parent reserved for
            // this program's pager, where nothing else of this program's is;
            // the write faults until the pager has mapped a writable frame.
            unsafe { core::ptr::write_volatile(at, 1) };
            samples.add(clock() - before);
        }
        count += REGION_PAGES;
        call(CONTROL, &Message::new(RESET, [0; 4]), 0, NEVER)?;
        if clock() >= stop {
            break;
        }
    }
    let (median, high) = samples.percentiles();
    let words = [count, clock() - from, median, high];
    call(CONTROL, &Message::new(DONE, words), 0, NEVER)?;
    thread_exit()
}

/// A domain whose threads, on cores 1 to `threads`, run user code for ever,
/// once it has said that they started.
pub fn spinner(threads: usize) -> Result<(), Error> {
    // With none to run, the domain is still to be there: it waits for ever.
    if threads == 0 {
        let never = create_notification(BUDGET)?;
        wait_until(never, u64::MAX, NEVER)?;
    }
    let stack = stacks(threads)?;
    for n in 1..threads {
        start_thread(stack(n), worker_time(SPIN, 1 + n), spin, 0)?;
    }
    call(CONTROL, &Message::new(READY, [0; 4]), 0, NEVER)?;
    spin(0)
}

extern "C" fn spin(_: usize) -> ! {
    let mut n = 0u64;
    loop {
        n = core::hint::black_box(n.wrapping_add(1));
    }
}

/// The worker of an `UNMAP` case, on core 0: maps and unmaps in a region of
/// another domain, `cores - 1` of whose threads run meanwhile.
pub fn unmapper(cores: usize, size: usize, length: usize) -> Result<(), Error> {
    let pages = SIZES[size];
    let siblings = cores - 1;
    let source = allocate(REGION_PAGES as usize)?;
    let endpoint = create_endpoint(BUDGET)?;
    let answer = create_reply(BUDGET)?;
    let what = argument(SPINNER, 0, siblings, 0, 0);
    let core = if siblings == 0 { usize::MAX } else { 1 };
    let share = siblings as u64 * SHARE_A_CORE;
    let (child, paid) = start_child(what, SPINNER_PAGES, endpoint, core, UNMAP, share, length)?;
    if siblings != 0 {
        receive(endpoint, answer, 0, NEVER)?;
        reply(answer, &Message::new(0, [0; 4]))?;
    }
    let region = region(child, source, endpoint)?;
    let mut samples = Samples::new()?;
    let stop = ready()?;
    let from = clock();
    let mut count = 0;
    while clock() < stop {
        pager::map(region, 0, 0, 0, pages, abi::access::READ_WRITE)?;
        let before = clock();
        unmap_all(region, pages)?;
        samples.add(clock() - before);
        count += 1;
    }
    let elapsed = clock() - from;
    // With the threads still running, for the broadcast to reach (M6).
    if pages < REGION_PAGES {
        let _ = syscall(abi::bench::CALL, [abi::bench::TLBI, pages, 0, 0]);
    }
    let (median, high) = samples.percentiles();
    destroy(paid)?;
    report([count, elapsed, median, high])?;
    thread_exit()
}

/// The worker of a `DELETE` case, on core 0: maps one page `MAPPINGS` times
/// through a capability and deletes it, which removes them all, while
/// `cores - 1` threads of its own domain run on other cores.
pub fn deleter(cores: usize) -> Result<(), Error> {
    let memory = allocate(1)?;
    let mut samples = Samples::new()?;
    if cores > 1 {
        let stack = stacks(cores)?;
        for n in 1..cores {
            start_thread(stack(n), worker_time(SPIN, n), spin, 0)?;
        }
    }
    let stop = ready()?;
    let from = clock();
    let mut count = 0;
    while clock() < stop {
        let through = derive(memory, ALL, 0)?;
        for n in 0..MAPPINGS {
            map_memory(through, MAPPINGS_AT.part(n * PAGE, PAGE))?;
        }
        let before = clock();
        delete(through)?;
        samples.add(clock() - before);
        count += 1;
    }
    let elapsed = clock() - from;
    let (median, high) = samples.percentiles();
    report([count, elapsed, median, high])?;
    thread_exit()
}

/// How the workers of a run are laid out.
#[derive(Clone, Copy)]
enum Shape {
    /// A domain and budget a core, or one of each for a thread a core.
    Own,
    Shared,
    /// A domain and budget a core, each a pager and its client.
    Paging,
    /// One worker, whose case uses all the cores, with a size of its own.
    Single(usize),
}

/// What a run measured: operations a second on all cores, the worst of the
/// workers' percentiles, and what the observer saw.
#[derive(Default)]
struct Run {
    rate: u64,
    median: u64,
    high: u64,
    late: u64,
    worst: u64,
    trip: u64,
}

impl Parent {
    fn measure(&self, case: usize, cores: usize, shape: Shape, off: bool) -> Result<Run, Error> {
        let run = split(BUDGET, RUN_PAGES)?;
        let length = self.image.len();
        let observer = argument(OBSERVER, 0, 0, 0, length);
        let mut contexts = [NEVER; MOST + 1];
        let time = observer_time(OBSERVER_LEVEL);
        contexts[MOST] = self.start(run, OBSERVER_PAGES, observer, time, OBSERVER_SHARE, OBSERVER_BADGE)?;
        let workers = match shape {
            Shape::Own | Shape::Paging => cores,
            _ => 1,
        };
        for n in 0..workers {
            let (threads, core, pages) = match shape {
                Shape::Own => (1, n, WORKER_PAGES),
                Shape::Paging => (1, n, WORKER_PAGES),
                Shape::Shared => (cores, 0, SHARED_PAGES),
                Shape::Single(size) => (cores, size, SHARED_PAGES),
            };
            let what = argument(WORKER, case, threads, core, length);
            // Its own threads' share, and what it hands a child of its own:
            // a pager half of it, a case that uses every core all but one.
            let share = match shape {
                Shape::Single(_) => cores as u64 * SHARE_A_CORE,
                _ => threads as u64 * SHARE_A_CORE,
            };
            contexts[n] = self.start(run, pages, what, worker_time(case, n), share, WORKER_BADGE)?;
        }
        // Each thread of a shared worker says it is ready, and reports.
        let threads = match shape {
            Shape::Shared => cores,
            _ => workers,
        };
        for &answer in &self.answers[..threads + 1] {
            let got = receive(self.control, answer, 0, NEVER)?;
            if got.message.label != READY {
                return Err(Error::Invalid);
            }
        }
        mark();
        if off {
            syscall(abi::bench::CALL, [abi::bench::ENTER_OFF, 1, 0, 0])?;
        }
        let start = clock() + 5_000_000;
        for &answer in &self.answers[..threads + 1] {
            reply(answer, &Message::new(GO, [start, DURATION, 0, 0]))?;
        }
        let mut measured = Run::default();
        for _ in 0..threads + 1 {
            let got = receive(self.control, self.answers[0], 0, NEVER)?;
            let [a, b, c, d] = got.message.words;
            if got.badge == OBSERVER_BADGE {
                (measured.late, measured.worst, measured.trip) = (a, b, c);
            } else if c == FAILED && b == 0 {
                return Err(Error::Invalid);
            } else {
                measured.rate += a * 1_000_000_000 / b.max(1);
                measured.median = measured.median.max(c);
                measured.high = measured.high.max(d);
            }
            reply(self.answers[0], &Message::new(0, [0; 4]))?;
        }
        if off {
            syscall(abi::bench::CALL, [abi::bench::ENTER_OFF, 0, 0, 0])?;
        }
        mark();
        destroy(run)?;
        delete(run)?;
        for context in contexts.into_iter().filter(|&context| context != NEVER) {
            let _ = delete(context);
        }
        user::let_contexts_go(WORKER_PERIOD_NS)?;
        Ok(measured)
    }
}

pub fn parent(length: usize) -> Result<(), Error> {
    let (parent, cores) = prepare(length)?;
    let mut clock_cost = u64::MAX;
    for _ in 0..1000 {
        let before = clock();
        clock_cost = clock_cost.min(clock() - before);
    }
    let kernel = version();
    println!(
        "bench: {cores} cores, {} ms a run, ABI {}.{}, a reading of the clock {clock_cost} ns",
        DURATION / 1_000_000,
        kernel.major,
        kernel.minor
    );
    #[cfg(target_arch = "x86_64")]
    probe()?;
    for round in 0..ROUNDS {
        println!("bench: round {} of {ROUNDS}", round + 1);
        suite(&parent, cores, round)?;
    }
    let _ = syscall(abi::bench::CALL, [abi::bench::DONE, 0, 0, 0]);
    println!("scale: done");
    Ok(())
}

/// What this core does without the kernel, and what a call costs it, in
/// cycles of the time stamp counter, for the report a PC saves.
#[cfg(target_arch = "x86_64")]
fn probe() -> Result<(), Error> {
    fn cycles() -> u64 {
        // SAFETY: reads the time stamp counter, which programs may.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    fn median(mut each: impl FnMut()) -> u64 {
        let mut times = [0u64; 101];
        for time in &mut times {
            let from = cycles();
            each();
            *time = cycles() - from;
        }
        times.sort_unstable();
        times[50]
    }
    let give = |index: u64, value: u64| {
        user::syscall8(abi::bench::CALL, [abi::bench::PROBE, index, value, 0, 0, 0, 0, 0]);
    };
    let additions = median(|| {
        for n in 0..1000u64 {
            core::hint::black_box(n);
        }
    });
    let mut samples = Samples::new()?;
    let mut walk = || {
        for word in samples.at.iter_mut().step_by(8) {
            *word = core::hint::black_box(*word).wrapping_add(1);
        }
    };
    walk();
    let lines = median(&mut walk) / (SAMPLES / 8) as u64;
    give(0, additions);
    let version_call = median(|| {
        core::hint::black_box(version());
    });
    let clock_call = median(|| {
        core::hint::black_box(clock());
    });
    give(1, version_call);
    give(2, clock_call);
    give(3, lines);
    give(4, 0);
    give(6, 1);
    Ok(())
}

fn suite(parent: &Parent, cores: usize, round: usize) -> Result<(), Error> {
    let one = |name: &str, case, count: usize, shape, off| -> Result<(), Error> {
        println!("bench: begin {name} {count}");
        let m = parent.measure(case, count, shape, off)?;
        println!(
            "bench: end {name} {count} rate={} p50={} p99={} late={} worst={} trip={}",
            m.rate, m.median, m.high, m.late, m.worst, m.trip
        );
        if let Some(number) = abi::bench::CASES.iter().position(|&n| n == name) {
            let id = (number | count << 8 | round << 16) as u64;
            user::syscall8(
                abi::bench::CALL,
                [abi::bench::RECORD, id, m.rate, m.median, m.high, m.late, m.worst, m.trip],
            );
        }
        Ok(())
    };
    for count in [1, 2, 4, 8] {
        if count > cores {
            break;
        }
        one("spin-own", SPIN, count, Shape::Own, false)?;
        one("null-own", NULL, count, Shape::Own, false)?;
        one("null-shared", NULL, count, Shape::Shared, false)?;
        one("null-own-off", NULL, count, Shape::Own, true)?;
        one("null-shared-off", NULL, count, Shape::Shared, true)?;
    }
    // Two domains a core, of the sixteen there are.
    for count in [1, 2, 4, 6] {
        if count <= cores {
            one("pagein", PAGEIN, count, Shape::Paging, false)?;
        }
    }
    for count in [1, 2, 4, 8] {
        if count > cores {
            break;
        }
        for (size, name) in ["unmap-1", "unmap-16", "unmap-512"].into_iter().enumerate() {
            one(name, UNMAP, count, Shape::Single(size), false)?;
        }
        one("delete-16", DELETE, count, Shape::Single(0), false)?;
    }
    Ok(())
}
