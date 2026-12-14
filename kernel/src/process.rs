//! The kernel's side of scheduling: what needs the hardware. Each core's run
//! loop, its queue of runnable threads, idle sleep, the timer slice, and the
//! page tables a core has active. The scheduling decisions themselves, the
//! system calls and the capabilities are `nacre_core::scheduler`, which reaches
//! this through `Host`.
//!
//! Each core has its own queue of runnable threads and its own lock, and an
//! idle core steals from the others. Preempting a thread touches only its
//! core's queue. The scheduler has no one lock for the system calls on the IPC
//! path: each takes the locks of the objects it names (see `docs/ipc.md`
//! section 4.13), so calls on different endpoints and notifications do not wait
//! for each other, and what is not on that path takes the scheduler's global
//! lock. After a call that does not block, the core goes back into the same
//! thread without queueing it.
//!
//! A call that blocks its thread leaves it with the object it waits on. Whoever
//! wakes it may be another core, at once; so the core that blocked it first
//! switches away from its page tables, and only then `park`s it, which hands it
//! back if it was woken meanwhile and otherwise lets the waker queue it.
//!
//! Each core also has a queue of deadlines, for the threads that blocked on
//! it with one. Its timer is set before every run to the earlier of the end of
//! the slice and the first deadline, and before every sleep to the first
//! deadline, so that an idle core wakes for a deadline though nothing else
//! would wake it. When one has come, the core takes its entries off its queue
//! and, under the lock of the object each waits on, wakes whoever still waits
//! for them.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::metrics::CoreMetrics;
use nacre_core::queue::RunQueues;
use nacre_core::scheduler::{
    After, Event, FaultReport, Host, MAX_DOMAINS, MAX_THREADS, Run, ThreadId, WORDS,
};
use nacre_core::shootdown::Shootdown;
use nacre_core::timer::{Entry, Timers};

use crate::arch::{self, Context, Trap};
use crate::irq;
use crate::machine::Hw;

pub use nacre_core::scheduler::Scheduler as Generic;

/// The scheduler, fixed to this machine.
pub type Scheduler = Generic<Hw>;

/// Per core queues of runnable threads, and how many cores hold one. An entry
/// is only a thread's name; its registers stay in its record in the scheduler
/// until the core that takes the entry is given them (`Scheduler::admit`, which
/// says why no context is then run or overwritten while another core uses it).
/// Idle cores sleep, and are woken by the queues' kick.
///
/// A queue has room for a thread each, and for one more entry per core: a
/// thread that ends while a core is about to queue it leaves that entry, which
/// the scheduler's `admit` refuses when it is taken, and a core has at most one
/// thread in that moment.
static QUEUES: RunQueues<ThreadId, { arch::MAX_CORES }, { MAX_THREADS + arch::MAX_CORES }> =
    RunQueues::new(kick_core);
/// Per core: the deadlines of the threads that blocked on it.
static TIMERS: Timers<{ arch::MAX_CORES }, MAX_THREADS> = Timers::new();
/// How long a thread runs before the timer takes the CPU from it, if any
/// other thread could use it, in nanoseconds.
const SLICE: u64 = arch::TIME_SLICE_US * 1_000;
/// Per core: how often it woke from sleeping with nothing to do or something.
static WAKEUPS: [AtomicU64; arch::MAX_CORES] = [const { AtomicU64::new(0) }; arch::MAX_CORES];
/// Which cores run each domain, and who must flush: see `Shootdown`.
static SHOOTDOWN: Shootdown<{ arch::MAX_CORES }, MAX_DOMAINS> = Shootdown::new();
/// What each core counts about itself: time idle, interrupts, kicks and
/// shootdowns. What is counted about threads and domains, and the CPU time
/// charged to them, is in the scheduler (`Scheduler::metrics`).
static CORE_METRICS: CoreMetrics = CoreMetrics::new();

/// Interrupts `core`, so that it looks at its queue, and counts it as a kick
/// by the core that does it.
fn kick_core(core: usize) {
    CORE_METRICS.kick(arch::core_id());
    arch::interrupt_core(core);
}

