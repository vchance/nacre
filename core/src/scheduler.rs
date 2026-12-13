//! Processes, their system calls, and the state machine that wakes them:
//! everything the scheduler decides, apart from what needs the hardware.
//! Portable, so it builds for the host and its tests drive it with fake
//! processes.
//!
//! The kernel keeps what only a machine can do: running a program, its page
//! tables, the timer, sleeping cores, the console. It reaches them through
//! `Host`, which says what this code needs and nothing more, so that a test can
//! stand in for all of it.
//!
//! A runnable process's saved registers travel with it in a queue; a blocked
//! one's stay in its thread record.
//!
//! Locks: the IPC calls (`SEND`, `CALL`, `RECEIVE`, `REPLY`, `REPLY_RECEIVE`,
//! `SIGNAL`, `WAIT`) take their caller's capability table and the locks of the
//! endpoint, notification and reply objects they name, and nothing global; every
//! other call, and an IPC call that moves capabilities, takes the global lock and
//! every table. The order, outermost first, is in `sync::rank` and
//! `docs/ipc.md` section 4.13, and is checked in every host build.
//!
//! Capabilities name four kinds of object (see `object.rs`). Endpoints carry
//! messages of four words and up to four capabilities, a call waits for its
//! answer through a reply object. Bulk data goes through rings in shared
//! memory with a notification for each direction (`user::channel`), as
//! ARCHITECTURE.md section 9 describes. A capability given away is derived from
//! the giver's, so the giver can revoke it, and every mapping made through it.
#![forbid(unsafe_code)]

use core::fmt;
use core::marker::PhantomData;

use crate::arch::Arch;
use crate::cap::{self, Capability, Kind, ObjectId, Rights, rights};
use crate::elf;
use crate::frames::PageList;
use crate::ipc::{
    CAPS, Endpoint, Notification, Parcel, Queued, Reply as ReplyObject, ReplyState, Threads,
};
use crate::mm::{Kind as Access, PAGE};
use crate::object::{ChargeError, Object, Objects, Slot};
use crate::space::{AddressSpace, MapError, USER_BASE, USER_END};
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicBool, AtomicU64};
use crate::sync::{Guard, SpinLock, array_of, rank};
use crate::timer::NEVER;

/// Small under loom, whose models take every lock of every domain.
pub const MAX_PROCESSES: usize = if cfg!(loom) { 4 } else { 16 };
/// How many words a system call takes and returns: every call has room for
/// eight of each, and takes the ones it needs.
pub const WORDS: usize = 8;
const MAX_MAPPINGS: usize = 16;
/// Where every process finds a capability to its own budget, which pays for
/// its address space and anything it allocates.
pub const BUDGET_SLOT: usize = cap::SLOTS - 1;
const STACK_PAGES: usize = 4;
const STACK_TOP: usize = USER_BASE + (1 << 30);
const MAX_WRITE: usize = 256;

/// What the scheduler needs from the kernel it runs in. Everything is an
/// associated function, as in `Arch`: there is one kernel, and the scheduler
/// is generic over it rather than holding it.
pub trait Host: Arch {
    /// A program's saved registers.
    type Context;
    /// What a program did wrong, as the hardware reported it, for the log.
    type Fault: fmt::Debug;
    /// How many cores the machine can have.
    const MAX_CORES: usize;

    /// The registers of a program about to start at `entry`, with `stack` as
    /// its stack pointer and `argument` in its first argument register.
    fn new_context(entry: usize, stack: usize, argument: usize) -> Self::Context;
    /// Sets the eight values the program's system call returns, the status
    /// first.
    fn set_result(context: &mut Self::Context, values: [u64; WORDS]);
    /// Puts a runnable process on `core`'s queue.
    fn enqueue(core: usize, run: Run<Self::Context>);
    /// Prints what a program asked to have written.
    fn output(text: &[u8]);
    /// Logs a line about the kernel's doing.
    fn log(message: fmt::Arguments);
    /// Stops using the tables of the process whose system call is being
    /// handled, which are about to be freed.
    fn deactivate_paging();
    /// Pages were just unmapped from `process`: makes sure no core can still
    /// reach them. `current` is the process whose system call is being
    /// handled, on this core. See `Shootdown`.
    fn unmapped(process: usize, current: Option<usize>);
    /// A new process starts at `index`: forgets what the last one there left.
    fn started(index: usize);
    /// Says how process `index` ran, for the line logged when it exits.
    fn exit_detail(index: usize, out: &mut dyn fmt::Write) -> fmt::Result;
    /// The monotonic clock, in nanoseconds. It never goes back, and every core
    /// sees the same one.
    fn now() -> u64;
    /// Process `thread`, which blocked on `core` in the wait numbered `epoch`,
    /// is to be woken at `deadline` if nothing has by then: the host calls
    /// `Scheduler::timeout` with the same `thread` and `epoch` once the time
    /// has come, on any core, and need not take the entry back.
    fn deadline(core: usize, thread: usize, epoch: u64, deadline: u64);
}

/// What brought a process back to the kernel, apart from the timer, which is
/// handled without the scheduler's lock.
pub enum Event<F> {
    Fault(F),
    Syscall { number: u64, args: [u64; WORDS] },
}

/// A runnable process.
pub struct Run<C> {
    pub index: usize,
    pub root: usize,
    pub context: C,
}

/// What a core does after handling a process's system call or fault.
pub enum After<C> {
    /// It may run on.
    Continue(C),
    /// It waits, and the core is to run this partner, which the call made
    /// runnable, in its place and on the spot: the same-core fast path. As
    /// after `Stop`, the core must switch away from the caller's page tables
    /// (switching to the partner's does) and only then `park` the caller; the
    /// partner is not on any queue, and the core still holds the work it had.
    Switch(Run<C>),
    /// It waits, or it is gone.
    Stop,
}

/// Prints `Host::exit_detail`, and how many times the process's calls were
/// handed straight to their partner (see `Scheduler::handoff`), so it can sit
/// in a log line.
struct ExitDetail<H>(usize, u64, PhantomData<H>);

impl<H: Host> fmt::Display for ExitDetail<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        H::exit_detail(self.0, f)?;
        if self.1 != 0 {
            write!(f, ", {} direct switches", self.1)?;
        }
        Ok(())
    }
}

// The system-call interface: numbers, status codes and message encoding,
// shared with the `user` library through the `abi` crate.
pub use abi::{MAX_ACCEPT, NO_SLOT, NO_SLOTS, NONE, call, info, kind, status};
const _: () = {
    assert!(WORDS == abi::ARGS);
    assert!(CAPS == abi::CAPS);
    assert!(crate::ipc::WORDS == abi::MESSAGE_WORDS);
    assert!(BUDGET_SLOT == abi::BUDGET_SLOT);
    assert!(crate::timer::NEVER == abi::NEVER);
};

/// The four slots of a message's slots word.
fn slot_fields(word: u64) -> [u64; CAPS] {
    core::array::from_fn(|k| (word >> (16 * k)) & 0xffff)
}

/// The slots word that holds `slots`, each at its place.
fn pack_slots(slots: [Option<u64>; CAPS]) -> u64 {
    slots.iter().enumerate().fold(0, |word, (k, slot)| {
        word | slot.unwrap_or(NO_SLOT) << (16 * k)
    })
}

fn status_of(error: cap::Error) -> u64 {
    match error {
        cap::Error::NoCapability => status::NO_CAPABILITY,
        cap::Error::Full => status::FULL,
    }
}

/// The results a call gives: the status, then seven words.
type Results = [u64; WORDS];

/// The status and up to three more results, the others zero.
fn short([status, first, second, third]: [u64; 4]) -> Results {
    [status, first, second, third, 0, 0, 0, 0]
}

/// The results of `call::VERSION`: the status, major, minor and features.
fn version() -> Results {
    short([status::OK, abi::VERSION_MAJOR, abi::VERSION_MINOR, abi::feature::NONE])
}

/// Results now, or `None` if the caller now waits and is answered later.
type Reply = Result<Option<Results>, u64>;

const DONE: Reply = Ok(Some([status::OK, 0, 0, 0, 0, 0, 0, 0]));

pub use crate::ipc::Transfer;

/// What a process is doing, as far as who can wake it goes. Whoever it waits
/// for is queued on the object, in `Scheduler::threads`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    Receiving(ObjectId),
    /// In an endpoint's queue of senders, a caller among them.
    Sending(ObjectId),
    Waiting(ObjectId),
    /// A caller whose message was taken, waiting for the reply object to be
    /// used to answer it. It holds no capability to the reply object.
    Calling(ObjectId),
}

/// Shared memory mapped through a capability, removed when it is deleted.
#[derive(Clone, Copy)]
pub struct Mapping {
    pub address: usize,
    pub pages: usize,
    pub object: ObjectId,
    pub capability: u64,
}

/// What belongs to a process apart from its capabilities and its thread:
/// its address space and what pays for it. Under the global lock.
pub struct Process<H: Host> {
    pub name: &'static str,
    /// Pays for its address space; holds a reference.
    pub budget: ObjectId,
    /// How much of the budget its address space uses.
    pub charged: usize,
    pub space: AddressSpace<H>,
    pub mappings: [Option<Mapping>; MAX_MAPPINGS],
}

/// The reply object a thread waits to receive with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Armed {
    object: ObjectId,
    slot: Slot,
}

/// A process's thread: what a waker needs to make it run again. Its own lock,
/// below every object's, so that a wake-up can be made while holding the lock
/// of the object the thread waited on.
struct Thread<C> {
    state: State,
    /// Whether it waits with a deadline, which will wake it.
    timed: bool,
    /// While it waits to receive: the reply object it is armed with.
    armed: Option<Armed>,
    /// While it waits to receive: flags for what it will receive, as when
    /// the reply that came with the call found no caller.
    flags: u64,
    /// Here while it is blocked, or while the kernel handles its system call;
    /// in a queue or on a core while it is runnable.
    context: Option<C>,
    /// The core it last ran on, whose queue it goes back to when woken.
    last_core: usize,
    /// Its address space's root, for the `Run` it is queued as.
    root: usize,
    /// There is a process.
    alive: bool,
    /// Its core has finished stopping it (see `Scheduler::park`): the waker
    /// that finds it set puts it on a queue.
    parked: bool,
    /// It was woken before its core had parked it.
    woken: bool,
    /// How many of its calls were handed straight to their partner.
    direct: u64,
}

