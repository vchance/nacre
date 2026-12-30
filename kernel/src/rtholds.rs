//! Only in the report build `rt-report` (`docs/realtime-measurement.md`): the
//! longest times a core runs with interrupts masked, and so cannot switch
//! threads, with the system call or path each time began with.
//!
//! A core takes interrupts in three places: in a program, in `idle`, and in
//! `poll_interrupts` between the steps of a long call. A hold is the time from
//! leaving one of them to entering the next. Each is timed by its own core, on
//! its own counters, with no lock.
//!
//! The measuring program says when to record, by the lines it writes
//! (`CONTROL`), and the kernel then prints what it saw.

use core::fmt::Write;
use core::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

use nacre_core::scheduler::MAX_THREADS;

use crate::arch;

#[path = "../../report/src/hist.rs"]
mod hist;

/// Cores whose holds are kept.
const CORES: usize = 32;
/// Calls are numbered below this; a larger number is counted with the last.
const CALLS: usize = 80;
/// The labels of holds: a call from its entry, a call going on after it took
/// interrupts (`CALLS` on), and then these.
const TIMER: usize = 2 * CALLS;
const KICK: usize = TIMER + 1;
const DEVICE: usize = TIMER + 2;
const FAULT: usize = TIMER + 3;
const IDLE: usize = TIMER + 4;
const LABELS: usize = TIMER + 5;
/// The phases that are recorded: with no load, and with it.
const PHASES: usize = 2;
const PHASE_NAMES: [&str; PHASES] = ["idle", "load"];
/// Paths named in the report, a phase.
const WORST: usize = 8;

struct Path {
    most: AtomicU64,
    count: AtomicU64,
}

struct Phase {
    buckets: [AtomicU64; hist::BUCKETS],
    paths: [Path; LABELS],
    /// Holds longer than the L that admission assumes.
    over: AtomicU64,
    least: AtomicU64,
}

struct Core {
    /// When interrupts were masked, on the clock; 0 before the first time.
    since: AtomicU64,
    label: AtomicUsize,
    phases: [Phase; PHASES],
}

static HOLDS: [Core; CORES] = [const {
    Core {
        since: AtomicU64::new(0),
        label: AtomicUsize::new(IDLE),
        phases: [const {
            Phase {
                buckets: [const { AtomicU64::new(0) }; hist::BUCKETS],
                paths: [const { Path { most: AtomicU64::new(0), count: AtomicU64::new(0) } }; LABELS],
                over: AtomicU64::new(0),
                least: AtomicU64::new(u64::MAX),
            }
        }; PHASES],
    }
}; CORES];

/// The last call of each thread, by its slot: what it goes on with after
/// `poll_interrupts`.
static CALLED: [AtomicUsize; MAX_THREADS] = [const { AtomicUsize::new(CALLS - 1) }; MAX_THREADS];

/// 0 while nothing is recorded, else a phase and one.
static PHASE: AtomicUsize = AtomicUsize::new(0);
static PRINT: AtomicBool = AtomicBool::new(false);
/// Cores above `CORES` entered the kernel: their holds are not kept.
static UNKEPT: AtomicBool = AtomicBool::new(false);

/// A line a program wrote, seen as it passes the console.
pub fn control(line: &[u8]) {
    match line {
        b"rtr: phase idle" => PHASE.store(1, Release),
        b"rtr: phase load" => PHASE.store(2, Release),
        b"rtr: quiet" => PHASE.store(0, Release),
        b"rtr: stop" => {
            PHASE.store(0, Release);
            PRINT.store(true, Release);
        }
        _ => {}
    }
}

/// This core has masked interrupts.
fn masked(label: usize) {
    let core = arch::core_id();
    let Some(mine) = HOLDS.get(core) else {
        UNKEPT.store(true, Relaxed);
        return;
    };
    mine.label.store(label, Relaxed);
    mine.since.store(arch::now_ns().max(1), Relaxed);
}

/// This core is about to take interrupts again.
pub fn unmasking() {
    let phase = PHASE.load(Acquire);
    let Some(mine) = HOLDS.get(arch::core_id()) else {
        return;
    };
    let since = mine.since.swap(0, Relaxed);
    if phase == 0 || since == 0 {
        return;
    }
    let held = arch::now_ns().saturating_sub(since);
    let phase = &mine.phases[phase - 1];
    phase.buckets[hist::bucket(held)].fetch_add(1, Relaxed);
    let path = &phase.paths[mine.label.load(Relaxed)];
    path.count.fetch_add(1, Relaxed);
    path.most.fetch_max(held, Relaxed);
    phase.least.fetch_min(held, Relaxed);
    if held > nacre_core::scheduler::DEFAULT_HOLD_NS {
        phase.over.fetch_add(1, Relaxed);
    }
}

/// A program made system call `number`.
pub fn entered_call(number: u64) {
    masked(usize::try_from(number).map_or(CALLS - 1, |n| n.min(CALLS - 1)));
}

pub fn entered_timer() {
    masked(TIMER);
}

pub fn entered_kick() {
    masked(KICK);
}

pub fn entered_device() {
    masked(DEVICE);
}

pub fn entered_fault() {
    masked(FAULT);
}

/// `idle` returned.
pub fn woke() {
    masked(IDLE);
}

