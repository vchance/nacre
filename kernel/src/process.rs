//! The kernel's side of scheduling: what needs the hardware. Each core's run
//! loop, its queue of runnable processes, idle sleep, the timer slice, and the
//! page tables a core has active. The scheduling decisions themselves, the
//! system calls and the capabilities are `nacre_core::scheduler`, which reaches
//! this through `Host`.
//!
//! Each core has its own queue of runnable processes and its own lock, and an
//! idle core steals from the others. Preempting a process touches only its
//! core's queue. System calls still share one lock, since capabilities and
//! objects are shared; after a call that does not block, the core goes back
//! into the same process without queueing it.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::queue::RunQueues;
use nacre_core::scheduler::{After, Event, Host, MAX_PROCESSES, Run, WORDS};
use nacre_core::shootdown::Shootdown;
use nacre_core::sync::SpinLock;

use crate::arch::{self, Context, Trap};
use crate::machine::Hw;

pub use nacre_core::scheduler::Scheduler as Generic;

/// The scheduler, fixed to this machine.
pub type Scheduler = Generic<Hw>;

/// Per core queues of runnable processes, and how many cores hold one.
/// Idle cores sleep, and are woken by the queues' kick.
static QUEUES: RunQueues<Run<Context>, { arch::MAX_CORES }, MAX_PROCESSES> =
    RunQueues::new(arch::interrupt_core);
/// Per core: how often it woke from sleeping with nothing to do or something.
static WAKEUPS: [AtomicU64; arch::MAX_CORES] = [const { AtomicU64::new(0) }; arch::MAX_CORES];
/// Which core runs each process, and who must flush: see `Shootdown`.
static SHOOTDOWN: Shootdown<{ arch::MAX_CORES }, MAX_PROCESSES> = Shootdown::new();
/// Per process: every core it has run on, one bit each, and how often the
/// timer took the CPU from it.
static CORES: [AtomicU64; MAX_PROCESSES] = [const { AtomicU64::new(0) }; MAX_PROCESSES];
static PREEMPTIONS: [AtomicU64; MAX_PROCESSES] = [const { AtomicU64::new(0) }; MAX_PROCESSES];

/// Prints a set of cores as "0, 2".
struct Cores(u64);

impl fmt::Display for Cores {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for core in (0..64).filter(|core| self.0 & (1 << core) != 0) {
            write!(f, "{}{core}", if first { "" } else { ", " })?;
            first = false;
        }
        Ok(())
    }
}

/// Each core runs this until no process is left.
///
/// A core keeps a process's tables active while it runs the process and while
/// the kernel handles its system calls; there is no switch on entering the
/// kernel, which lives in the other half of the address space. Before it lets
/// a process go, to a queue or to wait, it drops the tables, so only the core
/// running a process can have its tables active, and a process's tables can be
/// freed once it is ended on its own core.
pub fn run_core(scheduler: &SpinLock<Scheduler>, core: usize) {
    let mut loaded: Option<usize> = None;
    let mut current: Option<Run<Context>> = None;
    loop {
        let run = match current.take().or_else(|| QUEUES.next(core)) {
            Some(run) => run,
            None => {
                // Announce, then look once more, so that whatever is queued
                // or ends after the announcement wakes this core: see
                // `RunQueues`. Interrupts are masked, so a wake-up that comes
                // before the sleep begins is still pending when it does.
                QUEUES.idle_enter(core);
                if let Some(run) = QUEUES.next(core) {
                    QUEUES.idle_leave(core);
                    run
                } else if finished(scheduler) {
                    QUEUES.idle_leave(core);
                    // The others sleep, and must see it too.
                    QUEUES.wake_all();
                    return;
                } else {
                    arch::disarm_slice();
                    arch::idle();
                    WAKEUPS[core].fetch_add(1, Relaxed);
                    QUEUES.idle_leave(core);
                    continue;
                }
            }
        };
        let Run {
            index,
            root,
            mut context,
        } = run;
        let stale = SHOOTDOWN.enter(core, index);
        CORES[index].fetch_or(1 << core, Relaxed);
        if loaded != Some(index) || stale {
            arch::paging::activate(root, tag(index), stale);
            loaded = Some(index);
        }
        arch::arm_slice();
        let trap = arch::run(&mut context);
        SHOOTDOWN.leave(core);
        if let Trap::Interrupt = trap {
            PREEMPTIONS[index].fetch_add(1, Relaxed);
            SHOOTDOWN.stopped(index);
            arch::paging::deactivate();
            loaded = None;
            // Back of its own queue, and the next piece of work, usually this
            // process again.
            current = QUEUES.requeue(
                core,
                Run {
                    index,
                    root,
                    context,
                },
            );
            continue;
        }
        let mut locked = scheduler.lock();
        let event = match trap {
            Trap::Interrupt => unreachable!("preemption is handled without the lock"),
            Trap::Fault(fault) => Event::Fault(fault),
            Trap::Syscall { number, args } => Event::Syscall { number, args },
        };
        match locked.finish(index, context, event, core) {
            After::Continue(context) => {
                current = Some(Run {
                    index,
                    root,
                    context,
                })
            }
            After::Stop => {
                // Under the lock: once it is let go, another core may run it,
                // or end it and free its tables.
                SHOOTDOWN.stopped(index);
                arch::paging::deactivate();
                loaded = None;
                drop(locked);
                QUEUES.done();
            }
        }
    }
}