impl<C> Thread<C> {
    const fn new() -> Self {
        Thread {
            state: State::Ready,
            timed: false,
            armed: None,
            flags: 0,
            context: None,
            last_core: 0,
            root: 0,
            alive: false,
            parked: false,
            woken: false,
            direct: 0,
        }
    }
}

/// What belongs to one process's domain and is locked apart from the rest:
/// its capability table, and its thread.
struct Domain<C> {
    caps: SpinLock<cap::Table>,
    thread: SpinLock<Thread<C>>,
}

impl<C> Domain<C> {
    #[cfg(not(loom))]
    const fn new() -> Self {
        Domain {
            caps: SpinLock::new(cap::Table::new()),
            thread: SpinLock::new(Thread::new()),
        }
    }

    #[cfg(loom)]
    fn new() -> Self {
        Domain {
            caps: SpinLock::new(cap::Table::new()),
            thread: SpinLock::new(Thread::new()),
        }
    }
}

fn is_budget<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Budget { .. })
}

fn is_memory<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Memory { .. })
}

/// How many endpoints, notifications and reply objects can exist at once; a
/// slot of each kind has a lock of its own. Small under loom, whose models
/// build one scheduler per interleaving.
///
/// These pools are static and shared by every budget, and their slots cost no
/// pages: a budget pays only for its share of an object chunk. A program with
/// enough budget can therefore take every slot, after which `create_object`
/// answers `NO_MEMORY` to everyone. Making that bound per budget needs each
/// budget to count its slots, and the slots to be given back when it is torn
/// down; that waits for budget teardown.
const ENDPOINTS: usize = if cfg!(loom) { 4 } else { 1024 };
const NOTIFICATIONS: usize = if cfg!(loom) { 4 } else { 1024 };
const REPLIES: usize = if cfg!(loom) { 4 } else { 1024 };

/// Which of `N` slots are taken.
struct Slots<const N: usize>([bool; N]);

impl<const N: usize> Slots<N> {
    const fn new() -> Self {
        Slots([false; N])
    }

    fn take(&mut self) -> Option<Slot> {
        let slot = self.0.iter().position(|taken| !taken)?;
        self.0[slot] = true;
        Some(slot as Slot)
    }

    fn give_back(&mut self, slot: Slot) {
        assert!(self.0[usize::from(slot)], "slot freed twice");
        self.0[usize::from(slot)] = false;
    }
}

/// Everything that is not a plain IPC call needs this lock, and what it
/// guards: the processes' address spaces, the objects and what they cost,
/// and which IPC slots are in use. It is the outermost lock.
pub struct Global<H: Host> {
    pub processes: [Option<Process<H>>; MAX_PROCESSES],
    pub objects: Objects<H>,
    last_id: u64,
    /// How many cores take work, for spreading new processes.
    cores: usize,
    /// The process whose system call is being handled, by the core that
    /// holds the lock.
    current: Option<usize>,
    endpoint_slots: Slots<ENDPOINTS>,
    notification_slots: Slots<NOTIFICATIONS>,
    reply_slots: Slots<REPLIES>,
    /// For each endpoint slot: how many capabilities, in any table, name it
    /// with the `RECEIVE` right. Kept exactly: every place a capability is put
    /// in a table (`note_received`) and every deletion (`delete_capability`)
    /// updates it, and all of them run under this lock, so it needs no other.
    /// The IPC path, which never takes this lock, does not read it: when it
    /// falls to zero, the endpoint is closed (`Endpoint::close`) under the
    /// endpoint's own lock, and `CALL` and `SEND` read that flag there.
    receivers: [u32; ENDPOINTS],
    /// Which endpoints have been closed (their count fell from some to none).
    /// A closed endpoint never opens again: see `note_received`.
    closed: [bool; ENDPOINTS],
}

pub struct Scheduler<H: Host> {
    global: SpinLock<Global<H>>,
    domains: [Domain<H::Context>; MAX_PROCESSES],
    /// The state of every endpoint, notification and reply object, each under
    /// its own lock; the objects in `Global` say which slot is whose.
    endpoints: [SpinLock<Endpoint>; ENDPOINTS],
    notifications: [SpinLock<Notification>; NOTIFICATIONS],
    replies: [SpinLock<ReplyObject>; REPLIES],
    /// Who waits where, each thread's link under a lock of its own; see `ipc`.
    threads: Threads<MAX_PROCESSES>,
    /// Set while every process is being ended: none is queued again, since
    /// its address space is about to be freed.
    ending_all: AtomicBool,
    /// How many times a call took the global lock, for tests and reports.
    slow_calls: AtomicU64,
    /// How many `CALL`s and `REPLY_RECEIVE`s were handed straight to a
    /// partner on the same core (section 4.11), for tests and reports.
    fast_calls: AtomicU64,
    fast_replies: AtomicU64,
    /// Whether the same-core fast path is used at all: tests turn it off to
    /// compare it with the general path.
    fast_enabled: AtomicBool,
}

impl<H: Host> Default for Scheduler<H> {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! scheduler_body {
    () => {
        Scheduler {
            global: SpinLock::new(Global {
                processes: [const { None }; MAX_PROCESSES],
                objects: Objects::new(),
                last_id: 0,
                cores: 1,
                current: None,
                endpoint_slots: Slots::new(),
                notification_slots: Slots::new(),
                reply_slots: Slots::new(),
                receivers: [0; ENDPOINTS],
                closed: [false; ENDPOINTS],
            }),
            domains: array_of!(MAX_PROCESSES, Domain::new()),
            endpoints: array_of!(ENDPOINTS, SpinLock::new(Endpoint::new())),
            notifications: array_of!(NOTIFICATIONS, SpinLock::new(Notification::new())),
            replies: array_of!(REPLIES, SpinLock::new(ReplyObject::new())),
            threads: Threads::new(),
            ending_all: AtomicBool::new(false),
            slow_calls: AtomicU64::new(0),
            fast_calls: AtomicU64::new(0),
            fast_replies: AtomicU64::new(0),
            fast_enabled: AtomicBool::new(true),
        }
    };
}

/// What a system call did to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// It was answered, and runs on.
    Ran,
    /// It waits, and whoever wakes it answers it.
    Blocked,
    /// It waits as `Blocked`, and the call made this process runnable, on this
    /// core, to be run next without being queued: see `Scheduler::handoff`.
    Handoff(usize),
    /// It is gone.
    Ended,
}

/// Why waiting ends, and with what.
enum How {
    /// The thread runs again, with these results.
    Wake(Results),
    /// The thread is leaving: it is ending.
    Quiet,
}

/// Which waits a cancellation applies to, beyond the epoch.
#[derive(Clone, Copy)]
enum Filter {
    Any,
    /// Only a wait that has to do with the reply object in this slot.
    Reply(Slot),
}

/// A call that finds out, before it has changed anything, that it needs the
/// global lock after all, answers with this, and is made again with it held.
const RETRY: u64 = u64::MAX;

