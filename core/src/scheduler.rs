//! Domains and threads, their system calls, and the state machine that wakes
//! them: everything the scheduler decides, apart from what needs the hardware.
//! Portable, so it builds for the host and its tests drive it with fake
//! programs.
//!
//! Two indexes are kept apart throughout. A domain index `d` (`MAX_DOMAINS`)
//! names what isolates: a capability table, an address space, its mappings and
//! budget, a TLB tag. A thread index `t` (`MAX_THREADS`) names what runs and
//! waits: registers, state, wait links, epochs, deadlines and run-queue
//! entries. A thread belongs to one domain (`Thread::domain`), and every
//! capability lookup for a call made by a thread uses that domain. For now each
//! domain has exactly one thread, created when the domain is spawned
//! (docs/threads.md).
//!
//! The kernel keeps what only a machine can do: running a program, its page
//! tables, the timer, sleeping cores, the console. It reaches them through
//! `Host`, which says what this code needs and nothing more, so that a test can
//! stand in for all of it.
//!
//! A runnable thread's saved registers travel with it in a queue; a blocked
//! one's stay in its thread record.
//!
//! Locks: the IPC calls (`SEND`, `CALL`, `RECEIVE`, `REPLY`, `REPLY_RECEIVE`,
//! `SIGNAL`, `WAIT`) take their caller's domain's capability table and the locks of the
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

mod faults;
pub use faults::FaultReport;
use faults::Pending;
mod answerers;
use answerers::Answerers;

mod devices;
pub mod donation;
use devices::{Claim, DEVICE_SLOTS, Line, NO_LINE};
mod dma;

mod teardown;
pub use teardown::{DEAD_BATCH, SWEEP_STEP};
use teardown::{End, Work};

mod allocate;
use allocate::Making;

mod shared;

mod mapping;
mod revoke;
use revoke::Revocation;

mod priority;
/// L of admission unless the kernel sets another at boot
/// (`Scheduler::set_hold`): 100 us.
pub const DEFAULT_HOLD_NS: u64 = 100_000;

mod budget;
pub use budget::{CoreTime, Yielded};

mod services;
pub use priority::Placement;

use crate::queue::Rank;
use crate::arch::Arch;
use crate::cap::{self, Capability, Kind, ObjectId, Rights, rights};
use crate::elf;
use crate::frames::PageTree;
use crate::ipc::{
    CAPS, Endpoint, Notification, Parcel, Queued, Reply as ReplyObject, ReplyState, Threads, Window,
};
use crate::memory::{DomainCell, MemoryGuard, MemoryLocks};
use crate::metrics::{self, Cores, Metrics, Millis};
use crate::mm::{Kind as Access, PAGE};
use crate::name::Name;
use crate::object::{ChargeError, Handle, Meter, Object, Objects, Owed, Slot, Table};
use crate::records::{Pool, RecordId, Records};
use crate::serial::Console;
use crate::slots::Slots;
use crate::space::{AddressSpace, MapError, USER_BASE, USER_END};
use crate::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use crate::sync::{Guard, SpinLock, array_of, rank};
use crate::tally;
use crate::timer::NEVER;
use crate::tree::Tree;
use core::sync::atomic::{AtomicBool as Flag, AtomicU32 as Counter};
use crate::world::{CoreBlock, Exclusive, WorldLock};
use core::marker::PhantomData;

/// How many domains there can be: capability tables, address spaces, TLB tags.
/// Small under loom, whose models take every lock of every domain.
pub const MAX_DOMAINS: usize = if cfg!(loom) {
    4
} else if cfg!(miri) {
    8
} else if cfg!(feature = "domains-64") {
    64
} else {
    16
};
/// How many threads there can be: wait links, timer entries, run-queue entries.
/// Small under loom, whose models build one scheduler per interleaving.
pub const MAX_THREADS: usize = if cfg!(loom) {
    4
} else if cfg!(miri) {
    16
} else {
    64
};
/// How many words a system call takes and returns: every call has room for
/// eight of each, and takes the ones it needs.
pub const WORDS: usize = 8;
/// Where every domain finds a capability to its own budget, which pays for
/// its address space and anything it allocates.
pub const BUDGET_SLOT: usize = abi::BUDGET_SLOT;
/// The first stack of the program the kernel starts (the root program): 24 KiB, `user::spawn::ROOT_STACK_PAGES`.
const STACK_PAGES: usize = 6;
const STACK_TOP: usize = USER_BASE + (1 << 30);

/// What the scheduler needs from the kernel it runs in. Everything is an
/// associated function, as in `Arch`: there is one kernel, and the scheduler
/// is generic over it rather than holding it.
pub trait Host: Arch + crate::dma::DmaHost {
    /// A thread's saved registers.
    type Context;
    /// What a program did wrong, as the hardware reported it, for the log.
    type Fault: fmt::Debug;
    /// What a fault handler is told about `fault`, which a thread took with
    /// the registers `context`.
    fn report_fault(fault: &Self::Fault, context: &Self::Context) -> FaultReport;
    /// Makes a thread run from `address` when it next runs: an address of
    /// program memory.
    fn resume_at(context: &mut Self::Context, address: usize);
    /// Whether a memory fault was for want of a translation or of permission,
    /// so that an entry allowing the access lets a retry through.
    fn mapping_fault(fault: &Self::Fault) -> bool;
    /// Makes a thread that took a fault run on at `address`, an address of
    /// program memory, with `unreached` in its first argument register and
    /// the cause in the second on hosts supporting regions (`abi::call::RECOVER`).
    fn recover_at(context: &mut Self::Context, address: usize, unreached: u64, cause: u64);
    /// Called with no lock held, after an `ALLOCATE` step has taken and
    /// zeroed its frames and before it takes the lock to record them: where
    /// the tests and the fuzzer put what other cores may do meanwhile.
    fn allocation_filled() {}
    /// The registers of a program about to start at `entry`, with `stack` as
    /// its stack pointer and `argument` in its first argument register.
    fn new_context(entry: usize, stack: usize, argument: usize) -> Self::Context;
    /// Sets the eight values the program's system call returns, the status
    /// first.
    fn set_result(context: &mut Self::Context, values: [u64; WORDS]);
    /// Puts a runnable thread on `core`'s queue, at `rank` (`queue::Rank`:
    /// best effort, a reservation's deadline or a band level). It is that
    /// core's to run, and preempts what ranks lower there.
    fn enqueue(core: usize, rank: Rank, run: Run<&Self::Context>);
    /// Interrupts `core`, the caller's own included, to look again at what it
    /// runs: the priority or core of that thread changed. It may be called
    /// with locks held.
    fn reschedule(core: usize);
    /// Prints what a program asked to have written.
    fn output(text: &[u8]);
    /// Logs a line about the kernel's doing.
    fn log(message: fmt::Arguments);
    /// Stops using the tables of the domain whose system call is being
    /// handled, which are about to be freed.
    fn deactivate_paging();
    /// Pages were just unmapped from `domain`: makes sure no core can still
    /// reach them. `current` is the domain whose thread's system call is being
    /// handled, on this core. `pages` is how many were unmapped, for counting.
    /// See `Shootdown`.
    fn unmapped(domain: usize, current: Option<usize>, pages: usize);
    /// A new domain starts at `domain`: forgets what the last one there left.
    fn started(domain: usize);
    /// The monotonic clock, in nanoseconds. It never goes back, and every core
    /// sees the same one.
    fn now() -> u64;
    /// Thread `thread`, in the wait numbered `epoch`, is to be woken at
    /// `deadline` if nothing has by then: the host calls `Scheduler::timeout`
    /// with the same `thread` and `epoch` once the time has come, on any core,
    /// and need not take the entry back. `core` is the caller's own, which
    /// may not be where the thread blocked: a core reads its own earliest
    /// deadline only on its way back to a program or to sleep, so only it
    /// adds to its queue.
    ///
    /// The entry carries the thread's generation as well as its epoch. The
    /// epoch alone already makes a stale entry harmless, since epochs are never
    /// reset when a slot is reused: no wait of a later thread in the slot has
    /// the number of an earlier one. The generation says the same thing a
    /// second way, so that the entry names the thread it was made for and
    /// `timeout` does not rely on that property of epochs.
    fn deadline(core: usize, thread: ThreadId, epoch: u64, deadline: u64);
    /// Interrupts `core`, which then enters the kernel at once if it runs a
    /// program, or at the next time it runs one if it is in the kernel: the
    /// way a thread running on another core is made to end (see
    /// `Scheduler::interrupted`). It may be called with locks held.
    fn kick(core: usize);
    /// Takes thread `thread`'s entry out of the run queues, if it is in one;
    /// true if it did. It need not find it: a core that took the entry out
    /// a moment before has it in hand, and `Scheduler::admit` tells that core
    /// the thread is gone. It may be called with locks held.
    fn dequeue(thread: ThreadId) -> bool;

    // What devices need of the machine (`docs/devices.md`). All may be called
    // with locks held.

    /// Whether a program may be given the `bytes` of physical memory at
    /// `base`: only registers of devices the machine knows cannot write
    /// memory, and none the kernel drives.
    fn device_memory_allowed(base: usize, bytes: usize) -> bool;
    /// A capability for those bytes has been made: the program may draw or
    /// write there from now on. The kernel gives up what it did with them.
    fn device_memory_given(_base: usize, _bytes: usize) {}
    /// Whether a program may be given interrupt line `line`.
    fn interrupt_allowed(line: u32) -> bool;
    /// Whether the machine has I/O ports.
    fn has_ports() -> bool;
    /// Whether a program may be given the `count` ports from `first`.
    fn ports_allowed(first: u16, count: u16) -> bool;
    /// Stops `line` from interrupting.
    fn mask_line(line: u32);
    /// Lets `line` interrupt, on the core it is routed to.
    fn unmask_line(line: u32);
    /// Sends `line`'s interrupts to `core`.
    fn route_line(line: u32, core: usize);
    /// Domain `domain` can reach the ports in `ranges`, as (first, count), and
    /// no others. Returns only when no core can reach any other port for it.
    fn set_ports(domain: usize, ranges: &[(u16, u16)]);

    // The serial port the log goes to, which a console program writes too
    // (`CONSOLE_WRITE`, `docs/terminal.md`).

    /// Whether the registers of that port are in the `pages` at `base`.
    fn console_memory(_base: usize, _pages: usize) -> bool {
        false
    }
    /// Whether its I/O ports are among the `count` from `first`.
    fn console_ports(_first: u16, _count: u16) -> bool {
        false
    }
    /// Whether `line` is the interrupt of that port.
    fn console_line(_line: u32) -> bool {
        false
    }
    /// Writes of `bytes` to it what it takes now, and says how much. Never
    /// waits. Called with the console lock held.
    fn serial_try_write(bytes: &[u8]) -> usize {
        bytes.len()
    }
    /// Writes `bytes` to it, and nowhere else, before a line of the log.
    fn serial_break(_bytes: &[u8]) {}
    /// Before a line of the kernel's, or of a program under its name, starts:
    /// a screen that has a row begun ends it, by what the screen itself shows
    /// (its own column), and does nothing for a row that is empty.
    fn screen_break() {}

    /// Mixes into `entropy` what the machine can give at this moment, with
    /// the credit it deserves: called by the core that does a reseed, with no
    /// lock held (`docs/entropy-and-time.md`). A machine with no source of its
    /// own does nothing.
    fn fresh_entropy(_entropy: &crate::entropy::Entropy) {}
}

/// What brought a thread back to the kernel, apart from the timer, which is
/// handled without the scheduler's lock.
pub enum Event<F> {
    Fault(F),
    Syscall { number: u64, args: [u64; WORDS] },
    /// The next step of the `DESTROY` or `REVOKE` it is doing (`Scheduler::is_working`).
    Work,
}

/// A thread, named across time: its slot, and which use of that slot it is.
/// A slot is reused after its thread ends, and each reuse counts up the
/// generation, so a `ThreadId` kept past the end of its thread no longer
/// matches the slot's occupant: what is done with it does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThreadId {
    pub slot: usize,
    pub generation: u64,
}

/// A runnable thread as the core that runs it holds it: `thread` and `generation` are what the scheduler knows
/// it by (see `ThreadId`), and `domain` is what the core needs to run it (its
/// TLB tag and shootdown record) and `root` its address space's page-table
/// root.
pub struct Run<C> {
    pub thread: usize,
    pub generation: u64,
    pub domain: usize,
    pub root: usize,
    pub context: C,
}

impl<C> Run<C> {
    /// The thread this runs, to hand back to `Scheduler::finish` and `park`.
    pub fn id(&self) -> ThreadId {
        ThreadId {
            slot: self.thread,
            generation: self.generation,
        }
    }
}

/// What a core found of a thread it held when it let it go (`park_held`,
/// `let_go_held`).
enum LetGo<T> {
    /// Kept, as the plain call says.
    Kept(T),
    /// Not the thread in its slot any more: nothing was done.
    Gone,
    /// Ending: the core is to end it, which takes the world lock.
    Ending(ThreadId),
}

/// What became of the caller of a direct switch (`Scheduler::let_go_switched`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switched {
    /// It was woken before it was parked: the core queues it on this core's
    /// queue, at this priority.
    pub queue: Option<(usize, Rank, ThreadId)>,
    /// The core left the program's shootdown record and entered it again
    /// meanwhile, and must forget the domain's translations before it runs it.
    pub stale: bool,
}

/// What a core does after handling a thread's system call or fault.
pub enum After<C> {
    /// It may run on.
    Continue(C),
    /// It waits, and the core is to run this partner, which the call made
    /// runnable, in its place and on the spot: the same-core fast path. As
    /// after `Stop`, the core must switch away from the caller's page tables
    /// (switching to the partner's does) and only then `park` the caller; the
    /// partner is not on any queue, and the core still holds the work it had.
    Switch(Run<C>),
    /// It is in a `DESTROY` or a `REVOKE` and has a step left: the core takes its interrupts,
    /// may preempt it as it would a program, and calls `finish` with
    /// `Event::Work` to go on, and not run its program. The flag says that the
    /// step found a thread still to stop on another core, so the core had
    /// better let others run first.
    Work(C, bool),
    /// It waits, or it is gone.
    Stop,
}

/// Says how a domain ran, from its counters (`metrics`): how often the timer
/// preempted it, how much CPU its threads used, which cores they ran on, and
/// how many times its thread's calls were handed straight to their partner (see
/// `Scheduler::handoff`), so it can sit in a log line.
struct ExitDetail<'a>(&'a Metrics, usize, u64);

impl fmt::Display for ExitDetail<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let totals = self.0.domain(self.1);
        write!(
            f,
            "preempted {} times, used {} CPU, ran on cores {}",
            totals.preemptions,
            Millis(totals.cpu_ns),
            Cores(self.0, self.1),
        )?;
        if self.2 != 0 {
            write!(f, ", {} direct switches", self.2)?;
        }
        // Faults its recovery range took (`RECOVER`): no handler saw them.
        let recovered = self.0.domain_faults_recovered(self.1);
        if recovered != 0 {
            write!(f, ", {recovered} faults recovered")?;
        }
        Ok(())
    }
}

/// Whose use of the tables a `slots:` line says: the first program on the
/// budget, or the budget's number.
#[cfg(feature = "slots-report")]
struct Whose(Option<Name>, usize);

#[cfg(feature = "slots-report")]
impl fmt::Display for Whose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(name) => write!(f, "{name}"),
            None => write!(f, "budget {}", self.1),
        }
    }
}

// The system-call interface: numbers, status codes and message encoding,
// shared with the `user` library through the `abi` crate.
pub use abi::{MAX_ACCEPT, NO_SLOT, NO_SLOTS, NONE, call, domain, info, kind, status};
const _: () = {
    assert!(WORDS == abi::ARGS);
    assert!(CAPS == abi::CAPS);
    assert!(crate::ipc::WORDS == abi::MESSAGE_WORDS);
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
        cap::Error::Occupied => status::OCCUPIED,
        cap::Error::OutOfRange => status::INVALID,
        cap::Error::Deleting => status::GONE,
    }
}

/// No device slot is the serial port's.
const NO_CONSOLE: u32 = u32::MAX;

/// The results a call gives: the status, then seven words.
type Results = [u64; WORDS];

/// The status and up to three more results, the others zero.
fn short([status, first, second, third]: [u64; 4]) -> Results {
    [status, first, second, third, 0, 0, 0, 0]
}

/// The results of `call::VERSION`: the status, major, minor and features.
fn version() -> Results {
    short([status::OK, abi::VERSION_MAJOR, abi::VERSION_MINOR, abi::feature::ALL])
}

/// Results now, or `None` if the caller now waits and is answered later.
type Reply = Result<Option<Results>, u64>;

const DONE: Reply = Ok(Some([status::OK, 0, 0, 0, 0, 0, 0, 0]));

pub use crate::ipc::Transfer;

/// What a thread is doing, as far as who can wake it goes. Whoever it waits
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
    /// Made by `THREAD_CREATE` and not started: it has no registers and is on
    /// no queue, and only `THREAD_START` or the end of its domain changes
    /// that. It is a thread of its domain (it has a slot, and the domain's
    /// threads include it) but not a live one: it does not keep the domain
    /// from ending when the last started thread has.
    Stopped,
    /// In `THREAD_STOP`, waiting for this thread, running on another core, to
    /// be stopped by that core. Woken by whoever retires that thread.
    Stopping(ThreadId),
}

pub use mapping::{DROP_STEP, HANDLER_BATCH, MAP_PAGES, UNMAP_BATCH, UNMAP_PAGES};
#[cfg(any(test, feature = "fake"))]
pub use mapping::{Mapping, Tie};
use mapping::{Allowance, Bond, Deletion, Drops, Notice};

/// A domain's recovery range (`abi::call::RECOVER`): a data fault of one of
/// its threads at an instruction in `start..end` goes on at `resume`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub start: u64,
    pub end: u64,
    pub resume: u64,
}

/// What belongs to a domain apart from its capabilities and its threads:
/// its address space and what pays for it. Under the global lock.
pub struct DomainState<H: Host> {
    pub name: Name,
    /// Pays for its address space; holds a reference.
    pub budget: ObjectId,
    /// Its address space, its regions, and what it is charged, under its
    /// memory lock (`Scheduler::memory`).
    pub memory: DomainCell<Memory<H>>,
    /// Its mappings (`records`, the `DOMAIN` ring: what its threads mapped,
    /// what others mapped into it, and what its image and stack were loaded
    /// into), and the pages their records are in, which its budget pays for.
    pub records: Pool<H>,
    /// It has been ended, but a thread of it still runs on some core, so its
    /// address space stays until the last of them has stopped (see
    /// `Locked::end`). Its capabilities are of no use, though some may still
    /// be in its table, and no new thread is made.
    pub ending: bool,
    /// Ending, and its capabilities take more than one hold to remove
    /// (`Global::drop_step`): a `DOMAIN_END` of it waits until they are gone.
    pub stripping: bool,
    /// A budget whose `DESTROY` is finished once this domain is freed: a
    /// thread of the domain destroyed a budget that pays for it, and ended
    /// with it. Holds a reference. Whoever takes the last step of freeing
    /// the domain is handed it (`Freed::Done`).
    pub finish: Option<ObjectId>,
    /// While it is being freed: memory that is being freed and that the
    /// steps that free the domain free before they go on (`free_domain_step`):
    /// what each of its mappings and capabilities dropped, then what its
    /// budget had being freed when those were gone (`swept`).
    pub owed: Option<Owed>,
    /// The steps that free it have looked at what its budget has being
    /// freed.
    pub swept: bool,
    /// The object that names it, which `DOMAIN_CREATE` made, holding a
    /// reference; none for a domain the kernel made at boot.
    pub object: Option<ObjectId>,
    /// Where the faults of its threads that have no handler of their own go:
    /// a capability to an endpoint with `SEND`, held by the kernel and in no
    /// table, which holds a reference to the endpoint. Derived from the one
    /// given to `FAULT_HANDLER`, so revoking that removes it.
    pub handler: Option<Capability>,
    /// Where its threads go on after a data fault in a range of its code,
    /// in place of everything else a fault does (`RECOVER`).
    pub recovery: Option<Recovery>,
    /// The highest priority its threads may have (`DOMAIN_CEILING`).
    pub ceiling: u16,
    /// Its share of CPU, in parts per million of a core
    /// (`docs/realtime.md` 7b): what it was given, what the contexts it has
    /// set take of it (those leaving included, which `share_leaving` says
    /// when to take off), what it has given to children that live, and the
    /// domain that gave it its own, if that still lives.
    pub share: u32,
    pub share_bound: u32,
    pub share_leaving: crate::admit::Leaving<u64>,
    pub share_given: u32,
    pub giver: Option<usize>,
    /// What is signalled when it has ended (`DOMAIN_NOTIFY`): one at most.
    pub watch: Option<Watch>,
}

/// A `DOMAIN_NOTIFY` registration, kept in the domain it is about. The
/// notification is a weak name, as an unmap notice's is (`Record::notice`): no
/// reference is held, so nothing stays alive for it, and an object that has
/// gone names nothing. `owner` is the domain that registered it; its end
/// takes the registration back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    pub notification: ObjectId,
    pub bits: u64,
    pub owner: usize,
}

/// What a domain's memory lock guards of it (`memory`), with the mutable part
/// of its region attachments.
pub struct Memory<H: Host> {
    /// How much of the budget the domain uses itself: its page tables, its
    /// pages of mapping records and the frames of its regions.
    pub charged: usize,
    pub space: AddressSpace<H>,
    pub(crate) regions: crate::pager::Regions<H>,
}

#[cfg(any(test, feature = "fake"))]
impl<H: Host> Memory<H> {
    /// The frames `charged` counts for its regions. For the fuzzer's books.
    pub fn region_frames(&self) -> usize {
        self.regions.frames()
    }
}

/// How a step of freeing a domain left it (`Locked::free_domain_step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Freed {
    /// There is more to free.
    More,
    /// A core still holds a thread of it.
    Wait,
    /// It is gone, and its slot free. With it comes the budget whose
    /// `DESTROY` the domain's end held up (`Domain::finish`), and the
    /// reference to it, for the caller to finish or to let go.
    Done(Option<ObjectId>),
}

/// How much one step of freeing an address space does
/// (`AddressSpace::free_step`): how many entries of its upper tables it looks
/// at (four tables' worth: reading is cheap, and a program that keeps to its
/// first gigabyte is then done in one step), and how many page tables it
/// frees, within three (about what an address space could hold in all before
/// they were counted, which was the bound of this hold then). One table a
/// step under loom, so that the models interleave calls between steps.
pub const TABLE_STEP: (usize, usize) = if cfg!(loom) { (2048, 1) } else { (2048, 128) };

/// The reply object a thread waits to receive with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Armed {
    object: ObjectId,
    slot: Slot,
}