/// The next thread to run from the queues, or none: an entry of a thread that
/// ended while it was queued is dropped (`Scheduler::admit`).
fn take(scheduler: &Scheduler, core: usize) -> Option<Run<Context>> {
    while let Some(id) = QUEUES.next(core) {
        if let Some(run) = scheduler.admit(id, core) {
            return Some(run);
        }
        QUEUES.done();
    }
    None
}

/// Puts thread `id`, which this core held and has given back to the scheduler
/// (`Scheduler::let_go`), on the back of its queue, and takes the next piece
/// of work: usually the same thread again.
fn requeue(scheduler: &Scheduler, core: usize, id: ThreadId) -> Option<Run<Context>> {
    let mut next = QUEUES.requeue(core, id);
    while let Some(id) = next {
        if let Some(run) = scheduler.admit(id, core) {
            return Some(run);
        }
        QUEUES.done();
        next = QUEUES.next(core);
    }
    None
}

/// Each core runs this until no thread is left.
///
/// CPU time is exact, not sampled: `since` is the moment up to which the thread
/// the core holds has been charged. It is set when the core takes a thread up,
/// moved on to the time of every trap (so the time a call takes in the kernel
/// is charged to the thread that made it, at the next trap or when it is
/// let go), and cleared when the core lets the thread go. The clock is
/// `arch::now_ns`, the one deadlines use (the cycle counter, scaled), read once
/// per trap and once more if the thread is let go after a call.
///
/// A core keeps a domain's tables active while it runs one of its threads and
/// while the kernel handles their system calls; there is no switch on entering
/// the kernel, which lives in the other half of the address space. Before it
/// lets a thread go, to a queue or to wait, it drops the tables, so only the
/// core running a domain can have its tables active, and a domain's tables can
/// be freed once it is ended on its own core.
pub fn run_core(scheduler: &Scheduler, core: usize) {
    // The domain whose tables are active.
    let mut loaded: Option<usize> = None;
    let mut current: Option<Run<Context>> = None;
    // When the slice now running ends, on the clock. A slice starts when a
    // core with nothing to run is given something, and is not restarted at
    // each system call, so a thread that makes them cannot keep the CPU by it.
    let mut slice_end: Option<u64> = None;
    // The time the core's timer is set for, if it is known.
    let mut armed: Option<u64> = None;
    // A thread that blocked and handed the CPU straight to its partner, and
    // is not parked yet: that waits until the partner's tables are active.
    let mut switched_from: Option<ThreadId> = None;
    // Up to when the thread this core holds has been charged CPU time.
    let mut since: Option<u64> = None;
    let metrics = scheduler.metrics();
    loop {
        // After a direct switch nothing else is looked at: the next thread
        // is the partner, the queues are as they were, and no timer changed.
        if switched_from.is_none() {
            // A device interrupt taken while this core slept.
            deliver(scheduler, core);
        }
        if switched_from.is_none() && expire(scheduler, core) {
            // Something woke: it may run before what is running continues.
            if let Some(run) = current.take() {
                // It is let go, and taken up again if nothing else runs.
                if let Some(from) = since.take() {
                    let now = arch::now_ns();
                    metrics.cpu(core, run.id(), run.domain, now.saturating_sub(from));
                }
                // It may be run elsewhere once queued, so its tables go first.
                if loaded.take().is_some() {
                    SHOOTDOWN.stopped(core, run.domain);
                    arch::paging::deactivate();
                }
                let id = run.id();
                current = if scheduler.let_go(run) {
                    requeue(scheduler, core, id)
                } else {
                    // It was ending, and is ended.
                    QUEUES.done();
                    None
                };
            }
        }
        let run = match current.take().or_else(|| take(scheduler, core)) {
            Some(run) => run,
            None => {
                // Announce, then look once more, so that whatever is queued
                // or ends after the announcement wakes this core: see
                // `RunQueues`. Interrupts are masked, so a wake-up that comes
                // before the sleep begins is still pending when it does.
                QUEUES.idle_enter(core);
                if let Some(run) = take(scheduler, core) {
                    QUEUES.idle_leave(core);
                    run
                } else if finished(scheduler) {
                    QUEUES.idle_leave(core);
                    // The others sleep, and must see it too.
                    QUEUES.wake_all();
                    return;
                } else {
                    // Nothing runs, so no slice; but wake for a deadline.
                    slice_end = None;
                    match TIMERS.earliest(core) {
                        Some(due) => arch::arm_timer(due),
                        None => arch::disarm_timer(),
                    }
                    armed = None;
                    let from = arch::now_ns();
                    arch::idle();
                    CORE_METRICS.idle(core, arch::now_ns().saturating_sub(from));
                    WAKEUPS[core].fetch_add(1, Relaxed);
                    QUEUES.idle_leave(core);
                    continue;
                }
            }
        };
        let Run {
            thread,
            generation,
            domain,
            root,
            mut context,
        } = run;
        let id = ThreadId {
            slot: thread,
            generation,
        };
        let stale = SHOOTDOWN.enter(core, domain);
        if stale {
            CORE_METRICS.shootdown_received(core);
        }
        // A thread taken up (a direct switch counted its partner already).
        if since.is_none() {
            metrics.ran(core, id, domain);
            since = Some(arch::now_ns());
        }
        if loaded != Some(domain) || stale {
            arch::paging::activate(root, tag(domain), stale);
            // The I/O ports it may use, which a revocation changes as it does
            // the mappings, and interrupts this core the same way.
            arch::load_ports(core, domain);
            loaded = Some(domain);
        }
        // The caller of a direct switch has now been left: its tables are no
        // longer active, so it may be run elsewhere once parked. If it was
        // woken meanwhile, this core still holds it: queue it here.
        if let Some(from) = switched_from.take() {
            if let Some(run) = scheduler.park(from) {
                let id = run.id();
                if scheduler.let_go(run) {
                    QUEUES.push(core, id);
                }
            }
        } else {
            // Interrupt at the end of the slice, or at the first deadline if
            // it comes sooner. A direct switch changes neither, and keeps the
            // timer as it is.
            let end = *slice_end.get_or_insert_with(|| arch::now_ns() + SLICE);
            let target = TIMERS.earliest(core).map_or(end, |due| due.min(end));
            if armed != Some(target) {
                arch::arm_timer(target);
                armed = Some(target);
            }
        }
        // A thread in the middle of a `DESTROY` has no program to run: it
        // takes what interrupts are pending, as its program would, and goes on
        // in the kernel, unless the timer is due.
        let trap = if scheduler.is_working(id) {
            arch::poll_interrupts();
            armed
                .is_some_and(|time| arch::now_ns() >= time)
                .then_some(Trap::Interrupt)
        } else {
            Some(arch::run(&mut context))
        };
        SHOOTDOWN.leave(core);
        // Charged up to the trap, whichever it is.
        let trapped = arch::now_ns();
        if let Some(from) = since.replace(trapped) {
            metrics.cpu(core, id, domain, trapped.saturating_sub(from));
        }
        if let Some(Trap::Interrupt) = trap {
            CORE_METRICS.interrupt(core);
            // Whether the timer was what interrupted, judged by the time it
            // was set for, which is forgotten below. If that is not known,
            // assume it was.
            let timer_fired = armed.is_none_or(|time| arch::now_ns() >= time);
            if timer_fired {
                metrics.preempted(core, id, domain);
            }
            SHOOTDOWN.stopped(core, domain);
            arch::paging::deactivate();
            loaded = None;
            // The timer is spent if it was what interrupted: set it again.
            armed = None;
            if slice_end.is_some_and(|end| arch::now_ns() >= end) {
                slice_end = None;
            }
            let run = Run {
                thread,
                generation,
                domain,
                root,
                context,
            };
            // Whoever a device interrupt wakes is queued before the queue is
            // looked at.
            deliver(scheduler, core);
            // Only the timer takes the CPU. A kick, or a shootdown, that came
            // first just makes the core look at its queue: the program goes to
            // the back of it only if something is waiting there, and otherwise
            // keeps its place and the rest of its slice. When the owner's
            // scheduling-context model (ARCHITECTURE.md section 8) is built,
            // this becomes a comparison of the priorities and budgets of the
            // woken thread and the running one, not of queue lengths.
            let queue = timer_fired || QUEUES.queued(core) > 0;
            // Given up to the back of its own queue, and the next piece of
            // work taken, usually this thread again; or kept.
            let held = if queue {
                scheduler.let_go(run).then(|| {
                    since = None;
                    requeue(scheduler, core, id)
                })
            } else {
                scheduler.interrupted(id).then_some(Some(run))
            };
            current = held.unwrap_or_else(|| {
                // A kick that was for it: it is ending, and has been ended.
                since = None;
                QUEUES.done();
                None
            });
            continue;
        }
        let event = match trap {
            Some(Trap::Interrupt) => unreachable!("preemption is handled without the lock"),
            Some(Trap::Fault(fault)) => Event::Fault(fault),
            Some(Trap::Syscall { number, args }) => Event::Syscall { number, args },
            None => Event::Work,
        };
        match scheduler.finish(id, context, event, core) {
            After::Continue(context) => {
                current = Some(Run {
                    thread,
                    generation,
                    domain,
                    root,
                    context,
                })
            }
            After::Work(context, waiting) => {
                let run = Run {
                    thread,
                    generation,
                    domain,
                    root,
                    context,
                };
                // If what it waits for is elsewhere, others here go first.
                if waiting && QUEUES.queued(core) > 0 {
                    if let Some(from) = since.take() {
                        metrics.cpu(core, id, domain, arch::now_ns().saturating_sub(from));
                    }
                    SHOOTDOWN.stopped(core, domain);
                    arch::paging::deactivate();
                    loaded = None;
                    current = if scheduler.let_go(run) {
                        requeue(scheduler, core, id)
                    } else {
                        QUEUES.done();
                        None
                    };
                } else {
                    current = Some(run);
                }
            }
            After::Switch(next) => {
                // The partner runs next, on this CPU, with no queue or timer
                // work in between. The caller is parked once the partner's
                // tables have replaced its own; `loaded` forces that. The
                // caller is charged up to now, and the partner starts here.
                let now = arch::now_ns();
                if let Some(from) = since.replace(now) {
                    metrics.cpu(core, id, domain, now.saturating_sub(from));
                }
                metrics.ran(core, next.id(), next.domain);
                SHOOTDOWN.stopped(core, domain);
                loaded = None;
                switched_from = Some(id);
                current = Some(next);
            }
            After::Stop => {
                // Before it is parked, which is when another core may start to
                // run it, or end it and free its tables.
                if let Some(from) = since.take() {
                    metrics.cpu(core, id, domain, arch::now_ns().saturating_sub(from));
                }
                SHOOTDOWN.stopped(core, domain);
                arch::paging::deactivate();
                loaded = None;
                match scheduler.park(id) {
                    // Woken meanwhile: this core still holds it.
                    Some(run) => current = Some(run),
                    None => QUEUES.done(),
                }
            }
        }
    }
}