impl<H: Host> Scheduler<H> {
    /// Constant, so the scheduler, which is large, can be a static: built on
    /// the stack, it would overflow it.
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        scheduler_body!()
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        scheduler_body!()
    }

    fn lock_global(&self) -> Guard<'_, Global<H>> {
        self.global.lock_rank(rank::GLOBAL)
    }

    /// The global lock, for what a test or the kernel's boot code needs to
    /// look at or do while nothing else is running.
    pub fn global(&self) -> Guard<'_, Global<H>> {
        self.lock_global()
    }

    fn table(&self, p: usize) -> Guard<'_, cap::Table> {
        self.domains[p].caps.lock_rank(rank::TABLE | p as u32)
    }

    fn thread(&self, i: usize) -> Guard<'_, Thread<H::Context>> {
        self.domains[i].thread.lock_rank(rank::THREAD | i as u32)
    }

    fn endpoint(&self, slot: Slot) -> Guard<'_, Endpoint> {
        self.endpoints[usize::from(slot)].lock_rank(rank::OBJECT | u32::from(slot))
    }

    fn notification(&self, slot: Slot) -> Guard<'_, Notification> {
        self.notifications[usize::from(slot)]
            .lock_rank(rank::OBJECT | rank::NOTIFICATION | u32::from(slot))
    }

    fn reply_object(&self, slot: Slot) -> Guard<'_, ReplyObject> {
        self.replies[usize::from(slot)].lock_rank(rank::REPLY | u32::from(slot))
    }

    /// The global lock and every capability table, in the order of the lock
    /// ranks: what everything that is not a plain IPC call runs under.
    fn lock_slow(&self, current: Option<usize>) -> SlowLock<'_, H> {
        self.slow_calls.fetch_add(1, Relaxed);
        let mut guard = self.lock_global();
        guard.current = current;
        let tables = core::array::from_fn(|p| self.table(p));
        SlowLock {
            scheduler: self,
            tables,
            guard,
        }
    }

    /// Spreads new processes over the first `cores` cores' queues.
    pub fn set_cores(&self, cores: usize) {
        self.lock_global().cores = cores.clamp(1, H::MAX_CORES);
    }

    /// Ends process `i`: deletes its capabilities, frees its address space and
    /// gives its budget back what it used.
    pub fn end(&self, i: usize, why: fmt::Arguments) {
        let mut slow = self.lock_slow(None);
        slow.view().end(i, why);
    }

    /// Ends every process, for a reason. One ended may wake another, which
    /// must not be queued, as it is ended next.
    pub fn end_all(&self, why: fmt::Arguments) {
        let mut slow = self.lock_slow(None);
        slow.view().end_all(why);
    }

    /// For the kernel's end of the run: if no process can ever run again,
    /// ends them all and says so. `quiescent` says whether no core holds work
    /// and none is queued; it is asked with the global lock held, and so with
    /// no call that blocks anyone in progress. A process that waits with a
    /// deadline will be woken by it, so nothing is stuck while one does; it is
    /// looked for before and after, so that a deadline that set in or went
    /// off while the queues were looked at is not missed.
    pub fn end_if_stuck(&self, quiescent: impl FnOnce() -> bool, why: fmt::Arguments) -> bool {
        let mut slow = self.lock_slow(None);
        if self.has_deadlines() || !quiescent() || self.has_deadlines() {
            return false;
        }
        slow.view().end_all(why);
        true
    }

    /// Ends every process and destroys every object, in place.
    pub fn clear(&self) {
        let mut slow = self.lock_slow(None);
        let locked = slow.view();
        for process in &mut locked.g.processes {
            *process = None;
        }
        locked.g.objects.clear();
        locked.g.endpoint_slots = Slots::new();
        locked.g.notification_slots = Slots::new();
        locked.g.reply_slots = Slots::new();
        locked.g.receivers = [0; ENDPOINTS];
        locked.g.closed = [false; ENDPOINTS];
        for p in 0..MAX_PROCESSES {
            *locked.tables[p] = cap::Table::new();
            *self.thread(p) = Thread::new();
        }
        for slot in &self.endpoints {
            *slot.lock() = Endpoint::new();
        }
        for slot in &self.notifications {
            *slot.lock() = Notification::new();
        }
        for slot in &self.replies {
            *slot.lock() = ReplyObject::new();
        }
    }

    /// The kernel's own object, made at boot; running out of memory then is fatal.
    pub fn create(&self, object: Object<H>) -> ObjectId {
        let mut slow = self.lock_slow(None);
        slow.view().create(object)
    }

    /// Loads `image`, gives it `capabilities` in its first slots and `budget`
    /// in `BUDGET_SLOT`, and makes it ready to start with `argument` in its
    /// first argument register. The budget pays for its address space.
    ///
    /// Each capability is (object, rights, badge); a badge of zero is none.
    /// Badges given here are the boot code's to choose, and, being set, cannot
    /// be changed by the program (`DERIVE` sets a badge only once).
    pub fn spawn(
        &self,
        name: &'static str,
        image: &[u8],
        argument: usize,
        capabilities: &[(ObjectId, Rights, u64)],
        budget: ObjectId,
    ) -> Result<(), &'static str> {
        let mut slow = self.lock_slow(None);
        slow.view().spawn(
            name,
            argument,
            capabilities.iter().copied(),
            budget,
            |space| {
                let entry = elf::load(image, space)?;
                for i in 1..=STACK_PAGES {
                    space
                        .map(STACK_TOP - i * PAGE, Access::Data, |_| {})
                        .ok_or("out of memory or over its budget")?;
                }
                Ok(entry)
            },
        )
    }

    /// As `spawn`, for the model checks: a process whose address space holds
    /// nothing, which starts at 0.
    #[cfg(test)]
    pub fn spawn_bare(
        &self,
        name: &'static str,
        capabilities: &[(ObjectId, Rights)],
        budget: ObjectId,
    ) -> Result<(), &'static str> {
        let mut slow = self.lock_slow(None);
        slow.view()
            .spawn(
                name,
                0,
                capabilities.iter().map(|&(object, rights)| (object, rights, 0)),
                budget,
                |_| Ok(0),
            )
    }

    /// Gives process `to` a capability derived from the one in slot `slot` of
    /// process `from`, with the rights in `keep`, as `DERIVE` and a `SEND` would;
    /// returns its slot. For the model checks.
    #[cfg(test)]
    pub fn give(&self, from: usize, slot: u64, to: usize, keep: Rights) -> u64 {
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        let source = locked.tables[from].get(slot).expect("a capability to give");
        locked.g.last_id += 1;
        let capability = source.derive(locked.g.last_id, keep);
        locked.g.objects.acquire(source.object);
        locked.note_received(&capability);
        locked.tables[to].insert(capability).expect("room") as u64
    }

    /// Handles what brought process `i` back to the kernel on `core`.
    ///
    /// After `After::Stop` the core must switch away from the process's page
    /// tables and then call `park`; until it has, a waker only notes that the
    /// process was woken.
    pub fn finish(
        &self,
        i: usize,
        context: H::Context,
        event: Event<H::Fault>,
        core: usize,
    ) -> After<H::Context> {
        {
            let mut thread = self.thread(i);
            thread.context = Some(context);
            thread.last_core = core;
        }
        let flow = match event {
            Event::Fault(fault) => {
                let mut slow = self.lock_slow(Some(i));
                slow.view().end(i, format_args!("killed: {fault:x?}"));
                Flow::Ended
            }
            Event::Syscall { number, args } => self.syscall(i, number, args),
        };
        match flow {
            Flow::Ran => After::Continue(
                self.thread(i)
                    .context
                    .take()
                    .expect("its context is here"),
            ),
            Flow::Blocked | Flow::Ended => After::Stop,
            Flow::Handoff(next) => {
                let mut thread = self.thread(next);
                After::Switch(Run {
                    index: next,
                    root: thread.root,
                    context: thread.context.take().expect("its context is here"),
                })
            }
        }
    }

    /// The core that handled a call that blocked process `i` has stopped
    /// using its page tables, and the process may now be run elsewhere. If it
    /// was woken meanwhile it is returned, for this core to run; otherwise
    /// whoever wakes it queues it.
    pub fn park(&self, i: usize) -> Option<Run<H::Context>> {
        let mut thread = self.thread(i);
        if !thread.alive {
            return None;
        }
        if thread.woken {
            thread.woken = false;
            let context = thread.context.take().expect("a woken process has its context");
            return Some(Run {
                index: i,
                root: thread.root,
                context,
            });
        }
        thread.parked = true;
        None
    }

    /// The partner of a call that took the fast path is handed to the core
    /// directly: wakes parked process `i` with `values` as `wake` does, but
    /// leaves it, and its context, to `finish` to return as `After::Switch`
    /// instead of putting it on a run queue. Called with the object's lock
    /// held, and only for a process that is `parked` and last ran on this core.
    fn wake_directly(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        assert!(thread.parked, "only a stopped process is handed over");
        thread.state = State::Ready;
        thread.timed = false;
        thread.parked = false;
        H::set_result(
            thread.context.as_mut().expect("a blocked process has its context"),
            values,
        );
    }

    /// Sets the results of process `i`'s system call.
    fn answer(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        H::set_result(
            thread.context.as_mut().expect("process is running"),
            values,
        );
    }

    /// Makes blocked process `i` runnable, with `values` as its system call's
    /// result, on the queue of the core it last ran on, once its own core has
    /// stopped it. Called with the lock of the object it waited on held; the
    /// object's lock is what makes this the only wake-up of this wait.
    fn wake(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        thread.state = State::Ready;
        thread.timed = false;
        H::set_result(
            thread.context.as_mut().expect("a blocked process has its context"),
            values,
        );
        if self.ending_all.load(Acquire) {
            // About to be ended.
            return;
        }
        if thread.parked {
            thread.parked = false;
            let context = thread.context.take().expect("its context is here");
            H::enqueue(
                thread.last_core,
                Run {
                    index: i,
                    root: thread.root,
                    context,
                },
            );
        } else {
            thread.woken = true;
        }
    }

    /// Wakes `i` at `deadline`, if it is one: `epoch` is the wait it ends. On
    /// the core that is handling the call, which is where the thread blocked.
    fn set_deadline(&self, i: usize, epoch: u64, deadline: u64) {
        if deadline != NEVER {
            let core = {
                let mut thread = self.thread(i);
                thread.timed = true;
                thread.last_core
            };
            H::deadline(core, i, epoch, deadline);
        }
    }

    /// Ends the wait of thread `t`, if it is still in the one that began at
    /// `epoch` (any, if none is given) and, with a `filter`, is about that
    /// reply object: takes it out of whatever it waits in, and wakes it as
    /// `how` says. True if it did.
    ///
    /// The wait is read without any lock, which only says which lock to take;
    /// under that lock it is read again, and if it moved on meanwhile, as a
    /// caller whose message was taken does, the new lock is taken instead. A
    /// wait that has ended, however it ended, finds nothing to do.
    fn cancel(&self, t: usize, epoch: Option<u64>, filter: Filter, how: &How) -> bool {
        loop {
            let Some(wait) = self.threads.wait(t) else {
                return false;
            };
            if epoch.is_some_and(|epoch| epoch != wait.epoch) {
                return false;
            }
            match wait.on {
                Queued::Senders | Queued::Receivers => {
                    let mut endpoint = self.endpoint(wait.slot);
                    if self.threads.wait(t) != Some(wait) {
                        continue;
                    }
                    let armed = {
                        let thread = self.thread(t);
                        thread.armed
                    };
                    if let Filter::Reply(slot) = filter {
                        if wait.on != Queued::Receivers || armed.map(|a| a.slot) != Some(slot) {
                            return false;
                        }
                    }
                    endpoint.remove(&self.threads, t);
                    let armed = {
                        let mut thread = self.thread(t);
                        thread.flags = 0;
                        thread.armed.take()
                    };
                    if let Some(armed) = armed {
                        let mut reply = self.reply_object(armed.slot);
                        if reply.state() == ReplyState::Armed(t) {
                            reply.clear();
                        }
                    }
                    return self.ended(t, how);
                }
                Queued::Waiters => {
                    let mut notification = self.notification(wait.slot);
                    if self.threads.wait(t) != Some(wait) {
                        continue;
                    }
                    if matches!(filter, Filter::Reply(_)) {
                        return false;
                    }
                    notification.remove(&self.threads, t);
                    return self.ended(t, how);
                }
                Queued::Reply => {
                    let mut reply = self.reply_object(wait.slot);
                    if self.threads.wait(t) != Some(wait) {
                        continue;
                    }
                    if matches!(filter, Filter::Reply(slot) if slot != wait.slot) {
                        return false;
                    }
                    self.threads.release_hold(t);
                    if reply.state() == ReplyState::Bound(t) {
                        reply.clear();
                    }
                    return self.ended(t, how);
                }
                Queued::No => return false,
            }
        }
    }

    fn ended(&self, t: usize, how: &How) -> bool {
        match how {
            How::Wake(values) => self.wake(t, *values),
            How::Quiet => {
                let mut thread = self.thread(t);
                thread.state = State::Ready;
                thread.timed = false;
            }
        }
        true
    }

    /// The deadline of the wait numbered `epoch` of process `i` has come:
    /// wakes it with `TIMED_OUT`, unless it has been woken since, or is
    /// waiting again, or is another process, which the epoch says.
    pub fn timeout(&self, i: usize, epoch: u64) {
        self.cancel(
            i,
            Some(epoch),
            Filter::Any,
            &How::Wake(short([status::TIMED_OUT, 0, 0, 0])),
        );
    }

    /// How many `CALL`s were handed straight to a receiver on the same core.
    pub fn fast_calls(&self) -> u64 {
        self.fast_calls.load(Relaxed)
    }

    /// How many `REPLY_RECEIVE`s were handed straight to the caller they
    /// answered, on the same core.
    pub fn fast_replies(&self) -> u64 {
        self.fast_replies.load(Relaxed)
    }

    /// Turns the same-core fast path on or off. On by default.
    pub fn set_fast_path(&self, enabled: bool) {
        self.fast_enabled.store(enabled, Relaxed);
    }

    /// How many times the global lock has been taken, with every table, by a
    /// call or by the kernel: the calls that stay off it do not count.
    pub fn slow_calls(&self) -> u64 {
        self.slow_calls.load(Relaxed)
    }

    /// Process `i`'s state: what it waits for, if it does.
    pub fn state(&self, i: usize) -> State {
        self.thread(i).state
    }

    /// Whether there is a process `i`.
    pub fn alive(&self, i: usize) -> bool {
        self.thread(i).alive
    }

    /// The capability in slot `slot` of process `p`, if there is one.
    pub fn capability_of(&self, p: usize, slot: u64) -> Option<Capability> {
        self.table(p).get(slot).ok()
    }

    /// Whether some process waits for a deadline, so that it will be woken
    /// though nothing is running and nothing is runnable.
    pub fn has_deadlines(&self) -> bool {
        (0..MAX_PROCESSES).any(|i| self.thread(i).timed)
    }

    /// The state of the reply object `id`.
    pub fn reply_state(&self, id: ObjectId) -> Option<ReplyState> {
        let slot = match self.lock_global().objects.get(id)? {
            Object::Reply(slot) => *slot,
            _ => return None,
        };
        Some(self.reply_object(slot).state())
    }

    /// Dispatches system call `number` of process `i`.
    pub fn syscall(&self, i: usize, number: u64, args: [u64; WORDS]) -> Flow {
        match number {
            call::CALL | call::SEND | call::RECEIVE | call::REPLY | call::REPLY_RECEIVE
            | call::SIGNAL | call::WAIT => self.ipc(i, number, args),
            call::CLOCK => {
                self.answer(i, short([status::OK, H::now(), 0, 0]));
                Flow::Ran
            }
            call::VERSION => {
                self.answer(i, version());
                Flow::Ran
            }
            _ => {
                let mut slow = self.lock_slow(Some(i));
                slow.view().syscall(i, number, args)
            }
        }
    }

    /// Gives process `i` the results of a call that has them, or notes that it
    /// now waits.
    fn complete(&self, i: usize, reply: Reply) -> Flow {
        match reply {
            Ok(Some(values)) => self.answer(i, values),
            Ok(None) => return Flow::Blocked,
            Err(status) => self.answer(i, short([status, 0, 0, 0])),
        }
        Flow::Ran
    }

    /// The calls on the IPC path. Each takes only the caller's capability
    /// table and the locks of the objects it names, unless it carries
    /// capabilities, or finds that it must take some, which need the global
    /// lock: then it is made again with that lock held, before it has
    /// changed anything.
    fn ipc(&self, i: usize, number: u64, args: [u64; WORDS]) -> Flow {
        if matches!(number, call::CALL | call::REPLY_RECEIVE) {
            if let Some(next) = self.handoff(i, number, args) {
                return Flow::Handoff(next);
            }
        }
        let carries = matches!(number, call::CALL | call::SEND | call::REPLY | call::REPLY_RECEIVE)
            && slot_fields(args[2]).iter().any(|&slot| slot != NO_SLOT);
        let mut slow = carries;
        loop {
            let mut held = if slow {
                Held::Slow(self.lock_slow(Some(i)))
            } else {
                Held::Fast {
                    caller: i,
                    table: self.table(i),
                }
            };
            let reply = match number {
                call::CALL => self.send(&mut held, i, args, true),
                call::SEND => self.send(&mut held, i, args, false),
                call::RECEIVE => self.receive(&mut held, i, args[0], args[3]),
                call::REPLY => self.reply(&mut held, i, args),
                call::REPLY_RECEIVE => self.reply_receive(&mut held, i, args),
                call::SIGNAL => self.signal(&mut held, i, args[0]),
                call::WAIT => self.wait(&mut held, i, args[0], args[1], args[3]),
                _ => unreachable!("not an IPC call"),
            };
            drop(held);
            if reply == Err(RETRY) {
                slow = true;
                continue;
            }
            return self.complete(i, reply);
        }
    }

    /// The same-core fast path of `CALL` and `REPLY_RECEIVE` (section 4.11):
    /// if the partner is stopped on this core and nothing needs more than
    /// the caller's table and the two objects, does the call and returns the
    /// partner for the core to run next, in place of the caller, which waits
    /// (a `CALL`) or goes on to wait to receive (a `REPLY_RECEIVE`). Otherwise
    /// it has changed nothing and returns `None`, and the general path makes
    /// the call, which gives the same result: the fast path does what that
    /// would, with the same locks in the same order, but for the global lock,
    /// the run queues and the timer queue, which it never takes.
    ///
    /// It applies when the message carries no capabilities, the call has no
    /// deadline, and the partner is `parked` (its core has finished stopping
    /// it) and last ran on the caller's core, so nothing is left to hand over
    /// to another core. A deadline the partner or a bound caller has is left
    /// as it is, for its epoch to make a no-op, as on the general path.
    fn handoff(&self, i: usize, number: u64, args: [u64; WORDS]) -> Option<usize> {
        if !self.fast_enabled.load(Relaxed) || self.ending_all.load(Acquire) {
            return None;
        }
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        if deadline != NEVER || slot_fields(slots).iter().any(|&slot| slot != NO_SLOT) {
            return None;
        }
        // The table first: its lock ranks below the thread's.
        let table = self.table(i);
        let core = self.thread(i).last_core;
        if number == call::CALL {
            let sending = ipc_capability(&table, target & 0xffff, rights::SEND, Kind::Endpoint).ok()?;
            let accept = (target >> 32) & 0xffff;
            if accept > MAX_ACCEPT {
                return None;
            }
            // No capabilities (checked above), so none of `parcel`'s checks
            // can fail: the message is built directly, as `parcel` would.
            let parcel = Parcel {
                info: info & (info::LABEL | info::MOVE),
                words: [w0, w1, w2, w3],
                transfers: [None; CAPS],
                badge: sending.badge,
                via: sending.id,
                call: true,
                accept: accept as u8,
            };
            let mut endpoint = self.endpoint(sending.slot);
            // A closed endpoint has no receiver, so this would fall back; it
            // is said anyway, for the general path to answer `GONE`.
            if endpoint.is_closed() {
                return None;
            }
            let receiver = endpoint.receiver(&self.threads)?;
            let armed = self.thread(receiver).armed?;
            if !self.stopped_on(receiver, core) {
                return None;
            }
            let mut reply = self.reply_object(armed.slot);
            endpoint.take_receiver(&self.threads);
            let flags = {
                let mut thread = self.thread(receiver);
                thread.armed = None;
                core::mem::take(&mut thread.flags)
            };
            reply.bind(i, parcel.accept);
            let [w0, w1, w2, w3] = parcel.words;
            self.wake_directly(
                receiver,
                [
                    status::OK,
                    parcel.info & info::LABEL | flags | info::CALLED,
                    NO_SLOTS,
                    parcel.badge,
                    w0,
                    w1,
                    w2,
                    w3,
                ],
            );
            // No deadline: the wait for the answer has none.
            self.threads.begin_hold(i, armed.slot);
            {
                let mut thread = self.thread(i);
                thread.state = State::Calling(armed.object);
                thread.direct += 1;
            }
            self.fast_calls.fetch_add(1, Relaxed);
            Some(receiver)
        } else {
            let (endpoint, reply, accept) = self.receiving(&table, target).ok()?;
            let mut queue = self.endpoint(endpoint.slot);
            let mut state = self.reply_object(reply.slot);
            // A caller to answer, and nobody to receive from: then it waits.
            let ReplyState::Bound(caller) = state.state() else {
                return None;
            };
            if queue.has_senders() || !self.stopped_on(caller, core) {
                return None;
            }
            // No capabilities (checked above): only the label and words go.
            self.threads.release_hold(caller);
            state.clear();
            self.wake_directly(
                caller,
                [
                    status::OK,
                    info & info::LABEL,
                    NO_SLOTS,
                    0,
                    w0,
                    w1,
                    w2,
                    w3,
                ],
            );
            // The receive that follows finds nothing, and waits, with no deadline.
            queue.queue_receiver(&self.threads, i);
            state.arm(i, accept);
            {
                let mut thread = self.thread(i);
                thread.state = State::Receiving(endpoint.object);
                thread.armed = Some(Armed {
                    object: reply.object,
                    slot: reply.slot,
                });
                thread.flags = 0;
                thread.direct += 1;
            }
            self.fast_replies.fetch_add(1, Relaxed);
            Some(caller)
        }
    }

    /// Whether process `p` is alive, stopped by the core it last ran on and
    /// parked, and that core is `core`: it is then not running anywhere, has
    /// its context here, and is not about to be handed to another core.
    fn stopped_on(&self, p: usize, core: usize) -> bool {
        let thread = self.thread(p);
        thread.alive && thread.parked && thread.last_core == core && thread.context.is_some()
    }

    /// `CALL` and `SEND`: `args` are the endpoint (low 16 bits; a call also
    /// takes how many capabilities it will accept in the reply, from bit 32),
    /// info, slots, deadline and four words.
    ///
    /// Locks, in order: the caller's table; the endpoint; the reply object of
    /// a receiver that waits.
    fn send(&self, held: &mut Held<'_, H>, i: usize, args: [u64; WORDS], call: bool) -> Reply {
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let sending = ipc_capability(held.table(i), target & 0xffff, rights::SEND, Kind::Endpoint)?;
        let accept = (target >> 32) & 0xffff;
        if call && accept > MAX_ACCEPT {
            return Err(status::INVALID);
        }
        let parcel = parcel(
            held.table(i),
            sending.rights & rights::GRANT != 0,
            [info, slots, w0, w1, w2, w3],
            Some(&sending),
            call.then_some(accept as u8),
        )?;
        let expired = deadline != NEVER && deadline <= H::now();
        let mut endpoint = self.endpoint(sending.slot);
        // No capability to receive is left: nobody will ever answer. Whatever
        // its deadline, the message fails at once with `GONE`, which is
        // checked before the deadline so that the answer does not depend on
        // the time, and nothing of it is kept.
        if endpoint.is_closed() {
            return Err(status::GONE);
        }
        // A call that is already late is not made: no answer could come in time.
        if call && expired {
            return Err(status::TIMED_OUT);
        }
        if let Some(receiver) = endpoint.receiver(&self.threads) {
            let armed = self
                .thread(receiver)
                .armed
                .expect("a waiting receiver is armed");
            let mut reply = self.reply_object(armed.slot);
            let carries = parcel.has_transfers();
            // If it cannot take the capabilities it keeps waiting.
            if carries {
                held.slow()?
                    .can_take(i, receiver, reply.accept(), &parcel.transfers)?;
            }
            endpoint.take_receiver(&self.threads);
            let landed = if carries {
                held.slow()?.transfer(i, receiver, &parcel)
            } else {
                NO_SLOTS
            };
            let mut flags = {
                let mut thread = self.thread(receiver);
                thread.armed = None;
                core::mem::take(&mut thread.flags)
            };
            if call {
                flags |= info::CALLED;
                reply.bind(i, parcel.accept);
            } else {
                reply.clear();
            }
            self.wake(
                receiver,
                [
                    status::OK,
                    parcel.info & info::LABEL | flags,
                    landed,
                    parcel.badge,
                    w0,
                    w1,
                    w2,
                    w3,
                ],
            );
            if !call {
                return DONE;
            }
            // Its deadline now runs for the answer.
            let epoch = self.threads.begin_hold(i, armed.slot);
            self.thread(i).state = State::Calling(armed.object);
            self.set_deadline(i, epoch, deadline);
            return Ok(None);
        }
        // `deadline` 0 delivers only to a receiver that already waits.
        if expired {
            return Err(status::TIMED_OUT);
        }
        let epoch = endpoint.queue_sender(&self.threads, i, parcel);
        self.thread(i).state = State::Sending(sending.object);
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// The endpoint, reply object and number of capabilities a receiving call
    /// names in its first word.
    fn receiving(
        &self,
        table: &cap::Table,
        target: u64,
    ) -> Result<(Capability, Capability, u8), u64> {
        let endpoint = ipc_capability(table, target & 0xffff, rights::RECEIVE, Kind::Endpoint)?;
        let reply = ipc_capability(table, (target >> 16) & 0xffff, 0, Kind::Reply)?;
        let accept = (target >> 32) & 0xffff;
        if accept > MAX_ACCEPT {
            return Err(status::INVALID);
        }
        Ok((endpoint, reply, accept as u8))
    }

    fn receive(&self, held: &mut Held<'_, H>, i: usize, target: u64, deadline: u64) -> Reply {
        let (endpoint, reply, accept) = self.receiving(held.table(i), target)?;
        let mut queue = self.endpoint(endpoint.slot);
        let mut state = self.reply_object(reply.slot);
        if state.state() != ReplyState::Idle {
            return Err(status::INVALID);
        }
        self.receive_on(
            held,
            i,
            (&mut queue, endpoint.object),
            (&mut state, reply),
            accept,
            deadline,
            0,
        )
    }

    /// Takes the sender or caller that has waited longest, or waits for one
    /// until `deadline`, armed with `reply`. `lost` is a flag to set in what
    /// it receives. Holds the endpoint and the reply object.
    #[allow(clippy::too_many_arguments)]
    fn receive_on(
        &self,
        held: &mut Held<'_, H>,
        i: usize,
        (endpoint, endpoint_object): (&mut Endpoint, ObjectId),
        (reply, reply_capability): (&mut ReplyObject, Capability),
        accept: u8,
        deadline: u64,
        lost: u64,
    ) -> Reply {
        // A sender's capabilities are taken under the global lock.
        if !held.is_slow() && endpoint.senders_carry(&self.threads) {
            return Err(RETRY);
        }
        // Longest waiting first; one whose capabilities cannot be taken is
        // told so, and the next is tried.
        while let Some((sender, parcel)) =
            endpoint.take_sender_holding(&self.threads, Some(reply_capability.slot))
        {
            let carries = parcel.has_transfers();
            let taken = if carries {
                held.slow()
                    .expect("a sender's capabilities were checked for")
                    .can_take(sender, i, accept, &parcel.transfers)
            } else {
                Ok(())
            };
            match taken {
                Ok(()) => {
                    let landed = if carries {
                        held.slow()
                            .expect("a sender's capabilities were checked for")
                            .transfer(sender, i, &parcel)
                    } else {
                        NO_SLOTS
                    };
                    let mut flags = lost;
                    if parcel.call {
                        // It waits on, for the answer, in the same wait.
                        self.thread(sender).state = State::Calling(reply_capability.object);
                        reply.bind(sender, parcel.accept);
                        flags |= info::CALLED;
                    } else {
                        self.wake(sender, short([status::OK, 0, 0, 0]));
                    }
                    let [w0, w1, w2, w3] = parcel.words;
                    return Ok(Some([
                        status::OK,
                        parcel.info & info::LABEL | flags,
                        landed,
                        parcel.badge,
                        w0,
                        w1,
                        w2,
                        w3,
                    ]));
                }
                Err(status) => {
                    if parcel.call {
                        self.threads.release_hold(sender);
                    }
                    self.wake(sender, short([status, 0, 0, 0]));
                }
            }
        }
        // `deadline` 0 takes only what is there.
        if deadline != NEVER && deadline <= H::now() {
            return Err(status::TIMED_OUT);
        }
        let epoch = endpoint.queue_receiver(&self.threads, i);
        reply.arm(i, accept);
        {
            let mut thread = self.thread(i);
            thread.state = State::Receiving(endpoint_object);
            thread.armed = Some(Armed {
                object: reply_capability.object,
                slot: reply_capability.slot,
            });
            thread.flags = lost;
        }
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// `REPLY`: answers the caller bound to the reply object in `w0`.
    fn reply(&self, held: &mut Held<'_, H>, i: usize, args: [u64; WORDS]) -> Reply {
        let [slot, info, slots, _, w0, w1, w2, w3] = args;
        let reply = ipc_capability(held.table(i), slot, 0, Kind::Reply)?;
        let answer = parcel(held.table(i), true, [info, slots, w0, w1, w2, w3], None, None)?;
        let mut state = self.reply_object(reply.slot);
        if self.answer_caller(held, i, &mut state, &answer)? {
            DONE
        } else {
            Err(status::GONE)
        }
    }

    /// `REPLY_RECEIVE`: answers the caller bound to the reply object, if
    /// there is one, and receives with it. Everything it checks is checked
    /// before it does either.
    fn reply_receive(&self, held: &mut Held<'_, H>, i: usize, args: [u64; WORDS]) -> Reply {
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let (endpoint, reply, accept) = self.receiving(held.table(i), target)?;
        let mut queue = self.endpoint(endpoint.slot);
        let mut state = self.reply_object(reply.slot);
        if matches!(state.state(), ReplyState::Armed(_)) {
            return Err(status::INVALID);
        }
        let answer = parcel(held.table(i), true, [info, slots, w0, w1, w2, w3], None, None)?;
        // Not once the answer is given: see `receive_on`.
        if !held.is_slow() && queue.senders_carry(&self.threads) {
            return Err(RETRY);
        }
        let lost = if self.answer_caller(held, i, &mut state, &answer)? {
            0
        } else {
            info::REPLY_LOST
        };
        self.receive_on(
            held,
            i,
            (&mut queue, endpoint.object),
            (&mut state, reply),
            accept,
            deadline,
            lost,
        )
    }

    /// Gives the caller bound to `reply` the answer `answer`, from `i`, and
    /// wakes it. False if there is none, as when its deadline passed. A caller
    /// that cannot take what the answer carries keeps waiting, and the
    /// answerer is told `REFUSED`.
    fn answer_caller(
        &self,
        held: &mut Held<'_, H>,
        i: usize,
        reply: &mut ReplyObject,
        answer: &Parcel,
    ) -> Result<bool, u64> {
        let ReplyState::Bound(caller) = reply.state() else {
            return Ok(false);
        };
        let carries = answer.has_transfers();
        if carries {
            held.slow()?
                .can_take(i, caller, reply.accept(), &answer.transfers)?;
        }
        let landed = if carries {
            held.slow()?.transfer(i, caller, answer)
        } else {
            NO_SLOTS
        };
        self.threads.release_hold(caller);
        reply.clear();
        let [w0, w1, w2, w3] = answer.words;
        self.wake(
            caller,
            [
                status::OK,
                answer.info & info::LABEL,
                landed,
                0,
                w0,
                w1,
                w2,
                w3,
            ],
        );
        Ok(true)
    }

    /// `SIGNAL`: sets the bits, then serves the waiters. Locks the
    /// notification alone.
    fn signal(&self, held: &mut Held<'_, H>, i: usize, slot: u64) -> Reply {
        let signalling = ipc_capability(
            held.table(i),
            slot,
            rights::SIGNAL,
            Kind::Notification,
        )?;
        let mut notification = self.notification(signalling.slot);
        // Without a badge, bit 0.
        notification.signal(signalling.badge.max(1));
        while let Some((waiter, bits)) = notification.next_waiter(&self.threads) {
            self.wake(waiter, short([status::OK, bits, 0, 0]));
        }
        DONE
    }

    /// Collects the bits of `mask` (all, if it is zero) that are set, or
    /// waits for one until `deadline`.
    fn wait(&self, held: &mut Held<'_, H>, i: usize, slot: u64, mask: u64, deadline: u64) -> Reply {
        let waiting = ipc_capability(held.table(i), slot, rights::WAIT, Kind::Notification)?;
        let mut notification = self.notification(waiting.slot);
        let bits = notification.take(mask);
        if bits != 0 {
            return Ok(Some(short([status::OK, bits, 0, 0])));
        }
        // A deadline already past means not to wait.
        if deadline != NEVER && deadline <= H::now() {
            return Err(status::TIMED_OUT);
        }
        let epoch = notification.queue_waiter(&self.threads, i, mask);
        self.thread(i).state = State::Waiting(waiting.object);
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// Checks that what processes wait in and what reply objects say agree:
    /// a process that receives is the one its reply object is armed with, a
    /// caller that waits is the one it is bound to, and the reverse. Panics
    /// if not. For tests, between calls.
    pub fn check_waits(&self) {
        let mut slow = self.lock_slow(None);
        let locked = slow.view();
        let state = |reply: Slot| self.reply_object(reply).state();
        let slot_of = |reply: ObjectId| match locked.g.objects.get(reply) {
            Some(Object::Reply(slot)) => *slot,
            _ => panic!("a wait names an object that is not a reply"),
        };
        for i in 0..MAX_PROCESSES {
            let (alive, thread_state, armed, flags) = {
                let thread = self.thread(i);
                (thread.alive, thread.state, thread.armed, thread.flags)
            };
            if !alive {
                continue;
            }
            match thread_state {
                State::Receiving(_) => {
                    let armed = armed.expect("a receiver is armed");
                    assert_eq!(state(armed.slot), ReplyState::Armed(i));
                    assert_eq!(slot_of(armed.object), armed.slot);
                    assert!(self.threads.is_queued(i));
                }
                State::Calling(reply) => {
                    assert_eq!(state(slot_of(reply)), ReplyState::Bound(i));
                    assert!(self.threads.is_queued(i));
                    assert!(armed.is_none());
                }
                State::Ready => {
                    assert!(armed.is_none(), "a running process is not armed");
                    assert_eq!(flags, 0);
                    assert!(!self.threads.is_queued(i));
                }
                State::Sending(_) | State::Waiting(_) => {
                    assert!(armed.is_none());
                    assert!(self.threads.is_queued(i));
                }
            }
        }
        for (p, _, capability) in locked.capabilities() {
            if capability.kind != Kind::Reply {
                continue;
            }
            match state(capability.slot) {
                ReplyState::Idle => {}
                ReplyState::Armed(t) => {
                    let thread = self.thread(t);
                    assert!(thread.alive, "an armed receiver");
                    assert_eq!(
                        thread.armed.map(|a| a.object),
                        Some(capability.object),
                        "held by {p}"
                    );
                }
                ReplyState::Bound(t) => {
                    let thread = self.thread(t);
                    assert!(thread.alive, "a bound caller");
                    assert_eq!(thread.state, State::Calling(capability.object));
                }
            }
        }
    }
}

/// The capability in `slot` of `table`, if it names the right kind of IPC
/// object and has every right in `needed`. No object is looked up: the
/// capability itself says.
fn ipc_capability(
    table: &cap::Table,
    slot: u64,
    needed: Rights,
    kind: Kind,
) -> Result<Capability, u64> {
    let capability = table.get(slot).map_err(status_of)?;
    if capability.kind != kind {
        return Err(status::NO_CAPABILITY);
    }
    if capability.rights & needed != needed {
        return Err(status::NOT_PERMITTED);
    }
    Ok(capability)
}

/// The message a call sends, checked: `words` are info, slots and the four
/// data words. `call` is the number of capabilities the reply may carry, for
/// a call.
fn parcel(
    table: &cap::Table,
    grant: bool,
    [info, slots, w0, w1, w2, w3]: [u64; 6],
    through: Option<&Capability>,
    call: Option<u8>,
) -> Result<Parcel, u64> {
    let moving = info & info::MOVE != 0;
    let mut transfers = [None; CAPS];
    for (k, slot) in slot_fields(slots).into_iter().enumerate() {
        if slot == NO_SLOT {
            continue;
        }
        if transfers
            .iter()
            .flatten()
            .any(|t: &Transfer| t.slot == slot)
        {
            return Err(status::INVALID);
        }
        let capability = table.get(slot).map_err(status_of)?;
        // A reply goes where it is sent, and leaves where it was.
        if capability.kind == Kind::Reply && !moving {
            return Err(status::NOT_PERMITTED);
        }
        transfers[k] = Some(Transfer {
            slot,
            id: capability.id,
            rights: capability.rights,
        });
    }
    if !grant && transfers.iter().any(Option::is_some) {
        return Err(status::NOT_PERMITTED);
    }
    Ok(Parcel {
        info: info & (info::LABEL | info::MOVE),
        words: [w0, w1, w2, w3],
        transfers,
        badge: through.map_or(0, |c| c.badge),
        via: through.map_or(0, |c| c.id),
        call: call.is_some(),
        accept: call.unwrap_or(0),
    })
}

/// What a call on the IPC path holds: just the caller's table, or the global
/// lock with every table.
enum Held<'a, H: Host> {
    Fast {
        caller: usize,
        table: Guard<'a, cap::Table>,
    },
    Slow(SlowLock<'a, H>),
}

impl<'a, H: Host> Held<'a, H> {
    fn is_slow(&self) -> bool {
        matches!(self, Held::Slow(_))
    }

    fn table(&self, p: usize) -> &cap::Table {
        match self {
            Held::Fast { caller, table } => {
                assert_eq!(*caller, p, "a fast call reads only its caller's table");
                table
            }
            Held::Slow(lock) => &lock.tables[p],
        }
    }

    /// The global state, if the call holds it; else the call is to be made
    /// again with it, and must not have changed anything.
    fn slow(&mut self) -> Result<Locked<'_, 'a, H>, u64> {
        match self {
            Held::Fast { .. } => Err(RETRY),
            Held::Slow(lock) => Ok(lock.view()),
        }
    }
}

/// The global lock and every capability table, held.
struct SlowLock<'a, H: Host> {
    scheduler: &'a Scheduler<H>,
    /// First, so the tables go before the global lock does.
    tables: [Guard<'a, cap::Table>; MAX_PROCESSES],
    guard: Guard<'a, Global<H>>,
}

impl<'a, H: Host> SlowLock<'a, H> {
    fn view(&mut self) -> Locked<'_, 'a, H> {
        Locked {
            s: self.scheduler,
            g: &mut self.guard,
            tables: &mut self.tables,
        }
    }
}

/// What a system call that is not a plain IPC call works on: everything that
/// is under the global lock, and every capability table.
struct Locked<'l, 't, H: Host> {
    s: &'l Scheduler<H>,
    g: &'l mut Global<H>,
    tables: &'l mut [Guard<'t, cap::Table>; MAX_PROCESSES],
}

impl<H: Host> Locked<'_, '_, H> {
    fn process(&mut self, i: usize) -> &mut Process<H> {
        self.g.processes[i].as_mut().expect("no such process")
    }

    /// Makes sure no core can still reach pages just unmapped from process
    /// `p`; see `Shootdown`.
    fn shootdown(&self, p: usize) {
        H::unmapped(p, self.g.current);
    }

    /// The capability in `slot`, if it names the right kind of object and has
    /// every right in `needed`.
    fn capability(
        &self,
        i: usize,
        slot: u64,
        needed: Rights,
        kind: fn(&Object<H>) -> bool,
    ) -> Result<Capability, u64> {
        let capability = self.tables[i].get(slot).map_err(status_of)?;
        if !self.g.objects.get(capability.object).is_some_and(kind) {
            return Err(status::NO_CAPABILITY);
        }
        if capability.rights & needed != needed {
            return Err(status::NOT_PERMITTED);
        }
        Ok(capability)
    }

    fn new_capability(
        &mut self,
        object: ObjectId,
        rights: Rights,
        parent: Option<u64>,
    ) -> Capability {
        let (kind, slot) = self
            .g
            .objects
            .get(object)
            .map_or((Kind::Other, 0), Object::ipc);
        self.g.objects.acquire(object);
        self.g.last_id += 1;
        Capability {
            object,
            rights,
            id: self.g.last_id,
            parent,
            badge: 0,
            kind,
            slot,
        }
    }

    /// Gives an IPC object the slot of its own, which it will be found by.
    /// False if there are no more.
    fn assign_slot(&mut self, object: &mut Object<H>) -> bool {
        match object {
            Object::Endpoint(slot) => {
                let Some(taken) = self.g.endpoint_slots.take() else {
                    return false;
                };
                *slot = taken;
                self.g.receivers[usize::from(taken)] = 0;
                self.g.closed[usize::from(taken)] = false;
                *self.s.endpoints[usize::from(taken)].lock() = {
                    let mut endpoint = Endpoint::new();
                    endpoint.set_slot(taken);
                    endpoint
                };
            }
            Object::Notification(slot) => {
                let Some(taken) = self.g.notification_slots.take() else {
                    return false;
                };
                *slot = taken;
                *self.s.notifications[usize::from(taken)].lock() = {
                    let mut notification = Notification::new();
                    notification.set_slot(taken);
                    notification
                };
            }
            Object::Reply(slot) => {
                let Some(taken) = self.g.reply_slots.take() else {
                    return false;
                };
                *slot = taken;
                *self.s.replies[usize::from(taken)].lock() = {
                    let mut reply = ReplyObject::new();
                    reply.set_slot(taken);
                    reply
                };
            }
            _ => {}
        }
        true
    }

    /// Takes the slot of an IPC object that is gone, or never was, back.
    fn free_slot(&mut self, (kind, slot): (Kind, Slot)) {
        match kind {
            Kind::Endpoint => {
                let mut endpoint = self.s.endpoints[usize::from(slot)].lock();
                assert!(endpoint.is_idle(), "an endpoint goes with someone waiting");
                *endpoint = Endpoint::new();
                self.g.endpoint_slots.give_back(slot);
            }
            Kind::Notification => {
                let mut notification = self.s.notifications[usize::from(slot)].lock();
                assert!(notification.is_idle(), "a notification goes with someone waiting");
                *notification = Notification::new();
                self.g.notification_slots.give_back(slot);
            }
            Kind::Reply => {
                let mut reply = self.s.replies[usize::from(slot)].lock();
                assert_eq!(reply.state(), ReplyState::Idle, "a reply goes in use");
                *reply = ReplyObject::new();
                self.g.reply_slots.give_back(slot);
            }
            Kind::Other => {}
        }
    }

    /// The kernel's own object, made at boot; running out of memory then is fatal.
    fn create(&mut self, mut object: Object<H>) -> ObjectId {
        assert!(self.assign_slot(&mut object), "too many kernel objects");
        let ipc = object.ipc();
        match self.g.objects.create(object) {
            Some(id) => id,
            None => {
                self.free_slot(ipc);
                panic!("too many kernel objects");
            }
        }
    }

    fn spawn(
        &mut self,
        name: &'static str,
        argument: usize,
        capabilities: impl ExactSizeIterator<Item = (ObjectId, Rights, u64)>,
        budget: ObjectId,
        load: impl FnOnce(&mut AddressSpace<H>) -> Result<usize, &'static str>,
    ) -> Result<(), &'static str> {
        let index = self
            .g
            .processes
            .iter()
            .position(Option::is_none)
            .ok_or("too many processes")?;
        if capabilities.len() >= BUDGET_SLOT {
            return Err("too many capabilities");
        }
        if !matches!(self.g.objects.get(budget), Some(Object::Budget { .. })) {
            return Err("not a budget");
        }
        let mut space = AddressSpace::new().ok_or("out of memory")?;
        space.set_limit(self.g.objects.left(budget));
        let entry = load(&mut space)?;
        let charged = space.frame_count();
        if !self.g.objects.charge(budget, charged) {
            return Err("over its budget");
        }
        let mut table = cap::Table::new();
        for (object, rights, badge) in capabilities {
            let capability = Capability {
                badge,
                ..self.new_capability(object, rights, None)
            };
            self.note_received(&capability);
            table.insert(capability).expect("checked above");
        }
        let capability = self.new_capability(budget, rights::SPEND, None);
        table
            .insert_at(BUDGET_SLOT, capability)
            .expect("checked above");
        self.g.objects.acquire(budget);
        let root = space.root();
        let core = index % self.g.cores;
        self.g.processes[index] = Some(Process {
            name,
            budget,
            charged,
            space,
            mappings: [None; MAX_MAPPINGS],
        });
        *self.tables[index] = table;
        *self.s.thread(index) = Thread {
            alive: true,
            last_core: core,
            root,
            ..Thread::new()
        };
        // Cores may still cache translations of the last process with its tag.
        H::started(index);
        let context = H::new_context(entry, STACK_TOP, argument);
        H::enqueue(
            core,
            Run {
                index,
                root,
                context,
            },
        );
        Ok(())
    }

    /// Ends every process, for a reason. One ended may wake another, which
    /// must not be queued, as it is ended next.
    fn end_all(&mut self, why: fmt::Arguments) {
        self.s.ending_all.store(true, Release);
        for i in 0..MAX_PROCESSES {
            if self.g.processes[i].is_some() {
                self.end(i, format_args!("{why}"));
            }
        }
        self.s.ending_all.store(false, Release);
    }

    /// Ends process `i`: deletes its capabilities, frees its address space and
    /// gives its budget back what it used.
    fn end(&mut self, i: usize, why: fmt::Arguments) {
        // A process that waits leaves what it waits in, and lets go of the
        // reply object it is armed or bound with, so that a server can use
        // that again. Nobody wakes it: it is ending.
        self.s.cancel(i, None, Filter::Any, &How::Quiet);
        for slot in 0..cap::SLOTS {
            self.delete_capability(i, slot);
        }
        if self.g.current == Some(i) {
            // Its tables are active here, and are about to be freed.
            H::deactivate_paging();
        }
        if let Some(process) = self.g.processes[i].take() {
            H::log(format_args!("{} {why}", process.name));
            let (budget, charged) = (process.budget, process.charged);
            // Frees its address space.
            drop(process);
            self.g.objects.refund(budget, charged);
            self.release(budget);
        }
        *self.s.thread(i) = Thread::new();
    }

    /// The system calls that are not on the IPC path.
    fn syscall(&mut self, i: usize, number: u64, args: [u64; WORDS]) -> Flow {
        let [a, b, c, ..] = args;
        let reply = match number {
            call::WRITE => self.write(i, a, b),
            call::EXIT => {
                let direct = self.s.thread(i).direct;
                self.end(
                    i,
                    format_args!("exited, {}", ExitDetail::<H>(i, direct, PhantomData)),
                );
                return Flow::Ended;
            }
            call::MAP => self.map(i, a, b),
            call::REVOKE => self.revoke(i, a),
            call::ALLOCATE => self.allocate(i, a, b),
            call::SPLIT => self.split(i, a, b),
            call::CREATE => self.create_object(i, a, b),
            call::DELETE => self.delete(i, a),
            call::DERIVE => self.derive_capability(i, a, b, c),
            // A call that does not exist, or no longer does, is an error the
            // caller can handle, not a fault: a program built for a newer
            // kernel can find out what this one offers.
            _ => Err(status::INVALID),
        };
        self.s.complete(i, reply)
    }

    fn write(&mut self, i: usize, address: u64, length: u64) -> Reply {
        let mut buffer = [0; MAX_WRITE];
        let text = usize::try_from(length)
            .ok()
            .and_then(|n| buffer.get_mut(..n));
        let text = text.ok_or(status::BAD_ADDRESS)?;
        let address = usize::try_from(address).map_err(|_| status::BAD_ADDRESS)?;
        if !self.process(i).space.read(address, text) {
            return Err(status::BAD_ADDRESS);
        }
        H::output(text);
        DONE
    }

    /// Whether `i`, which will take `accept` capabilities, can be given the
    /// ones in `transfers` from process `from`: `REFUSED` if not, and `GONE`
    /// or `NO_CAPABILITY` if one is not what it was when the send began.
    /// Nothing is changed.
    fn can_take(
        &mut self,
        from: usize,
        to: usize,
        accept: u8,
        transfers: &[Option<Transfer>; CAPS],
    ) -> Result<(), u64> {
        for transfer in transfers.iter().flatten() {
            let source = self.tables[from].get(transfer.slot).map_err(status_of)?;
            if source.id != transfer.id {
                return Err(status::GONE);
            }
        }
        let count = transfers.iter().flatten().count();
        if count > usize::from(accept) || self.tables[to].free_slots() < count {
            return Err(status::REFUSED);
        }
        Ok(())
    }

    /// Gives process `to` the capabilities of `parcel`, which `can_take` has
    /// agreed to, and returns the slots word they land in: the position of
    /// each is the one it had in the message. With `MOVE` the capability
    /// itself changes hands, keeping its place in the tree, and mappings made
    /// through it are removed; otherwise a child of it is made.
    fn transfer(&mut self, from: usize, to: usize, parcel: &Parcel) -> u64 {
        let moving = parcel.info & info::MOVE != 0;
        let mut landed = [None; CAPS];
        for (k, transfer) in parcel.transfers.iter().enumerate() {
            let Some(transfer) = transfer else { continue };
            let source = self.tables[from]
                .get(transfer.slot)
                .expect("checked by can_take");
            let capability = if moving {
                self.unmap_through(from, source.id);
                // Moved, not made or deleted: a `RECEIVE` capability stays
                // counted, and the endpoint never sees a moment with none.
                self.tables[from].remove(transfer.slot as usize);
                source
            } else {
                self.g.objects.acquire(source.object);
                self.g.last_id += 1;
                let derived = source.derive(self.g.last_id, transfer.rights);
                self.note_received(&derived);
                derived
            };
            let slot = self.tables[to]
                .insert(capability)
                .expect("checked by can_take");
            landed[k] = Some(slot as u64);
        }
        pack_slots(landed)
    }

    /// Maps every page of a memory object, writable only with the write right.
    fn map(&mut self, i: usize, slot: u64, address: u64) -> Reply {
        let capability = self.capability(i, slot, rights::READ, is_memory::<H>)?;
        let object = self
            .g.objects
            .get(capability.object)
            .ok_or(status::NO_CAPABILITY)?;
        let pages = object.page_count();
        let address = usize::try_from(address).map_err(|_| status::BAD_ADDRESS)?;
        let end = address
            .checked_add(pages * PAGE)
            .ok_or(status::BAD_ADDRESS)?;
        if address % PAGE != 0 || address < USER_BASE || end > USER_END {
            return Err(status::BAD_ADDRESS);
        }
        let kind = if capability.rights & rights::WRITE != 0 {
            Access::Data
        } else {
            Access::ReadOnly
        };

        let budget = self.g.processes[i].as_ref().expect("no such process").budget;
        let left = self.g.objects.left(budget);
        let process = self.g.processes[i].as_mut().expect("no such process");
        let free = process
            .mappings
            .iter()
            .position(Option::is_none)
            .ok_or(status::FULL)?;
        // New page tables come out of its budget.
        let before = process.space.frame_count();
        process.space.set_limit(before + left);
        let mut failed = None;
        for k in 0..pages {
            let frame = object.page_address(k);
            if let Err(error) = process.space.map_shared(address + k * PAGE, frame, kind) {
                for done in 0..k {
                    process.space.unmap(address + done * PAGE);
                }
                failed = Some(match error {
                    MapError::NoMemory => status::NO_MEMORY,
                    MapError::Taken => status::BAD_ADDRESS,
                });
                break;
            }
        }
        let used = process.space.frame_count() - before;
        process.charged += used;
        assert!(self.g.objects.charge(budget, used), "budget overdrawn");
        if let Some(status) = failed {
            return Err(status);
        }
        let process = self.g.processes[i].as_mut().expect("no such process");
        process.mappings[free] = Some(Mapping {
            address,
            pages,
            object: capability.object,
            capability: capability.id,
        });
        self.g.objects.acquire(capability.object);
        DONE
    }

    /// Creates a memory object of `pages` pages, paid for by the budget in
    /// `slot`, and gives it a capability with the read and write rights.
    ///
    /// This runs under the global lock, and the frame allocator zeroes every
    /// frame it hands out, so a call for the most pages (`PageList::MAX`, 512)
    /// holds the lock for 2 MiB of zeroing. Lowering that means taking the
    /// frames before the lock, which this call path does not allow, because
    /// the lock is taken before any call is dispatched; or lowering the most
    /// pages one call may ask for, which is a change to the system call
    /// interface. Neither is done here; the owner should decide.
    fn allocate(&mut self, i: usize, slot: u64, pages: u64) -> Reply {
        let budget = self
            .capability(i, slot, rights::SPEND, is_budget::<H>)?
            .object;
        let pages = usize::try_from(pages)
            .ok()
            .filter(|p| (1..=PageList::<H>::MAX).contains(p))
            .ok_or(status::INVALID)?;
        let cost = Object::<H>::memory_cost(pages);
        let object = self.create_charged(i, budget, cost, |budget| {
            Object::memory(pages, Some(budget))
        })?;
        let capability = self.new_capability(object, rights::READ | rights::WRITE, None);
        let slot = self.tables[i]
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// A new endpoint, notification or reply object, paid for by the budget in
    /// `slot`: it costs no pages of its own, only its share of a chunk. A
    /// reply object's capability has no rights: it is held, not derived.
    fn create_object(&mut self, i: usize, slot: u64, made: u64) -> Reply {
        let budget = self
            .capability(i, slot, rights::SPEND, is_budget::<H>)?
            .object;
        let (mut object, rights) = match made {
            kind::ENDPOINT => (
                Object::endpoint(),
                rights::SEND | rights::RECEIVE | rights::GRANT,
            ),
            kind::NOTIFICATION => (Object::notification(), rights::SIGNAL | rights::WAIT),
            kind::REPLY => (Object::reply(), 0),
            _ => return Err(status::INVALID),
        };
        if self.tables[i].is_full() {
            return Err(status::FULL);
        }
        if !self.assign_slot(&mut object) {
            return Err(status::NO_MEMORY);
        }
        let ipc = object.ipc();
        let object = match self.create_charged(i, budget, 0, |_| Some(object)) {
            Ok(object) => object,
            Err(status) => {
                self.free_slot(ipc);
                return Err(status);
            }
        };
        let capability = self.new_capability(object, rights, None);
        // The table is not full (checked above), so the insertion cannot fail
        // after the count is raised.
        self.note_received(&capability);
        let slot = self.tables[i].insert(capability).map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// A new capability for the object of the one in `slot`, with the rights
    /// it has and are in `keep`, and `badge` if that is not zero; zero keeps
    /// the badge it has. It is the source's child, so revoking the source
    /// revokes it. A badge is set once: giving one to a capability that has
    /// one is not permitted.
    fn derive_capability(&mut self, i: usize, slot: u64, keep: Rights, badge: u64) -> Reply {
        let source = self.tables[i].get(slot).map_err(status_of)?;
        // A reply cannot be derived, so cannot be revoked apart from its object.
        if source.kind == Kind::Reply {
            return Err(status::NOT_PERMITTED);
        }
        if self.tables[i].is_full() {
            return Err(status::FULL);
        }
        let id = self.g.last_id + 1;
        let capability = source
            .derive_badged(id, keep, badge)
            .ok_or(status::NOT_PERMITTED)?;
        self.g.last_id = id;
        self.g.objects.acquire(source.object);
        // The table is not full (checked above): the insertion cannot fail.
        self.note_received(&capability);
        let slot = self.tables[i]
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// Drops the capability in `slot`. What was derived from it stays, as if
    /// derived from its parent; the object goes if nothing else refers to it,
    /// and what it was charged goes back to its budget.
    fn delete(&mut self, i: usize, slot: u64) -> Reply {
        self.tables[i].get(slot).map_err(status_of)?;
        self.delete_capability(i, slot as usize);
        Ok(Some(short([status::OK, 0, 0, 0])))
    }

    /// Moves `pages` from the budget in `slot` to a new budget, given back
    /// when the new one is destroyed.
    fn split(&mut self, i: usize, slot: u64, pages: u64) -> Reply {
        let capability = self.capability(i, slot, rights::SPEND, is_budget::<H>)?;
        let pages = usize::try_from(pages).map_err(|_| status::INVALID)?;
        let object = self.create_charged(i, capability.object, pages, |parent| {
            Some(Object::Budget {
                left: pages,
                total: pages,
                parent: Some(parent),
            })
        })?;
        let capability = self.new_capability(object, capability.rights, None);
        let slot = self.tables[i]
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// Charges `budget` for `cost`, then creates the object `make` returns, in
    /// a chunk the budget paid for. Everything is undone on failure.
    fn create_charged(
        &mut self,
        i: usize,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<H>>,
    ) -> Result<ObjectId, u64> {
        if self.tables[i].is_full() {
            return Err(status::FULL);
        }
        self.g.objects
            .create_charged(budget, cost, make)
            .map_err(|ChargeError::NoMemory| status::NO_MEMORY)
    }


    /// Deletes every capability derived, directly or not, from the one in
    /// `slot`, wherever it is, and every mapping made through them.
    fn revoke(&mut self, i: usize, slot: u64) -> Reply {
        let root = self.tables[i].get(slot).map_err(status_of)?.id;
        let mut deleted = 0;
        while let Some((p, s)) = self.find_descendant(root) {
            self.delete_capability(p, s);
            deleted += 1;
        }
        Ok(Some(short([status::OK, deleted, 0, 0])))
    }

    fn capabilities(&self) -> impl Iterator<Item = (usize, usize, Capability)> + '_ {
        self.tables
            .iter()
            .enumerate()
            .flat_map(|(p, table)| table.iter().map(move |(s, c)| (p, s, c)))
    }

    /// The first capability, in any process, that descends from the one with id
    /// `root`.
    fn find_descendant(&self, root: u64) -> Option<(usize, usize)> {
        self.capabilities().find_map(|(p, s, capability)| {
            cap::descends_from(
                || self.capabilities().map(|(_, _, c)| c),
                capability.parent,
                root,
            )
            .then_some((p, s))
        })
    }

    /// Counts `capability`, about to be put in a table, if it lets its holder
    /// receive from an endpoint.
    ///
    /// An endpoint that is closed has no capability with `RECEIVE`, and
    /// cannot get one: the only ways to make a capability are `CREATE` (a new
    /// object, never closed), `DERIVE` and transfer (a child has at most its
    /// parent's rights, and every ancestor of a capability with `RECEIVE` has
    /// it too, so some capability with it must exist), and boot code, which
    /// names objects it has just made. The assertion states this.
    fn note_received(&mut self, capability: &Capability) {
        if capability.kind != Kind::Endpoint || capability.rights & rights::RECEIVE == 0 {
            return;
        }
        let slot = usize::from(capability.slot);
        assert!(!self.g.closed[slot], "an endpoint without receivers cannot open again");
        self.g.receivers[slot] += 1;
    }

    /// `capability`, just taken out of a table, was counted by `note_received`
    /// if it had `RECEIVE`; if it was the last, the endpoint is closed.
    ///
    /// Why a plain flag in the endpoint is enough: the count changes only here
    /// and in `note_received`, under the global lock, and so does closing.
    /// `CALL` and `SEND` read the flag under the endpoint's lock, and find the
    /// queue of senders under it too: a sender that queued before the close
    /// is woken by it, and one that comes after sees the flag; none can queue
    /// behind the close.
    fn note_unreceived(&mut self, capability: &Capability) {
        if capability.kind != Kind::Endpoint || capability.rights & rights::RECEIVE == 0 {
            return;
        }
        let slot = usize::from(capability.slot);
        self.g.receivers[slot] = self.g.receivers[slot]
            .checked_sub(1)
            .expect("a capability with RECEIVE was counted");
        if self.g.receivers[slot] > 0 {
            return;
        }
        self.g.closed[slot] = true;
        let mut endpoint = self.s.endpoint(capability.slot);
        assert!(
            endpoint.receivers_idle(),
            "a receiver waits at an endpoint that nobody can receive from"
        );
        endpoint.close();
        // Whoever waits for a receiver wakes at once; a wake-up for an older
        // wait cannot reach them, as they are taken from the queue their wait
        // (and its epoch) is in, under the endpoint's lock, as `cancel` does.
        while let Some((sender, _)) = endpoint.take_sender(&self.s.threads) {
            self.s.ended(sender, &How::Wake(short([status::GONE, 0, 0, 0])));
        }
    }

    fn delete_capability(&mut self, p: usize, slot: usize) {
        let Some(capability) = self.tables[p].remove(slot) else {
            return;
        };
        self.unmap_through(p, capability.id);
        for table in self.tables.iter_mut() {
            table.reparent(capability.id, capability.parent);
        }

        // A process waiting on an object it no longer holds would wait forever.
        // It leaves the queue before the object can go: a waiter holds a
        // capability, so the object outlives it until here. What it waits for
        // is read from where it waits, which says the same as its state does
        // and cannot change under this. A sender also leaves when the
        // capability it sends through goes, even if it holds another to the
        // same endpoint: its message carries this one's badge, which must not
        // be delivered once the capability is revoked.
        if let Some(wait) = self.s.threads.wait(p) {
            let holds = self.tables[p].holds(capability.object);
            let waits_here = match (wait.on, capability.kind) {
                (Queued::Senders, Kind::Endpoint) => {
                    wait.slot == capability.slot
                        && (!holds || self.s.threads.parcel(p).via == capability.id)
                }
                // A receiver needs a capability that lets it receive, not just
                // one to the same endpoint: it must not outlive the last.
                (Queued::Receivers, Kind::Endpoint) => {
                    wait.slot == capability.slot
                        && !self.tables[p]
                            .iter()
                            .any(|(_, c)| c.object == capability.object && c.rights & rights::RECEIVE != 0)
                }
                (Queued::Waiters, Kind::Notification) => !holds && wait.slot == capability.slot,
                _ => false,
            };
            if waits_here {
                self.s.cancel(
                    p,
                    Some(wait.epoch),
                    Filter::Any,
                    &How::Wake(short([status::GONE, 0, 0, 0])),
                );
            }
        }
        // The last capability to receive from an endpoint closes it, waking
        // every sender and caller still queued.
        self.note_unreceived(&capability);
        // The last capability to a reply object: whoever waits on it, to be
        // armed or answered, will wait for ever.
        if capability.kind == Kind::Reply && self.g.objects.references(capability.object) == 1 {
            self.drop_reply(capability.slot);
        }
        self.release(capability.object);
    }

    /// Removes every mapping process `p` made through the capability `id`.
    fn unmap_through(&mut self, p: usize, id: u64) {
        for k in 0..MAX_MAPPINGS {
            let Some(process) = self.g.processes[p].as_mut() else {
                return;
            };
            let Some(mapping) = process.mappings[k].filter(|m| m.capability == id) else {
                continue;
            };
            for page in 0..mapping.pages {
                process.space.unmap(mapping.address + page * PAGE);
            }
            process.mappings[k] = None;
            // Before the pages can be freed, no core may still reach them.
            self.shootdown(p);
            self.release(mapping.object);
        }
    }

    /// The reply object goes: a server that waits to receive with it is told,
    /// as is a caller waiting for it to answer.
    fn drop_reply(&mut self, slot: Slot) {
        let waiter = match self.s.reply_object(slot).state() {
            ReplyState::Idle => return,
            ReplyState::Armed(thread) | ReplyState::Bound(thread) => thread,
        };
        self.s.cancel(
            waiter,
            None,
            Filter::Reply(slot),
            &How::Wake(short([status::GONE, 0, 0, 0])),
        );
    }

    /// Drops one reference to an object. Nobody waits on an object that goes:
    /// a waiter holds a capability to it, so the last one is deleted only
    /// after the waiter has left. Its slot, if it has one, is free again.
    fn release(&mut self, object: ObjectId) {
        let ipc = self.g.objects.get(object).map(Object::ipc);
        if self.g.objects.release(object) {
            if let Some(ipc) = ipc {
                self.free_slot(ipc);
            }
        }
    }
}