/// The places a capability can be, each a node of the derivation tree when
/// there is one: every table's every slot, then each domain's default fault
/// handler, then each thread's own.
const TABLE_PLACES: usize = MAX_DOMAINS * cap::SLOTS;
/// A bit for each domain (`Global::owing`).
type Owing = u64;
const _: () = assert!(MAX_DOMAINS <= Owing::BITS as usize);
const PAGER_BASE: usize = TABLE_PLACES + MAX_DOMAINS + MAX_THREADS;
/// How many regions can have a pager attached at once, whichever domains they
/// are in: each takes a place in the derivation tree, which is one static
/// table. One domain holds at most `abi::region::MAX_ATTACHED` of them.
/// Regions themselves are bounded by budgets only. Until places move
/// into what holds them (`docs/limits.md` L6).
pub const PAGER_PLACES: usize = MAX_DOMAINS * if cfg!(loom) { 2 } else { 64 };
pub const PLACES: usize = PAGER_BASE + PAGER_PLACES;

fn slot_place(d: usize, slot: usize) -> usize {
    d * cap::SLOTS + slot
}

fn domain_handler_place(d: usize) -> usize {
    TABLE_PLACES + d
}

fn thread_handler_place(t: usize) -> usize {
    TABLE_PLACES + MAX_DOMAINS + t
}

/// A thread: what a waker needs to make it run again. Its own lock, below every
/// object's, so that a wake-up can be made while holding the lock of the object
/// the thread waited on.
struct Thread<C> {
    state: State,
    /// Whether it waits with a deadline, which will wake it.
    timed: bool,
    /// While it waits to receive: the reply object it is armed with.
    armed: Option<Armed>,
    /// While it waits to receive: flags for what it will receive, as when
    /// the reply that came with the call found no caller.
    flags: u64,
    /// Here while it is blocked, queued to run, or while the kernel handles
    /// its system call; with the core that runs it otherwise. Only a core that
    /// takes it, under this record's lock, has it (`admit`, `park`, `finish`).
    context: Option<C>,
    /// The core it last ran on, whose queue it goes back to when woken.
    last_core: usize,
    /// The domain it belongs to: whose capabilities its calls use, and whose
    /// address space it runs in. Set when the thread is made.
    domain: usize,
    /// Its domain's address space's root, for the `Run` it is queued as.
    root: usize,
    /// There is a thread.
    alive: bool,
    /// How many threads have taken this slot, counting the current one. It
    /// survives the thread's end (see `reset`) and is counted up when a new
    /// thread takes the slot, so a `ThreadId` of an earlier one never matches.
    generation: u64,
    /// Its core has finished stopping it (see `Scheduler::park`): the waker
    /// that finds it set puts it on a queue.
    parked: bool,
    /// It was woken before its core had parked it.
    woken: bool,
    /// How many of its calls were handed straight to their partner.
    direct: u64,
    /// A core holds it: from when that core took it from a queue (`admit`) or
    /// began handling its call (`finish`), to when it has switched away from
    /// its domain's page tables and let it go (`park`, `yield_run`) or ended
    /// it. While it is set the thread's domain's address space is not freed.
    /// Set and cleared under the thread's lock, as `dying` is, so that
    /// whoever marks it dying learns in the same step whether a core holds it.
    running: bool,
    /// It is to end: another thread stopped it, or its domain is ending. A
    /// core that holds it ends it at its next entry to the kernel instead of
    /// resuming it; one that does not is ended on the spot by whoever marked
    /// it. A thread is never un-marked, and nothing admits or wakes it.
    dying: bool,
    /// The threads, by slot, that wait in `THREAD_STOP` for this one to stop.
    awaited_by: u64,
    /// Where its faults go, if set, as `DomainState::handler` is for the
    /// domain's. Set and cleared under the global lock; released when the
    /// thread ends.
    handler: Option<Capability>,
    /// The fault it took, while it waits for its handler: it runs again only
    /// if the handler says so. Its wait is as a caller's (in an endpoint's
    /// queue of senders, or bound to a reply object).
    fault: Option<FaultReport>,
    /// While the original register report is withheld from a pager.
    pager: Option<ObjectId>,
    /// Whether it is on its region's list of waiters, and its neighbours
    /// there. Changed under that list's lock (`Scheduler::waiters`).
    pager_linked: bool,
    /// The pager place (in the derivation tree) whose list it is on, while
    /// `pager_linked`.
    pager_place: u16,
    pager_next: Option<u16>,
    pager_prev: Option<u16>,
    /// The absolute time its pager wait ends, or `NEVER`: kept so that a
    /// fault delivered again to a new pager keeps it.
    pager_deadline: u64,
    fault_cause: u64,
    /// The budget that paid for it, which it holds a reference to.
    budget: Option<ObjectId>,
    /// Whether `budget` was charged a slot of the thread table for it
    /// (`Table::Threads`), which it is given back when the thread ends. Not
    /// the thread that frees an ending domain (`undertake`): that must always
    /// be made.
    slot_paid: bool,
    /// The `DESTROY` or `REVOKE` it is in the middle of.
    work: Option<Work>,
    /// The scheduling context bound to it (`Object::Context`); no reference.
    sched: Option<ObjectId>,
}

const _: () = assert!(MAX_THREADS <= 64, "`awaited_by` has a bit per thread");

impl<C> Thread<C> {
    /// `new` as a constant, which is copied into place: a record is large, and
    /// a debug build would otherwise build it on the stack first.
    const EMPTY: Self = Self::new();

    const fn new() -> Self {
        Thread {
            state: State::Ready,
            timed: false,
            armed: None,
            flags: 0,
            context: None,
            last_core: 0,
            domain: 0,
            root: 0,
            alive: false,
            generation: 0,
            parked: false,
            woken: false,
            direct: 0,
            running: false,
            dying: false,
            awaited_by: 0,
            handler: None,
            fault: None,
            pager: None,
            pager_linked: false,
            pager_place: 0,
            pager_next: None,
            pager_prev: None,
            pager_deadline: NEVER,
            fault_cause: 0,
            budget: None,
            slot_paid: false,
            work: None,
            sched: None,
        }
    }

    /// Whether this is the thread `id` names: there is one, and it is the
    /// same use of the slot.
    fn is(&self, id: ThreadId) -> bool {
        self.alive && self.generation == id.generation
    }

    /// Empties the slot, for its thread has ended. The generation stays.
    fn reset(&mut self) {
        let generation = self.generation;
        *self = Self::EMPTY;
        self.generation = generation;
    }
}

/// What belongs to a domain and is locked apart from the rest: its capability
/// table.
struct Domain {
    caps: SpinLock<cap::Table>,
}

impl Domain {
    #[cfg(not(loom))]
    const fn new() -> Self {
        Domain {
            caps: SpinLock::new(cap::Table::new()),
        }
    }

    #[cfg(loom)]
    fn new() -> Self {
        Domain {
            caps: SpinLock::new(cap::Table::new()),
        }
    }
}

/// What the kernel may take for no budget once programs run: the chunks of the
/// device objects (at most one each). There are no object directories to add
/// (ids are chunks' frame numbers). It comes from the kernel pool, or from
/// sandbox memory when the pool is empty, so the root budget leaves that many
/// pages of sandbox memory out.
pub const fn kernel_reserve() -> usize {
    DEVICE_SLOTS
}

/// The root budget: `pages` pages, the free sandbox memory, less the kernel's
/// own reserve. Frames of the kernel pool are not counted: the pool is where
/// the kernel's frames come from first, and sandbox memory is where they come
/// from next, so every page a budget pays, for a program's memory or the
/// kernel's, is covered by a free frame of sandbox memory
/// (`docs/limits.md` section 3). Make it after everything else the kernel takes
/// at boot.
pub fn root_budget<H: Host>(pages: usize) -> Object<H> {
    Object::budget(pages.saturating_sub(kernel_reserve()))
}

fn is_budget<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Budget { .. })
}

fn is_memory<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Memory { .. } | Object::DeviceMemory { .. })
}

fn is_thread<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Thread { .. })
}

fn is_domain<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Domain { .. })
}