/// Delivers the device interrupts this core has taken. Holds nothing.
fn deliver(scheduler: &Scheduler, core: usize) {
    while let Some(line) = irq::take(core) {
        scheduler.interrupt(line);
    }
}

/// Wakes the threads whose deadlines on `core` have come, if any; true if it
/// did. Entries are not taken back when a thread is woken some other way, so
/// the scheduler decides whether each still means anything.
fn expire(scheduler: &Scheduler, core: usize) -> bool {
    let now = arch::now_ns();
    // Taken off the queue first, and its lock let go: it is below the
    // objects' in the order of locks.
    let mut due = [None; MAX_THREADS];
    let mut count = 0;
    while let Some(entry) = TIMERS.pop_due(core, now) {
        due[count] = Some(entry);
        count += 1;
    }
    if count == 0 {
        return false;
    }
    for entry in due.into_iter().flatten() {
        scheduler.timeout(entry.id(), entry.epoch);
    }
    true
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

/// The tag a domain's translations are cached under: never 0, the kernel's.
fn tag(domain: usize) -> usize {
    domain + 1
}

/// True once no thread is left. If none can run, none runs and none is
/// queued, whatever still waits never continues, and is ended.
fn finished(scheduler: &Scheduler) -> bool {
    if QUEUES.busy() != 0 {
        return false;
    }
    // With the global lock held, and every queue locked after it, as
    // everywhere: nothing can be queued or taken meanwhile. A thread waiting
    // for a deadline will be woken by it, on some core, so is not stuck.
    scheduler.end_if_stuck(
        || QUEUES.quiescent(),
        format_args!("stopped: waiting for something that cannot come"),
    )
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

    fn report_fault(fault: &crate::fault::Fault, context: &Context) -> FaultReport {
        use crate::fault::{Access, Fault};
        use abi::fault::{access, kind};
        let (kind, address, access) = match *fault {
            Fault::Memory { address, access } => {
                let access = match access {
                    Access::Read => access::READ,
                    Access::Write => access::WRITE,
                    Access::Execute => access::EXECUTE,
                };
                (kind::MEMORY, address as u64, access)
            }
            Fault::IllegalInstruction => (kind::ILLEGAL_INSTRUCTION, 0, access::NONE),
            Fault::Breakpoint => (kind::BREAKPOINT, 0, access::NONE),
            Fault::Unknown { .. } => (kind::OTHER, 0, access::NONE),
        };
        FaultReport {
            kind,
            address,
            ip: context.instruction_pointer(),
            access,
            sp: context.stack_pointer(),
        }
    }

    fn resume_at(context: &mut Context, address: usize) {
        context.set_instruction_pointer(address as u64);
    }

    fn enqueue(core: usize, run: Run<&Context>) {
        QUEUES.push(core, run.id());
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

    fn unmapped(domain: usize, _current: Option<usize>) {
        let core = arch::core_id();
        CORE_METRICS.shootdown_sent(core);
        SHOOTDOWN.shootdown(domain, core, kick_core);
    }

    fn started(domain: usize) {
        arch::clear_ports(domain);
        SHOOTDOWN.reset(domain);
    }

    fn now() -> u64 {
        arch::now_ns()
    }

    fn kick(core: usize) {
        // This core is in the kernel, and sees what it marked at its next
        // entry; it is not running the thread.
        if core != arch::core_id() {
            kick_core(core);
        }
    }

    fn dequeue(thread: ThreadId) {
        QUEUES.remove_where(|&queued| queued == thread);
    }

    fn device_memory_allowed(base: usize, bytes: usize) -> bool {
        arch::device_memory_allowed(base, bytes)
    }

    fn device_memory_given(base: usize, bytes: usize) {
        arch::device_memory_given(base, bytes);
    }

    fn interrupt_allowed(line: u32) -> bool {
        arch::interrupt_allowed(line)
    }

    fn has_ports() -> bool {
        arch::has_ports()
    }

    fn ports_allowed(first: u16, count: u16) -> bool {
        arch::ports_allowed(first, count)
    }

    fn mask_line(line: u32) {
        arch::mask_line(line);
    }

    fn unmask_line(line: u32) {
        arch::unmask_line(line);
    }

    fn route_line(line: u32, core: usize) {
        arch::route_line(line, core);
    }

    fn set_ports(domain: usize, ranges: &[(u16, u16)]) {
        arch::set_ports(domain, ranges);
        // As for pages: every core running the domain leaves it, and loads its
        // ports again before it goes back (it sees the flush this asks for).
        let core = arch::core_id();
        CORE_METRICS.shootdown_sent(core);
        SHOOTDOWN.shootdown(domain, core, kick_core);
    }

    fn deadline(core: usize, thread: ThreadId, epoch: u64, deadline: u64) {
        TIMERS.insert(
            core,
            Entry {
                deadline,
                thread: thread.slot,
                generation: thread.generation,
                epoch,
            },
        );
    }
}
