//! The kernel's side of scheduling: what needs the hardware. Each core's run
//! loop, its queue of runnable threads, idle sleep, the timer slice, and the
//! page tables a core has active. The scheduling decisions themselves, the
//! system calls and the capabilities are `nacre_core::scheduler`, which reaches
//! this through `Host`.
//!
//! Each core has its own queue of runnable threads and its own lock, and takes
//! work from no other's (`docs/realtime.md` 7a). Preempting a thread touches
//! only its core's queue. The scheduler has no one lock for the system calls on the IPC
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
//! it with one. Its timer is set before every run to the earliest of: the
//! first deadline; the first replenishment of a thread set aside out of
//! budget; the end of the running thread's budget or period; and the end of
//! the slice, if anything else is queued here. If there is none of them it is
//! not set at all: a thread alone on its core runs without timer interrupts.
//! Before every sleep it is set for the first deadline or replenishment, so
//! that an idle core wakes for one though nothing else would wake it. When one has come, the core takes its entries off its queue
//! and, under the lock of the object each waits on, wakes whoever still waits
//! for them.
#![forbid(unsafe_code)]

use core::fmt;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::cores::BootCell;
use nacre_core::metrics::{CoreMetrics, CoreSlot};
use nacre_core::queue::{Both, CoreQueue, Rank, RunQueues, idle_words};
use nacre_core::scheduler::{
    After, CoreTime, Event, FaultReport, Host, MAX_DOMAINS, MAX_THREADS, Run, ThreadId, WORDS,
    Yielded,
};
use nacre_core::shootdown::{Gather, ShootCore, Shootdown, set_words};
use nacre_core::timer::{CoreTimers, Entry, NEVER, Timers};
use nacre_core::world::CoreBlock;

use crate::arch::{self, Context, Trap};
use crate::irq;
use crate::machine::Hw;

pub use nacre_core::scheduler::Scheduler as Generic;

/// The scheduler, fixed to this machine.
pub type Scheduler = Generic<Hw>;

/// What there is one of per core, made at boot for the cores there are
/// (`init`).
struct PerCore {
    /// Per core queues of runnable threads, and how many cores hold one. An
    /// entry is only a thread's name; its registers stay in its record in the
    /// scheduler until the core that takes the entry is given them
    /// (`Scheduler::admit`, which says why no context is then run or
    /// overwritten while another core uses it). Idle cores sleep, and are woken
    /// by the queues' kick. A queue holds one entry a thread slot.
    queues: RunQueues<'static, ThreadId, MAX_THREADS>,
    /// Per core: the deadlines of the threads that blocked on it.
    timers: Timers<'static, MAX_THREADS>,
    /// Per core: how often it woke from sleeping with nothing to do or
    /// something.
    wakeups: &'static [AtomicU64],
    /// Which cores run each domain, and who must flush: see `Shootdown`.
    shootdown: Shootdown<'static>,
    /// What each core counts about itself: time idle, interrupts, kicks and
    /// shootdowns. What is counted about threads and domains, and the CPU time
    /// charged to them, is in the scheduler (`Scheduler::metrics`).
    metrics: CoreMetrics<'static>,
}

static PER_CORE: BootCell<PerCore> = BootCell::new();

fn per_core() -> &'static PerCore {
    PER_CORE.get().expect("the cores' queues are not made")
}

/// L of admission (`docs/realtime.md` section 8 and 7b): the longest time a
/// core of this machine is taken to run without being able to switch
/// threads. The boot setting: there is no command line to read one from
/// yet. It does not cover the holds `docs/realtime.md` section 7 marks
/// "remains", a console write among them.
const HOLD_NS: u64 = nacre_core::scheduler::DEFAULT_HOLD_NS;

/// How long a thread runs before the timer takes the CPU from it, if another
/// thread is queued on its core, in nanoseconds.
const SLICE: u64 = arch::TIME_SLICE_US * 1_000;

/// An entry of a thread that ended, still queued, gives way to one of the
/// thread that has its slot now, and never the other way round.
fn same_thread(queued: &ThreadId, pushed: &ThreadId) -> Both<()> {
    if queued.slot != pushed.slot {
        Both::Stay
    } else if queued.generation <= pushed.generation {
        Both::Drop(())
    } else {
        Both::Refuse
    }
}