/// The capability in `slot` of `table`, if it names the right kind of object and
/// has every right in `needed`.
fn checked_capability<H: Host>(
    table: &cap::Table,
    g: &Global<H>,
    slot: u64,
    needed: Rights,
    kind: fn(&Object<H>) -> bool,
) -> Result<Capability, u64> {
    let capability = table.get(slot).map_err(status_of)?;
    if capability.kind == Kind::Dead {
        return Err(status::GONE);
    }
    if !g.objects.get(capability.object).is_some_and(kind) {
        return Err(status::NO_CAPABILITY);
    }
    if capability.rights & needed != needed {
        return Err(status::NOT_PERMITTED);
    }
    // Nothing more can be paid for by a budget that is being destroyed.
    if needed & rights::SPEND != 0 && g.objects.doomed(capability.object) {
        return Err(status::GONE);
    }
    Ok(capability)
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
const ENDPOINTS: usize = if cfg!(loom) {
    4
} else if cfg!(miri) {
    // A test fills a program's whole table with them.
    crate::cap::SLOTS + 16
} else {
    1024
};
const NOTIFICATIONS: usize = if cfg!(loom) {
    4
} else if cfg!(miri) {
    // A test fills a program's whole table with them.
    crate::cap::SLOTS + 16
} else {
    1024
};
const REPLIES: usize = if cfg!(loom) {
    4
} else if cfg!(miri) {
    32
} else {
    1024
};

/// What the world lock guards: the domains' address spaces and the objects and
/// what they cost. It is the outermost lock. Most calls that are not plain IPC
/// need it exclusively, and may change anything in it; `ALLOCATE`, `CREATE`
/// and `SPLIT` hold it shared, and change only what is an atomic, a lock or a
/// slot of their own: see `shared`.
pub struct Global<H: Host> {
    /// What contexts whose numbers wait for their first period keep of those
    /// that ran before them (`priority::Waiting`).
    kept: [Option<(ObjectId, priority::Waiting)>; priority::KEPT],
    pub domains: [Option<DomainState<H>>; MAX_DOMAINS],
    pub objects: Objects<H>,
    /// What every capability, in a table or held by the kernel, was derived
    /// from. It has a node exactly where there is a capability.
    tree: Derivations,
    /// Every mapping's record (`mapping`).
    pub records: Records<H>,
    /// Per node of the tree: the first mapping its capability's holder made
    /// through it, and the first made from it into another domain
    /// (`mapping::OWN`, `mapping::DERIVED`). Both empty for a free node.
    heads: [[Option<RecordId>; 2]; PLACES],
    /// Per domain slot: how many domains have used it, counting the one there.
    /// A domain capability names the slot and this number.
    domain_generation: [u64; MAX_DOMAINS],
    /// Per domain slot: pages unmapped by this hold whose translations other
    /// cores may still use; the shootdown is owed (`flush_shootdowns`). All
    /// zero between holds.
    unflushed: [u32; MAX_DOMAINS],
    /// The domains whose count there is not zero, a bit for each, so that a
    /// hold looks at those alone.
    owing: Owing,
    /// How many cores take work, for spreading new domains.
    cores: usize,
    /// The core the next thread started by `THREAD_START` goes to.
    next_core: usize,
    /// What admission assumes of the machine (`docs/realtime.md` 7b).
    limits: crate::admit::Limits,
    /// For each endpoint slot: how many capabilities, in any table, name it
    /// with the `RECEIVE` right. Kept exactly: every place a capability is put
    /// in a table (`note_received`) and every deletion (`delete_finish`)
    /// updates it. They run with the world lock held, and a count changes only
    /// with the table of the capability held too, except by a call that holds
    /// it shared: that is `CREATE`, whose endpoint is new and not yet anyone's
    /// (see `shared`). The counts are atomic for that. The IPC path, which
    /// never takes this lock, does not read it: when it falls to zero, the
    /// endpoint is closed (`Endpoint::close`) under the endpoint's own lock,
    /// and `CALL` and `SEND` read that flag there.
    receivers: [Counter; ENDPOINTS],
    /// Which endpoints have been closed (their count fell from some to none).
    /// A closed endpoint never opens again: see `note_received`.
    closed: [Flag; ENDPOINTS],
    /// Which domains can receive at each endpoint, and which holds each reply
    /// object, counting only capabilities that can be used.
    answerers: Answerers,
    /// What each device slot's object has to itself, so nothing else can be
    /// given the same.
    devices: [Option<Claim>; DEVICE_SLOTS],
    /// Per device slot: the object in it, and the budget of the domain that
    /// made it, which it holds a reference to.
    device_objects: [Option<(ObjectId, ObjectId)>; DEVICE_SLOTS],
    /// Per domain: the device slots whose ports it can reach, a bit each.
    port_masks: [u64; MAX_DOMAINS],
    /// DMA spaces and the PCI functions handed out (`scheduler::dma`).
    pub dma: crate::dma::Dma<H>,
    /// Which region has the pager place `PAGER_BASE + n`.
    pager_places: [Option<ObjectId>; PAGER_PLACES],
    /// Per endpoint slot: the first place of each of its two rings, of the
    /// capabilities the kernel holds to it as a domain's or a thread's fault
    /// handler (`HANDLERS`) and as a region's pager (`PAGERS`).
    rings: [[u16; 2]; ENDPOINTS],
    /// Per handler place (from `TABLE_PLACES` on): the next and the previous
    /// on its ring.
    ring_links: [[u16; 2]; PLACES - TABLE_PLACES],
    /// Per thread: what is to be done about its fault once the call that
    /// found it has let go of every object's lock (`Locked::settle`). Empty
    /// whenever the global lock is free.
    pending: [Option<Pending>; MAX_THREADS],
    /// An ending domain has no thread to free it, for want of a thread slot
    /// (`Locked::undertake`): one is made when a slot is free.
    orphans: bool,
    /// How much one step of freeing an address space does (`TABLE_STEP`);
    /// tests make it small, so that a small space takes many steps.
    pub table_step: (usize, usize),
    /// How many mappings, and how many pages, one hold of the lock unmaps
    /// before it begins no further mapping: `(UNMAP_BATCH, UNMAP_PAGES)`. A
    /// test or a fuzzer may make it small.
    pub unmap_step: (usize, usize),
    /// How much one hold removes of an ending domain's capabilities, and how
    /// many children of a deleted one it hands up: `DROP_STEP`, which a test
    /// makes less.
    pub drop_step: (usize, usize),
    /// How many domains, and how many threads, one hold of a `DESTROY` looks
    /// at: `SWEEP_STEP`, which a test or a fuzzer makes less.
    pub sweep_step: (usize, usize),
    /// How many pages one hold of a `MAP` maps: `MAP_PAGES`, or fewer for a
    /// test.
    pub map_step: usize,
    /// The log2 of the entries a frame of a memory object's tree has
    /// (`PageTree::FAN_LOG`): a test or a fuzzer may make it small, so that
    /// objects of a few pages have trees of three levels.
    pub tree_fan: u32,
    /// What the last release in this hold left **being freed**
    /// (`Objects::release_noting`), for a call that frees what it drops
    /// before it answers: it empties this before the release it means, and
    /// looks after.
    queued: Option<Owed>,
    /// What a message of this hold moved out of a domain that its threads may
    /// wait on, and the domain (`transfer`): looked at once no object is
    /// locked (`wake_moved`), and empty between holds. One call delivers at
    /// most an answer and a message.
    moved: [Option<(usize, Capability)>; 2 * CAPS],
}

/// No place: the end of a ring.
const NO_PLACE: u16 = u16::MAX;
const _: () = assert!(PLACES < NO_PLACE as usize);

/// The two rings of an endpoint (`Global::rings`).
pub(super) const HANDLERS: usize = 0;
pub(super) const PAGERS: usize = 1;

impl<H: Host> Global<H> {
    fn ring_of(place: usize) -> usize {
        if place >= PAGER_BASE { PAGERS } else { HANDLERS }
    }

    /// The first place on ring `which` of the endpoint in `slot`.
    fn ring_head(&self, slot: Slot, which: usize) -> Option<usize> {
        tally::links(1);
        let head = self.rings[usize::from(slot)][which];
        (head != NO_PLACE).then_some(usize::from(head))
    }

    /// The handler capability at `place` now names the endpoint in `slot`.
    fn link_handler(&mut self, place: usize, slot: Slot) {
        let head = &mut self.rings[usize::from(slot)][Self::ring_of(place)];
        let next = core::mem::replace(head, place as u16);
        self.ring_links[place - TABLE_PLACES] = [next, NO_PLACE];
        if next != NO_PLACE {
            self.ring_links[usize::from(next) - TABLE_PLACES][1] = place as u16;
        }
    }

    /// The handler capability at `place`, to the endpoint in `slot`, is gone.
    fn unlink_handler(&mut self, place: usize, slot: Slot) {
        let [next, prev] = core::mem::replace(
            &mut self.ring_links[place - TABLE_PLACES],
            [NO_PLACE; 2],
        );
        if next != NO_PLACE {
            self.ring_links[usize::from(next) - TABLE_PLACES][1] = prev;
        }
        if prev != NO_PLACE {
            self.ring_links[usize::from(prev) - TABLE_PLACES][0] = next;
        } else {
            let head = &mut self.rings[usize::from(slot)][Self::ring_of(place)];
            debug_assert_eq!(usize::from(*head), place, "on the ring it says");
            *head = next;
        }
    }
}

/// The derivation tree: a node for each place a capability can be.
type Derivations = Tree<PLACES, { PLACES.div_ceil(64) }>;

impl<H: Host> Global<H> {
    /// The capability at `place`, just put in a table and in the tree, names
    /// `object`: it is one of its holders. Nothing for a dead one.
    fn join_holders(&self, place: usize, object: ObjectId) {
        if let Some(list) = self.objects.holders(object) {
            self.tree.join(list, place);
        }
    }

    /// The capability at `place` is about to leave its table and the tree, or
    /// to name `object` no more.
    fn leave_holders(&mut self, place: usize, object: ObjectId) {
        if let Some(list) = self.objects.holders(object) {
            self.tree.leave(list, place);
        }
    }

    /// Counts `capability`, just put in the table of domain `d`, against its
    /// object.
    fn count_capability(&self, d: usize, capability: &Capability) {
        self.objects
            .count_capability(capability.object, capability.rights & rights::CONTROL != 0);
        self.answerers.gains(d, capability);
    }

    /// `capability`, counted by `count_capability` for domain `d`, can no
    /// longer be used.
    fn uncount_capability(&self, d: usize, capability: &Capability) {
        self.objects
            .uncount_capability(capability.object, capability.rights & rights::CONTROL != 0);
        self.answerers.loses(d, capability);
    }

    /// `capability`, counted for domain `from`, is now in the table of `to`.
    fn pass_capability(&self, from: usize, to: usize, capability: &Capability) {
        self.answerers.loses(from, capability);
        self.answerers.gains(to, capability);
    }

    /// Counts `capability`, about to be put in a table, if it lets its holder
    /// receive from an endpoint. See `Locked::note_received`.
    fn note_received(&self, capability: &Capability) {
        if capability.kind != Kind::Endpoint || capability.rights & rights::RECEIVE == 0 {
            return;
        }
        let slot = usize::from(capability.slot);
        let before = self.receivers[slot].fetch_add(1, Relaxed);
        assert!(
            before > 0 || !self.closed[slot].load(Relaxed),
            "an endpoint without receivers cannot open again"
        );
    }
}

pub struct Scheduler<H: Host> {
    world: WorldLock<Global<H>>,
    /// Which IPC slots are in use: claimed with atomics, under no lock.
    endpoint_slots: Slots<ENDPOINTS, { ENDPOINTS.div_ceil(64) }>,
    notification_slots: Slots<NOTIFICATIONS, { NOTIFICATIONS.div_ceil(64) }>,
    reply_slots: Slots<REPLIES, { REPLIES.div_ceil(64) }>,
    /// Per domain: its capability table.
    domains: [Domain; MAX_DOMAINS],
    /// Per thread: its record. Indexed by thread, not by domain.
    records: [SpinLock<Thread<H::Context>>; MAX_THREADS],
    /// Per thread: the memory object it is making a chunk at a time, and the
    /// frames it has so far (`allocate`). Frames taken out, with no world lock,
    /// by the thread's core while it zeroes more, so that nothing else can free
    /// them then. Locked by the thread's core when it is in a shared section
    /// of its own `ALLOCATE`, and by anything that cancels one.
    making: [SpinLock<Making<H>>; MAX_THREADS],
    /// Whether `ALLOCATE`, `CREATE` and `SPLIT` hold the world lock shared (as
    /// always) or, for tests that compare the two, exclusively.
    shared_calls: AtomicBool,
    /// The state of every endpoint, notification and reply object, each under
    /// its own lock; the objects in `Global` say which slot is whose.
    endpoints: [SpinLock<Endpoint>; ENDPOINTS],
    notifications: [SpinLock<Notification>; NOTIFICATIONS],
    replies: [SpinLock<ReplyObject>; REPLIES],
    /// Each device slot's interrupt line, if it is one, under its own lock.
    lines: [SpinLock<Line>; DEVICE_SLOTS],
    /// The line in each slot, so that delivery finds it without the global
    /// lock.
    line_numbers: [AtomicU32; DEVICE_SLOTS],
    /// Who waits where, each thread's link under a lock of its own; see `ipc`.
    threads: Threads<MAX_THREADS>,
    /// Per thread: its priority and core, packed (`Placement`), for a core to
    /// read without a lock. Written under the global lock.
    placements: [AtomicU64; MAX_THREADS],
    /// Who runs on whose account (`donation`).
    loans: donation::Loans,
    /// Per thread slot: the CPU account of the context bound to the thread
    /// there (`budget`), `Account::NONE` otherwise, under a lock of its own.
    accounts: [SpinLock<crate::reserve::Account>; MAX_THREADS],
    /// Per thread slot: what an overrun of that context signals.
    overruns: [SpinLock<Option<budget::Overrun>>; MAX_THREADS],
    /// Per thread: the deadline of its account, by which a reservation is
    /// ranked, written under the account's lock.
    deadlines: [AtomicU64; MAX_THREADS],
    /// The thread slots bound to a context with a budget, a bit each: what a
    /// core reads before it takes an account's lock. Written under the
    /// global lock.
    budgeted: AtomicU64,
    /// The thread slots set aside until their next period, a bit each; the
    /// account's own flag, under its lock, is what decides.
    throttled: AtomicU64,
    /// The thread slots whose overrun is still to be signalled.
    overrun_pending: AtomicU64,
    /// Per core: when its first thread set aside is due back.
    times: budget::CoreTimes,
    /// One writer at a time to the kernel's output, apart from the global
    /// lock: `WRITE` to a slow port then holds up no call but another's
    /// output.
    pub(crate) console: Console,
    /// The device slot whose capability is for the serial port of the log, for
    /// `CONSOLE_WRITE`; `NO_CONSOLE` while there is none.
    console_device: AtomicU32,
    /// The device slot of the serial port's interrupt, which the console's
    /// signal goes to; `NO_CONSOLE` while there is none.
    console_interrupt: AtomicU32,
    /// Set while every domain is being ended: no thread is queued again, since
    /// its address space is about to be freed.
    ending_all: AtomicBool,
    /// The threads, by slot, in the middle of a `DESTROY`, `REVOKE` or
    /// `ALLOCATE`, a bit each. Written
    /// under the global lock; a core reads its own thread's bit.
    working: AtomicU64,
    /// Per domain slot: what guards its address space, its regions and their
    /// attachments.
    memory_locks: MemoryLocks<MAX_DOMAINS>,
    /// The threads waiting for a fault handler, a bit each. A bit is set under
    /// the world lock (and, in a shared section, the domain's memory lock, so
    /// that two threads of one domain cannot both pass the last-thread test of
    /// a shared fault); a pager's retry clears it on the IPC path.
    faulted: AtomicU64,
    /// Per pager place: the first of the threads whose faults are in flight on
    /// the region there, a list through their records. Its lock guards the
    /// links of the list; a pager's retry takes it on the IPC path, so the
    /// list is not in the region's object.
    waiters: [SpinLock<Option<u16>>; PAGER_PLACES],
    /// What is counted about threads, domains and calls: see `metrics`. The
    /// calls that took the global lock, and the `CALL`s and `REPLY_RECEIVE`s
    /// handed straight to a partner on the same core (section 4.11), are
    /// counted there.
    metrics: Metrics,
    /// The random number generator and the wall clock, which are capabilities
    /// (`services`); neither is under the world lock.
    entropy: crate::entropy::Entropy,
    wall_clock: crate::wallclock::WallClock,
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
    () => {{
        Scheduler {
            world: WorldLock::new(Global {
                domains: [const { None }; MAX_DOMAINS],
                objects: Objects::new(),
                tree: Tree::new(),
                records: Records::new(),
                heads: [[None; 2]; PLACES],
                domain_generation: [0; MAX_DOMAINS],
                unflushed: [0; MAX_DOMAINS],
                owing: 0,
                cores: 1,
                next_core: 0,
                limits: crate::admit::Limits {
                    hold: DEFAULT_HOLD_NS,
                    reserve: abi::sched::RESERVE,
                },
                receivers: [const { Counter::new(0) }; ENDPOINTS],
                closed: [const { Flag::new(false) }; ENDPOINTS],
                answerers: Answerers::new(),
                devices: [None; DEVICE_SLOTS],
                device_objects: [None; DEVICE_SLOTS],
                port_masks: [0; MAX_DOMAINS],
                dma: crate::dma::Dma::new(),
                pager_places: [None; PAGER_PLACES],
                rings: [[NO_PLACE; 2]; ENDPOINTS],
                ring_links: [[NO_PLACE; 2]; PLACES - TABLE_PLACES],
                pending: [None; MAX_THREADS],
                orphans: false,
                table_step: TABLE_STEP,
                unmap_step: (UNMAP_BATCH, UNMAP_PAGES),
                drop_step: DROP_STEP,
                sweep_step: SWEEP_STEP,
                kept: [None; priority::KEPT],
                map_step: MAP_PAGES,
                tree_fan: PageTree::<H>::FAN_LOG,
                queued: None,
                moved: [None; 2 * CAPS],
            }),
            endpoint_slots: Slots::new(),
            notification_slots: Slots::new(),
            reply_slots: Slots::new(),
            domains: array_of!(MAX_DOMAINS, Domain::new()),
            records: array_of!(MAX_THREADS, SpinLock::new(Thread::new())),
            making: array_of!(MAX_THREADS, SpinLock::new(Making::NONE)),
            shared_calls: AtomicBool::new(true),
            endpoints: array_of!(ENDPOINTS, SpinLock::new(Endpoint::new())),
            notifications: array_of!(NOTIFICATIONS, SpinLock::new(Notification::new())),
            replies: array_of!(REPLIES, SpinLock::new(ReplyObject::new())),
            lines: array_of!(DEVICE_SLOTS, SpinLock::new(Line::new())),
            line_numbers: array_of!(DEVICE_SLOTS, AtomicU32::new(NO_LINE)),
            threads: Threads::new(),
            placements: array_of!(MAX_THREADS, AtomicU64::new(0)),
            loans: donation::Loans::new(),
            accounts: array_of!(MAX_THREADS, SpinLock::new(crate::reserve::Account::NONE)),
            overruns: array_of!(MAX_THREADS, SpinLock::new(None)),
            deadlines: array_of!(MAX_THREADS, AtomicU64::new(0)),
            budgeted: AtomicU64::new(0),
            throttled: AtomicU64::new(0),
            overrun_pending: AtomicU64::new(0),
            times: budget::CoreTimes::new(),
            console: Console::new(),
            console_device: AtomicU32::new(NO_CONSOLE),
            console_interrupt: AtomicU32::new(NO_CONSOLE),
            ending_all: AtomicBool::new(false),
            working: AtomicU64::new(0),
            faulted: AtomicU64::new(0),
            memory_locks: MemoryLocks::new(),
            waiters: array_of!(PAGER_PLACES, SpinLock::new(None)),
            metrics: Metrics::new(),
            entropy: crate::entropy::Entropy::new(),
            wall_clock: crate::wallclock::WallClock::new(),
            fast_enabled: AtomicBool::new(true),
        }
    }};
}

/// What a system call did to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// It was answered, and runs on.
    Ran,
    /// It waits, and whoever wakes it answers it.
    Blocked,
    /// It waits as `Blocked`, and the call made this thread runnable, on this
    /// core, to be run next without being queued: see `Scheduler::handoff`.
    Handoff(usize),
    /// It has a step of a `DESTROY`, a `REVOKE` or an `ALLOCATE` left; see
    /// `After::Work`.
    Working(bool),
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

    /// The world lock, exclusively, with no capability table.
    fn lock_global(&self) -> Exclusive<'_, Global<H>> {
        self.world.exclusive()
    }

    /// The global lock, for what a test or the kernel's boot code needs to
    /// look at or do while nothing else is running.
    pub fn global(&self) -> Exclusive<'_, Global<H>> {
        self.lock_global()
    }

    /// The capability table of domain `d`.
    fn table(&self, d: usize) -> Guard<'_, cap::Table> {
        self.domains[d].caps.lock_rank(rank::TABLE | d as u32)
    }

    /// The record of thread `t`.
    fn thread(&self, t: usize) -> Guard<'_, Thread<H::Context>> {
        tally::threads(1);
        self.records[t].lock_rank(rank::THREAD | t as u32)
    }

    /// The domain thread `t` belongs to. Its lock is taken and let go, so this
    /// is for a caller that holds nothing ranked above a thread's.
    pub fn domain_of(&self, t: usize) -> usize {
        self.thread(t).domain
    }

    /// Who is making a call: thread `t`, and the domain whose table it uses.
    fn caller(&self, t: usize) -> Caller {
        Caller {
            thread: t,
            domain: self.domain_of(t),
        }
    }

    /// Takes the memory lock of domain slot `d`.
    pub fn memory(&self, d: usize) -> MemoryGuard<'_> {
        self.memory_locks.lock(d)
    }

    /// `look` at the memory of domain slot `d`, under its locks. For tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn inspect<R>(&self, d: usize, look: impl FnOnce(&Memory<H>) -> R) -> Option<R> {
        let global = self.global();
        let domain = global.domains[d].as_ref()?;
        let guard = self.memory(d);
        Some(look(guard.get(&domain.memory)))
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

    /// Gives the world lock what each core has to itself, one a core. Once,
    /// at boot, before any core enters shared or a capability is made.
    pub fn install_cores(&self, cores: &'static [CoreBlock]) {
        self.world.install(cores);
    }

    /// The world lock exclusively and every capability table, in the order of
    /// the lock ranks: what everything that is not a plain IPC call runs under.
    /// `current` is the thread whose call this is, if any.
    fn lock_slow(&self, current: Option<usize>) -> SlowLock<'_, H> {
        self.lock_slow_for(current, metrics::LOCK_OTHER)
    }

    /// `lock_slow`, saying what the hold is for (`metrics::LOCK_*`, or a
    /// call's `bucket`), for what is counted of the global lock.
    fn lock_slow_for(&self, current: Option<usize>, kind: usize) -> SlowLock<'_, H> {
        // Before the global lock: a thread's lock ranks below it.
        let thread = current;
        let current = current.map(|t| self.domain_of(t));
        let (guard, waited) = self.world.exclusive_timed(H::now);
        let timed = Timed {
            metrics: &self.metrics,
            core: H::core(),
            kind,
            waited,
            since: H::now(),
            _work: tally::Hold::begin(kind),
            machine: PhantomData,
        };
        // Counted with the lock held, which is what makes one writer at a time.
        self.metrics.slow_call();
        let tables = core::array::from_fn(|d| self.table(d));
        SlowLock {
            scheduler: self,
            current,
            current_thread: thread,
            tables,
            guard,
            _timed: timed,
        }
    }

    /// Spreads new domains over the first `cores` cores' queues.
    pub fn set_cores(&self, cores: usize) {
        self.lock_global().cores = cores.max(1);
    }

    /// L of admission (`docs/realtime.md` section 8): the longest time, in
    /// nanoseconds, a core of this machine runs without being able to
    /// switch threads. Once, at boot, before any context has a budget.
    pub fn set_hold(&self, nanoseconds: u64) {
        self.lock_global().limits.hold = nanoseconds;
    }

    /// What admission keeps of every core, in parts per million; for tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn set_reserve(&self, reserve: u64) {
        self.lock_global().limits.reserve = reserve;
    }

    /// Ends the domain thread `t` belongs to, and with it every thread in it:
    /// deletes its capabilities, frees its address space and gives its budget
    /// back what it used.
    pub fn end(&self, t: usize, why: fmt::Arguments) {
        let d = self.domain_of(t);
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        locked.end(d, domain::how::ENDED, why);
        locked.settle();
    }

    /// Ends every domain, for a reason. One ended may wake a thread of
    /// another, which must not be queued, as its domain is ended next.
    pub fn end_all(&self, why: fmt::Arguments) {
        let mut slow = self.lock_slow(None);
        slow.view().end_all(why);
    }

    /// For the kernel's end of the run: if no thread can ever run again,
    /// ends every domain and says so. `quiescent` says whether no core holds
    /// work and none is queued; it is asked with the global lock held, and so
    /// with no call that blocks anyone in progress. A thread that waits with a
    /// deadline will be woken by it, so nothing is stuck while one does; it is
    /// looked for before and after, so that a deadline that set in or went
    /// off while the queues were looked at is not missed. A thread set aside
    /// until its next period (`budget`) will run then, and counts the same.
    pub fn end_if_stuck(&self, quiescent: impl FnOnce() -> bool, why: fmt::Arguments) -> bool {
        let mut slow = self.lock_slow(None);
        if self.has_armed_interrupts()
            || self.has_deadlines()
            || self.has_throttled()
            || !quiescent()
            || self.has_deadlines()
            || self.has_throttled()
        {
            return false;
        }
        slow.view().end_all(why);
        true
    }

    /// Ends every domain and destroys every object, in place.
    pub fn clear(&self) {
        let mut slow = self.lock_slow(None);
        let locked = slow.view();
        // Each in place: a whole array of these, built first, is kilobytes of
        // stack. A domain's records go with it, all at once.
        for domain in &mut locked.g.domains {
            *domain = None;
        }
        locked.g.heads.fill([None; 2]);
        locked.g.objects.clear();
        self.endpoint_slots.clear();
        self.notification_slots.clear();
        self.reply_slots.clear();
        for (receivers, closed) in locked.g.receivers.iter().zip(&locked.g.closed) {
            receivers.store(0, Relaxed);
            closed.store(false, Relaxed);
        }
        locked.g.answerers.clear();
        locked.g.devices.fill(None);
        locked.g.device_objects.fill(None);
        self.working.store(0, Relaxed);
        locked.g.port_masks.fill(0);
        locked.g.dma = crate::dma::Dma::new();
        locked.g.pager_places.fill(None);
        locked.g.rings.fill([NO_PLACE; 2]);
        locked.g.ring_links.fill([NO_PLACE; 2]);
        self.faulted.store(0, Relaxed);
        for head in &self.waiters {
            *head.lock() = None;
        }
        locked.g.pending.fill(None);
        locked.g.orphans = false;
        // Frees the frames of what was being made.
        for making in &self.making {
            *making.lock() = Making::NONE;
        }
        locked.g.tree.clear();
        for (number, line) in self.line_numbers.iter().zip(&self.lines) {
            number.store(NO_LINE, Release);
            let mut line = line.lock();
            if line.number != NO_LINE {
                H::mask_line(line.number);
            }
            *line = Line::new();
        }
        for d in 0..MAX_DOMAINS {
            *locked.tables[d] = const { cap::Table::new() };
        }
        for t in 0..MAX_THREADS {
            self.thread(t).reset();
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

    /// The kernel's own object, made at boot; running out of memory then is
    /// fatal. The [`Handle`] is the boot code's reference, which it gives back
    /// with `release` once what it made is counted by what holds it.
    pub fn create(&self, object: Object<H>) -> Handle {
        let mut slow = self.lock_slow(None);
        slow.view().create(object)
    }

    /// Gives back the reference a [`Handle`] from `create` owns.
    pub fn release(&self, handle: Handle) {
        let mut slow = self.lock_slow(None);
        slow.view().release(handle.keep());
    }

    /// As `create`, for tests and the fuzzers: with no reference counted, as
    /// objects were before handles (`Objects::create_unowned`).
    #[cfg(any(test, feature = "fake"))]
    pub fn create_unowned(&self, object: Object<H>) -> ObjectId {
        let handle = self.create(object);
        let id = handle.id();
        self.global().objects.forget_count(handle);
        id
    }

    /// Makes a domain that loads `image`, gives it `capabilities` in its first
    /// slots and `budget` in `BUDGET_SLOT`, and makes its one thread ready to
    /// start with `argument` in its first argument register. The budget pays
    /// for its page tables and for the memory objects its image and stack are
    /// loaded into, which are mapped as `MAP_INTO` would map them and go with
    /// the domain. Returns the thread's slot.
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
    ) -> Result<usize, &'static str> {
        let mut slow = self.lock_slow(None);
        slow.view().spawn(
            name,
            argument,
            capabilities.iter().copied(),
            budget,
            Some(image),
        )
    }

    /// As `spawn`, for the model checks: a domain whose address space holds
    /// nothing, and whose thread starts at 0.
    #[cfg(test)]
    pub fn spawn_bare(
        &self,
        name: &'static str,
        capabilities: &[(ObjectId, Rights)],
        budget: ObjectId,
    ) -> Result<usize, &'static str> {
        let mut slow = self.lock_slow(None);
        slow.view()
            .spawn(
                name,
                0,
                capabilities.iter().map(|&(object, rights)| (object, rights, 0)),
                budget,
                None,
            )
    }

    /// Gives domain `to` a capability derived from the one in slot `slot` of
    /// domain `from`, with the rights in `keep`, as `DERIVE` and a `SEND` would,
    /// in the lowest free slot of its table; returns that slot. A reply object
    /// is moved there, as it cannot be derived. For the model checks, which
    /// have no use for choosing a slot.
    #[cfg(test)]
    pub fn give(&self, from: usize, slot: u64, to: usize, keep: Rights) -> u64 {
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        let source = locked.tables[from].get(slot).expect("a capability to give");
        let parent = slot_place(from, slot as usize);
        let there = (0..cap::SLOTS as u64)
            .find(|&s| locked.tables[to].peek(s as usize).is_none())
            .expect("room");
        if source.kind == Kind::Reply {
            locked.tables[from].remove(slot as usize);
            locked.tables[to].insert_at(there as usize, source).expect("room");
            locked.g.pass_capability(from, to, &source);
            locked.g.tree.relocate(parent, slot_place(to, there as usize));
            return there;
        }
        let capability = source.derive(self.next_id(), keep);
        locked.g.objects.hold(source.object);
        locked.note_received(&capability);
        locked
            .install_at(to, there as usize, capability, Some(parent))
            .expect("room");
        locked.note_ports(to, capability.kind);
        there
    }

    /// The capability in `slot` of domain `d` is being deleted, as a `DELETE`
    /// whose thread was stopped half way leaves it: of no use, not counted,
    /// and still in the table. For tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn abandon_delete(&self, d: usize, slot: usize) {
        let mut slow = self.lock_slow(None);
        let mut locked = slow.view();
        locked.set_deleting(d, slot);
    }

    /// The current `ThreadId` of the thread in slot `t`. For the test rigs,
    /// which know a thread by its slot; a core names the thread it runs by the
    /// id in its `Run`, which is what keeps it exact.
    pub fn id(&self, t: usize) -> ThreadId {
        ThreadId {
            slot: t,
            generation: self.thread(t).generation,
        }
    }

    /// Handles what brought thread `id` back to the kernel on `core`.
    ///
    /// After `After::Stop` the core must switch away from the thread's page
    /// tables and then call `park`; until it has, a waker only notes that the
    /// thread was woken.
    ///
    /// If `id` is not the thread in its slot any more (it ended, and the slot
    /// may have been reused), nothing is done, the context is dropped, and the
    /// answer is `After::Stop`: the core then calls `park`, which does nothing
    /// either.
    pub fn finish(
        &self,
        id: ThreadId,
        context: H::Context,
        event: Event<H::Fault>,
        core: usize,
    ) -> After<H::Context> {
        let i = id.slot;
        let domain;
        {
            let mut thread = self.thread(i);
            if !thread.is(id) {
                return After::Stop;
            }
            // This core holds it, whichever way it came to.
            thread.running = true;
            if thread.last_core != core {
                self.metrics.migrated(core, id);
            }
            thread.last_core = core;
            domain = thread.domain;
            if thread.dying {
                // Stopped while it ran: it does not make its call. Its core
                // parks it next, which ends it.
                return After::Stop;
            }
            thread.context = Some(context);
        }
        // What comes of the call is a function of its own, so that the frame
        // live under the call holds little: a debug build gives every `After`
        // of every arm a place of its own.
        let flow = match event {
            Event::Fault(fault) => {
                self.metrics.fault(core, id, domain);
                self.fault(id, fault)
            }
            Event::Syscall { number, args } => {
                self.metrics.syscall(core, id, domain, number);
                self.syscall(i, number, args)
            }
            Event::Work => self.work(i),
        };
        self.after(id, flow)
    }

    /// What the core of thread `id` does after `finish` handled its event.
    fn after(&self, id: ThreadId, flow: Flow) -> After<H::Context> {
        let i = id.slot;
        match flow {
            Flow::Ran => {
                let mut thread = self.thread(i);
                if !thread.is(id) || thread.dying {
                    // Stopped, or its domain ended, while its call ran.
                    return After::Stop;
                }
                After::Continue(thread.context.take().expect("its context is here"))
            }
            Flow::Blocked | Flow::Ended => After::Stop,
            Flow::Working(waiting) => {
                let mut thread = self.thread(i);
                if !thread.is(id) || thread.dying {
                    return After::Stop;
                }
                After::Work(thread.context.take().expect("its context is here"), waiting)
            }
            Flow::Handoff(next) => {
                let mut thread = self.thread(next);
                // The partner was taken off its wait by the call, with the
                // caller's locks held, but its own domain may have ended since
                // (end retires, or marks, a thread that is not running): then
                // there is nothing to switch to, and the caller just waits.
                if !thread.alive || thread.dying || thread.context.is_none() {
                    return After::Stop;
                }
                thread.running = true;
                After::Switch(Run {
                    thread: next,
                    generation: thread.generation,
                    domain: thread.domain,
                    root: thread.root,
                    context: thread.context.take().expect("its context is here"),
                })
            }
        }
    }

    /// A core took the entry of thread `id` from a run queue: if it may run,
    /// gives the core its context and marks it held (`running`); `None` if the
    /// thread ended while it was queued (it was stopped, or its domain ended,
    /// and the entry could not be taken back, or was taken just now), and the
    /// core drops the entry. A core learns `root` only from this: the page
    /// tables of a thread that has ended may be freed with its domain.
    ///
    /// Why no context is run or overwritten while a core still uses it: there
    /// is one, a value that is in the thread's record or with the core that
    /// runs it, never both. A queue holds only the thread's name. It leaves
    /// the record here (or in `park`, or for a direct switch), under the
    /// thread's lock, to one core, which gives it back (`let_go`, `finish`)
    /// only after `arch::run` has returned, and only then can the thread be
    /// queued or woken for another core to take it.
    ///
    /// The thread's lock covers the test and the marking, and `end` and
    /// `THREAD_STOP` mark a thread dying and look at `running` under that
    /// lock too, so either this core sees the mark and refuses, or whoever
    /// marks sees the thread held, and waits for this core to stop it.
    pub fn admit(&self, id: ThreadId, core: usize) -> Option<Run<H::Context>> {
        let mut thread = self.thread(id.slot);
        if !thread.is(id) || thread.dying {
            return None;
        }
        thread.running = true;
        if thread.last_core != core {
            self.metrics.migrated(core, id);
        }
        thread.last_core = core;
        Some(Run {
            thread: id.slot,
            generation: id.generation,
            domain: thread.domain,
            root: thread.root,
            context: thread.context.take().expect("a queued thread has its context"),
        })
    }

    /// A core that held thread `id` was interrupted (by its timer, or kicked)
    /// and has switched to the kernel's tables, and goes on holding it. False
    /// if the thread is ending: it has been ended here and the core drops it.
    pub fn interrupted(&self, id: ThreadId) -> bool {
        {
            let thread = self.thread(id.slot);
            if !thread.is(id) {
                return false;
            }
            if !thread.dying {
                return true;
            }
        }
        self.retire(id.slot);
        false
    }

    /// As `interrupted`, but the core gives the thread up to put it on a
    /// queue: `run`'s context goes back to the thread's record, and it no
    /// longer counts as running. True if the core is to queue it; false if it
    /// is ending, and is ended. The core must have left the thread's page
    /// tables.
    pub fn let_go(&self, run: Run<H::Context>) -> bool {
        match self.let_go_held(run) {
            LetGo::Kept(()) => true,
            LetGo::Gone => false,
            LetGo::Ending(id) => {
                self.retire(id.slot);
                false
            }
        }
    }

    /// `let_go`, but a thread that is ending is not ended: it is the
    /// caller's to end, with `retire_held`.
    fn let_go_held(&self, run: Run<H::Context>) -> LetGo<()> {
        let id = run.id();
        let mut thread = self.thread(id.slot);
        if !thread.is(id) {
            return LetGo::Gone;
        }
        if thread.dying {
            return LetGo::Ending(id);
        }
        thread.context = Some(run.context);
        thread.running = false;
        LetGo::Kept(())
    }

    /// Ends thread `id`, which this core held, and which was found ending
    /// when it let it go. Takes the world lock exclusively.
    fn retire_held(&self, id: ThreadId) {
        // Only the core that holds an ending thread ends it, so the slot is
        // still its.
        debug_assert!(self.thread(id.slot).is(id));
        self.retire(id.slot);
    }

    /// The core that handled a call that blocked thread `id` has stopped
    /// using its page tables, and the thread may now be run elsewhere. If it
    /// was woken meanwhile it is returned, for this core to run; otherwise
    /// whoever wakes it queues it.
    ///
    /// If `id` is not the thread in its slot any more, nothing is done and
    /// the answer is `None`. This is the case the generation is for: the
    /// thread ended between the stop and this call, and its slot may now hold
    /// a new thread, which this must not mark as parked, for the fast path
    /// would then hand its core to a thread that is running elsewhere.
    pub fn park(&self, id: ThreadId) -> Option<Run<H::Context>> {
        match self.park_held(id) {
            LetGo::Kept(run) => run,
            LetGo::Gone => None,
            LetGo::Ending(id) => {
                // Stopped, or its domain ended, while this core held it, and
                // the core has now left its page tables: the last place it
                // could be seen running. Ending it may free the domain.
                self.retire(id.slot);
                None
            }
        }
    }

    /// `park`, but a thread that is ending is not ended: it is the caller's
    /// to end, with `retire_held`.
    fn park_held(&self, id: ThreadId) -> LetGo<Option<Run<H::Context>>> {
        let i = id.slot;
        let mut thread = self.thread(i);
        if !thread.is(id) {
            return LetGo::Gone;
        }
        if thread.dying {
            return LetGo::Ending(id);
        }
        if thread.woken {
            thread.woken = false;
            // Sent home while it waited (`run_out`), its account is its own
            // again: it wants it now, and is ranked by its deadline.
            if self.budgeted(i) {
                let a = self.runs_on(i);
                self.with_account(a, |account| {
                    if self.runner(a) == i && self.runs_on(i) == a {
                        account.wake(H::now());
                    }
                });
            }
            // This core goes on with it: it still holds it.
            let context = thread.context.take().expect("a woken thread has its context");
            return LetGo::Kept(Some(Run {
                thread: i,
                generation: thread.generation,
                domain: thread.domain,
                root: thread.root,
                context,
            }));
        }
        thread.running = false;
        thread.parked = true;
        if self.budgeted(i) {
            // It no longer wants the CPU: its context's period is not missed
            // for it. Unless the account is another's by now.
            let a = self.runs_on(i);
            self.with_account(a, |account| {
                if self.runner(a) == i && self.runs_on(i) == a {
                    account.block(H::now());
                }
            });
        }
        LetGo::Kept(None)
    }

    /// The caller `from` of a direct switch, on core `core`, once the
    /// partner's tables are active there: parks it, or, if it was woken
    /// meanwhile, lets it go to be queued where `queue` says. `entered` is the
    /// shootdown record and domain the core entered for the partner
    /// (`Shootdown::enter`), if it did.
    pub fn let_go_switched(
        &self,
        from: ThreadId,
        core: usize,
        entered: Option<(&crate::shootdown::Shootdown<'_>, usize)>,
    ) -> Switched {
        let mut out = Switched { queue: None, stale: false };
        let ending = match self.park_held(from) {
            LetGo::Kept(None) | LetGo::Gone => return out,
            LetGo::Ending(id) => id,
            LetGo::Kept(Some(run)) => {
                let id = run.id();
                match self.let_go_held(run) {
                    LetGo::Gone => return out,
                    LetGo::Ending(id) => id,
                    LetGo::Kept(()) => {
                        if let Yielded::Queue { core, rank } = self.yielded(id, core) {
                            out.queue = Some((core, rank, id));
                        }
                        return out;
                    }
                }
            }
        };
        // Ending it takes the world lock exclusively, which a core marked as
        // in a program must not wait for: a holder of the lock, in either
        // way, may be shooting down the domain this core entered, and waits
        // for this core to leave the program or to enter after it asked
        // (`Shootdown::shootdown`). So the core leaves while it waits, and
        // enters again, flushing if a shootdown came meanwhile.
        if let Some((shootdown, _)) = entered {
            shootdown.leave(core);
        }
        self.retire_held(ending);
        if let Some((shootdown, domain)) = entered {
            out.stale = shootdown.enter(core, domain);
        }
        out
    }

    /// The partner of a call that took the fast path is handed to the core
    /// directly: wakes parked thread `i` with `values` as `wake` does, but
    /// leaves it, and its context, to `finish` to return as `After::Switch`
    /// instead of putting it on a run queue. Called with the object's lock
    /// held, and only for a thread that is `parked` and last ran on this core.
    fn wake_directly(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        assert!(thread.parked, "only a stopped thread is handed over");
        thread.state = State::Ready;
        thread.timed = false;
        thread.parked = false;
        H::set_result(
            thread.context.as_mut().expect("a blocked thread has its context"),
            values,
        );
    }

    /// Sets the results of thread `i`'s system call.
    fn answer(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        H::set_result(
            thread.context.as_mut().expect("thread is running"),
            values,
        );
    }

    /// Makes blocked thread `i` runnable, with `values` as its system call's
    /// result, on the queue of the core it last ran on, once its own core has
    /// stopped it. Called with the lock of the object it waited on held; the
    /// object's lock is what makes this the only wake-up of this wait.
    fn wake(&self, i: usize, values: Results) {
        let mut thread = self.thread(i);
        self.wake_locked(i, &mut thread, values);
    }

    /// `wake`, with the thread's lock held.
    fn wake_locked(&self, i: usize, thread: &mut Thread<H::Context>, values: Results) {
        H::set_result(
            thread.context.as_mut().expect("a blocked thread has its context"),
            values,
        );
        self.run_again(i, thread);
    }

    /// Makes blocked thread `i` runnable with its registers as they are.
    fn run_again(&self, i: usize, thread: &mut Thread<H::Context>) {
        thread.state = State::Ready;
        thread.timed = false;
        if self.ending_all.load(Acquire) || thread.dying {
            // About to be ended: if its core still holds it, that core ends it
            // when it parks it.
            return;
        }
        if thread.parked {
            thread.parked = false;
            self.enqueue(i, thread);
        } else {
            thread.woken = true;
        }
    }

    /// The thread `target`, which a `THREAD_STOP` of thread `i` waited for, has
    /// stopped: wakes `i`, if it still waits for that. Under the global lock,
    /// which `THREAD_STOP` holds when it starts to wait, so that this finds
    /// the wait either not begun (and the call sees the target gone) or begun.
    fn wake_stopper(&self, i: usize, target: ThreadId) {
        let mut thread = self.thread(i);
        if thread.alive && thread.state == State::Stopping(target) {
            self.wake_locked(i, &mut thread, short([status::OK, 0, 0, 0]));
        }
    }

    /// Ends thread `t`, which a core no longer holds or is just now done with
    /// (it was found dying by `park` or `interrupted`): see `Locked::retire`.
    fn retire(&self, t: usize) {
        let mut slow = self.lock_slow(None);
        slow.view().retire(t);
    }

    /// Wakes `i` at `deadline`, if it is one: `epoch` is the wait it ends.
    /// On the queue of the core that is handling the call, which only that
    /// core adds to (`Host::deadline`). That is usually where `i` blocked, but
    /// not when another core's call hands a waiting fault to a new pager
    /// (`redeliver_pager_waits`); a deadline goes off on any core.
    fn set_deadline(&self, i: usize, epoch: u64, deadline: u64) {
        if deadline != NEVER {
            let core = H::core();
            let generation = {
                let mut thread = self.thread(i);
                thread.timed = true;
                thread.generation
            };
            H::deadline(
                core,
                ThreadId {
                    slot: i,
                    generation,
                },
                epoch,
                deadline,
            );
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
                    self.call_ended(t);
                    // Nobody waits for what was lent: it goes back.
                    self.recall(t, donation::Back::Withdrawn, false);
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

    /// The deadline of the wait numbered `epoch` of thread `t` has come:
    /// wakes it with `TIMED_OUT`, unless it has been woken since, or is
    /// waiting again, which the epoch says, or is not the thread `t` names,
    /// which the generation says (and, as epochs are never reset, the epoch
    /// would too).
    pub fn timeout(&self, t: ThreadId, epoch: u64) {
        if !self.thread(t.slot).is(t) {
            return;
        }
        if self.thread(t.slot).pager.is_some() {
            let mut slow = self.lock_slow(None);
            let mut locked = slow.view();
            let waiting = {
                let thread = self.thread(t.slot);
                thread.is(t) && thread.pager.is_some() && thread.timed
            };
            if waiting && self.cancel(t.slot, Some(epoch), Filter::Any, &How::Quiet) {
                locked.g.pending[t.slot] = Some(Pending::PagerFailed(crate::pager::TIMEOUT));
                locked.settle();
            }
            return;
        }
        self.cancel(
            t.slot,
            Some(epoch),
            Filter::Any,
            &How::Wake(short([status::TIMED_OUT, 0, 0, 0])),
        );
    }

    /// How many `CALL`s were handed straight to a receiver on the same core.
    pub fn fast_calls(&self) -> u64 {
        self.metrics.fast_calls()
    }

    /// How many `REPLY_RECEIVE`s were handed straight to the caller they
    /// answered, on the same core.
    pub fn fast_replies(&self) -> u64 {
        self.metrics.fast_replies()
    }

    /// Turns the same-core fast path on or off. On by default.
    pub fn set_fast_path(&self, enabled: bool) {
        self.fast_enabled.store(enabled, Relaxed);
    }

    /// How many times the global lock has been taken, with every table, by a
    /// call or by the kernel: the calls that stay off it do not count.
    pub fn slow_calls(&self) -> u64 {
        self.metrics.slow_calls()
    }

    /// A new capability's id, from this core's own range.
    fn next_id(&self) -> u64 {
        self.world.next_id(H::core())
    }

    /// What a budget split from another gets of the fixed tables when nothing
    /// says otherwise (`Objects::set_default_share`). At boot.
    pub fn set_default_share(&self, share: Option<u32>) {
        self.global().objects.set_default_share(share);
    }

    /// The counters of threads, domains and calls.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Thread `t`'s state: what it waits for, if it does.
    pub fn state(&self, t: usize) -> State {
        self.thread(t).state
    }

    /// Whether there is a thread `t`.
    pub fn alive(&self, t: usize) -> bool {
        self.thread(t).alive
    }

    /// The capability in slot `slot` of domain `d`, if there is one.
    pub fn capability_of(&self, d: usize, slot: u64) -> Option<Capability> {
        self.table(d).peek(usize::try_from(slot).ok()?)
    }

    /// Which slots of domain `d`'s capability table hold a capability that can
    /// be used, one not being deleted: bit `i` for slot `i`.
    #[cfg(test)]
    pub fn usable(&self, d: usize) -> u64 {
        let table = self.table(d);
        (0..cap::SLOTS).filter(|&slot| table.get(slot as u64).is_ok()).fold(0, |held, slot| held | 1 << slot)
    }

    /// Which slots of domain `d`'s capability table hold nothing, bit `i` for
    /// slot `i`, read under one lock: for tests, which would otherwise ask
    /// `capability_of` for each slot, a lock each.
    #[cfg(any(test, feature = "fake"))]
    pub fn free_slots(&self, d: usize) -> u64 {
        let table = self.table(d);
        (0..cap::SLOTS).filter(|&slot| table.peek(slot).is_none()).fold(0, |free, slot| free | 1 << slot)
    }

    /// Every mapping of domain `d`, with what it goes with. For tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn mappings(&self, d: usize) -> Vec<Mapping> {
        let mut slow = self.lock_slow(None);
        slow.view().mappings(d)
    }

    /// How far each mapping of domain `d` has got: its address, how many of
    /// its pages are in the page tables, and how many it has. For tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn progress(&self, d: usize) -> Vec<(usize, usize, usize)> {
        let mut slow = self.lock_slow(None);
        slow.view().progress(d)
    }

    /// How many frames `budget` (the kernel, for `None`) is still charged
    /// for memory that is being freed. For tests and the fuzzers.
    #[cfg(any(test, feature = "fake"))]
    pub fn freeing_frames(&self, budget: Option<ObjectId>) -> usize {
        self.global().objects.freeing_frames(budget)
    }

    /// Whether some thread waits for a deadline, so that it will be woken
    /// though nothing is running and nothing is runnable.
    /// Every capability there is, in a table or held by the kernel: where it
    /// is (`PLACES`), its id and the id of the one it was derived from. For
    /// tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn derivations(&self) -> Vec<(usize, u64, Option<u64>)> {
        let mut slow = self.lock_slow(None);
        let locked = slow.view();
        (0..PLACES)
            .filter_map(|place| {
                let id = locked.capability_at(place)?.id;
                Some((place, id, locked.parent_id(place)))
            })
            .collect()
    }

    pub fn has_deadlines(&self) -> bool {
        (0..MAX_THREADS).any(|t| self.thread(t).timed)
    }

    /// The state of the reply object `id`.
    pub fn reply_state(&self, id: ObjectId) -> Option<ReplyState> {
        let slot = match self.lock_global().objects.get(id)? {
            Object::Reply(slot) => *slot,
            _ => return None,
        };
        Some(self.reply_object(slot).state())
    }

    /// The finished mappings of domain `d` that have an unmap notice: the
    /// address, the notification and the bits. For tests and the fuzzer.
    #[cfg(any(test, feature = "fake"))]
    pub fn notices(&self, d: usize) -> Vec<(usize, ObjectId, u64)> {
        let mut slow = self.lock_slow(None);
        slow.view().notices(d)
    }

    /// The bits pending in the notification `id`, left there; for tests.
    #[cfg(any(test, feature = "fake"))]
    pub fn notification_bits(&self, id: ObjectId) -> u64 {
        let slot = match self.lock_global().objects.get(id) {
            Some(Object::Notification(slot)) => *slot,
            _ => return 0,
        };
        self.notification(slot).pending()
    }

    /// Dispatches system call `number` of thread `i`.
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
            call::INTERRUPT_ACK => self.interrupt_ack(i, args[0]),
            call::ENTROPY_READ => self.entropy_read(i, args[0], args[1]),
            call::ENTROPY_ADD => self.entropy_add(i, args),
            call::CONSOLE_WRITE => self.console_program(i, args),
            call::TIME_READ => self.time_read(i, args[0]),
            call::TIME_SET => self.time_set(i, args[0], args[1]),
            call::TIME_SET_FROM => self.time_set_from(i, args),
            call::ALLOCATE => self.allocate(i, args[0], args[1], args[2]),
            call::CREATE if !create_flags(args[1], args[3]) => {
                self.complete(i, Err(status::INVALID))
            }
            call::CREATE => self.create_call(i, args[0], args[1], args[2], args[3] != 0),
            call::REPLY_INFO => {
                let reply = self.reply_info_call(i, args[0]);
                self.complete(i, reply)
            }
            call::RANGE_CREATE => self.range_create_call(i, args),
            call::RANGE_DERIVE => self.range_derive_call(i, args),
            call::RANGE_INFO => self.range_info_call(i, args),
            call::SPLIT => self.split_call(i, args[0], args[1], args[2]),
            call::REGION_MAP | call::REGION_UNMAP => self.region_change_call(i, number, args),
            call::PRINT => {
                let reply = self.print(i, args[0], args[1], args[2]);
                self.complete(i, reply)
            }
            _ => {
                let mut slow = self.lock_slow_for(Some(i), metrics::bucket(number));
                slow.view().syscall(i, number, args)
            }
        }
    }

    /// A line of the kernel's log, kept whole.
    pub(crate) fn log(&self, message: fmt::Arguments) {
        self.console_write();
        let mut console = self.console.lock();
        H::serial_break(console.kernel().bytes());
        H::screen_break();
        H::log(message);
    }

    /// Gives thread `i` the results of a call that has them, or notes that it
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
        let who = self.caller(i);
        let id = self.id(i);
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
                Held::Slow(self.lock_slow_for(Some(i), metrics::bucket(number)))
            } else {
                Held::Fast {
                    domain: who.domain,
                    table: self.table(who.domain),
                }
            };
            let reply = match number {
                call::CALL => self.send(&mut held, who, args, true),
                call::SEND => self.send(&mut held, who, args, false),
                call::RECEIVE => self.receive(&mut held, who, args[0], args[3]),
                call::REPLY => self.reply(&mut held, who, args),
                call::REPLY_RECEIVE => self.reply_receive(&mut held, who, args),
                call::SIGNAL => self.signal(&mut held, who, args[0]),
                call::WAIT => self.wait(&mut held, who, args[0], args[1], args[3]),
                _ => unreachable!("not an IPC call"),
            };
            if reply == Err(RETRY) {
                drop(held);
                slow = true;
                continue;
            }
            // What an answer to a fault, or the loss of a capability, asks
            // for, now that no object is locked. It may end the caller.
            if let Held::Slow(lock) = &mut held {
                let mut locked = lock.view();
                locked.wake_moved();
                locked.settle();
                if !self.thread(i).is(id) {
                    return Flow::Ended;
                }
            }
            drop(held);
            return self.complete(i, reply);
        }
    }

    /// The same-core fast path of `CALL` and `REPLY_RECEIVE` (section 4.11):
    /// if the partner is stopped on this core and nothing needs more than
    /// the caller's domain's table and the two objects, does the call and returns the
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
        if deadline != NEVER
            || slot_fields(slots).iter().any(|&slot| slot != NO_SLOT)
            || info & info::FAULT != 0
        {
            // The general path refuses a message marked as a fault.
            return None;
        }
        // The table first: its lock ranks below the thread's.
        let table = self.table(self.domain_of(i));
        let core = self.thread(i).last_core;
        if number == call::CALL {
            let sending = ipc_capability(&table, target & 0xffff, rights::SEND, Kind::Endpoint).ok()?;
            // A window that is not slots is for the general path to refuse.
            let accept = Window::from_word(target)?;
            // No capabilities (checked above), so none of `parcel`'s checks
            // can fail: the message is built directly, as `parcel` would.
            let parcel = Parcel {
                info: info & (info::LABEL | info::MOVE),
                words: [w0, w1, w2, w3],
                transfers: [None; CAPS],
                badge: sending.badge,
                via: sending.id,
                call: true,
                accept,
            };
            let mut endpoint = self.endpoint(sending.slot);
            // A closed endpoint has no receiver, so this would fall back; it
            // is said anyway, for the general path to answer `GONE`.
            // A donating endpoint is the general path's (stage 6b will change
            // that).
            if endpoint.is_closed() || endpoint.is_donating() {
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
            self.metrics.fast_call(core);
            Some(receiver)
        } else {
            let (endpoint, reply, accept) = self.receiving(&table, target).ok()?;
            let mut queue = self.endpoint(endpoint.slot);
            let mut state = self.reply_object(reply.slot);
            // A caller to answer, and nobody to receive from: then it waits.
            let ReplyState::Bound(caller) = state.state() else {
                return None;
            };
            // An answer to a fault is for the general path to read, as is
            // everything about a loan.
            if queue.has_senders()
                || queue.is_closed()
                || queue.is_donating()
                || self.any_loan(i, caller)
                || self.has_taken(i)
                || !self.stopped_on(caller, core)
                || self.thread(caller).fault.is_some()
            {
                return None;
            }
            // No capabilities (checked above): only the label and words go.
            self.threads.release_hold(caller);
            state.clear();
            self.call_ended(caller);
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
            self.metrics.fast_reply(core);
            Some(caller)
        }
    }

    /// Whether thread `t` is alive, stopped by the core it last ran on and
    /// parked, and that core is `core`: it is then not running anywhere, has
    /// its context here, and is not about to be handed to another core.
    ///
    /// `t` comes from a link under the lock of the object the call is on (the
    /// queue of receivers, or the reply object's caller), which `end` clears
    /// under the same lock before it frees the slot, so it names the thread
    /// that waited there and no generation is needed to find it. What the
    /// generation does protect is `parked`: only a `park` carrying the
    /// slot's current generation sets it, so a late `park` of an earlier
    /// thread cannot make a new, running one look stopped.
    fn stopped_on(&self, t: usize, core: usize) -> bool {
        let thread = self.thread(t);
        thread.alive
            && !thread.dying
            && thread.parked
            && thread.last_core == core
            && thread.context.is_some()
            && self.placement(t).core.is_none_or(|home| home == core)
    }

    /// `CALL` and `SEND`: `args` are the endpoint (low 16 bits; a call also
    /// takes how many capabilities it will accept in the reply, from bit 32),
    /// info, slots, deadline and four words.
    ///
    /// Locks, in order: the caller's table; the endpoint; the reply object of
    /// a receiver that waits.
    fn send(&self, held: &mut Held<'_, H>, who: Caller, args: [u64; WORDS], call: bool) -> Reply {
        let Caller { thread: i, domain: d } = who;
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let sending = ipc_capability(held.table(d), target & 0xffff, rights::SEND, Kind::Endpoint)?;
        let accept = if call {
            Some(Window::from_word(target).ok_or(status::INVALID)?)
        } else {
            None
        };
        let parcel = parcel(
            held.table(d),
            sending.rights & rights::GRANT != 0,
            [info, slots, w0, w1, w2, w3],
            Some(&sending),
            accept,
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
                    .can_take(d, self.domain_of(receiver), reply.accept(), &parcel.transfers)?;
            }
            endpoint.take_receiver(&self.threads);
            let landed = if carries {
                held.slow()?.transfer(d, self.domain_of(receiver), reply.accept(), &parcel)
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
                if endpoint.is_donating() && self.lend(i, receiver, armed.slot, sending.slot) {
                    flags |= info::LENT;
                }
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
        // A caller with a context waits: whoever serves here as best effort
        // goes home.
        if call && endpoint.is_donating() && self.budgeted(i) {
            self.call_queued(sending.slot);
        }
        Ok(None)
    }

    /// The endpoint, reply object and number of capabilities a receiving call
    /// names in its first word.
    fn receiving(
        &self,
        table: &cap::Table,
        target: u64,
    ) -> Result<(Capability, Capability, Window), u64> {
        let endpoint = ipc_capability(table, target & 0xffff, rights::RECEIVE, Kind::Endpoint)?;
        let reply = ipc_capability(table, (target >> 16) & 0xffff, 0, Kind::Reply)?;
        let accept = Window::from_word(target).ok_or(status::INVALID)?;
        Ok((endpoint, reply, accept))
    }

    fn receive(&self, held: &mut Held<'_, H>, who: Caller, target: u64, deadline: u64) -> Reply {
        let (endpoint, reply, accept) = self.receiving(held.table(who.domain), target)?;
        let mut queue = self.endpoint(endpoint.slot);
        let mut state = self.reply_object(reply.slot);
        if state.state() != ReplyState::Idle || self.without_home(who.thread, &queue) {
            return Err(status::INVALID);
        }
        // Closed while this capability can be used: its `DESTROY` is between
        // two steps, and may stay there if the thread doing it has ended.
        // Nothing can be sent here any more.
        if queue.is_closed() {
            return Err(status::GONE);
        }
        self.receive_on(
            held,
            who,
            (&mut queue, endpoint.object),
            (&mut state, reply),
            accept,
            deadline,
            0,
        )
    }

    /// Whether thread `i` may not receive from `endpoint` for lack of a
    /// context of its own to go back to.
    fn without_home(&self, i: usize, endpoint: &Endpoint) -> bool {
        endpoint.is_donating() && self.thread(i).sched.is_none()
    }

    /// Takes the sender or caller that has waited longest, or waits for one
    /// until `deadline`, armed with `reply`. `lost` is a flag to set in what
    /// it receives. Holds the endpoint and the reply object.
    #[allow(clippy::too_many_arguments)]
    fn receive_on(
        &self,
        held: &mut Held<'_, H>,
        who: Caller,
        (endpoint, endpoint_object): (&mut Endpoint, ObjectId),
        (reply, reply_capability): (&mut ReplyObject, Capability),
        accept: Window,
        deadline: u64,
        lost: u64,
    ) -> Reply {
        let Caller { thread: i, domain: d } = who;
        // A sender's capabilities are taken under the global lock.
        if !held.is_slow() && endpoint.senders_carry(&self.threads) {
            return Err(RETRY);
        }
        // It waits for a new message: what it was lent for the last goes back.
        self.end_loan(i);
        // Longest waiting first; one whose capabilities cannot be taken is
        // told so, and the next is tried.
        while let Some((sender, parcel)) =
            endpoint.take_sender_holding(&self.threads, Some(reply_capability.slot))
        {
            let carries = parcel.has_transfers();
            let taken = if carries {
                held.slow()
                    .expect("a sender's capabilities were checked for")
                    .can_take(self.domain_of(sender), d, accept, &parcel.transfers)
            } else {
                Ok(())
            };
            match taken {
                Ok(()) => {
                    let landed = if carries {
                        held.slow()
                            .expect("a sender's capabilities were checked for")
                            .transfer(self.domain_of(sender), d, accept, &parcel)
                    } else {
                        NO_SLOTS
                    };
                    let mut flags = lost;
                    if parcel.call {
                        // It waits on, for the answer, in the same wait.
                        self.thread(sender).state = State::Calling(reply_capability.object);
                        reply.bind(sender, parcel.accept);
                        flags |= info::CALLED;
                        // A fault lends nothing.
                        if endpoint.is_donating()
                            && parcel.info & info::FAULT == 0
                            && self.lend(sender, i, reply_capability.slot, endpoint.slot())
                        {
                            flags |= info::LENT;
                        }
                    } else {
                        self.wake(sender, short([status::OK, 0, 0, 0]));
                    }
                    let [w0, w1, w2, w3] = parcel.words;
                    return Ok(Some([
                        status::OK,
                        // `FAULT` is set only in what the kernel made.
                        parcel.info & (info::LABEL | info::FAULT) | flags,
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

    /// `REPLY_INFO`: what became of the call the reply object in `slot`
    /// answers. Any thread of the domain that holds the capability may ask.
    fn reply_info_call(&self, i: usize, slot: u64) -> Reply {
        let table = self.table(self.domain_of(i));
        let reply = ipc_capability(&table, slot, 0, Kind::Reply)?;
        let state = self.reply_object(reply.slot);
        let caller = match state.state() {
            ReplyState::Bound(caller) => Some(caller),
            _ => None,
        };
        Ok(Some(short([status::OK, self.reply_info(i, reply.slot, caller), 0, 0])))
    }

    /// `REPLY`: answers the caller bound to the reply object in `w0`.
    fn reply(&self, held: &mut Held<'_, H>, who: Caller, args: [u64; WORDS]) -> Reply {
        let [slot, info, slots, _, w0, w1, w2, w3] = args;
        let reply = ipc_capability(held.table(who.domain), slot, 0, Kind::Reply)?;
        let answer = parcel(held.table(who.domain), true, [info, slots, w0, w1, w2, w3], None, None)?;
        let mut state = self.reply_object(reply.slot);
        if self.answer_caller(held, who, &mut state, &answer)? {
            DONE
        } else {
            Err(status::GONE)
        }
    }

    /// `REPLY_RECEIVE`: answers the caller bound to the reply object, if
    /// there is one, and receives with it. Everything it checks is checked
    /// before it does either.
    fn reply_receive(&self, held: &mut Held<'_, H>, who: Caller, args: [u64; WORDS]) -> Reply {
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let (endpoint, reply, accept) = self.receiving(held.table(who.domain), target)?;
        let mut queue = self.endpoint(endpoint.slot);
        let mut state = self.reply_object(reply.slot);
        if matches!(state.state(), ReplyState::Armed(_)) || self.without_home(who.thread, &queue) {
            return Err(status::INVALID);
        }
        // As for `receive`, and before the answer is given: `REPLY` gives it.
        if queue.is_closed() {
            return Err(status::GONE);
        }
        let answer = parcel(held.table(who.domain), true, [info, slots, w0, w1, w2, w3], None, None)?;
        // Not once the answer is given: see `receive_on`.
        if !held.is_slow() && queue.senders_carry(&self.threads) {
            return Err(RETRY);
        }
        let lost = if self.answer_caller(held, who, &mut state, &answer)? {
            0
        } else {
            info::REPLY_LOST
        };
        // The answer may have moved away what it was to receive with: then who
        // sends here sends to the new holder, and none of it is taken.
        if answer.info & info::MOVE != 0 {
            let mut left = held.table(who.domain).iter();
            if !left.any(|(_, c)| c.object == endpoint.object && c.rights & rights::RECEIVE != 0) {
                return Err(status::GONE);
            }
        }
        self.receive_on(
            held,
            who,
            (&mut queue, endpoint.object),
            (&mut state, reply),
            accept,
            deadline,
            lost,
        )
    }

    /// Gives the caller bound to `reply` the answer `answer`, from `who`, and
    /// wakes it. False if there is none, as when its deadline passed. A caller
    /// that cannot take what the answer carries keeps waiting, and the
    /// answerer is told `REFUSED`.
    fn answer_caller(
        &self,
        held: &mut Held<'_, H>,
        who: Caller,
        reply: &mut ReplyObject,
        answer: &Parcel,
    ) -> Result<bool, u64> {
        let ReplyState::Bound(caller) = reply.state() else {
            return Ok(false);
        };
        let (fault, pager) = {
            let thread = self.thread(caller);
            (thread.fault, thread.pager)
        };
        if let Some(report) = fault {
            // A pager's retry changes nothing but the client's wait, and is
            // made where any reply is (`docs/design-fault-locking.md` F3).
            // Badly formed answers and failures are not a retry.
            if pager.is_some()
                && self.shared_calls.load(Relaxed)
                && matches!(
                    crate::pager::answer(answer, report.access, false),
                    crate::pager::Outcome::Retry
                )
            {
                self.threads.release_hold(caller);
                reply.clear();
                self.resume_pager_wait(caller);
                return Ok(true);
            }
            // Any other answer to a fault ends a thread or a domain, so it
            // takes the global lock, and is not given to the thread, so
            // nothing it carries moves.
            if pager.is_some() {
                held.tag(metrics::LOCK_PAGER_REPLY);
            }
            let mut locked = held.slow()?;
            self.threads.release_hold(caller);
            reply.clear();
            locked.answer_fault(caller, answer);
            return Ok(true);
        }
        let carries = answer.has_transfers();
        if carries {
            held.slow()?
                .can_take(who.domain, self.domain_of(caller), reply.accept(), &answer.transfers)?;
        }
        let landed = if carries {
            held.slow()?.transfer(who.domain, self.domain_of(caller), reply.accept(), answer)
        } else {
            NO_SLOTS
        };
        self.threads.release_hold(caller);
        reply.clear();
        // What was lent goes back before the caller runs. A server that
        // answers for itself returns it; another thread takes it from it.
        let why = if matches!(self.loan(who.thread), donation::Loan::Lent { caller: c, .. } | donation::Loan::Unhomed { caller: c, .. } if c == caller)
        {
            donation::Back::Returned
        } else {
            donation::Back::Withdrawn
        };
        self.call_ended(caller);
        self.recall(caller, why, false);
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
    fn signal(&self, held: &mut Held<'_, H>, who: Caller, slot: u64) -> Reply {
        let signalling = ipc_capability(
            held.table(who.domain),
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
    fn wait(&self, held: &mut Held<'_, H>, who: Caller, slot: u64, mask: u64, deadline: u64) -> Reply {
        let i = who.thread;
        let waiting = ipc_capability(held.table(who.domain), slot, rights::WAIT, Kind::Notification)?;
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

    /// Checks that what threads wait in and what reply objects say agree:
    /// a thread that receives is the one its reply object is armed with, a
    /// caller that waits is the one it is bound to, and the reverse. Panics
    /// if not. For tests, between calls.
    pub fn check_waits(&self) {
        let mut slow = self.lock_slow(None);
        let locked = slow.view();
        locked.check_tree();
        locked.check_held();
        #[cfg(any(test, feature = "fake"))]
        locked.check_answerers();
        locked.check_waiters();
        #[cfg(any(test, feature = "fake"))]
        locked.check_rings();
        #[cfg(any(test, feature = "fake"))]
        locked.check_mappings();
        #[cfg(any(test, feature = "fake"))]
        locked.check_dma();
        let state = |reply: Slot| self.reply_object(reply).state();
        let slot_of = |reply: ObjectId| match locked.g.objects.get(reply) {
            Some(Object::Reply(slot)) => *slot,
            _ => panic!("a wait names an object that is not a reply"),
        };
        assert!(
            locked.g.pending.iter().all(Option::is_none),
            "a fault was left unsettled"
        );
        assert!(locked.g.moved.iter().all(Option::is_none), "a move was left unlooked at");
        for i in 0..MAX_THREADS {
            let (alive, thread_state, armed, flags, fault, dying) = {
                let thread = self.thread(i);
                (
                    thread.alive,
                    thread.state,
                    thread.armed,
                    thread.flags,
                    thread.fault.is_some(),
                    thread.dying,
                )
            };
            assert_eq!(self.faulted.load(Relaxed) & 1 << i != 0, alive && fault, "thread {i}");
            // One cancelled while its core was zeroing outlives its thread
            // only until that core takes the lock. A thread between two steps
            // owes one.
            let (allocating, half) = {
                let making = self.making(i);
                (
                    making.allocation.as_ref().is_some_and(|a| !a.cancelled),
                    making.half.is_some(),
                )
            };
            if allocating {
                assert!(alive, "thread {i} left an allocation");
                if half {
                    let work = self.thread(i).work;
                    assert!(work == Some(Work::Allocate), "thread {i} left an allocation");
                }
            }
            if !alive {
                continue;
            }
            // A thread waiting for its handler waits, unless it is ending.
            if fault && !dying {
                assert!(
                    matches!(thread_state, State::Sending(_) | State::Calling(_)),
                    "a faulted thread waits for its handler, not {thread_state:?}"
                );
            }
            // And its domain holds what lets it wait, being deleted or not: a
            // thread whose domain has lost that, in whatever way, is told.
            if let Some(wait) = self.threads.wait(i).filter(|_| !fault && !dying) {
                let d = self.thread(i).domain;
                let held = |wanted: &dyn Fn(&Capability) -> bool| locked.tables[d].iter_all().any(|(_, c)| wanted(&c));
                let may = match (wait.on, thread_state) {
                    (Queued::Senders, _) => held(&|c| c.id == self.threads.parcel(i).via),
                    (Queued::Receivers, State::Receiving(object)) => {
                        held(&|c| c.object == object && c.rights & rights::RECEIVE != 0)
                    }
                    (Queued::Waiters, State::Waiting(object)) => {
                        held(&|c| c.object == object && c.rights & rights::WAIT != 0)
                    }
                    _ => true,
                };
                assert!(may, "thread {i} waits for what domain {d} has no capability to: {wait:?}");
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
                    assert!(armed.is_none(), "a running thread is not armed");
                    assert_eq!(flags, 0);
                    assert!(!self.threads.is_queued(i));
                }
                State::Sending(_) | State::Waiting(_) => {
                    assert!(armed.is_none());
                    assert!(self.threads.is_queued(i));
                }
                State::Stopped | State::Stopping(_) => {
                    assert!(armed.is_none());
                    assert!(!self.threads.is_queued(i));
                }
            }
        }
        let held = locked.tables.iter().enumerate();
        let held = held.flat_map(|(d, table)| table.iter().map(move |(_, c)| (d, c)));
        for (d, capability) in held {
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
                        "held by domain {d}"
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
    if capability.kind == Kind::Dead {
        return Err(status::GONE);
    }
    if capability.kind != kind {
        return Err(status::NO_CAPABILITY);
    }
    if capability.rights & needed != needed {
        return Err(status::NOT_PERMITTED);
    }
    Ok(capability)
}

/// The message a call sends, checked: `words` are info, slots and the four
/// data words. `call` is where the capabilities of the reply go, for a call.
fn parcel(
    table: &cap::Table,
    grant: bool,
    [info, slots, w0, w1, w2, w3]: [u64; 6],
    through: Option<&Capability>,
    call: Option<Window>,
) -> Result<Parcel, u64> {
    // Only the kernel makes a fault message.
    if info & info::FAULT != 0 {
        return Err(status::INVALID);
    }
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
        accept: call.unwrap_or(Window::NONE),
    })
}

/// Whether `CREATE` of `made` takes the flags `flags`.
fn create_flags(made: u64, flags: u64) -> bool {
    flags == 0 || (made == abi::kind::ENDPOINT && flags == abi::endpoint::DONATING)
}

/// Who makes a call: the thread, which waits and is woken, and the domain
/// whose capabilities it uses.
#[derive(Clone, Copy)]
struct Caller {
    thread: usize,
    domain: usize,
}

/// What a call on the IPC path holds: just the table of the caller's domain,
/// or the global lock with every table.
enum Held<'a, H: Host> {
    Fast {
        domain: usize,
        table: Guard<'a, cap::Table>,
    },
    Slow(SlowLock<'a, H>),
}

impl<'a, H: Host> Held<'a, H> {
    fn is_slow(&self) -> bool {
        matches!(self, Held::Slow(_))
    }

    fn table(&self, d: usize) -> &cap::Table {
        match self {
            Held::Fast { domain, table } => {
                assert_eq!(*domain, d, "a fast call reads only its caller's table");
                table
            }
            Held::Slow(lock) => &lock.tables[d],
        }
    }

    /// Counts the hold of the global lock, if there is one, as `kind`.
    fn tag(&mut self, kind: usize) {
        if let Held::Slow(lock) = self {
            lock._timed.kind = kind;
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
    tables: [Guard<'a, cap::Table>; MAX_DOMAINS],
    guard: Exclusive<'a, Global<H>>,
    /// The domain whose thread's system call this hold is for, and the
    /// thread.
    current: Option<usize>,
    current_thread: Option<usize>,
    /// Last, so that the hold is counted to the moment the locks are let go.
    _timed: Timed<'a, H>,
}

/// A hold of the global lock being timed: counted when it is dropped.
struct Timed<'a, H: Host> {
    metrics: &'a Metrics,
    core: usize,
    kind: usize,
    waited: Option<u64>,
    since: u64,
    /// What is done in it, for the host tests.
    _work: tally::Hold,
    machine: PhantomData<fn() -> H>,
}

impl<H: Host> Drop for Timed<'_, H> {
    fn drop(&mut self) {
        let held = H::now().saturating_sub(self.since);
        self.metrics.global_lock(self.core, self.kind, self.waited, held);
    }
}

impl<H: Host> Drop for SlowLock<'_, H> {
    /// What the hold unmapped is out of every core's reach before the lock
    /// goes: the fields, the lock among them, are dropped after this.
    fn drop(&mut self) {
        self.view().flush_shootdowns();
    }
}

impl<'a, H: Host> SlowLock<'a, H> {
    fn view(&mut self) -> Locked<'_, 'a, H> {
        Locked {
            s: self.scheduler,
            g: &mut self.guard,
            tables: &mut self.tables,
            current: self.current,
            current_thread: self.current_thread,
        }
    }
}

/// Every thread slot, lowest first. Each loop over them goes through here, so
/// that the host tests can count its turns (`tally`).
fn every_thread() -> impl DoubleEndedIterator<Item = usize> {
    (0..MAX_THREADS).inspect(|_| tally::threads(1))
}

/// Every domain slot, as `every_thread`.
fn every_domain() -> impl DoubleEndedIterator<Item = usize> {
    (0..MAX_DOMAINS).inspect(|_| tally::domains(1))
}

/// The live threads of domain `d`. Each thread's lock is taken, and let go, as
/// it is looked at.
fn threads_of<H: Host>(s: &Scheduler<H>, d: usize) -> impl Iterator<Item = usize> + '_ {
    every_thread().filter(move |&t| {
        let thread = s.thread(t);
        thread.alive && thread.domain == d
    })
}

/// The live threads of domain `d`, a bit for each slot.
fn thread_mask<H: Host>(s: &Scheduler<H>, d: usize) -> u64 {
    threads_of(s, d).fold(0, |mask, t| mask | 1 << t)
}

/// The numbers of the bits set in `mask`, lowest first.
fn bits(mask: u64) -> impl Iterator<Item = usize> {
    every_thread().filter(move |&t| mask & (1 << t) != 0)
}

/// What a system call that is not a plain IPC call works on: everything that
/// is under the global lock, and every capability table.
struct Locked<'l, 't, H: Host> {
    s: &'l Scheduler<H>,
    g: &'l mut Global<H>,
    tables: &'l mut [Guard<'t, cap::Table>; MAX_DOMAINS],
    /// Who is calling, if a call: see `SlowLock`.
    current: Option<usize>,
    current_thread: Option<usize>,
}

impl<H: Host> Locked<'_, '_, H> {
    /// Panics unless the tree's links agree, it has a node exactly where there
    /// is a capability, and every capability names what its parent names (or
    /// both are dead, or the object is being destroyed and one of them is)
    /// with no right the parent lacks. For tests.
    fn check_tree(&self) {
        self.g.tree.check();
        for place in 0..PLACES {
            let capability = self.capability_at(place);
            let node = self.g.tree.node(place);
            assert_eq!(capability.is_some(), node.is_some(), "place {place}");
            let (Some(child), Some(node)) = (capability, node) else {
                continue;
            };
            let Some(parent) = self.g.tree.parent(node) else {
                continue;
            };
            let above = self.g.tree.at(parent);
            let parent = above.and_then(|at| self.capability_at(at));
            let parent = parent.expect("a parent is somewhere");
            // One of the two may be dead before the other: the object is being
            // destroyed, a number of its holders a hold (`make_dead`). Or one
            // is being deleted, and is dead until its children are handed up
            // (`make_dead_in_place`).
            let half_dead = (child.object == cap::DEAD) != (parent.object == cap::DEAD);
            let deleting = |at: usize| at < TABLE_PLACES && self.tables[at / cap::SLOTS].is_deleting(at % cap::SLOTS);
            let dead = if child.object == cap::DEAD { Some(place) } else { above };
            if half_dead && dead.is_some_and(deleting) {
                // Nothing to compare.
            } else if half_dead {
                let live = if child.object == cap::DEAD { parent.object } else { child.object };
                let owner = self.g.objects.owner(live).or_else(|| {
                    let mut devices = self.g.device_objects.iter().flatten();
                    devices.find(|(object, _)| *object == live).map(|&(_, owner)| owner)
                });
                let doomed = [Some(live), owner].into_iter().flatten().any(|id| self.g.objects.doomed(id));
                assert!(doomed, "place {place}: dead apart from its parent, and {live:?} stays");
            } else {
                assert_eq!(child.object, parent.object, "place {place}");
            }
            assert_eq!(child.rights & !parent.rights, 0, "place {place}");
        }
    }

    /// Panics unless every object's counts of capabilities are what a sweep
    /// of the tables finds. For tests.
    fn check_held(&self) {
        let counted = |id: ObjectId| {
            let swept = self.tables.iter().flat_map(|table| table.iter());
            let (mut held, mut controls) = (0, 0);
            for (_, c) in swept.filter(|(_, c)| c.object == id) {
                held += 1;
                controls += u32::from(c.rights & rights::CONTROL != 0);
            }
            assert_eq!(self.g.objects.held(id), (held, controls), "{id:?}");
            // And its list of holders is every place that names it, those
            // being deleted among them.
            #[cfg(any(test, feature = "fake"))]
            {
                let list = self.g.objects.holders(id).expect("named, so there");
                let mut listed = self.g.tree.holders(list);
                listed.sort_unstable();
                let tables = self.tables.iter().enumerate();
                let swept = tables.flat_map(|(d, table)| {
                    table.iter_all().filter(|(_, c)| c.object == id).map(move |(slot, _)| slot_place(d, slot))
                });
                assert_eq!(listed, swept.collect::<Vec<_>>(), "the holders of {id:?}");
            }
        };
        // Every object something names, in a table or not.
        for place in 0..PLACES {
            let named = self.capability_at(place).filter(|c| c.object != cap::DEAD);
            if let Some(capability) = named {
                counted(capability.object);
            }
        }
    }

    /// Panics unless each region's list of waiters holds exactly the threads
    /// a sweep of `pager` finds. For tests.
    fn check_waiters(&self) {
        let mut listed = 0u64;
        for t in 0..MAX_THREADS {
            let (alive, dying, pager, linked, prev) = {
                let th = self.s.thread(t);
                (th.alive, th.dying, th.pager, th.pager_linked, th.pager_prev)
            };
            if !linked {
                assert!(!alive || dying || pager.is_none(), "thread {t} is not on a list");
                continue;
            }
            assert!(alive && pager.is_some(), "thread {t}");
            if prev.is_some() {
                continue;
            }
            let region = pager.expect("checked");
            let attachment = self.g.attachment(region).expect("a wait has an attachment");
            assert_eq!(usize::from(self.s.thread(t).pager_place), attachment.place);
            let mut at = self.s.first_waiter(attachment.place);
            assert_eq!(at, Some(t), "a list has one head");
            let mut before = None;
            while let Some(w) = at {
                let th = self.s.thread(w);
                assert_eq!((th.pager, th.pager_linked), (Some(region), true), "thread {w}");
                assert_eq!(th.pager_prev.map(usize::from), before, "thread {w}");
                assert_eq!(listed & 1 << w, 0, "thread {w} is listed twice");
                listed |= 1 << w;
                (before, at) = (at, th.pager_next.map(usize::from));
            }
        }
        for t in 0..MAX_THREADS {
            assert_eq!(listed & 1 << t != 0, self.s.thread(t).pager_linked, "thread {t}");
        }
    }

    #[cfg(any(test, feature = "fake"))]
    /// Panics unless each endpoint's rings hold exactly the handler places
    /// that name it, as a sweep of them finds. For tests.
    fn check_rings(&self) {
        let mut listed = std::collections::HashSet::new();
        for (slot, heads) in self.g.rings.iter().enumerate() {
            for (which, &head) in heads.iter().enumerate() {
                let (mut at, mut prev) = (head, NO_PLACE);
                while at != NO_PLACE {
                    let place = usize::from(at);
                    assert!(listed.insert(place), "place {place} is on two rings");
                    assert_eq!(Global::<H>::ring_of(place), which, "place {place}");
                    let handler = self.capability_at(place).expect("a ring names a handler");
                    assert_eq!(usize::from(handler.slot), slot, "place {place}");
                    let [next, back] = self.g.ring_links[place - TABLE_PLACES];
                    assert_eq!(back, prev, "place {place}");
                    (prev, at) = (at, next);
                }
            }
        }
        for place in TABLE_PLACES..PLACES {
            assert_eq!(
                self.capability_at(place).is_some(),
                listed.contains(&place),
                "place {place}"
            );
            assert!(
                listed.contains(&place) || self.g.ring_links[place - TABLE_PLACES] == [NO_PLACE; 2],
                "place {place} keeps links"
            );
        }
    }

    fn domain(&mut self, d: usize) -> &mut DomainState<H> {
        self.g.domains[d].as_mut().expect("no such domain")
    }

    /// Makes the shootdowns this hold owes, one a domain however many
    /// mappings it removed from it (`docs/locking.md` 3.6). To be called before
    /// anything that lets go of what was unmapped: a frame freed, a notice
    /// that a mapping has gone, or the lock.
    fn flush_shootdowns(&mut self) {
        // Lowest first, as a loop over all would.
        while self.g.owing != 0 {
            let d = self.g.owing.trailing_zeros() as usize;
            tally::domains(1);
            self.g.owing &= self.g.owing - 1;
            let pages = core::mem::take(&mut self.g.unflushed[d]);
            H::unmapped(d, self.current, pages as usize);
        }
        #[cfg(any(test, feature = "fake"))]
        assert_eq!(self.g.unflushed, [0; MAX_DOMAINS], "a domain that owes is marked");
    }

    /// The capability in `slot`, if it names the right kind of object and has
    /// every right in `needed`.
    fn capability(
        &self,
        d: usize,
        slot: u64,
        needed: Rights,
        kind: fn(&Object<H>) -> bool,
    ) -> Result<Capability, u64> {
        checked_capability(&self.tables[d], self.g, slot, needed, kind)
    }

    /// Puts `capability` in `slot` of domain `d`'s table, linked as a child of
    /// the one at `parent`, if it has one. `OCCUPIED` or `INVALID` if `slot`
    /// is not free: the calls check their destination before they change
    /// anything, so this does not fail after that.
    fn install_at(
        &mut self,
        d: usize,
        slot: usize,
        capability: Capability,
        parent: Option<usize>,
    ) -> Result<(), u64> {
        self.tables[d].insert_at(slot, capability).map_err(status_of)?;
        self.g.count_capability(d, &capability);
        self.g.tree.insert(slot_place(d, slot), parent);
        self.g.join_holders(slot_place(d, slot), capability.object);
        Ok(())
    }

    /// The capability that is at `place`, if there is one.
    fn capability_at(&self, place: usize) -> Option<Capability> {
        if place < TABLE_PLACES {
            self.tables[place / cap::SLOTS].peek(place % cap::SLOTS)
        } else if place < TABLE_PLACES + MAX_DOMAINS {
            self.g.domains[place - TABLE_PLACES].as_ref()?.handler
        } else {
            if place >= PAGER_BASE {
                return self.g.pager_child(&self.s.memory_locks, place).map(|(_, cap)| cap);
            }
            self.s.thread(place - TABLE_PLACES - MAX_DOMAINS).handler
        }
    }

    /// The id of the capability the one at `place` was derived from.
    #[cfg(any(test, feature = "fake"))]
    fn parent_id(&self, place: usize) -> Option<u64> {
        let parent = self.g.tree.parent(self.g.tree.node(place)?)?;
        Some(self.capability_at(self.g.tree.at(parent)?)?.id)
    }

    fn new_capability(&mut self, object: Handle, rights: Rights) -> Capability {
        self.s.new_capability(self.g, object, rights)
    }

    /// Gives an IPC object the slot of its own, which it will be found by.
    /// False if there are no more.
    fn assign_slot(&mut self, object: &mut Object<H>) -> bool {
        self.s.assign_slot(self.g, object)
    }

    /// Takes the slot of an IPC object that is gone, or never was, back.
    fn free_slot(&mut self, (kind, slot): (Kind, Slot)) {
        match kind {
            Kind::Endpoint | Kind::Notification | Kind::Reply => self.s.free_ipc_slot(self.g, kind, slot),
            Kind::DeviceMemory | Kind::Interrupt | Kind::Ports => self.free_device(kind, slot),
            Kind::Function => {
                self.free_function(slot);
                self.free_device(kind, slot);
            }
            Kind::Dma => self.free_dma(slot),
            // A thread's record and a domain's state are the scheduler's, not
            // pools the object took a slot of: they keep their slots until the
            // thread or domain ends.
            Kind::Thread | Kind::Domain | Kind::Service | Kind::Other | Kind::Dead => {}
        }
    }

    /// The kernel's own object, made at boot; running out of memory then is fatal.
    fn create(&mut self, mut object: Object<H>) -> Handle {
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
        image: Option<&[u8]>,
    ) -> Result<usize, &'static str> {
        let domain = self.free_domain_slot().ok_or("too many processes")?;
        // Thread slots are taken from the top, and domain slots from the
        // bottom, so that the two indexes differ and a place that confuses
        // one with the other shows up in the tests.
        let thread = every_thread()
            .rev()
            .find(|&t| !self.s.thread(t).alive)
            .ok_or("too many threads")?;
        if capabilities.len() >= BUDGET_SLOT {
            return Err("too many capabilities");
        }
        if !matches!(self.g.objects.get(budget), Some(Object::Budget { .. })) {
            return Err("not a budget");
        }
        // The slots of the domain and of the thread, and the root table, charged before they are taken.
        if !self.g.objects.charge_slot(budget, Table::Domains) {
            return Err("over its budget of domains");
        }
        if !self.g.objects.charge_slot(budget, Table::Threads) {
            self.g.objects.refund_slot(budget, Table::Domains);
            return Err("over its budget of threads");
        }
        let given_back = |this: &Self| {
            this.g.objects.refund_slot(budget, Table::Domains);
            this.g.objects.refund_slot(budget, Table::Threads);
        };
        if !self.g.objects.charge(budget, 1) {
            given_back(self);
            return Err("over its budget");
        }
        let Some(space) = AddressSpace::new() else {
            self.g.objects.refund(budget, 1);
            given_back(self);
            return Err("out of memory");
        };
        self.install_domain(domain, Name::new(name), budget, space, 1, None);
        let entry = match image {
            Some(image) => self.load_image(domain, image),
            None => Ok(0),
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(why) => {
                // What was loaded goes, as at the domain's end. Nothing ran,
                // so what a failed segment left being freed is freed in one go.
                self.domain(domain).ending = true;
                self.free_domain_now(domain);
                while self.g.objects.free_step(Some(budget), usize::MAX) != 0 {}
                // The domain's slot went with it; the thread was never made.
                self.g.objects.refund_slot(budget, Table::Threads);
                return Err(why);
            }
        };
        // Straight into the slot's table, which is empty: nothing below fails.
        let mut capabilities_placed = 0;
        for (object, rights, badge) in capabilities {
            let capability = Capability {
                badge,
                ..self.new_capability(self.g.objects.retain(object), rights)
            };
            self.note_received(&capability);
            // The kernel places a program's first capabilities in slots 0 up
            // (`abi::boot`), in the order given.
            let slot = capabilities_placed;
            capabilities_placed += 1;
            self.install_at(domain, slot, capability, None)
                .expect("checked above");
        }
        let capability = self.new_capability(self.g.objects.retain(budget), rights::SPEND);
        self.install_at(domain, BUDGET_SLOT, capability, None)
            .expect("checked above");
        let root = self.s.memory(domain).get(&self.domain(domain).memory).space.root();
        let core = domain % self.g.cores;
        // A program the kernel starts may be given any priority.
        self.domain(domain).ceiling = abi::sched::LEVELS as u16;
        self.s.loans.ceilings[domain].store(abi::sched::LEVELS as u16, Release);
        // And all the CPU there is: a core's worth a core.
        self.domain(domain).share = (abi::sched::SHARE_WHOLE as usize)
            .saturating_mul(self.g.cores)
            .min(u32::MAX as usize) as u32;
        self.note_ports(domain, Kind::Ports);
        // A new use of the slot: stale references to its last thread (a
        // `park` or a deadline that was still on its way) stop matching.
        let generation = self.new_thread(thread, domain, root, core, budget);
        self.g.objects.hold(budget);
        self.s.metrics.thread_started(thread, generation);
        let mut record = self.s.thread(thread);
        record.slot_paid = true;
        record.context = Some(H::new_context(entry, STACK_TOP, argument));
        self.s.enqueue(thread, &record);
        Ok(thread)
    }

    /// Loads the program `image` into the new domain `d`: each segment, and
    /// the stack, in memory objects its budget pays for, mapped where they
    /// belong and held by those mappings alone. Returns the entry point.
    fn load_image(&mut self, d: usize, image: &[u8]) -> Result<usize, &'static str> {
        let entry = elf::segments::<H>(image, |segment| {
            let (start, end) = segment.pages();
            self.map_new_memory(d, start, (end - start) / PAGE, segment.kind, |page, bytes| {
                segment.fill(page, bytes)
            })
        })?;
        let stack = STACK_TOP - STACK_PAGES * PAGE;
        self.map_new_memory(d, stack, STACK_PAGES, Access::Data, |_, _| {})?;
        Ok(entry)
    }

    /// Makes a memory object of `pages` pages, paid for by domain `d`'s
    /// budget, lets `fill` write each page (it is given the address the page
    /// will have), and maps it at `address`, as `kind`. In one go, whatever
    /// its size: nothing runs yet that could be kept waiting.
    fn map_new_memory(
        &mut self,
        d: usize,
        address: usize,
        pages: usize,
        kind: Access,
        fill: impl Fn(usize, &mut [u8]),
    ) -> Result<(), &'static str> {
        let budget = self.domain(d).budget;
        let fan = self.g.tree_fan;
        let cost = PageTree::<H>::cost(pages, fan).ok_or("a segment larger than memory can be")?;
        let made = self.g.objects.create_charged(budget, cost, |b| {
            let mut list = PageTree::<H>::allocate_with(pages, fan)?;
            list.fill_each(|index, bytes| fill(address + index * PAGE, bytes));
            Some(Object::Memory {
                regions: None,
                pages: list,
                budget: Some(b),
                mapped: None,
            })
        });
        let Ok(handle) = made else {
            return Err("out of memory or over its budget");
        };
        let object = handle.keep();
        let mapped = self.map_whole(d, object, address, kind);
        // The mapping holds it now, or nothing does and it goes.
        self.release(object);
        mapped.map_err(|status| match status {
            status::BAD_ADDRESS => "segments share a page",
            _ => "out of memory or over its budget",
        })
    }

    /// Makes the empty slot `t` a new thread of domain `d`, paid for by
    /// `budget`, and returns its generation.
    fn new_thread(&mut self, t: usize, d: usize, root: usize, core: usize, budget: ObjectId) -> u64 {
        let mut record = self.s.thread(t);
        record.reset();
        record.generation += 1;
        record.alive = true;
        record.last_core = core;
        record.domain = d;
        record.root = root;
        record.budget = Some(budget);
        record.generation
    }

    /// Says what budgets took of the fixed tables at most, of what has changed
    /// (`slots-report`: test kernels).
    #[cfg(feature = "slots-report")]
    fn say_slots(&self) {
        use crate::object::slots;
        let unnoted = self.g.objects.report_slots(|name, index, most, total| {
            let one = |t| (slots::of(most.tables, t), slots::of(total, t));
            let (d, th, dma) = (one(Table::Domains), one(Table::Threads), one(Table::Dma));
            let [endpoints, notifications, replies, pagers] = most.pools;
            self.s.log(format_args!(
                "slots: {}: at most domains {}/{}, threads {}/{}, dma {}/{}, endpoints {endpoints}, notifications {notifications}, replies {replies}, pagers {pagers}",
                Whose(name, index), d.0, d.1, th.0, th.1, dma.0, dma.1
            ));
        });
        if unnoted != 0 {
            self.s.log(format_args!("slots: INCOMPLETE: {unnoted} uses are in no line, every row was taken"));
        }
    }

    /// `LIMITS`: reads or sets what the budget in `slot` may take of the fixed
    /// tables (`abi::call::LIMITS`).
    fn limits(&mut self, d: usize, slot: u64, set: u64, counts: [u64; 3]) -> Reply {
        if set > 1 || counts.iter().any(|&count| count > abi::limits::MOST) {
            return Err(status::INVALID);
        }
        // Setting needs the right the one that split the budget off has.
        let needed = if set == 0 { rights::SPEND } else { rights::DESTROY };
        let budget = self.capability(d, slot, needed, is_budget::<H>)?.object;
        if set == 1 {
            let [domains, threads, dma] = counts;
            let new = abi::limits::pack(domains, threads, dma) as u32;
            self.g.objects.set_slots(budget, new).map_err(|why| match why {
                crate::object::LimitError::Gone => status::GONE,
                crate::object::LimitError::NotPermitted => status::NOT_PERMITTED,
                crate::object::LimitError::NoMemory => status::NO_MEMORY,
            })?;
        }
        let account = self.g.objects.get(budget).and_then(Object::account).ok_or(status::NO_CAPABILITY)?;
        let mask = crate::object::slots::MASK;
        Ok(Some([
            status::OK,
            u64::from(account.slots_left & mask),
            u64::from(account.slots_total & mask),
            0,
            0,
            0,
            0,
            0,
        ]))
    }

    fn free_domain_slot(&self) -> Option<usize> {
        every_domain().find(|&d| self.g.domains[d].is_none())
    }

    /// Puts a domain with no threads in the free slot `d`: the one way a domain
    /// is made, at boot and by `DOMAIN_CREATE`. The caller has charged
    /// `budget` `charged` for `space`; the domain takes a reference to the
    /// budget and to `object`. The table of the slot is empty, for the last
    /// domain's capabilities went when it ended.
    fn install_domain(
        &mut self,
        d: usize,
        name: Name,
        budget: ObjectId,
        space: AddressSpace<H>,
        charged: usize,
        object: Option<ObjectId>,
    ) {
        self.g.objects.hold(budget);
        #[cfg(feature = "slots-report")]
        {
            self.g.objects.note_peak(budget, Some(name));
            self.say_slots();
        }
        if let Some(object) = object {
            self.g.objects.hold(object);
        }
        self.g.domain_generation[d] += 1;
        // The slot's last domain's is not this one's.
        self.s.loans.ceilings[d].store(0, crate::sync::atomic::Ordering::SeqCst);
        self.g.domains[d] = Some(DomainState {
            name,
            budget,
            memory: DomainCell::new(
                d,
                Memory {
                    charged,
                    space,
                    regions: crate::pager::Regions::new(),
                },
            ),
            records: Pool::new(),
            ending: false,
            stripping: false,
            finish: None,
            owed: None,
            swept: false,
            watch: None,
            object,
            handler: None,
            recovery: None,
            ceiling: 0,
            share: 0,
            share_bound: 0,
            share_leaving: Default::default(),
            share_given: 0,
            giver: None,
        });
        self.s.metrics.domain_started(d);
        // Cores may still cache translations of the last domain with its tag.
        H::started(d);
    }

    /// Ends every domain, for a reason. A thread of one ended may wake a
    /// thread of another, which must not be queued, as its domain is ended next.
    /// Nothing runs (the caller has seen no core hold a thread), so every
    /// domain is freed at once.
    fn end_all(&mut self, why: fmt::Arguments) {
        self.s.ending_all.store(true, Release);
        for d in 0..MAX_DOMAINS {
            if self.g.domains[d].is_some() {
                self.end_domain(d, domain::how::ENDED, format_args!("{why}"), true);
                // One that was ending already keeps only threads that free
                // it, or that a core held then; none is held now.
                for t in bits(thread_mask(self.s, d)) {
                    self.retire_thread(t);
                }
                // In one go: nothing runs that could be kept waiting.
                self.free_domain_now(d);
            }
        }
        self.settle();
        self.s.ending_all.store(false, Release);
    }

    /// Ends domain `d`: ends its threads, deletes its capabilities, and begins
    /// to free its address space and give its budget back what it used
    /// (`free_domain_step`). If a thread of it still runs on another core, the
    /// address space stays whole until the last of them has stopped.
    fn end(&mut self, d: usize, how: u64, why: fmt::Arguments) {
        self.end_domain(d, how, why, false);
    }

    /// `end`; with `nothing_runs`, no thread counts as running, whatever its
    /// record says (see `end_all`).
    ///
    /// Why the address space is freed only after the last thread stopped, and
    /// why that is enough:
    ///
    /// 1. Every thread of the domain is marked dying, and whether a core holds
    ///    it is read, in one step under its lock. A core takes a thread (`admit`)
    ///    or starts handling its call (`finish`) under the same lock and finds
    ///    the mark, so it never runs a thread marked before it took it; a
    ///    thread it took before is seen here as running.
    /// 2. A thread no core holds is ended here and now: it leaves its wait
    ///    (`cancel`), its queued entry is taken back, if a core has not got
    ///    it already (`admit` refuses it), and its slot is emptied.
    /// 3. A thread a core holds stays, marked, and its core is kicked. That
    ///    core ends it (`park`, `let_go`, `interrupted`, or at once if the call that ran
    ///    was this one) only after it has switched to the kernel's tables, so
    ///    it is out of the domain's address space by then. Ending the last
    ///    thread of an ending domain begins to free the space, under this
    ///    same lock.
    /// 4. So no part of the space is freed while a thread of the domain is
    ///    held by any core: each core's use of it ends before that core's
    ///    thread is ended, and `free_domain_step` does nothing while a thread
    ///    that ran the domain's program is left.
    ///
    /// The capabilities are of no use from this call on, before any other
    /// thread of the domain can make one more call: a call a thread has begun
    /// on another core finds them gone or being deleted. (Its table's lock is
    /// held by this call now, so such a call either finished before, or finds
    /// them so.)
    ///
    /// What this hold costs is fixed by the tables of threads and
    /// capabilities; the mappings and page tables, of which there may be any
    /// number, go in steps (`free_domain_step`), the first of them here.
    fn end_domain(&mut self, d: usize, how: u64, why: fmt::Arguments, nothing_runs: bool) {
        let s = self.s;
        let object = match self.g.domains[d].as_mut() {
            Some(domain) if !domain.ending => {
                domain.ending = true;
                s.log(format_args!("{} {why}", domain.name));
                domain.object
            }
            // Already ending: its threads are marked and kicked.
            _ => return,
        };
        // What it asked to be told of other domains' ends lapses with it.
        for e in every_domain() {
            if let Some(other) = self.g.domains[e].as_mut()
                && other.watch.is_some_and(|w| w.owner == d)
            {
                other.watch = None;
            }
        }
        // Kept in the object, to be asked about when the domain has gone.
        if let Some(Object::Domain { how: ended, .. }) =
            object.and_then(|object| self.g.objects.get_mut(object))
        {
            *ended = how;
        }
        s.metrics.domain_ended(how);
        // Before anything that can wake a client of this domain: a device it
        // alone can reach is blocked, so that a client told `GONE` may reuse
        // what the domain's device could write to.
        self.detach_ending(d);
        // The caller's thread, if it is of this domain: its core is in the
        // kernel on this very call.
        let caller = self
            .current_thread
            .filter(|&c| s.thread(c).alive && s.thread(c).domain == d);
        // Step 1: mark every thread.
        for t in every_thread() {
            let mut thread = s.thread(t);
            if thread.alive && thread.domain == d {
                thread.dying = true;
                self.g.tree.stop_closing(t);
            }
        }
        // A thread that waits leaves what it waits in, and lets go of the
        // reply object it is armed or bound with, so that a server can use
        // that again. Nobody wakes it: it is ending.
        for t in threads_of(s, d) {
            s.cancel(t, None, Filter::Any, &How::Quiet);
        }
        // Step 2.
        for t in bits(thread_mask(s, d)) {
            let held = !nothing_runs && (s.thread(t).running || Some(t) == caller);
            if !held {
                self.retire_thread(t);
            }
        }
        // Its default fault handler goes with it; its threads' own go as
        // each ends.
        if let Some(handler) = self.g.domains[d].as_mut().and_then(|d| d.handler.take()) {
            self.drop_handler(domain_handler_place(d), handler);
        }
        // Its capabilities are of no use from here on, what only it received
        // from or could answer through closes now (`close_ending`), and those
        // with nothing mapped that stands in their way go, `Global::drop_step`
        // of them. The others are being deleted, and go in the steps that free
        // the domain (`free_domain_step`), which remove its mappings first.
        // So do those to a large memory object, which this may be the last
        // to hold: its pages are freed by those steps, not by this hold.
        let mut drops = Drops::new(self.g.drop_step);
        self.drop_capabilities(d, &mut drops);

        // What still lives is held by a core. Step 3.
        let mut others = false;
        for t in bits(thread_mask(s, d)) {
            if Some(t) != caller {
                others = true;
                let core = s.thread(t).last_core;
                H::kick(core);
            }
        }
        if let (Some(caller), false) = (caller, others) {
            // Only this core holds a thread of the domain, and it is about to
            // leave: its tables are active here and are about to be freed.
            self.retire_thread(caller);
        }
        if !others && !nothing_runs {
            self.free_or_undertake(d, &mut drops);
        }
    }

    /// One step of freeing domain `d`, which is ending: what is left of it
    /// after its capabilities, in this order, each step bounded whatever the
    /// domain held (`docs/limits.md` 4.3, 4.4):
    ///
    /// 1. its mappings (what others mapped into it, and what its image and
    ///    stack were loaded into) and then its capabilities: at most
    ///    `UNMAP_PAGES` pages unmapped or freed in this step, a mapping or
    ///    memory object larger than what is left of that being taken up
    ///    again by the next step (`Record::mapped`, `DomainState::owed`), and
    ///    at most `Global::drop_step` capabilities removed and children of
    ///    theirs handed up;
    /// 2. its page tables, `Global::table_step` entries looked at and tables
    ///    freed (`TABLE_STEP`: 2 048 and 128, within three), each given back
    ///    to its budget at once;
    /// 3. then the domain itself: its budget and its object are let go, and
    ///    the slot is free.
    ///
    /// Nothing is remembered but what the domain holds (the cursor is the
    /// address space's own), so any holder of the lock may take the next
    /// step: the thread made for it (`undertake`), a `DESTROY` of its budget,
    /// the end of the run. `Wait` if a thread that ran its program is still
    /// held by a core, which may have its tables active, or if a thread made
    /// to free it is held by another core, which then takes the last step
    /// itself: the slot is not free while any thread but the caller names it.
    fn free_domain_step(&mut self, d: usize, drops: &mut Drops) -> Freed {
        let s = self.s;
        if self.g.domains[d].is_none() {
            return Freed::Done(None);
        }
        // A thread that ran its program, or one made to free it that has
        // been told to end (below) and whose core has yet to let it go.
        let held_up = threads_of(s, d).any(|t| {
            let thread = s.thread(t);
            !matches!(thread.work, Some(Work::End(_))) || (thread.dying && Some(t) != self.current_thread)
        });
        if held_up {
            return Freed::Wait;
        }
        if self.current == Some(d) {
            // Its tables may be active here, and are about to be freed.
            H::deactivate_paging();
        }
        // Its mappings, along its own ring; then what is left of its
        // capabilities, which nothing of its own is mapped through any more.
        // What any of these drops the last reference to, if it is large, is
        // freed before the next is begun (`drain`), within the same
        // allowance: one thing is owed at a time.
        let mut allowance = Allowance::new(self.g.unmap_step);
        loop {
            if let Some(owed) = self.domain(d).owed {
                if !self.drain(owed, &mut allowance) {
                    return Freed::More;
                }
                self.domain(d).owed = None;
            }
            self.g.queued = None;
            if let Some(record) = self.domain(d).records.first {
                if allowance.spent() {
                    return Freed::More;
                }
                // Out of every core's reach before the memory can be freed.
                self.unmap_within(record, &mut allowance);
            } else if let Some(slot) = self.next_to_drop(d) {
                // Endpoints that pagers kept open at the start, whatever
                // `drops` has left.
                self.close_ending(d, &mut allowance);
                if !self.drop_within(d, slot, &mut allowance, drops) {
                    let queued = self.g.queued.take();
                    self.domain(d).owed = queued;
                    return Freed::More;
                }
            } else if !self.domain(d).swept {
                // Last, what its budget has being freed now that every
                // thread of the domain is gone: one of them may have been
                // ended in the middle of freeing, or of an `ALLOCATE`. Up to
                // the newest of now, once, so that others who share the
                // budget cannot keep these steps going.
                let budget = self.domain(d).budget;
                let newest = self.g.objects.freeing(None, Some(budget));
                let domain = self.domain(d);
                domain.swept = true;
                domain.owed = newest.map(|(_, ticket)| Owed {
                    budget: Some(budget),
                    ticket,
                });
                continue;
            } else {
                break;
            }
            let queued = self.g.queued.take();
            self.domain(d).owed = queued;
        }
        let (look, most) = self.g.table_step;
        let domain = self.domain(d);
        let budget = domain.budget;
        let (freed, done) = {
            let mut guard = s.memory(d);
            let memory = guard.get_mut(&domain.memory);
            debug_assert!(memory.regions.is_empty(), "region survived its domain ring");
            let (freed, done) = memory.space.free_step(look, most);
            memory.charged -= freed;
            (freed, done)
        };
        // The frames are back before the budget is told it has them.
        self.g.objects.refund(budget, freed);
        if !done {
            return Freed::More;
        }
        // A thread made to free it, other than the caller, has nothing left
        // to do. It is marked dying, and whether a core holds it is read
        // under the same lock, as for any thread that is ended (`admit`): one
        // no core holds goes now; one a core holds is ended by that core,
        // which finds the mark at its next step, and the end of the last
        // thread of an ending domain takes this step again (`retire`).
        let mut held = false;
        for t in bits(thread_mask(s, d)) {
            if Some(t) == self.current_thread {
                continue;
            }
            let running = {
                let mut thread = s.thread(t);
                thread.dying = true;
                thread.running
            };
            self.g.tree.stop_closing(t);
            if running {
                held = true;
            } else {
                self.retire_thread(t);
            }
        }
        if held {
            return Freed::Wait;
        }
        // While it can still be charged, before what it has moves on.
        self.surrender_places(d);
        let domain = self.g.domains[d].take().expect("seen above");
        // It has ended, as `DOMAIN_INFO` will now say: the one signal, taken
        // out of the domain so that nothing can send it twice.
        if let Some(watch) = domain.watch {
            self.signal_weak(watch.notification, watch.bits);
        }
        self.return_share(d, &domain);
        let (budget, object) = (domain.budget, domain.object);
        let finish = domain.finish;
        // Nothing reaches it any more: the space goes with it.
        let memory = domain.memory.into_inner();
        let charged = memory.charged;
        debug_assert_eq!(charged, 0, "page tables were lost or counted twice");
        drop(memory);
        self.g.objects.refund(budget, charged);
        self.g.objects.refund_slot(budget, Table::Domains);
        #[cfg(feature = "slots-report")]
        self.say_slots();
        if let Some(object) = object {
            self.release(object);
        }
        self.release(budget);
        Freed::Done(finish)
    }

    /// Domain `d` is ending and no thread that ran its program is left:
    /// takes the first step of freeing it, which is all there is to do for a
    /// domain that held little, and otherwise leaves the rest to a thread
    /// made for it.
    fn free_or_undertake(&mut self, d: usize, drops: &mut Drops) {
        match self.free_domain_step(d, drops) {
            Freed::Done(finish) => {
                if let Some(root) = finish {
                    self.release(root);
                    self.finish_teardown(root);
                }
            }
            Freed::More | Freed::Wait => self.undertake(d),
        }
    }

    /// Frees the ending domain `d` in one go: only where nothing runs that
    /// could be kept waiting (the end of the run, a program that could not be
    /// loaded), and no core holds a thread of it.
    fn free_domain_now(&mut self, d: usize) {
        loop {
            match self.free_domain_step(d, &mut Drops::new(self.g.drop_step)) {
                Freed::More => {}
                Freed::Wait => unreachable!("a core holds a thread of a domain freed in one go"),
                // The budget goes with everything else, or never had a
                // `DESTROY`.
                Freed::Done(finish) => {
                    if let Some(root) = finish {
                        self.release(root);
                    }
                    return;
                }
            }
        }
    }

    /// Makes a thread that frees the ending domain `d` in steps
    /// (`Work::End`), if it has none: a thread of that domain, paid for by its
    /// budget and charged to it, with no program to run and no page tables
    /// (`root` 0), at the best-effort priority. It takes the place of the
    /// thread that exited, faulted or was stopped last, whose slot is free by
    /// now; so the work is done on the domain's own time, preemptibly, and by
    /// no thread of anybody else's.
    ///
    /// If there is no thread slot (the domain had no thread, and every slot
    /// is taken), nothing is made: the domain stays as it is until a thread
    /// ends (`retire`) or its budget is destroyed, whose steps take these.
    fn undertake(&mut self, d: usize) {
        let s = self.s;
        let Some(domain) = self.g.domains[d].as_ref() else {
            return;
        };
        // One thread frees it. (One that is dying is on its way out, and its
        // end comes back here.)
        if threads_of(s, d).next().is_some() {
            return;
        }
        let (budget, generation) = (domain.budget, self.g.domain_generation[d]);
        let Some(t) = every_thread().rev().find(|&t| !s.thread(t).alive) else {
            self.g.orphans = true;
            return;
        };
        let core = H::core() % self.g.cores;
        let thread_generation = self.new_thread(t, d, 0, core, budget);
        self.g.objects.hold(budget);
        s.metrics.thread_started(t, thread_generation);
        s.working.fetch_or(1 << t, Relaxed);
        let mut record = s.thread(t);
        record.work = Some(Work::End(End {
            domain: d,
            generation,
        }));
        // It never runs a program: the registers are only there to be held
        // (a stack address a machine can make a context of, no more).
        record.context = Some(H::new_context(0, STACK_TOP, 0));
        s.enqueue(t, &record);
    }

    /// Makes the threads that domains left without one are owed (`undertake`
    /// found no slot), now that a slot may be free. Looked at when a call
    /// that is not plain IPC is done (`settle`).
    pub(super) fn adopt_orphans(&mut self) {
        if !core::mem::take(&mut self.g.orphans) {
            return;
        }
        for d in every_domain() {
            let ending = self.g.domains[d].as_ref().is_some_and(|domain| domain.ending);
            if ending && threads_of(self.s, d).next().is_none() {
                self.undertake(d);
            }
        }
    }

    /// Empties thread `t`'s slot: it leaves what it waits in, its queued entry
    /// is dropped, a `THREAD_STOP` that waited for it is woken, and the slot's
    /// generation stays, so that what names the thread reads as gone. For a
    /// thread no core holds, or whose core has stopped using its domain's
    /// address space.
    fn retire_thread(&mut self, t: usize) {
        let s = self.s;
        s.cancel(t, None, Filter::Any, &How::Quiet);
        let id = s.id(t);
        H::dequeue(id);
        self.cancel_allocation(t);
        self.forget_context(t);
        s.unlink_waiter(t);
        let (waiters, handler, paid, work, slot_paid) = {
            let mut thread = s.thread(t);
            let waiters = thread.awaited_by;
            let handler = thread.handler.take();
            let (paid, work, slot_paid) = (thread.budget, thread.work, thread.slot_paid);
            thread.reset();
            (waiters, handler, paid, work, slot_paid)
        };
        // A mapping it was making stays as far as it got; memory it was
        // freeing stays being freed, for whoever comes next (`mapping`).
        self.forget_mapping(work);
        self.g.tree.stop_closing(t);
        s.working.fetch_and(!(1 << t), Relaxed);
        self.s.faulted.fetch_and(!(1 << t), Relaxed);
        self.g.pending[t] = None;
        if let Some(handler) = handler {
            self.drop_handler(thread_handler_place(t), handler);
        }
        // A `REVOKE` stops where it is: nothing is left to do or to hold.
        match work {
            Some(Work::Destroy(budget, _)) => self.release(budget),
            _ => {}
        }
        if let Some(paid) = paid {
            // The slot is free: given back before the reference that keeps
            // the budget goes.
            if slot_paid {
                self.g.objects.refund_slot(paid, Table::Threads);
            }
            self.release(paid);
        }
        for w in bits(waiters) {
            s.wake_stopper(w, id);
        }
    }

    /// Thread `t` is dying and its core has left its domain's address space:
    /// ends it, and, if its domain is ending and it was the last, frees the
    /// domain.
    fn retire(&mut self, t: usize) {
        let s = self.s;
        let d = {
            let thread = s.thread(t);
            if !thread.alive {
                return;
            }
            thread.domain
        };
        self.retire_thread(t);
        let ending = self.g.domains[d].as_ref().is_some_and(|domain| domain.ending);
        if ending && threads_of(s, d).next().is_none() {
            self.free_or_undertake(d, &mut Drops::new(self.g.drop_step));
        }
        // The last thread that could answer a fault may be gone.
        self.settle();
    }

    /// The system calls that are not on the IPC path, made by thread `t`.
    fn syscall(&mut self, t: usize, number: u64, args: [u64; WORDS]) -> Flow {
        let [a, b, c, ..] = args;
        let d = self.s.domain_of(t);
        let id = self.s.id(t);
        // `Err` is what the call did to its caller, if it answers itself.
        let done: Result<Reply, Flow> = 'call: {
            Ok(match number {
            call::EXIT => break 'call Err(self.exit(t, d, domain::how::EXIT)),
            call::THREAD_CREATE => self.thread_create(d, a, b, c),
            call::REGION_CREATE | call::REGION_ATTACH => {
                match self.region_call(t, d, number, args) {
                    Ok(reply) => reply,
                    Err(flow) => break 'call Err(flow),
                }
            }
            call::DOMAIN_CREATE => self.domain_create(d, a, Name::from_words([b, c]), args[3]),
            call::DOMAIN_GIVE => self.domain_give(d, args),
            call::MAP_INTO => match self.map_into(t, d, a, b, c, args[3]) {
                Ok(reply) => reply,
                Err(flow) => break 'call Err(flow),
            },
            call::DOMAIN_END => match self.domain_running(d, a, rights::CONTROL) {
                // Ending its own domain is `EXIT`.
                Ok(e) if e == d => break 'call Err(self.exit(t, d, domain::how::EXIT)),
                Ok(e) => {
                    let generation = self.g.domain_generation[e];
                    self.end(e, domain::how::ENDED, format_args!("ended by another"));
                    // What one hold could not remove of its capabilities
                    // goes before the call is answered, but for what waits
                    // for a step of freeing the domain.
                    if self.unstripped(e) && !self.s.thread(t).dying {
                        self.s.working.fetch_or(1 << t, Relaxed);
                        self.s.thread(t).work = Some(Work::Strip(End { domain: e, generation }));
                        break 'call Err(Flow::Working(false));
                    }
                    DONE
                }
                Err(status) => Err(status),
            },
            call::DOMAIN_INFO => self.domain_info(d, a),
            call::DOMAIN_NOTIFY => self.domain_notify(d, a, b, c),
            call::THREAD_START => self.thread_start(t, d, a, b, c, args[3]),
            call::THREAD_EXIT => break 'call Err(self.thread_exit(t, d)),
            call::THREAD_STOP => match self.thread_named(d, a) {
                // A thread that stops itself exits.
                Ok(id) if id.slot == t && self.s.thread(t).generation == id.generation => {
                    break 'call Err(self.thread_exit(t, d));
                }
                Ok(id) => self.thread_stop(t, d, id),
                Err(status) => Err(status),
            },
            call::DEVICE_MEMORY => self.device_memory(d, a, b, c, args[3]),
            call::INTERRUPT_CREATE => self.interrupt_create(d, a, b, c),
            call::PORTS_CREATE => self.ports_create(d, a, b, c, args[3]),
            call::INTERRUPT_BIND => self.interrupt_bind(t, d, a, b, c),
            call::PCI_INFO => self.pci_info(d, a, b, c, args[3]),
            call::PCI_CLAIM => self.pci_claim(d, a, b, c, args[3]),
            call::MESSAGE => self.message(d, a, b, c),
            call::DMA_CREATE => self.dma_create(d, a, b),
            call::DMA_ATTACH => self.dma_attach(d, a, b),
            call::DMA_MAP => self.dma_map(d, a, b, c, args[3]),
            call::DMA_UNMAP => match self.dma_unmap(t, d, a, b) {
                Ok(reply) => reply,
                Err(flow) => break 'call Err(flow),
            },
            call::DMA_INFO => self.dma_info(d, a),
            call::DMA_PHYSICAL => self.dma_physical(d, a, b, c),
            call::RECOVER => self.recover(d, a, b, c),
            call::MAP => match self.map(t, d, a, b, c, args[3]) {
                Ok(reply) => reply,
                Err(flow) => break 'call Err(flow),
            },
            call::REVOKE => match self.revoke(t, d, a) {
                Ok(reply) => reply,
                Err(flow) => break 'call Err(flow),
            },
            call::CONTEXT_SET => self.context_set(t, d, args),
            call::CONTEXT_BIND if c != 0 => Err(status::INVALID),
            call::CONTEXT_BIND => self.context_bind(d, a, b),
            call::CONTEXT_NOTIFY if args[3] != 0 => Err(status::INVALID),
            call::CONTEXT_NOTIFY => self.context_notify(d, a, b, c),
            call::CONTEXT_INFO if b != 0 => Err(status::INVALID),
            call::CONTEXT_INFO => self.context_info(d, a),
            call::LIMITS if args[5..].iter().any(|&word| word != 0) => Err(status::INVALID),
            call::LIMITS => self.limits(d, a, b, [c, args[3], args[4]]),
            call::DOMAIN_CEILING if args[3] != 0 => Err(status::INVALID),
            call::DOMAIN_CEILING => self.domain_ceiling(d, a, b, c),
            call::DELETE => match self.delete(t, d, a) {
                Ok(reply) => reply,
                Err(flow) => break 'call Err(flow),
            },
            call::DERIVE => self.derive_capability(d, a, b, c, args[3]),
            // A call that does not exist, or no longer does, is an error the
            // caller can handle, not a fault: a program built for a newer
            // kernel can find out what this one offers.
            call::FAULT_HANDLER => self.fault_handler(d, a, b, c),
            call::DESTROY => match self.destroy(t, d, a) {
                Ok(flow) => break 'call Err(flow),
                Err(status) => Err(status),
            },
            _ => Err(status::INVALID),
            })
        };
        // What the call took away may leave a fault without a handler, and
        // that may end the caller's own domain.
        self.settle();
        if !self.s.thread(t).is(id) {
            return Flow::Ended;
        }
        match done {
            Ok(reply) => self.s.complete(t, reply),
            Err(flow) => flow,
        }
    }

    /// Caller `t` ends its own domain `d`, as `EXIT` does; `how` says why.
    fn exit(&mut self, t: usize, d: usize, how: u64) -> Flow {
        let direct = self.s.thread(t).direct;
        self.end(
            d,
            how,
            format_args!("exited, {}", ExitDetail(&self.s.metrics, d, direct)),
        );
        Flow::Ended
    }

    /// What the domain capability in `slot` of domain `d` names: the domain's
    /// slot, which use of the slot, and how it ended; needs `needed`.
    fn domain_named(&self, d: usize, slot: u64, needed: Rights) -> Result<(usize, u64, u64), u64> {
        let capability = self.capability(d, slot, needed, is_domain::<H>)?;
        match self.g.objects.get(capability.object) {
            Some(&Object::Domain {
                slot,
                generation,
                how,
            }) => Ok((slot, generation, how)),
            _ => Err(status::NO_CAPABILITY),
        }
    }

    /// The state of the domain in slot `e`, if the `generation`-th use of the
    /// slot is still there.
    fn domain_still(&self, e: usize, generation: u64) -> Option<&DomainState<H>> {
        self.g.domains[e]
            .as_ref()
            .filter(|_| self.g.domain_generation[e] == generation)
    }

    /// `GONE` if domain `e`'s budget is being destroyed: nothing is added to it.
    fn refuse_dying(&self, e: usize) -> Result<(), u64> {
        match self.g.domains[e].as_ref() {
            Some(domain) if self.g.objects.doomed(domain.budget) => Err(status::GONE),
            _ => Ok(()),
        }
    }

    /// `GONE` if the budget that `object` goes with is being destroyed: nothing
    /// is added to the object, no mapping, window or attachment. A step of
    /// the `DESTROY` takes some of those away and the object only once there
    /// are none, so whoever could add one between two steps could keep it
    /// going for ever. A device's object sits in the kernel's memory; it goes
    /// with the budget of the domain that made it.
    fn refuse_doomed(&self, object: ObjectId) -> Result<(), u64> {
        let goes_with = self.g.objects.owner(object).or_else(|| {
            let mut devices = self.g.device_objects.iter().flatten();
            devices.find(|(device, _)| *device == object).map(|&(_, owner)| owner)
        });
        match goes_with {
            Some(budget) if self.g.objects.doomed(budget) => Err(status::GONE),
            _ => Ok(()),
        }
    }

    /// `GONE` if a `REVOKE` in progress has reached the capability in `slot` of
    /// domain `d`, which is there: nothing is derived from it, mapped or
    /// attached through it, or passed on with it any more
    /// (`docs/revocation.md` section 9). In every call that adds something
    /// below a capability or to its mappings, or the `REVOKE` might not end.
    fn refuse_closed(&self, d: usize, slot: u64) -> Result<(), u64> {
        match self.g.tree.node(slot_place(d, slot as usize)) {
            Some(node) if self.g.tree.is_closed(node) => Err(status::GONE),
            _ => Ok(()),
        }
    }

    /// The slot of the domain the capability in `slot` of domain `d` names, if
    /// that domain can still be changed: `GONE` if it is ending or has ended.
    ///
    /// Why the global lock is all that changing another domain needs: none of
    /// `DOMAIN_GIVE`, `MAP_INTO`, `THREAD_CREATE` and `DOMAIN_END` is on the
    /// IPC path, so each runs under the global lock with every table, taken in
    /// index order (`lock_slow`). Two tables are then held with no order of
    /// their own to choose, the target's plain IPC calls, which take its table,
    /// are kept out, and the domain cannot begin to end between this check and
    /// the change.
    fn domain_running(&self, d: usize, slot: u64, needed: Rights) -> Result<usize, u64> {
        let (e, generation, _) = self.domain_named(d, slot, needed)?;
        match self.domain_still(e, generation) {
            Some(state) if !state.ending => Ok(e),
            _ => Err(status::GONE),
        }
    }

    /// `DOMAIN_CREATE`: a new, empty domain paid for by the budget in `slot`,
    /// and a capability to it.
    fn domain_create(&mut self, d: usize, slot: u64, name: Name, destination: u64) -> Reply {
        let budget = self
            .capability(d, slot, rights::SPEND, is_budget::<H>)?
            .object;
        let destination = self.tables[d].check_free(destination).map_err(status_of)?;
        let e = self.free_domain_slot().ok_or(status::NO_MEMORY)?;
        // Its slot and the root table, charged before they are taken.
        if !self.g.objects.charge_slot(budget, Table::Domains) {
            return Err(status::NO_MEMORY);
        }
        if !self.g.objects.charge(budget, 1) {
            self.g.objects.refund_slot(budget, Table::Domains);
            return Err(status::NO_MEMORY);
        }
        let Some(space) = AddressSpace::new() else {
            self.g.objects.refund(budget, 1);
            self.g.objects.refund_slot(budget, Table::Domains);
            return Err(status::NO_MEMORY);
        };
        let charged = space.table_count();
        debug_assert_eq!(charged, 1);
        // `install_domain` counts the slot's next use, which the object names.
        let generation = self.g.domain_generation[e] + 1;
        let object = match self.create_charged(budget, 0, |_| Some(Object::domain(e, generation)))
        {
            Ok(object) => object,
            Err(status) => {
                self.g.objects.refund(budget, charged);
                self.g.objects.refund_slot(budget, Table::Domains);
                return Err(status);
            }
        };
        self.install_domain(e, name, budget, space, charged, Some(object.id()));
        let capability = self.new_capability(object, rights::CONTROL | rights::READ);
        // The destination is free (checked above), so this cannot fail.
        self.install_at(d, destination, capability, None)?;
        DONE
    }

    /// `DOMAIN_GIVE`: as `DERIVE`, into a chosen slot of another domain's
    /// table. Everything is checked before anything changes.
    fn domain_give(&mut self, d: usize, args: [u64; WORDS]) -> Reply {
        let [target, here, there, keep, badge, ..] = args;
        let e = self.domain_running(d, target, rights::CONTROL)?;
        self.refuse_dying(e)?;
        let there = usize::try_from(there)
            .ok()
            .filter(|&slot| slot < cap::SLOTS)
            .ok_or(status::INVALID)?;
        if self.tables[e].peek(there).is_some() {
            return Err(status::OCCUPIED);
        }
        let capability = self.derived(d, here, keep, badge)?;
        self.g.objects.hold(capability.object);
        self.note_received(&capability);
        // `derived` found `here` in the table.
        let parent = slot_place(d, here as usize);
        self.install_at(e, there, capability, Some(parent))?;
        self.note_ports(e, capability.kind);
        self.s.metrics.given(e);
        DONE
    }

    /// `DOMAIN_INFO`.
    fn domain_info(&mut self, d: usize, slot: u64) -> Reply {
        let (e, generation, how) = self.domain_named(d, slot, rights::READ)?;
        let (state, threads) = match self.domain_still(e, generation) {
            Some(state) => {
                let s = self.s;
                let threads = threads_of(s, e)
                    .filter(|&t| s.thread(t).state != State::Stopped)
                    .count() as u64;
                let state = if state.ending {
                    domain::state::ENDING
                } else {
                    domain::state::RUNNING
                };
                (state, threads)
            }
            None => (domain::state::ENDED, 0),
        };
        Ok(Some(short([status::OK, state, threads, how])))
    }

    /// `DOMAIN_NOTIFY`: what the end of the domain the capability in `slot`
    /// names signals, once. Under the global lock, which also covers every
    /// domain's freeing (`free_domain_step`), so a registration is either
    /// seen by that step, which signals it, or made after it, when the
    /// generation is gone and the signal is made here: never both, never
    /// neither.
    fn domain_notify(&mut self, d: usize, slot: u64, notification: u64, bits: u64) -> Reply {
        let (e, generation, _) = self.domain_named(d, slot, rights::CONTROL)?;
        let watch = if notification == NONE {
            None
        } else {
            let signalled =
                ipc_capability(&self.tables[d], notification, rights::SIGNAL, Kind::Notification)?;
            if bits == 0 {
                return Err(status::INVALID);
            }
            // A badge says which bits its holder may set.
            if signalled.badge != 0 && bits & !signalled.badge != 0 {
                return Err(status::NOT_PERMITTED);
            }
            Some(Watch {
                notification: signalled.object,
                bits,
                owner: d,
            })
        };
        match self.domain_still(e, generation) {
            Some(_) => {
                if let Some(domain) = self.g.domains[e].as_mut() {
                    // Another holder's registration is not ours to replace
                    // or clear; it frees when its owner ends.
                    if domain.watch.is_some_and(|w| w.owner != d) {
                        return Err(status::NOT_PERMITTED);
                    }
                    domain.watch = watch;
                }
            }
            // Ended already: the end is told now.
            None => {
                if let Some(watch) = watch {
                    self.signal_weak(watch.notification, watch.bits);
                }
            }
        }
        DONE
    }

    /// Sets `bits` of the notification `object` names, if it is still there,
    /// and serves its waiters, as `SIGNAL` does. No IPC lock is held by any
    /// caller (see `notify_unmapped`).
    fn signal_weak(&mut self, object: ObjectId, bits: u64) {
        // Whoever is told may take the domain's memory to be out of reach.
        self.flush_shootdowns();
        let Some(&Object::Notification(slot)) = self.g.objects.get(object) else {
            return;
        };
        let s = self.s;
        let mut notification = s.notification(slot);
        notification.signal(bits);
        while let Some((waiter, bits)) = notification.next_waiter(&s.threads) {
            s.wake(waiter, short([status::OK, bits, 0, 0]));
        }
    }

    /// `THREAD_CREATE`: a new thread of the domain the capability in `target`
    /// of domain `d` names (`NO_SLOT`: of `d`), stopped, paid for by the budget
    /// in `slot`, as an endpoint is: it costs only its share of a chunk. The
    /// thread slot is the kernel's, from the same fixed table as every domain's
    /// threads. The budget's share of them (`LIMITS`) is what limits how many
    /// a program takes: `NO_MEMORY` past it.
    fn thread_create(&mut self, d: usize, slot: u64, target: u64, destination: u64) -> Reply {
        let budget = self
            .capability(d, slot, rights::SPEND, is_budget::<H>)?
            .object;
        let destination = self.tables[d].check_free(destination).map_err(status_of)?;
        let e = if target == NO_SLOT {
            d
        } else {
            self.domain_running(d, target, rights::CONTROL)?
        };
        self.refuse_dying(e)?;
        let s = self.s;
        // The global lock covers which slots are free: a slot is taken here,
        // by `spawn` and by `retire_thread`, and by nothing else. Taken from
        // the top, as `spawn` does.
        let thread = every_thread()
            .rev()
            .find(|&t| !s.thread(t).alive)
            .ok_or(status::NO_MEMORY)?;
        let generation = s.thread(thread).generation + 1;
        if !self.g.objects.charge_slot(budget, Table::Threads) {
            return Err(status::NO_MEMORY);
        }
        let object = match self.create_charged(budget, 0, |_| {
            Some(Object::thread(thread, generation))
        }) {
            Ok(object) => object,
            Err(status) => {
                self.g.objects.refund_slot(budget, Table::Threads);
                return Err(status);
            }
        };
        let capability = self.new_capability(object, rights::CONTROL);
        // The destination is free (checked above), so this cannot fail.
        self.install_at(d, destination, capability, None)?;
        let root = s.memory(e).get(&self.domain(e).memory).space.root();
        let core = s.thread(thread).last_core;
        self.new_thread(thread, e, root, core, budget);
        s.thread(thread).slot_paid = true;
        s.thread(thread).state = State::Stopped;
        self.g.objects.hold(budget);
        s.metrics.thread_started(thread, generation);
        DONE
    }

    /// The thread the capability in `slot` of domain `d` names, as it was
    /// when made; needs the `CONTROL` right.
    fn thread_named(&self, d: usize, slot: u64) -> Result<ThreadId, u64> {
        let capability = self.capability(d, slot, rights::CONTROL, is_thread::<H>)?;
        match self.g.objects.get(capability.object) {
            Some(&Object::Thread { slot, generation }) => Ok(ThreadId { slot, generation }),
            _ => Err(status::NO_CAPABILITY),
        }
    }

    /// `THREAD_START`: caller `t` of domain `d` starts the stopped thread the
    /// capability in `slot` names, in the thread's own domain, on the caller's
    /// core.
    fn thread_start(
        &mut self,
        t: usize,
        d: usize,
        slot: u64,
        entry: u64,
        stack: u64,
        argument: u64,
    ) -> Reply {
        let id = self.thread_named(d, slot)?;
        let s = self.s;
        let (paid, home) = {
            let thread = s.thread(id.slot);
            if !thread.is(id) {
                return Err(status::GONE);
            }
            (thread.budget, thread.domain)
        };
        if paid.is_some_and(|paid| self.g.objects.doomed(paid)) {
            return Err(status::GONE);
        }
        self.refuse_dying(home)?;
        // Cores take no work from each other (`queue`), so where a thread
        // starts is where it stays unless a context moves it: each new one
        // goes to the next core in turn. With one core, the caller's.
        let _ = t;
        let core = self.g.next_core % self.g.cores;
        self.g.next_core = (core + 1) % self.g.cores;
        let mut thread = s.thread(id.slot);
        if !thread.is(id) {
            return Err(status::GONE);
        }
        let user = USER_BASE as u64..USER_END as u64;
        // A stack grows down from its top, which may be the end of the space.
        // The thread may be of another domain than the caller's: the thread
        // capability is the authority. A domain that is ending has no stopped
        // threads left, so a thread of one reads as gone above.
        if thread.state != State::Stopped
            || !user.contains(&entry)
            || !(user.start < stack && stack <= user.end)
        {
            return Err(status::INVALID);
        }
        thread.state = State::Ready;
        thread.last_core = core;
        thread.context = Some(H::new_context(entry as usize, stack as usize, argument as usize));
        s.enqueue(id.slot, &thread);
        DONE
    }

    /// `THREAD_EXIT`: ends caller `t`. If no other started thread of its
    /// domain `d` is left, the domain ends as by `EXIT`; if one is, this
    /// thread is marked dying and its core, which is this one, ends it when
    /// it has left the domain's address space (`park`).
    fn thread_exit(&mut self, t: usize, d: usize) -> Flow {
        let s = self.s;
        let others = threads_of(s, d).any(|o| {
            let thread = s.thread(o);
            o != t && !thread.dying && thread.state != State::Stopped
        });
        if others {
            s.thread(t).dying = true;
        } else {
            return self.exit(t, d, domain::how::LAST_THREAD);
        }
        Flow::Ended
    }

    /// `THREAD_STOP`: caller `t` of domain `d` ends the thread `target` of the
    /// same domain, and waits for it to have stopped.
    ///
    /// A thread no core holds is ended here. One that a core holds is marked
    /// dying and its core kicked, and the caller blocks (it is woken when
    /// `retire_thread` ends the target). It does not spin: the target's core
    /// needs the global lock to end the thread, which the caller holds, and a
    /// spin that let the lock go would have to find its way back to the call;
    /// a blocked caller costs its core nothing, and two threads that stop each
    /// other cannot deadlock, since each, finding the other blocked or dying,
    /// ends it or is ended at its next entry.
    fn thread_stop(&mut self, t: usize, d: usize, target: ThreadId) -> Reply {
        let s = self.s;
        let held = {
            let mut thread = s.thread(target.slot);
            if !thread.is(target) {
                return Err(status::GONE);
            }
            if thread.domain != d {
                return Err(status::INVALID);
            }
            thread.dying = true;
            thread.running
        };
        // What a `REVOKE` of its had closed is open from now on.
        self.g.tree.stop_closing(target.slot);
        s.cancel(target.slot, None, Filter::Any, &How::Quiet);
        if !held {
            self.retire_thread(target.slot);
            return DONE;
        }
        H::kick(s.thread(target.slot).last_core);
        s.thread(t).state = State::Stopping(target);
        s.thread(target.slot).awaited_by |= 1 << t;
        Ok(None)
    }

    /// Whether domain `to`, which takes capabilities in the slots of `accept`,
    /// can be given the ones in `transfers` from domain `from`: `REFUSED` if
    /// not (one is in a position past the window, or a slot of it is taken),
    /// and `GONE` or `NO_CAPABILITY` if one is not what it was when the send
    /// began, or `GONE` if a `REVOKE` has closed it. Nothing is changed.
    fn can_take(
        &mut self,
        from: usize,
        to: usize,
        accept: Window,
        transfers: &[Option<Transfer>; CAPS],
    ) -> Result<(), u64> {
        for transfer in transfers.iter().flatten() {
            let source = self.tables[from].get(transfer.slot).map_err(status_of)?;
            if source.id != transfer.id {
                return Err(status::GONE);
            }
            self.refuse_closed(from, transfer.slot)?;
        }
        for (k, _) in transfers.iter().enumerate().filter(|(_, t)| t.is_some()) {
            if k >= usize::from(accept.len)
                || self.tables[to]
                    .check_free(u64::from(accept.base) + k as u64)
                    .is_err()
            {
                return Err(status::REFUSED);
            }
        }
        Ok(())
    }

    /// Gives domain `to` the capabilities of `parcel`, which `can_take` has
    /// agreed to, in the slots of `accept`, and returns the slots word they
    /// land in: the position of each is the one it had in the message, and its
    /// slot is `accept.base` more. With `MOVE` the capability
    /// itself changes hands, keeping its place in the tree, and what the
    /// sender mapped through it stays below it there, as what `MAP_INTO`
    /// derived from it does; otherwise a child of it is made.
    fn transfer(&mut self, from: usize, to: usize, accept: Window, parcel: &Parcel) -> u64 {
        let moving = parcel.info & info::MOVE != 0;
        let mut landed = [None; CAPS];
        for (k, transfer) in parcel.transfers.iter().enumerate() {
            let Some(transfer) = transfer else { continue };
            let source = self.tables[from]
                .get(transfer.slot)
                .expect("checked by can_take");
            let here = slot_place(from, transfer.slot as usize);
            let capability = if moving {
                // What the sender mapped through it stays mapped, and goes
                // with the capability from now on (`leave_mapped`).
                self.leave_mapped(here);
                // Moved, not made or deleted: a `RECEIVE` capability stays
                // counted, and the endpoint never sees a moment with none.
                self.tables[from].remove(transfer.slot as usize);
                self.note_ports(from, source.kind);
                // The sender's domain may have a thread that waits on it. Not
                // woken here: the objects of this message are locked.
                if from != to && matches!(source.kind, Kind::Endpoint | Kind::Notification) {
                    let free = self.g.moved.iter_mut().find(|entry| entry.is_none());
                    *free.expect("two messages a call") = Some((from, source));
                }
                source
            } else {
                // A dead one arrives dead: there is nothing to hold.
                if source.kind != Kind::Dead {
                    self.g.objects.hold(source.object);
                }
                let derived = source.derive(self.s.next_id(), transfer.rights);
                self.note_received(&derived);
                derived
            };
            let slot = usize::from(accept.base) + k;
            self.tables[to]
                .insert_at(slot, capability)
                .expect("checked by can_take");
            // A moved one stayed counted, and only changes domain.
            if moving {
                self.g.pass_capability(from, to, &capability);
            } else {
                self.g.count_capability(to, &capability);
            }
            if moving {
                // Its node moves with it, and stays among the holders.
                self.g.tree.relocate(here, slot_place(to, slot));
            } else {
                self.g.tree.insert(slot_place(to, slot), Some(here));
                self.g.join_holders(slot_place(to, slot), capability.object);
            }
            self.note_ports(to, capability.kind);
            landed[k] = Some(slot as u64);
        }
        pack_slots(landed)
    }

    /// Ends the waits of threads whose domain has just moved away what they
    /// wait on, as a `DELETE` of it would (`wake_unheld`). In the hold of the
    /// move, which has every table, so that no thread of the domain begins
    /// such a wait meanwhile; the caller does not (`reply_receive`).
    fn wake_moved(&mut self) {
        for entry in 0..self.g.moved.len() {
            if let Some((from, capability)) = self.g.moved[entry].take() {
                self.wake_unheld(from, &capability);
            }
        }
    }

    /// `MAP`: `MAP_INTO` of the caller's own domain, with the read right and,
    /// if the capability has it, the write right. `Err` is what is left of
    /// the thread if one hold did not map it all (`mapping`).
    ///
    /// With `bits` not zero the mapping has an unmap notice: those bits of
    /// the notification in slot `notification`, set when it is removed
    /// (`mapping`).
    fn map(
        &mut self,
        t: usize,
        d: usize,
        slot: u64,
        address: u64,
        notification: u64,
        bits: u64,
    ) -> Result<Reply, Flow> {
        let checked = (|| {
            let capability = self.capability(d, slot, rights::READ, is_memory::<H>)?;
            if bits == 0 {
                return Ok((capability, None));
            }
            let signalled =
                ipc_capability(&self.tables[d], notification, rights::SIGNAL, Kind::Notification)?;
            // A badge says which bits its holder may set.
            if signalled.badge != 0 && bits & !signalled.badge != 0 {
                return Err(status::NOT_PERMITTED);
            }
            let notice = Notice {
                object: signalled.object,
                bits,
            };
            Ok((capability, Some(notice)))
        })();
        let (capability, notice) = match checked {
            Ok(checked) => checked,
            Err(status) => return Ok(Err(status)),
        };
        let asked = capability.rights & (rights::READ | rights::WRITE);
        self.map_memory(t, d, d, slot, capability, address, asked, notice)
    }

    /// `RECOVER`: the recovery range of domain `d` (`abi::call::RECOVER`).
    fn recover(&mut self, d: usize, start: u64, end: u64, resume: u64) -> Reply {
        let range = if (start, end, resume) == (0, 0, 0) {
            None
        } else {
            if start >= end {
                return Err(status::INVALID);
            }
            let user = USER_BASE as u64..USER_END as u64;
            if !user.contains(&start) || end > user.end || !user.contains(&resume) {
                return Err(status::BAD_ADDRESS);
            }
            Some(Recovery { start, end, resume })
        };
        self.domain(d).recovery = range;
        DONE
    }

    /// Thread `t` took the fault `report`: if it is a data fault inside its
    /// domain's recovery range, the thread is made to run on at the range's
    /// resume address, told the address it could not reach, and this
    /// answers true. Its context is in its record.
    fn recovered(&mut self, t: usize, report: &FaultReport) -> bool {
        use abi::fault::{access, kind};
        let mut thread = self.s.thread(t);
        if !thread.alive || thread.dying {
            return false;
        }
        let data = report.kind == kind::MEMORY && matches!(report.access, access::READ | access::WRITE);
        let range = self.g.domains[thread.domain].as_ref().and_then(|domain| domain.recovery);
        match range {
            Some(range) if data && (range.start..range.end).contains(&report.ip) => {
                let cause = thread.fault_cause;
                let context = thread.context.as_mut().expect("its context is here");
                H::recover_at(context, range.resume as usize, report.address, cause);
                self.s.metrics.fault_recovered(thread.domain);
                true
            }
            _ => false,
        }
    }

    /// `MAP_INTO`: maps the memory in slot `memory` of domain `d` into the
    /// domain `target` names.
    fn map_into(
        &mut self,
        t: usize,
        d: usize,
        target: u64,
        memory: u64,
        address: u64,
        asked: u64,
    ) -> Result<Reply, Flow> {
        let checked = (|| {
            let e = self.domain_running(d, target, rights::CONTROL)?;
            let capability = self.capability(d, memory, rights::READ, is_memory::<H>)?;
            let allowed = rights::READ | rights::WRITE | rights::EXECUTE;
            let both = rights::WRITE | rights::EXECUTE;
            if asked & !allowed != 0 || asked & rights::READ == 0 || asked & both == both {
                return Err(status::INVALID);
            }
            if capability.rights & asked != asked {
                return Err(status::NOT_PERMITTED);
            }
            Ok((e, capability))
        })();
        match checked {
            Ok((e, capability)) => self.map_memory(t, d, e, memory, capability, address, asked, None),
            Err(status) => Ok(Err(status)),
        }
    }

    /// Maps every page of the memory `capability` of domain `d` names into
    /// domain `e` at `address`, writable or executable as `asked` says. The
    /// page tables come out of the budget of `e`.
    #[allow(clippy::too_many_arguments)]
    fn map_memory(
        &mut self,
        t: usize,
        d: usize,
        e: usize,
        slot: u64,
        capability: Capability,
        address: u64,
        asked: Rights,
        notice: Option<Notice>,
    ) -> Result<Reply, Flow> {
        let checked = (|| {
            let object = self
                .g
                .objects
                .get(capability.object)
                .ok_or(status::NO_CAPABILITY)?;
            self.refuse_doomed(capability.object)?;
            self.refuse_closed(d, slot)?;
            self.refuse_dying(e)?;
            let pages = object.page_count();
            let address = usize::try_from(address).map_err(|_| status::BAD_ADDRESS)?;
            let end = pages
                .checked_mul(PAGE)
                .and_then(|length| address.checked_add(length))
                .ok_or(status::BAD_ADDRESS)?;
            if address % PAGE != 0 || address < USER_BASE || end > USER_END {
                return Err(status::BAD_ADDRESS);
            }
            // Device registers are mapped uncached, and are never executable: the
            // capability has no execute right to ask for.
            let kind = if matches!(object, Object::DeviceMemory { .. }) {
                if asked & rights::WRITE != 0 {
                    Access::Device
                } else {
                    Access::DeviceReadOnly
                }
            } else if asked & rights::WRITE != 0 {
                Access::Data
            } else if asked & rights::EXECUTE != 0 {
                Access::Code
            } else {
                Access::ReadOnly
            };
            Ok((address, kind))
        })();
        let (address, kind) = match checked {
            Ok(checked) => checked,
            Err(status) => return Ok(Err(status)),
        };
        let place = slot_place(d, slot as usize);
        let bond = if d == e {
            Bond::Own(place)
        } else {
            Bond::Derived(place)
        };
        self.map_begin(t, e, (slot, capability), address, kind, bond, notice)
    }

    /// A new capability for the object of the one in `slot`, with the rights
    /// it has and are in `keep`, and `badge` if that is not zero; zero keeps
    /// the badge it has. It is the source's child, so revoking the source
    /// revokes it. A badge is set once: giving one to a capability that has
    /// one is not permitted.
    fn derive_capability(
        &mut self,
        d: usize,
        slot: u64,
        keep: Rights,
        badge: u64,
        destination: u64,
    ) -> Reply {
        let source = self.tables[d].get(slot).map_err(status_of)?;
        // A reply object cannot be derived, whatever the destination.
        let destination = if source.kind == Kind::Reply {
            None
        } else {
            Some(self.tables[d].check_free(destination).map_err(status_of)?)
        };
        let capability = self.derived(d, slot, keep, badge)?;
        let destination = destination.expect("a reply was refused by `derived`");
        self.g.objects.hold(capability.object);
        // The destination is free (checked above): the insertion cannot fail.
        self.note_received(&capability);
        let parent = slot_place(d, slot as usize);
        self.install_at(d, destination, capability, Some(parent))?;
        self.note_ports(d, capability.kind);
        DONE
    }

    /// A child of the capability in `slot` of domain `d`, with the rights it
    /// has that are in `keep`, and `badge` if that is not zero: what `DERIVE`
    /// and `DOMAIN_GIVE` put in a table. It is not yet counted anywhere.
    fn derived(&mut self, d: usize, slot: u64, keep: Rights, badge: u64) -> Result<Capability, u64> {
        let source = self.tables[d].get(slot).map_err(status_of)?;
        if source.kind == Kind::Dead {
            return Err(status::GONE);
        }
        // A reply cannot be derived, so cannot be revoked apart from its object.
        if source.kind == Kind::Reply {
            return Err(status::NOT_PERMITTED);
        }
        self.refuse_closed(d, slot)?;
        // An id taken for a capability that is refused is never used.
        source
            .derive_badged(self.s.next_id(), keep, badge)
            .ok_or(status::NOT_PERMITTED)
    }

    /// Charges `budget` for `cost` pages, then creates the object `make`
    /// returns, in a chunk the budget paid for. Everything is undone on failure.
    fn create_charged(
        &mut self,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<H>>,
    ) -> Result<Handle, u64> {
        self.g.objects
            .create_charged(budget, cost, make)
            .map_err(|ChargeError::NoMemory| status::NO_MEMORY)
    }


    /// Counts `capability`, about to be put in a table, if it lets its holder
    /// receive from an endpoint.
    ///
    /// A `DESTROY` closes an endpoint in its first step and may take more to
    /// come to its capabilities: those that receive can be copied until then,
    /// and the copies are made dead with them. The endpoint stays closed.
    ///
    /// Otherwise an endpoint that is closed has no capability with `RECEIVE`,
    /// and cannot get one: the only ways to make a capability are `CREATE` (a new
    /// object, never closed), `DERIVE` and transfer (a child has at most its
    /// parent's rights, and every ancestor of a capability with `RECEIVE` has
    /// it too, so some capability with it must exist), and boot code, which
    /// names objects it has just made. The assertion states this.
    fn note_received(&mut self, capability: &Capability) {
        if capability.kind != Kind::Endpoint || capability.rights & rights::RECEIVE == 0 {
            return;
        }
        self.g.note_received(capability);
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
        let before = self.g.receivers[slot].fetch_sub(1, Relaxed);
        assert!(before > 0, "a capability with RECEIVE was counted");
        if before > 1 {
            return;
        }
        self.shut_endpoint(capability.slot);
        // Pager children were closed before this was let go (`pagers_block`).
        debug_assert!(self.g.ring_head(capability.slot, PAGERS).is_none());
    }

    /// Closes the endpoint in `slot`, which nobody can receive from any more:
    /// whoever is queued there is told. Closing it again finds nobody.
    fn shut_endpoint(&mut self, slot: Slot) {
        self.g.closed[usize::from(slot)].store(true, Relaxed);
        let mut endpoint = self.s.endpoint(slot);
        assert!(
            endpoint.receivers_idle(),
            "a receiver waits at an endpoint that nobody can receive from"
        );
        endpoint.close();
        // Whoever waits for a receiver wakes at once; a wake-up for an older
        // wait cannot reach them, as they are taken from the queue their wait
        // (and its epoch) is in, under the endpoint's lock, as `cancel` does.
        while let Some((sender, _)) = endpoint.take_sender(&self.s.threads) {
            if self.s.thread(sender).fault.is_some() {
                // A fault queued here has lost its handler.
                self.s.ended(sender, &How::Quiet);
                self.g.pending[sender] = Some(Pending::Redeliver);
            } else {
                self.s.ended(sender, &How::Wake(short([status::GONE, 0, 0, 0])));
            }
        }
    }

    /// The reply object goes: a server that waits to receive with it is told,
    /// as is a caller waiting for it to answer.
    fn drop_reply(&mut self, slot: Slot) {
        let waiter = match self.s.reply_object(slot).state() {
            ReplyState::Idle => return,
            ReplyState::Armed(thread) | ReplyState::Bound(thread) => thread,
        };
        // A faulted thread whose answer can no longer come ends.
        if self.s.thread(waiter).fault.is_some() {
            self.s
                .cancel(waiter, None, Filter::Reply(slot), &How::Quiet);
            self.g.pending[waiter] = Some(Pending::EndThread);
            return;
        }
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
        // The last reference frees the object, and what it frees may be memory
        // just unmapped: no core may still reach it.
        if self.g.objects.references(object) == 1 {
            self.flush_shootdowns();
        }
        let ipc = self.g.objects.get(object).map(Object::ipc);
        let bound = self.g.objects.get(object).and_then(Object::bound_thread);
        let admitted = self.admission_of(object);
        let handle = self.g.objects.reclaim(object);
        let mut queued = None;
        let gone = self.g.objects.release_noting(None, handle, &mut queued);
        if queued.is_some() {
            self.g.queued = queued;
        }
        if gone {
            // Its last capability is gone: its thread is best-effort again.
            let resume = bound.and_then(|thread| self.unbind(thread, object));
            // And its core and its payer's share are free of it, at its
            // zero-lag time.
            self.drop_admission(admitted, resume);
            if let Some(ipc) = ipc {
                self.free_slot(ipc);
            }
        }
    }
}