/// Thread slot `slot` made call `number`.
pub fn called(slot: usize, number: u64) {
    if let Some(last) = CALLED.get(slot) {
        last.store(usize::try_from(number).map_or(CALLS - 1, |n| n.min(CALLS - 1)), Relaxed);
    }
}

/// This core, between two steps of the call of the thread in `slot`, has taken
/// its interrupts and goes on.
pub fn going_on(slot: usize) {
    masked(CALLS + CALLED.get(slot).map_or(CALLS - 1, |c| c.load(Relaxed)));
}

/// A path's name.
struct Name(usize);

impl core::fmt::Display for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            TIMER => f.write_str("timer interrupt"),
            KICK => f.write_str("interrupt from another core"),
            DEVICE => f.write_str("device interrupt"),
            FAULT => f.write_str("fault"),
            IDLE => f.write_str("waking from idle"),
            label => {
                let number = (label % CALLS) as u64;
                match call_name(number) {
                    Some(name) => f.write_str(name)?,
                    None => write!(f, "call {number}")?,
                }
                if label >= CALLS {
                    f.write_str(" (a later step)")?;
                }
                Ok(())
            }
        }
    }
}

fn call_name(number: u64) -> Option<&'static str> {
    macro_rules! names {
        ($($name:ident)*) => {
            match number {
                $(abi::call::$name => Some(stringify!($name)),)*
                _ => None,
            }
        };
    }
    names!(WRITE EXIT SIGNAL WAIT MAP REVOKE ALLOCATE SPLIT CREATE DELETE DERIVE CLOCK CALL SEND RECEIVE REPLY
        REPLY_RECEIVE VERSION THREAD_CREATE THREAD_START THREAD_EXIT THREAD_STOP DOMAIN_CREATE DOMAIN_GIVE
        MAP_INTO DOMAIN_END DOMAIN_INFO DEVICE_MEMORY INTERRUPT_CREATE PORTS_CREATE INTERRUPT_BIND INTERRUPT_ACK
        FAULT_HANDLER DESTROY CONTEXT_SET CONTEXT_BIND DOMAIN_CEILING ENTROPY_READ ENTROPY_ADD TIME_READ
        TIME_SET CONTEXT_NOTIFY CONTEXT_INFO DOMAIN_NOTIFY CONSOLE_WRITE)
}

/// Microseconds, to a tenth.
struct Us(u64);

impl core::fmt::Display for Us {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.0 / 1000, self.0 / 100 % 10)
    }
}

/// Prints what was recorded, once, if the measuring program has asked. Called
/// where the core holds nothing.
pub fn print_if_asked() {
    if !PRINT.load(Relaxed) || !PRINT.swap(false, AcqRel) {
        return;
    }
    let mut out = arch::Console;
    let _ = writeln!(out, "rtr: == longest time a core could not switch threads, us (all cores) ==");
    for (p, name) in PHASE_NAMES.iter().enumerate() {
        let phases = || HOLDS.iter().map(move |core| &core.phases[p]);
        let count: u64 = phases().flat_map(|ph| &ph.buckets).map(|b| b.load(Relaxed)).sum();
        let most = phases().flat_map(|ph| &ph.paths).map(|path| path.most.load(Relaxed)).max().unwrap_or(0);
        let least = phases().map(|ph| ph.least.load(Relaxed)).min().unwrap_or(0);
        let over: u64 = phases().map(|ph| ph.over.load(Relaxed)).sum();
        let at = |per_mille| {
            let buckets = (0..hist::BUCKETS).map(|b| phases().map(|ph| ph.buckets[b].load(Relaxed)).sum());
            Us(hist::quantile(buckets, count, per_mille, most))
        };
        let _ = writeln!(
            out,
            "rtr: hold {name} all: n={count} min={} med={} p99={} p99.9={} max={}",
            Us(if count == 0 { 0 } else { least }),
            at(500),
            at(990),
            at(999),
            Us(most)
        );
        let _ = writeln!(
            out,
            "rtr: hold {name}: {over} of them over the assumed L of {} us",
            nacre_core::scheduler::DEFAULT_HOLD_NS / 1000
        );
        // The worst paths, each once, longest first.
        let path = |label: usize| {
            phases().fold((0u64, 0u64), |(most, count), ph| {
                (most.max(ph.paths[label].most.load(Relaxed)), count + ph.paths[label].count.load(Relaxed))
            })
        };
        let mut said = [false; LABELS];
        for _ in 0..WORST {
            let Some(label) = (0..LABELS)
                .filter(|&l| !said[l] && path(l).1 != 0)
                .max_by_key(|&l| path(l).0)
            else {
                break;
            };
            said[label] = true;
            let (most, count) = path(label);
            let _ = writeln!(out, "rtr: hold {name} path {}: max={} n={count}", Name(label), Us(most));
        }
        for (n, core) in HOLDS.iter().enumerate() {
            let paths = &core.phases[p].paths;
            if let Some(label) = (0..LABELS)
                .filter(|&l| paths[l].count.load(Relaxed) != 0)
                .max_by_key(|&l| paths[l].most.load(Relaxed))
            {
                let _ = writeln!(
                    out,
                    "rtr: hold {name} core {n}: max={} in {}",
                    Us(paths[label].most.load(Relaxed)),
                    Name(label)
                );
            }
        }
    }
    if UNKEPT.load(Relaxed) {
        let _ = writeln!(out, "rtr: hold: cores from {CORES} up are not recorded");
    }
    let _ = writeln!(out, "rtr: kernel end");
}