/// Says how often each core woke and was interrupted by its timer, so a run
/// shows that idle cores sleep: they wake for work, not on a clock.
pub fn report_idle(console: &mut impl fmt::Write) {
    for core in 0..arch::MAX_CORES {
        let (wakeups, ticks) = (WAKEUPS[core].load(Relaxed), arch::ticks(core));
        if wakeups + ticks != 0 {
            let _ = writeln!(
                console,
                "core {core}: {wakeups} wake-ups from idle, {ticks} timer ticks"
            );
        }
    }
}

/// The tag a process's translations are cached under: never 0, the kernel's.
fn tag(index: usize) -> usize {
    index + 1
}

/// True once no process is left. If none can run, none runs and none is
/// queued, whatever still waits never continues, and is ended.
fn finished(scheduler: &SpinLock<Scheduler>) -> bool {
    if QUEUES.busy() != 0 {
        return false;
    }
    let mut locked = scheduler.lock();
    // Every queue locked, after the scheduler, as everywhere: nothing can be
    // queued or taken meanwhile.
    if !QUEUES.quiescent() {
        return false;
    }
    locked.end_all(format_args!(
        "stopped: waiting for something that cannot come"
    ));
    true
}

impl Host for Hw {
    type Context = Context;
    type Fault = crate::fault::Fault;
    const MAX_CORES: usize = arch::MAX_CORES;

    fn new_context(entry: usize, stack: usize, argument: usize) -> Context {
        Context::new(entry, stack, argument)
    }

    fn set_result(context: &mut Context, values: [u64; WORDS]) {
        context.set_result(values);
    }

    fn enqueue(core: usize, run: Run<Context>) {
        QUEUES.push(core, run);
    }

    fn output(text: &[u8]) {
        for &byte in text {
            let _ = arch::Console.write_char(char::from(byte));
        }
    }

    fn log(message: fmt::Arguments) {
        // A failed console write has nowhere to be reported.
        let _ = writeln!(arch::Console, "[kernel] {message}");
    }

    fn deactivate_paging() {
        arch::paging::deactivate();
    }

    fn unmapped(process: usize, current: Option<usize>) {
        SHOOTDOWN.shootdown(process, current, arch::interrupt_core);
    }

    fn started(index: usize) {
        SHOOTDOWN.reset(index);
        CORES[index].store(0, Relaxed);
        PREEMPTIONS[index].store(0, Relaxed);
    }

    fn exit_detail(index: usize, out: &mut dyn fmt::Write) -> fmt::Result {
        let preemptions = PREEMPTIONS[index].load(Relaxed);
        let cores = Cores(CORES[index].load(Relaxed));
        write!(out, "preempted {preemptions} times, ran on cores {cores}")
    }
}