/// Makes what each of `cores` cores needs here and in `scheduler`, before any
/// but core 0 runs more than its own start-up.
pub fn init(scheduler: &Scheduler, cores: usize) {
    use crate::percore::slice;
    let queues = slice(cores, |_| CoreQueue::new());
    let idle = slice(idle_words(cores), |_| AtomicU64::new(0));
    let timers = slice(cores, |_| CoreTimers::new());
    let shoot = slice(cores, |_| ShootCore::new());
    let sets = slice(set_words(MAX_DOMAINS, cores), |_| AtomicU64::new(0));
    PER_CORE.set(PerCore {
        queues: RunQueues::new(queues, idle, kick_core)
            .replacing(same_thread)
            .nudging(nudge_core),
        timers: Timers::new(timers),
        wakeups: slice(cores, |_| AtomicU64::new(0)),
        shootdown: Shootdown::new(shoot, sets, MAX_DOMAINS),
        metrics: CoreMetrics::new(slice(cores, |_| CoreSlot::new())),
    });
    scheduler.metrics().install(crate::percore::counters(cores));
    scheduler.install_cores(crate::percore::slice(cores, |_| CoreBlock::new()));
    scheduler.install_times(crate::percore::slice(cores, |_| CoreTime::new()));
    scheduler.set_hold(HOLD_NS);
    scheduler.set_cores(cores);
}

/// Interrupts `core`, so that it looks at its queue, and counts it as a kick
/// by the core that does it.
fn kick_core(core: usize) {
    per_core().metrics.kick(arch::core_id());
    arch::interrupt_core(core);
}

/// Tells `core`, which is busy, that its queue is no longer empty: it starts
/// a slice. Not this core, which looks at its queue before it runs a program.
fn nudge_core(core: usize) {
    if core != arch::core_id() {
        kick_core(core);
    }
}

/// Makes every other core running `domain` forget its translations, and counts
/// it: `pages` is how many were unmapped, none for a change of I/O ports. The
/// interrupts go one write a group of cores, all before any core is waited for
/// (`docs/design-shootdown-send.md`).
fn shootdown(domain: usize, pages: usize) {
    let core = arch::core_id();
    let metrics = &per_core().metrics;
    metrics.shootdown_sent(core);
    let from = arch::now_ns();
    let mut first = true;
    let mut gather = Gather::new(|group, bits| {
        if first {
            arch::kick_fence();
            first = false;
        }
        arch::kick_write(group, bits);
    });
    let gather = core::cell::RefCell::new(&mut gather);
    #[cfg(feature = "bench")]
    let sent = core::cell::Cell::new(from);
    let interrupted = per_core().shootdown.shootdown_gathered(
        domain,
        core,
        |target| {
            metrics.kick(core);
            let (group, bits) = arch::kick_group(target);
            gather.borrow_mut().add(group, bits);
        },
        || {
            gather.borrow_mut().finish();
            #[cfg(feature = "bench")]
            sent.set(arch::now_ns());
        },
    );
    // A kernel built to measure also notes how long the sending took.
    #[cfg(feature = "bench")]
    crate::bench::sent(sent.get().saturating_sub(from));
    let spent = arch::now_ns().saturating_sub(from);
    metrics.shootdown_waited(core, interrupted, pages, spent);
}

/// The cores' counters, for the dumps of a kernel built to measure.
#[cfg(feature = "bench")]
pub fn core_metrics() -> &'static CoreMetrics<'static> {
    &per_core().metrics
}

/// Queues thread `id` at `rank` on `core`, which alone runs it.
fn push(core: usize, rank: Rank, id: ThreadId) {
    per_core().queues.push_at(core, rank, id);
}

/// Whether thread `id`, held by `core`, is now another core's to run.
fn moved(scheduler: &Scheduler, core: usize, id: ThreadId) -> bool {
    scheduler
        .placement(id.slot)
        .core
        .is_some_and(|home| home != core)
}

/// The next thread to run from the queues, or none: an entry of a thread that
/// ended while it was queued is dropped (`Scheduler::admit`).
fn take(scheduler: &Scheduler, core: usize) -> Option<Run<Context>> {
    while let Some(id) = per_core().queues.next(core) {
        if let Some(run) = scheduler.admit(id, core) {
            return Some(run);
        }
        per_core().queues.done();
    }
    None
}

/// Puts thread `id`, which this core held and has given back to the scheduler
/// (`Scheduler::let_go`), on the back of its queue, and takes the next piece
/// of work: usually the same thread again. A thread whose scheduling context
/// is another core's goes there instead, and one that is out of budget
/// nowhere: the scheduler has set it aside (`Scheduler::yielded`).
fn requeue(scheduler: &Scheduler, core: usize, id: ThreadId) -> Option<Run<Context>> {
    let rank = match scheduler.yielded(id, core) {
        Yielded::Throttled => {
            per_core().queues.set_aside();
            return None;
        }
        Yielded::Queue { core: home, rank } if home != core => {
            push(home, rank, id);
            per_core().queues.done();
            return None;
        }
        Yielded::Queue { rank, .. } => rank,
    };
    let mut next = per_core().queues.requeue_at(core, rank, id);
    while let Some(id) = next {
        if let Some(run) = scheduler.admit(id, core) {
            return Some(run);
        }
        per_core().queues.done();
        next = per_core().queues.next(core);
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
/// per trap and once more if the thread is let go after a call. What is
/// counted for a thread is charged to its scheduling context's budget at the
/// same moments (`Scheduler::charge`), and the answer, when that budget or its
/// period ends, is one of the times the timer is set for (`budget`).
///
/// A core keeps a domain's tables active while it runs one of its threads and
/// while the kernel handles their system calls; there is no switch on entering
/// the kernel, which lives in the other half of the address space. Before it
/// lets a thread go, to a queue or to wait, it drops the tables, so only the
/// core running a domain can have its tables active, and a domain's tables can
/// be freed once it is ended on its own core.
///
/// Each part of a turn of the loop is a function of its own, and the thread's
/// registers stay where they are in `Cpu::current` where they can: they are
/// large, and a debug build gives every copy, in every branch, a place of its
/// own in the frame.
pub fn run_core(scheduler: &Scheduler, core: usize) {
    let mut cpu = Cpu {
        core,
        loaded: None,
        unmaps: 0,
        current: None,
        slice_end: None,
        armed: None,
        switched_from: None,
        since: None,
        budget: NEVER,
        probe: [0; 4],
        ticks: 0,
    };
    loop {
        // After a direct switch nothing else is looked at: the next thread
        // is the partner, the queues are as they were, and no timer changed.
        if cpu.switched_from.is_none() {
            // A device interrupt taken while this core slept.
            deliver(scheduler, core);
            // Both, whatever the first finds: deadlines that have come, and
            // threads whose next period has.
            if expire(scheduler, core) | scheduler.replenish(core, arch::now_ns()) {
                // Something woke: it may run before what is running continues.
                cpu.yield_to_woken(scheduler);
            }
        }
        // What the measurement recorded, once it is asked for: here the core
        // holds nothing.
        #[cfg(feature = "rt-report")]
        crate::rtholds::print_if_asked();
        // The console program's signal, owed by whoever let the console's lock
        // go: here nothing is held, and whatever this core logged since it
        // was last here comes before it runs a program or sleeps.
        scheduler.console_signal();
        if cpu.current.is_none() {
            cpu.current = take(scheduler, core);
        }
        if cpu.current.is_none() {
            match cpu.idle(scheduler) {
                Idle::Found => {}
                Idle::Slept => continue,
                Idle::Finished => return,
            }
        }
        cpu.check_placement(scheduler);
        match cpu.run(scheduler) {
            Some(Trap::Interrupt) => cpu.interrupted(scheduler),
            trap => {
                let number = match &trap {
                    Some(Trap::Syscall { number, .. }) => *number as i64,
                    Some(_) => -2,
                    None => -1,
                };
                let (from, budget) = (arch::now_ns(), cpu.probe[2]);
                let handled = cpu.call_scheduler(scheduler, trap);
                let (slot, to) = (handled.id.slot, arch::now_ns());
                cpu.handle(scheduler, handled);
                if number >= 0 && budget != NEVER && to - from > 3_000_000 {
                    use nacre_core::scheduler::PROBE_HELD;
                    let [since, held, logged, by, kind] = core::array::from_fn(|n| PROBE_HELD[n].load(Relaxed));
                    scheduler.log(format_args!(
                        "PROBE CALL core {core}: thread {slot} with a budget was {} us in call {number}; the last long hold of the world lock: core {by}, kind {kind}, {} us, {} of it writing lines, from {} us to {} us after the call began",
                        (to - from) / 1000, held / 1000, logged / 1000,
                        (since as i64 - from as i64) / 1000,
                        ((since + held) as i64 - from as i64) / 1000,
                    ));
                }
            }
        }
    }
}

/// What a core's loop carries from one turn to the next.
struct Cpu {
    core: usize,
    /// The domain whose tables are active.
    loaded: Option<usize>,
    /// The count of frames unmapped from the kernel's half that this core has
    /// caught up with (`paging::forget_kernel_unmaps`).
    unmaps: u64,
    /// The thread this core holds.
    current: Option<Run<Context>>,
    /// When the slice now running ends, on the clock. A slice starts when the
    /// core, about to run a thread, finds another queued, and is not restarted
    /// at each system call, so a thread that makes them cannot keep the CPU by
    /// it. No slice while the queue is empty.
    slice_end: Option<u64>,
    /// The time the core's timer is set for, if it is known; `NEVER` if it is
    /// known not to be set.
    armed: Option<u64>,
    /// A thread that blocked and handed the CPU straight to its partner, and
    /// is not parked yet: that waits until the partner's tables are active.
    switched_from: Option<ThreadId>,
    /// Up to when the thread this core holds has been charged CPU time.
    since: Option<u64>,
    /// When the budget or the period of the thread this core holds ends, as
    /// of its last charge (`Scheduler::charge`); `NEVER` without a budget.
    budget: u64,
    /// PROBE: when the program was entered, what the timer was set for, and
    /// the ends of the budget and of the slice then.
    probe: [u64; 4],
    /// PROBE: the timer interrupts this core had taken by then.
    ticks: u64,
}

/// PROBE: when each core was last told to look at its thread again.
static KICKED: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

/// A thread's event, handled: who it was and what the scheduler answered.
struct Handled {
    id: ThreadId,
    domain: usize,
    root: usize,
    after: After<Context>,
}

/// How looking for work, and sleeping if there is none, ended.
enum Idle {
    /// `Cpu::current` holds a thread.
    Found,
    /// The core slept, and looks again.
    Slept,
    /// No thread is left.
    Finished,
}

impl Cpu {
    /// Charges `run` up to now, and no longer counts it as held for time.
    fn charge(&mut self, scheduler: &Scheduler, id: ThreadId, domain: usize) {
        if let Some(from) = self.since.take() {
            let now = arch::now_ns();
            let spent = now.saturating_sub(from);
            scheduler.metrics().cpu(self.core, id, domain, spent);
            scheduler.charge(id, now, spent);
        }
        self.budget = NEVER;
    }

    /// Leaves `domain`'s page tables, before its thread is let go.
    fn leave(&mut self, domain: usize) {
        per_core().shootdown.stopped(self.core, domain);
        arch::paging::deactivate();
        self.loaded = None;
    }

    /// Gives up the thread held, to the back of this core's queue, and takes
    /// the next piece of work: usually the same thread again. If it is ending,
    /// it has been ended and is dropped. The caller has charged it and left
    /// its page tables.
    fn requeue(&mut self, scheduler: &Scheduler) {
        let run = self.current.take().expect("a thread held");
        let id = run.id();
        self.current = if scheduler.let_go(run) {
            requeue(scheduler, self.core, id)
        } else {
            per_core().queues.done();
            None
        };
    }

    /// The thread held, if any, goes to the back of the queue.
    fn yield_to_woken(&mut self, scheduler: &Scheduler) {
        let Some((id, domain)) = self.current.as_ref().map(|run| (run.id(), run.domain)) else {
            return;
        };
        // It is let go, and taken up again if nothing else runs.
        self.charge(scheduler, id, domain);
        // It may be run elsewhere once queued, so its tables go first.
        if self.loaded.is_some() {
            self.leave(domain);
        }
        self.requeue(scheduler);
    }

    /// Nothing to run: looks once more, and sleeps.
    fn idle(&mut self, scheduler: &Scheduler) -> Idle {
        let core = self.core;
        // Announce, then look once more, so that whatever is queued or ends
        // after the announcement wakes this core: see `RunQueues`. Interrupts
        // are masked, so a wake-up that comes before the sleep begins is still
        // pending when it does.
        per_core().queues.idle_enter(core);
        self.current = take(scheduler, core);
        if self.current.is_some() {
            per_core().queues.idle_leave(core);
            Idle::Found
        } else if finished(scheduler) {
            per_core().queues.idle_leave(core);
            // The others sleep, and must see it too.
            per_core().queues.wake_all();
            Idle::Finished
        } else if scheduler.console_signal() {
            // Owed for a line this core logged since the top of its loop, as
            // in ending a stuck program: what it woke may be run here.
            per_core().queues.idle_leave(core);
            Idle::Slept
        } else {
            // Nothing runs, so no slice; but wake for a deadline, or for a
            // thread set aside whose next period begins.
            self.slice_end = None;
            let due = [per_core().timers.earliest(core), scheduler.next_replenishment(core)];
            match due.into_iter().flatten().min() {
                Some(due) => arch::arm_timer(due),
                None => arch::disarm_timer(),
            }
            self.armed = None;
            let from = arch::now_ns();
            arch::idle();
            // What was unmapped from the kernel's half while this core slept.
            arch::paging::forget_kernel_unmaps(&mut self.unmaps);
            per_core().metrics.idle(core, arch::now_ns().saturating_sub(from));
            per_core().wakeups[core].fetch_add(1, Relaxed);
            per_core().queues.idle_leave(core);
            Idle::Slept
        }
    }

    /// The thread about to run may not be the one the queues handed over (a
    /// direct switch, a thread woken before it was parked), and its context may
    /// have changed. If it is another core's now, or something queued here is
    /// higher, this core interrupts itself, which is taken as soon as the
    /// thread is run and makes `interrupted` sort it out. Best-effort threads
    /// with nothing higher cost two loads, and a reservation three.
    fn check_placement(&self, scheduler: &Scheduler) {
        let core = self.core;
        let run = self.current.as_ref().expect("a thread to run");
        // Its deadline moves as its periods pass, and with it its rank.
        let rank = scheduler.rank_of(run.thread);
        let elsewhere = moved(scheduler, core, run.id());
        let higher = rank != per_core().queues.running(core)
            && per_core().queues.set_running(core, rank);
        if elsewhere || higher {
            arch::interrupt_core(core);
        }
    }

    /// Runs the thread held until it traps, or, in the middle of a `DESTROY`,
    /// looks at the interrupts. Charges it up to the trap.
    fn run(&mut self, scheduler: &Scheduler) -> Option<Trap> {
        let core = self.core;
        let metrics = scheduler.metrics();
        let run = self.current.as_ref().expect("a thread to run");
        let (id, domain, root) = (run.id(), run.domain, run.root);
        // A thread the kernel made to free an ending domain (`root` 0) has no
        // program and runs on the kernel's own tables: the domain's are being
        // freed under it, so they are never made active for it, and it is in
        // no program for a shootdown to wait for.
        let bare = root == 0;
        // Frames other cores unmapped from the kernel's half since this core
        // last looked are forgotten here, before it runs a program or takes a
        // step of kernel work (x86-64; `linear`).
        arch::paging::forget_kernel_unmaps(&mut self.unmaps);
        if bare && self.loaded.is_some() {
            arch::paging::deactivate();
            self.loaded = None;
        }
        // Only in a kernel built to measure, and only while it asks: what an
        // entry costs without its shootdown accounting. A return to the domain
        // already loaded then records nothing, which is unsafe if anything is
        // unmapped meanwhile.
        #[cfg(feature = "bench")]
        let skip = crate::bench::enter_off() && self.loaded == Some(domain);
        #[cfg(not(feature = "bench"))]
        let skip = false;
        let entered = !bare && !skip;
        let stale = entered && per_core().shootdown.enter(core, domain);
        if stale {
            per_core().metrics.shootdown_received(core);
        }
        // A thread taken up (a direct switch counted its partner already).
        if self.since.is_none() {
            metrics.ran(core, id, domain);
            let now = arch::now_ns();
            self.since = Some(now);
            self.budget = scheduler.charge(id, now, 0);
        }
        if !bare && (self.loaded != Some(domain) || stale) {
            arch::paging::activate(root, tag(domain), stale);
            // The I/O ports it may use, which a revocation changes as it does
            // the mappings, and interrupts this core the same way.
            arch::load_ports(core, domain);
            self.loaded = Some(domain);
        }
        // The caller of a direct switch has now been left: its tables are no
        // longer active, so it may be run elsewhere once parked. If it was
        // woken meanwhile, this core still holds it: queue it here.
        // If it is ending, ending it takes the world lock, which this core
        // waits for out of the program it entered (`let_go_switched`): it
        // forgets the domain's translations again if a shootdown came.
        if let Some(from) = self.switched_from.take() {
            let entered = entered.then_some((&per_core().shootdown, domain));
            let switched = scheduler.let_go_switched(from, core, entered);
            if let Some((core, rank, id)) = switched.queue {
                push(core, rank, id);
            }
            if switched.stale {
                per_core().metrics.shootdown_received(core);
                arch::paging::activate(root, tag(domain), true);
                arch::load_ports(core, domain);
            }
        }
        // Interrupt at the earliest of: the end of the thread's budget or
        // period; the first deadline; the first replenishment; and the end of
        // the slice, which there is only while something else is queued here.
        // With none of them the timer is not set. A direct switch between two
        // threads without budgets, or on one budget, changes none of these, so
        // it finds the timer as it must be and writes nothing.
        let slice = if per_core().queues.waiting(core) {
            *self.slice_end.get_or_insert_with(|| arch::now_ns() + SLICE)
        } else {
            self.slice_end = None;
            NEVER
        };
        let due = [per_core().timers.earliest(core), scheduler.next_replenishment(core)];
        let target = due.into_iter().flatten().fold(slice.min(self.budget), u64::min);
        if self.armed != Some(target) {
            if target == NEVER {
                arch::disarm_timer();
            } else {
                arch::arm_timer(target);
            }
            self.armed = Some(target);
        }
        // A thread in the middle of a `DESTROY` has no program to run: it
        // takes what interrupts are pending, as its program would, and goes on
        // in the kernel, unless the timer is due.
        let trap = if scheduler.is_working(id) {
            arch::poll_interrupts();
            #[cfg(feature = "rt-report")]
            crate::rtholds::going_on(id.slot);
            (self.armed.is_some_and(|time| time != NEVER && arch::now_ns() >= time)
                || per_core().queues.preempts(core)
                || moved(scheduler, core, id))
                .then_some(Trap::Interrupt)
        } else {
            let run = self.current.as_mut().expect("a thread to run");
            #[cfg(all(feature = "bench", target_arch = "x86_64"))]
            arch::laptop::entering_program();
            self.probe = [arch::now_ns(), target, self.budget, slice];
            self.ticks = arch::ticks(core);
            let trap = arch::run(&mut run.context);
            #[cfg(all(feature = "bench", target_arch = "x86_64"))]
            arch::laptop::left_program();
            Some(trap)
        };
        per_core().shootdown.leave(core);
        // And here, as the core comes from the program: before any kernel
        // code that a program's arguments steer.
        arch::paging::forget_kernel_unmaps(&mut self.unmaps);
        // Charged up to the trap, whichever it is.
        let trapped = arch::now_ns();
        if let Some(from) = self.since.replace(trapped) {
            let spent = trapped.saturating_sub(from);
            metrics.cpu(core, id, domain, spent);
            self.budget = scheduler.charge(id, trapped, spent);
        }
        trap
    }

    /// PROBE: the thread held had a budget and its interrupt came late: says
    /// what the timer had been set for, and how long a kick was on its way.
    /// All times from when the program was entered, in microseconds.
    fn probe(&self, scheduler: &Scheduler, kicked: u64) {
        let [entered, target, budget, slice] = self.probe;
        let Some(trapped) = self.since else { return };
        if budget == NEVER {
            return;
        }
        let after = |time: u64| if time == NEVER { -1 } else { (time as i64 - entered as i64) / 1000 };
        let late = trapped.saturating_sub(target.max(entered));
        let kick = if kicked == 0 { 0 } else { trapped.saturating_sub(kicked.max(entered)) };
        if late > 3_000_000 || kick > 3_000_000 {
            scheduler.log(format_args!(
                "PROBE core {}: interrupted at {} us; timer set for {} us, the budget's end at {} us, the slice's at {} us; kicked at {} us; timer interrupts meanwhile {}",
                self.core, after(trapped), after(target), after(budget), after(slice),
                if kicked == 0 { -1 } else { after(kicked) },
                arch::ticks(self.core).wrapping_sub(self.ticks),
            ));
        }
    }

    /// The thread held was interrupted.
    fn interrupted(&mut self, scheduler: &Scheduler) {
        let core = self.core;
        let kicked = KICKED[core].swap(0, Relaxed);
        self.probe(scheduler, kicked);
        let run = self.current.as_ref().expect("a thread held");
        let (id, domain) = (run.id(), run.domain);
        per_core().metrics.interrupt(core);
        // Whether the timer was what interrupted, judged by the time it was
        // set for, which is forgotten below. If that is not known, assume it
        // was.
        let timer_fired = self.armed.is_none_or(|time| time != NEVER && arch::now_ns() >= time);
        if timer_fired {
            scheduler.metrics().preempted(core, id, domain);
        }
        self.leave(domain);
        // What it was lent may have been taken back from another core.
        if scheduler.retimed(id.slot) {
            self.budget = scheduler.charge(id, arch::now_ns(), 0);
        }
        // The timer is spent if it was what interrupted: set it again.
        self.armed = None;
        if self.slice_end.is_some_and(|end| arch::now_ns() >= end) {
            self.slice_end = None;
        }
        // Whoever a device interrupt wakes is queued before the queue is
        // looked at.
        deliver(scheduler, core);
        // Only the timer takes the CPU among equals. A kick, or a shootdown,
        // that came first just makes the core look at its queue: a best-effort
        // program goes to the back of it only if something is waiting there,
        // a real-time one only for something higher (or if its context moved
        // it), and otherwise it keeps its place and the rest of its slice.
        if timer_fired || moved(scheduler, core, id) || per_core().queues.waiting_above(core) {
            // Back of its own queue, and the next piece of work, usually this
            // thread again.
            self.since = None;
            self.requeue(scheduler);
        } else if !scheduler.interrupted(id) {
            // A kick that was for it: it is ending, and has been ended.
            self.current = None;
            self.since = None;
            per_core().queues.done();
        }
    }

    /// Hands the scheduler the registers of the thread held, and what brought
    /// it to the kernel: a system call, a fault, or (no trap) a step of a
    /// `DESTROY` to take. A function of its own so that little is on the stack
    /// under the call, which is where the kernel goes deepest.
    fn call_scheduler(&mut self, scheduler: &Scheduler, trap: Option<Trap>) -> Handled {
        let Run {
            thread,
            generation,
            domain,
            root,
            context,
        } = self.current.take().expect("a thread held");
        let id = ThreadId {
            slot: thread,
            generation,
        };
        let event = match trap {
            Some(Trap::Interrupt) => unreachable!("preemption is handled without the lock"),
            Some(Trap::Fault(fault)) => Event::Fault(fault),
            Some(Trap::Syscall { number, args }) => {
                #[cfg(feature = "rt-report")]
                crate::rtholds::called(id.slot, number);
                #[cfg(feature = "bench")]
                let (number, args) = crate::bench::call(scheduler, number, args);
                Event::Syscall { number, args }
            }
            None => Event::Work,
        };
        Handled {
            id,
            domain,
            root,
            after: scheduler.finish(id, context, event, self.core),
        }
    }

    /// Does what the scheduler answered to `call_scheduler`.
    fn handle(&mut self, scheduler: &Scheduler, handled: Handled) {
        let core = self.core;
        let Handled {
            id,
            domain,
            root,
            after,
        } = handled;
        let held = |context| Run {
            thread: id.slot,
            generation: id.generation,
            domain,
            root,
            context,
        };
        // The call may have moved the thread to another account (a loan), so
        // its budget's end is asked again.
        if matches!(after, After::Continue(_)) && scheduler.retimed(id.slot) {
            self.budget = scheduler.charge(id, arch::now_ns(), 0);
        }
        match after {
            After::Continue(context) => self.current = Some(held(context)),
            After::Work(context, waiting) => {
                self.current = Some(held(context));
                // If what it waits for is elsewhere, others here go first.
                if waiting && per_core().queues.queued(core) > 0 {
                    self.charge(scheduler, id, domain);
                    self.leave(domain);
                    self.requeue(scheduler);
                }
            }
            After::Switch(next) => {
                // The partner runs next, on this CPU, with no queue or timer
                // work in between. The caller is parked once the partner's
                // tables have replaced its own; `loaded` forces that. The
                // caller is charged up to now, and the partner starts here.
                let metrics = scheduler.metrics();
                let now = arch::now_ns();
                if let Some(from) = self.since.replace(now) {
                    let spent = now.saturating_sub(from);
                    metrics.cpu(core, id, domain, spent);
                    scheduler.charge(id, now, spent);
                }
                metrics.ran(core, next.id(), next.domain);
                self.budget = scheduler.charge(next.id(), now, 0);
                per_core().shootdown.stopped(core, domain);
                self.loaded = None;
                self.switched_from = Some(id);
                self.current = Some(next);
            }
            After::Stop => {
                // Before it is parked, which is when another core may start to
                // run it, or end it and free its tables.
                self.charge(scheduler, id, domain);
                self.leave(domain);
                // Woken meanwhile: this core still holds it.
                self.current = scheduler.park(id);
                if self.current.is_none() {
                    per_core().queues.done();
                }
            }
        }
    }
}

/// Delivers the device interrupts this core has taken. Holds nothing.
fn deliver(scheduler: &Scheduler, core: usize) {
    while let Some(line) = irq::take(core) {
        // An IOMMU recorded a refused request: no program's interrupt.
        #[cfg(target_arch = "x86_64")]
        if line == arch::DMA_FAULT_LINE {
            arch::dma_fault_event();
            continue;
        }
        scheduler.interrupt(line);
    }
}

/// Wakes the threads whose deadlines on `core` have come, if any; true if it
/// did. Entries are not taken back when a thread is woken some other way, so
/// the scheduler decides whether each still means anything.
fn expire(scheduler: &Scheduler, core: usize) -> bool {
    let now = arch::now_ns();
    // One at a time: the queue's lock, which is below the objects' in the
    // order of locks, is let go by the time `timeout` takes theirs. Nothing
    // adds to this queue meanwhile, as only this core does.
    let mut any = false;
    while let Some(entry) = per_core().timers.pop_due(core, now) {
        scheduler.timeout(entry.id(), entry.epoch);
        any = true;
    }
    any
}

/// Says how often each core woke and was interrupted by its timer, so a run
/// shows that idle cores sleep: they wake for work, not on a clock.
pub fn report_idle(console: &mut impl fmt::Write) {
    for core in 0..per_core().wakeups.len() {
        let (wakeups, ticks) = (per_core().wakeups[core].load(Relaxed), arch::ticks(core));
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
    if per_core().queues.busy() != 0 {
        return false;
    }
    // With the global lock held, under which nothing that holds no work queues
    // any: the queues are then looked at one at a time (`quiescent`). A thread
    // waiting for a deadline will be woken by it, on some core, so is not
    // stuck.
    scheduler.end_if_stuck(
        || per_core().queues.quiescent(),
        format_args!("stopped: waiting for something that cannot come"),
    )
}

/// A machine with no PCI functions and no IOMMU the kernel drives: on x86-64
/// the functions and the VT-d units are in `arch::x86_64::iommu`.
#[cfg(not(target_arch = "x86_64"))]
impl nacre_core::dma::DmaHost for Hw {}

impl Host for Hw {
    type Context = Context;
    type Fault = crate::fault::Fault;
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
            Fault::Memory {
                address, access, ..
            } => {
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

    fn mapping_fault(fault: &crate::fault::Fault) -> bool {
        matches!(
            fault,
            crate::fault::Fault::Memory {
                translation: true,
                ..
            }
        )
    }

    fn resume_at(context: &mut Context, address: usize) {
        context.set_instruction_pointer(address as u64);
    }

    fn recover_at(context: &mut Context, address: usize, unreached: u64, cause: u64) {
        context.set_instruction_pointer(address as u64);
        context.set_argument(unreached);
        context.set_fault_cause(cause);
    }

    fn enqueue(core: usize, rank: Rank, run: Run<&Context>) {
        push(core, rank, run.id());
    }

    fn reschedule(core: usize) {
        KICKED[core].store(arch::now_ns(), Relaxed);
        kick_core(core);
    }

    fn output(text: &[u8]) {
        arch::program_output(text);
    }

    fn console_memory(base: usize, pages: usize) -> bool {
        arch::console_memory(base, pages)
    }

    fn console_ports(first: u16, count: u16) -> bool {
        arch::console_ports(first, count)
    }

    fn console_line(line: u32) -> bool {
        arch::console_line(line)
    }

    fn serial_try_write(bytes: &[u8]) -> usize {
        arch::serial_try_write(bytes)
    }

    fn serial_break(bytes: &[u8]) {
        arch::serial_break(bytes);
    }

    fn screen_break() {
        arch::screen_break();
    }

    fn log(message: fmt::Arguments) {
        arch::log(message);
    }

    fn deactivate_paging() {
        arch::paging::deactivate();
    }

    fn unmapped(domain: usize, _current: Option<usize>, pages: usize) {
        shootdown(domain, pages);
    }

    fn started(domain: usize) {
        arch::clear_ports(domain);
        per_core().shootdown.reset(domain);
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

    fn dequeue(thread: ThreadId) -> bool {
        per_core().queues.remove_where(|&queued| queued == thread).is_some()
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

    fn fresh_entropy(entropy: &nacre_core::entropy::Entropy) {
        arch::fresh_entropy(entropy)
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
        shootdown(domain, 0);
    }

    fn deadline(core: usize, thread: ThreadId, epoch: u64, deadline: u64) {
        // Only a core adds to its own queue (`Timers::insert`).
        debug_assert_eq!(core, arch::core_id());
        per_core().timers.insert(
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
