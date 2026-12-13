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
//! one's stay in its `Process`.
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
use crate::cap::{self, Capability, ObjectId, Rights, rights};
use crate::elf;
use crate::frames::PageList;
use crate::ipc::{CAPS, Endpoint, Notification, Parcel, Reply as ReplyObject, ReplyState, Threads};
use crate::mm::{Kind, PAGE};
use crate::object::{ChargeError, Object, Objects};
use crate::space::{AddressSpace, MapError, USER_BASE, USER_END};
use crate::timer::NEVER;

pub const MAX_PROCESSES: usize = 16;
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
    /// It waits, or it is gone.
    Stop,
}

/// Prints `Host::exit_detail`, so it can sit in a log line.
struct ExitDetail<H>(usize, PhantomData<H>);

impl<H: Host> fmt::Display for ExitDetail<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        H::exit_detail(self.0, f)
    }
}

/// System calls: a number, up to eight arguments, and up to eight results, the
/// first of which is a status. A call ignores the arguments it does not take,
/// and the results it does not give are zero. They must match the `user`
/// crate.
pub mod call {
    /// (address, length)
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    /// Retired: the numbers 2 and 3 were the one-word `SEND` and `RECEIVE`.
    pub const RETIRED: [u64; 2] = [2, 3];
    /// (notification)
    pub const SIGNAL: u64 = 4;
    /// (notification, mask: 0 for every bit, -, deadline: the time to give up,
    /// in nanoseconds on the clock; 0 does not wait, `NEVER` waits for ever)
    /// -> bits
    pub const WAIT: u64 = 5;
    /// (memory, address)
    pub const MAP: u64 = 6;
    /// (slot) -> how many capabilities were deleted
    pub const REVOKE: u64 = 7;
    /// (budget, pages) -> slot: a new memory object, readable and writable,
    /// paid for by the budget.
    pub const ALLOCATE: u64 = 8;
    /// (budget, pages) -> slot: a new budget holding pages taken from this one.
    pub const SPLIT: u64 = 9;
    /// (budget, kind: 0 endpoint, 1 notification) -> slot
    pub const CREATE: u64 = 10;
    /// (slot): drops that capability, and what was mapped through it.
    pub const DELETE: u64 = 11;
    /// (slot, rights to keep, badge: 0 keeps the source's) -> slot: a new
    /// capability for the same object, with fewer rights, and a badge if the
    /// source has none.
    pub const DERIVE: u64 = 12;
    /// () -> nanoseconds on the monotonic clock
    pub const CLOCK: u64 = 13;
    /// (endpoint | accept << 32, info, slots, deadline, m0..m3) -> (info,
    /// slots, -, -, m0..m3) of the reply. Sends, then waits for the answer,
    /// both until the deadline.
    pub const CALL: u64 = 14;
    /// As `CALL`, and returns only a status: waits only for a receiver.
    pub const SEND: u64 = 15;
    /// (endpoint | reply << 16 | accept << 32, -, -, deadline) -> (info,
    /// slots, badge, m0..m3 at r4..r7)
    pub const RECEIVE: u64 = 16;
    /// (reply, info, slots, -, m0..m3): answers the caller bound to the reply.
    pub const REPLY: u64 = 17;
    /// `REPLY` then `RECEIVE`, with the arguments of both, in one call.
    pub const REPLY_RECEIVE: u64 = 18;
}

/// The bits of a message's info word: the label below, flags above.
pub mod info {
    pub const LABEL: u64 = 0xffff_ffff;
    /// Sent: the capabilities leave the sender's table instead of being derived.
    pub const MOVE: u64 = 1 << 32;
    /// Received: a reply is expected, through the reply object.
    pub const CALLED: u64 = 1 << 33;
    /// Received by `REPLY_RECEIVE`: the reply found no caller.
    pub const REPLY_LOST: u64 = 1 << 34;
}

pub mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
    /// The object or capability went away.
    pub const GONE: u64 = 4;
    pub const FULL: u64 = 5;
    pub const NO_MEMORY: u64 = 6;
    pub const INVALID: u64 = 7;
    /// The deadline came before what the call waited for.
    pub const TIMED_OUT: u64 = 8;
    /// The receiver of a message cannot take its capabilities: too many for
    /// its `accept`, or no room in its table. The receiver is unaffected.
    pub const REFUSED: u64 = 9;
}

/// No capability, in the slot field of a call that takes one slot.
pub const NONE: u64 = u64::MAX;
/// No capability, in one of the four 16-bit fields of a message's slots word.
pub const NO_SLOT: u64 = 0xffff;
/// The slots word of a message with no capabilities.
pub const NO_SLOTS: u64 = u64::MAX;
/// The most capabilities a receiver may say it takes.
pub const MAX_ACCEPT: u64 = CAPS as u64;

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

impl State {
    /// The object whose loss, with the last capability to it, ends the wait.
    fn object(self) -> Option<ObjectId> {
        match self {
            State::Ready | State::Calling(_) => None,
            State::Receiving(object) | State::Waiting(object) | State::Sending(object) => {
                Some(object)
            }
        }
    }
}

/// Shared memory mapped through a capability, removed when it is deleted.
#[derive(Clone, Copy)]
pub struct Mapping {
    pub address: usize,
    pub pages: usize,
    pub object: ObjectId,
    pub capability: u64,
}

pub struct Process<H: Host> {
    pub name: &'static str,
    /// Pays for its address space; holds a reference.
    pub budget: ObjectId,
    /// How much of the budget its address space uses.
    pub charged: usize,
    pub space: AddressSpace<H>,
    /// Here while it is blocked, or while the kernel handles its system call;
    /// in a queue or on a core while it is runnable.
    context: Option<H::Context>,
    /// The core it last ran on, whose queue it goes back to when woken.
    last_core: usize,
    pub capabilities: cap::Table,
    pub mappings: [Option<Mapping>; MAX_MAPPINGS],
    pub state: State,
    /// Whether it waits with a deadline, which will wake it.
    timed: bool,
    /// While it waits to receive: the reply object it is armed with.
    armed: Option<ObjectId>,
    /// While it waits to receive: flags for what it will receive, as when
    /// the reply that came with the call found no caller.
    flags: u64,
}

fn is_endpoint<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Endpoint(_))
}

fn is_budget<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Budget { .. })
}

fn is_notification<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Notification(_))
}

fn is_reply<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Reply(_))
}

fn is_memory<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Memory { .. })
}

pub struct Scheduler<H: Host> {
    pub processes: [Option<Process<H>>; MAX_PROCESSES],
    pub objects: Objects<H>,
    /// Who waits on which endpoint or notification; see `ipc`.
    threads: Threads<MAX_PROCESSES>,
    last_id: u64,
    /// How many cores take work, for spreading new processes.
    cores: usize,
    /// The process whose system call is being handled.
    current: Option<usize>,
    /// Set while every process is being ended: none is queued again, since
    /// its address space is about to be freed.
    ending_all: bool,
}

impl<H: Host> Default for Scheduler<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: Host> Scheduler<H> {
    /// Constant, so the scheduler, which is large, can be a static: built on
    /// the stack, it would overflow it.
    pub const fn new() -> Self {
        Scheduler {
            processes: [const { None }; MAX_PROCESSES],
            objects: Objects::new(),
            threads: Threads::new(),
            last_id: 0,
            cores: 1,
            current: None,
            ending_all: false,
        }
    }

    /// Spreads new processes over the first `cores` cores' queues.
    pub fn set_cores(&mut self, cores: usize) {
        self.cores = cores.clamp(1, H::MAX_CORES);
    }

    /// Ends every process, for a reason. One ended may wake another, which
    /// must not be queued, as it is ended next.
    pub fn end_all(&mut self, why: fmt::Arguments) {
        self.ending_all = true;
        for i in 0..MAX_PROCESSES {
            if self.processes[i].is_some() {
                self.end(i, format_args!("{why}"));
            }
        }
        self.ending_all = false;
    }

    /// Ends every process and destroys every object, in place.
    pub fn clear(&mut self) {
        for process in &mut self.processes {
            *process = None;
        }
        self.objects.clear();
    }

    /// The kernel's own object, made at boot; running out of memory then is fatal.
    pub fn create(&mut self, object: Object<H>) -> ObjectId {
        self.objects
            .create(object)
            .expect("too many kernel objects")
    }

    fn new_capability(
        &mut self,
        object: ObjectId,
        rights: Rights,
        parent: Option<u64>,
    ) -> Capability {
        self.objects.acquire(object);
        self.last_id += 1;
        Capability {
            object,
            rights,
            id: self.last_id,
            parent,
            badge: 0,
        }
    }

    /// Loads `image`, gives it `capabilities` in its first slots and `budget`
    /// in `BUDGET_SLOT`, and makes it ready to start with `argument` in its
    /// first argument register. The budget pays for its address space.
    pub fn spawn(
        &mut self,
        name: &'static str,
        image: &[u8],
        argument: usize,
        capabilities: &[(ObjectId, Rights)],
        budget: ObjectId,
    ) -> Result<(), &'static str> {
        let index = self
            .processes
            .iter()
            .position(Option::is_none)
            .ok_or("too many processes")?;
        if capabilities.len() >= BUDGET_SLOT {
            return Err("too many capabilities");
        }
        if !matches!(self.objects.get(budget), Some(Object::Budget { .. })) {
            return Err("not a budget");
        }
        let mut space = AddressSpace::new().ok_or("out of memory")?;
        space.set_limit(self.objects.left(budget));
        let entry = elf::load(image, &mut space)?;
        for i in 1..=STACK_PAGES {
            space
                .map(STACK_TOP - i * PAGE, Kind::Data, |_| {})
                .ok_or("out of memory or over its budget")?;
        }
        let charged = space.frame_count();
        if !self.objects.charge(budget, charged) {
            return Err("over its budget");
        }
        let mut table = cap::Table::new();
        for &(object, rights) in capabilities {
            let capability = self.new_capability(object, rights, None);
            table.insert(capability).expect("checked above");
        }
        let capability = self.new_capability(budget, rights::SPEND, None);
        table
            .insert_at(BUDGET_SLOT, capability)
            .expect("checked above");
        self.objects.acquire(budget);
        let root = space.root();
        let core = index % self.cores;
        self.processes[index] = Some(Process {
            name,
            budget,
            charged,
            space,
            context: None,
            last_core: core,
            capabilities: table,
            mappings: [None; MAX_MAPPINGS],
            state: State::Ready,
            timed: false,
            armed: None,
            flags: 0,
        });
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

    /// Handles what brought process `i` back to the kernel on `core`.
    pub fn finish(
        &mut self,
        i: usize,
        context: H::Context,
        event: Event<H::Fault>,
        core: usize,
    ) -> After<H::Context> {
        let process = self.process(i);
        process.context = Some(context);
        process.last_core = core;
        self.current = Some(i);
        match event {
            Event::Fault(fault) => self.end(i, format_args!("killed: {fault:x?}")),
            Event::Syscall { number, args } => self.syscall(i, number, args),
        }
        self.current = None;
        match &mut self.processes[i] {
            Some(process) if matches!(process.state, State::Ready) => {
                After::Continue(process.context.take().expect("its context is here"))
            }
            _ => After::Stop,
        }
    }

    /// Makes sure no core can still reach pages just unmapped from process
    /// `p`; see `Shootdown`.
    fn shootdown(&self, p: usize) {
        H::unmapped(p, self.current);
    }

    fn process(&mut self, i: usize) -> &mut Process<H> {
        self.processes[i].as_mut().expect("no such process")
    }

    /// Sets the results of process `i`'s system call.
    fn answer(&mut self, i: usize, values: Results) {
        let context = self
            .process(i)
            .context
            .as_mut()
            .expect("process is running");
        H::set_result(context, values);
    }

    /// Makes blocked process `i` runnable, with `values` as its system call's
    /// result, on the queue of the core it last ran on.
    fn wake(&mut self, i: usize, values: Results) {
        let process = self.process(i);
        process.state = State::Ready;
        process.timed = false;
        self.answer(i, values);
        if self.current == Some(i) || self.ending_all {
            // Its own core runs on with it, or it is about to be ended.
            return;
        }
        let process = self.process(i);
        let context = process
            .context
            .take()
            .expect("a blocked process has its context");
        let run = Run {
            index: i,
            root: process.space.root(),
            context,
        };
        H::enqueue(process.last_core, run);
    }

    /// Ends process `i`: deletes its capabilities, frees its address space and
    /// gives its budget back what it used.
    pub fn end(&mut self, i: usize, why: fmt::Arguments) {
        // A process that waits leaves what it waits in, and lets go of the
        // reply object it is armed or bound with, so that a server can use
        // that again. Nobody wakes it: it is ending.
        if self.processes[i]
            .as_ref()
            .is_some_and(|p| p.state != State::Ready)
        {
            self.stop_waiting(i);
            let process = self.process(i);
            process.state = State::Ready;
            process.timed = false;
        }
        for slot in 0..cap::SLOTS {
            self.delete_capability(i, slot);
        }
        if self.current == Some(i) {
            // Its tables are active here, and are about to be freed.
            H::deactivate_paging();
        }
        if let Some(process) = self.processes[i].take() {
            H::log(format_args!("{} {why}", process.name));
            let (budget, charged) = (process.budget, process.charged);
            // Frees its address space.
            drop(process);
            self.objects.refund(budget, charged);
            self.objects.release(budget);
        }
    }

    pub fn syscall(&mut self, i: usize, number: u64, args: [u64; WORDS]) {
        let [a, b, c, d, ..] = args;
        let reply = match number {
            call::WRITE => self.write(i, a, b),
            call::EXIT => {
                return self.end(
                    i,
                    format_args!("exited, {}", ExitDetail::<H>(i, PhantomData)),
                );
            }
            call::CALL => self.send(i, args, true),
            call::SEND => self.send(i, args, false),
            call::RECEIVE => self.receive(i, a, d),
            call::REPLY => self.reply(i, args),
            call::REPLY_RECEIVE => self.reply_receive(i, args),
            call::SIGNAL => self.signal(i, a),
            call::WAIT => self.wait(i, a, b, d),
            call::MAP => self.map(i, a, b),
            call::REVOKE => self.revoke(i, a),
            call::ALLOCATE => self.allocate(i, a, b),
            call::SPLIT => self.split(i, a, b),
            call::CREATE => self.create_object(i, a, b),
            call::DELETE => self.delete(i, a),
            call::DERIVE => self.derive_capability(i, a, b, c),
            call::CLOCK => Ok(Some(short([status::OK, H::now(), 0, 0]))),
            _ => return self.end(i, format_args!("killed: no system call {number}")),
        };
        match reply {
            Ok(Some(values)) => self.answer(i, values),
            Ok(None) => {}
            Err(status) => self.answer(i, short([status, 0, 0, 0])),
        }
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
        let process = self.processes[i].as_ref().expect("no such process");
        let capability = process.capabilities.get(slot).map_err(status_of)?;
        if !self.objects.get(capability.object).is_some_and(kind) {
            return Err(status::NO_CAPABILITY);
        }
        if capability.rights & needed != needed {
            return Err(status::NOT_PERMITTED);
        }
        Ok(capability)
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

    /// `CALL` and `SEND`: `args` are the endpoint (low 16 bits; a call also
    /// takes how many capabilities it will accept in the reply, from bit 32),
    /// info, slots, deadline and four words.
    fn send(&mut self, i: usize, args: [u64; WORDS], call: bool) -> Reply {
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let sending = self.capability(i, target & 0xffff, rights::SEND, is_endpoint::<H>)?;
        let accept = (target >> 32) & 0xffff;
        if call && accept > MAX_ACCEPT {
            return Err(status::INVALID);
        }
        let parcel = self.parcel(
            i,
            sending.rights & rights::GRANT != 0,
            [info, slots, w0, w1, w2, w3],
            sending.badge,
            call.then_some(accept as u8),
        )?;
        let endpoint = sending.object;
        let expired = deadline != NEVER && deadline <= H::now();
        // A call that is already late is not made: no answer could come in time.
        if call && expired {
            return Err(status::TIMED_OUT);
        }
        let (queue, threads) = self.endpoint(endpoint);
        if let Some(receiver) = queue.receiver(threads) {
            let reply = self
                .process(receiver)
                .armed
                .expect("a waiting receiver is armed");
            // If it cannot take the capabilities it keeps waiting.
            let taking = self.reply_object(reply).accept();
            self.can_take(i, receiver, taking, &parcel.transfers)?;
            let (queue, threads) = self.endpoint(endpoint);
            queue.take_receiver(threads);
            let landed = self.transfer(i, receiver, &parcel);
            self.process(receiver).armed = None;
            let mut flags = core::mem::take(&mut self.process(receiver).flags);
            if call {
                flags |= info::CALLED;
                self.reply_object(reply).bind(i, parcel.accept);
            } else {
                self.reply_object(reply).clear();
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
            let epoch = self.threads.begin_hold(i);
            self.process(i).state = State::Calling(reply);
            self.set_deadline(i, epoch, deadline);
            return Ok(None);
        }
        // `deadline` 0 delivers only to a receiver that already waits.
        if expired {
            return Err(status::TIMED_OUT);
        }
        let (queue, threads) = self.endpoint(endpoint);
        let epoch = queue.queue_sender(threads, i, parcel);
        self.process(i).state = State::Sending(endpoint);
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// Wakes `i` at `deadline`, if it is one: `epoch` is the wait it ends.
    fn set_deadline(&mut self, i: usize, epoch: u64, deadline: u64) {
        if deadline != NEVER {
            let process = self.process(i);
            process.timed = true;
            H::deadline(process.last_core, i, epoch, deadline);
        }
    }

    /// The message a call sends, checked: `words` are info, slots and the four
    /// data words. `call` is the number of capabilities the reply may carry,
    /// for a call.
    fn parcel(
        &mut self,
        i: usize,
        grant: bool,
        [info, slots, w0, w1, w2, w3]: [u64; 6],
        badge: u64,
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
            let capability = self.process(i).capabilities.get(slot).map_err(status_of)?;
            // A reply goes where it is sent, and leaves where it was.
            let is_reply = self
                .objects
                .get(capability.object)
                .is_some_and(is_reply::<H>);
            if is_reply && !moving {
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
            badge,
            call: call.is_some(),
            accept: call.unwrap_or(0),
        })
    }

    /// The reply object `id`, which the caller has checked is one.
    fn reply_object(&mut self, id: ObjectId) -> &mut ReplyObject {
        match self.objects.get_mut(id) {
            Some(Object::Reply(reply)) => reply,
            _ => unreachable!("checked to be a reply"),
        }
    }

    /// The endpoint, reply object and number of capabilities a receiving call
    /// names in its first word.
    fn receiving(&self, i: usize, target: u64) -> Result<(ObjectId, u64, ObjectId, u8), u64> {
        let endpoint = self.capability(i, target & 0xffff, rights::RECEIVE, is_endpoint::<H>)?;
        let slot = (target >> 16) & 0xffff;
        let reply = self.capability(i, slot, 0, is_reply::<H>)?;
        let accept = (target >> 32) & 0xffff;
        if accept > MAX_ACCEPT {
            return Err(status::INVALID);
        }
        Ok((endpoint.object, slot, reply.object, accept as u8))
    }

    fn receive(&mut self, i: usize, target: u64, deadline: u64) -> Reply {
        let (endpoint, _, reply, accept) = self.receiving(i, target)?;
        if self.reply_object(reply).state() != ReplyState::Idle {
            return Err(status::INVALID);
        }
        self.receive_on(i, endpoint, reply, accept, deadline, 0)
    }

    /// Takes the sender or caller that has waited longest, or waits for one
    /// until `deadline`, armed with `reply`. `lost` is a flag to set in what
    /// it receives.
    fn receive_on(
        &mut self,
        i: usize,
        endpoint: ObjectId,
        reply: ObjectId,
        accept: u8,
        deadline: u64,
        lost: u64,
    ) -> Reply {
        // Longest waiting first; one whose capabilities cannot be taken is
        // told so, and the next is tried.
        loop {
            let (queue, threads) = self.endpoint(endpoint);
            let Some((sender, parcel)) = queue.take_sender(threads) else {
                break;
            };
            match self.can_take(sender, i, accept, &parcel.transfers) {
                Ok(()) => {
                    let landed = self.transfer(sender, i, &parcel);
                    let mut flags = lost;
                    if parcel.call {
                        // It waits on, for the answer, in the same wait.
                        self.threads.hold(sender);
                        self.process(sender).state = State::Calling(reply);
                        self.reply_object(reply).bind(sender, parcel.accept);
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
                Err(status) => self.wake(sender, short([status, 0, 0, 0])),
            }
        }
        // `deadline` 0 takes only what is there.
        if deadline != NEVER && deadline <= H::now() {
            return Err(status::TIMED_OUT);
        }
        let (queue, threads) = self.endpoint(endpoint);
        let epoch = queue.queue_receiver(threads, i);
        self.reply_object(reply).arm(i, accept);
        let process = self.process(i);
        process.state = State::Receiving(endpoint);
        process.armed = Some(reply);
        process.flags = lost;
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// `REPLY`: answers the caller bound to the reply object in `w0`.
    fn reply(&mut self, i: usize, args: [u64; WORDS]) -> Reply {
        let [slot, info, slots, _, w0, w1, w2, w3] = args;
        let reply = self.capability(i, slot, 0, is_reply::<H>)?.object;
        let answer = self.parcel(i, true, [info, slots, w0, w1, w2, w3], 0, None)?;
        if self.answer_caller(i, reply, &answer)? {
            DONE
        } else {
            Err(status::GONE)
        }
    }

    /// `REPLY_RECEIVE`: answers the caller bound to the reply object, if
    /// there is one, and receives with it. Everything it checks is checked
    /// before it does either.
    fn reply_receive(&mut self, i: usize, args: [u64; WORDS]) -> Reply {
        let [target, info, slots, deadline, w0, w1, w2, w3] = args;
        let (endpoint, _, reply, accept) = self.receiving(i, target)?;
        if matches!(self.reply_object(reply).state(), ReplyState::Armed(_)) {
            return Err(status::INVALID);
        }
        let answer = self.parcel(i, true, [info, slots, w0, w1, w2, w3], 0, None)?;
        let lost = if self.answer_caller(i, reply, &answer)? {
            0
        } else {
            info::REPLY_LOST
        };
        self.receive_on(i, endpoint, reply, accept, deadline, lost)
    }

    /// Gives the caller bound to `reply` the answer `answer`, from `i`, and
    /// wakes it. False if there is none, as when its deadline passed. A caller
    /// that cannot take what the answer carries keeps waiting, and the
    /// answerer is told `REFUSED`.
    fn answer_caller(&mut self, i: usize, reply: ObjectId, answer: &Parcel) -> Result<bool, u64> {
        let ReplyState::Bound(caller) = self.reply_object(reply).state() else {
            return Ok(false);
        };
        let taking = self.reply_object(reply).accept();
        self.can_take(i, caller, taking, &answer.transfers)?;
        let landed = self.transfer(i, caller, answer);
        self.threads.release_hold(caller);
        self.reply_object(reply).clear();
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

    /// The queues of the endpoint `id`, which the caller has checked is one,
    /// with the links of the threads in them.
    fn endpoint(&mut self, id: ObjectId) -> (&mut Endpoint, &mut Threads<MAX_PROCESSES>) {
        match self.objects.get_mut(id) {
            Some(Object::Endpoint(endpoint)) => (endpoint, &mut self.threads),
            _ => unreachable!("checked to be an endpoint"),
        }
    }

    /// The bits and waiters of the notification `id`, which the caller has
    /// checked is one, with the links of the threads in them.
    fn notification(&mut self, id: ObjectId) -> (&mut Notification, &mut Threads<MAX_PROCESSES>) {
        match self.objects.get_mut(id) {
            Some(Object::Notification(notification)) => (notification, &mut self.threads),
            _ => unreachable!("checked to be a notification"),
        }
    }

    /// Whether process `to`, which will take `accept` capabilities, can be
    /// given the ones in `transfers` from process `from`: `REFUSED` if not,
    /// and `GONE` or `NO_CAPABILITY` if one is not what it was when the send
    /// began. Nothing is changed.
    fn can_take(
        &mut self,
        from: usize,
        to: usize,
        accept: u8,
        transfers: &[Option<Transfer>; CAPS],
    ) -> Result<(), u64> {
        for transfer in transfers.iter().flatten() {
            let source = self
                .process(from)
                .capabilities
                .get(transfer.slot)
                .map_err(status_of)?;
            if source.id != transfer.id {
                return Err(status::GONE);
            }
        }
        let count = transfers.iter().flatten().count();
        if count > usize::from(accept) || self.process(to).capabilities.free_slots() < count {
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
            let source = self
                .process(from)
                .capabilities
                .get(transfer.slot)
                .expect("checked by can_take");
            let capability = if moving {
                self.unmap_through(from, source.id);
                self.process(from)
                    .capabilities
                    .remove(transfer.slot as usize);
                source
            } else {
                self.objects.acquire(source.object);
                self.last_id += 1;
                source.derive(self.last_id, transfer.rights)
            };
            let slot = self
                .process(to)
                .capabilities
                .insert(capability)
                .expect("checked by can_take");
            landed[k] = Some(slot as u64);
        }
        pack_slots(landed)
    }

    fn signal(&mut self, i: usize, slot: u64) -> Reply {
        let signalling = self.capability(i, slot, rights::SIGNAL, is_notification::<H>)?;
        let object = signalling.object;
        let (notification, _) = self.notification(object);
        // Without a badge, bit 0.
        notification.signal(signalling.badge.max(1));
        while let Some((waiter, bits)) = {
            let (notification, threads) = self.notification(object);
            notification.next_waiter(threads)
        } {
            self.wake(waiter, short([status::OK, bits, 0, 0]));
        }
        DONE
    }

    /// Collects the bits of `mask` (all, if it is zero) that are set, or
    /// waits for one until `deadline`.
    fn wait(&mut self, i: usize, slot: u64, mask: u64, deadline: u64) -> Reply {
        let object = self
            .capability(i, slot, rights::WAIT, is_notification::<H>)?
            .object;
        let (notification, threads) = self.notification(object);
        let bits = notification.take(mask);
        if bits != 0 {
            return Ok(Some(short([status::OK, bits, 0, 0])));
        }
        // A deadline already past means not to wait.
        if deadline != NEVER && deadline <= H::now() {
            return Err(status::TIMED_OUT);
        }
        let epoch = notification.queue_waiter(threads, i, mask);
        let process = self.process(i);
        process.state = State::Waiting(object);
        self.set_deadline(i, epoch, deadline);
        Ok(None)
    }

    /// The deadline of the wait numbered `epoch` of process `i` has come:
    /// wakes it with `TIMED_OUT`, unless it has been woken since, or is
    /// waiting again, or is another process, which the epoch says.
    pub fn timeout(&mut self, i: usize, epoch: u64) {
        if self.processes[i].is_none() || !self.threads.is_waiting(i, epoch) {
            return;
        }
        self.stop_waiting(i);
        self.wake(i, short([status::TIMED_OUT, 0, 0, 0]));
    }

    /// Checks that what processes wait in and what reply objects say agree:
    /// a process that receives is the one its reply object is armed with, a
    /// caller that waits is the one it is bound to, and the reverse. Panics
    /// if not. For tests.
    pub fn check_waits(&self) {
        for (i, process) in self.processes.iter().enumerate() {
            let Some(process) = process else { continue };
            let state = |reply: ObjectId| match self.objects.get(reply) {
                Some(Object::Reply(reply)) => reply.state(),
                _ => panic!("a wait names an object that is not a reply"),
            };
            match process.state {
                State::Receiving(_) => {
                    let reply = process.armed.expect("a receiver is armed");
                    assert_eq!(state(reply), ReplyState::Armed(i));
                    assert!(self.threads.is_queued(i));
                }
                State::Calling(reply) => {
                    assert_eq!(state(reply), ReplyState::Bound(i));
                    assert!(self.threads.is_queued(i));
                    assert!(process.armed.is_none());
                }
                State::Ready => {
                    assert!(process.armed.is_none(), "a running process is not armed");
                    assert_eq!(process.flags, 0);
                    assert!(!self.threads.is_queued(i));
                }
                State::Sending(_) | State::Waiting(_) => {
                    assert!(process.armed.is_none());
                    assert!(self.threads.is_queued(i));
                }
            }
        }
        for (p, _, capability) in self.capabilities() {
            let Some(Object::Reply(reply)) = self.objects.get(capability.object) else {
                continue;
            };
            match reply.state() {
                ReplyState::Idle => {}
                ReplyState::Armed(t) => {
                    let process = self.processes[t].as_ref().expect("an armed receiver");
                    assert_eq!(process.armed, Some(capability.object), "held by {p}");
                }
                ReplyState::Bound(t) => {
                    let process = self.processes[t].as_ref().expect("a bound caller");
                    assert_eq!(process.state, State::Calling(capability.object));
                }
            }
        }
    }

    /// Whether some process waits for a deadline, so that it will be woken
    /// though nothing is running and nothing is runnable.
    pub fn has_deadlines(&self) -> bool {
        self.processes.iter().flatten().any(|p| p.timed)
    }

    /// Maps every page of a memory object, writable only with the write right.
    fn map(&mut self, i: usize, slot: u64, address: u64) -> Reply {
        let capability = self.capability(i, slot, rights::READ, is_memory::<H>)?;
        let object = self
            .objects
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
            Kind::Data
        } else {
            Kind::ReadOnly
        };

        let budget = self.processes[i].as_ref().expect("no such process").budget;
        let left = self.objects.left(budget);
        let process = self.processes[i].as_mut().expect("no such process");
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
        assert!(self.objects.charge(budget, used), "budget overdrawn");
        if let Some(status) = failed {
            return Err(status);
        }
        let process = self.processes[i].as_mut().expect("no such process");
        process.mappings[free] = Some(Mapping {
            address,
            pages,
            object: capability.object,
            capability: capability.id,
        });
        self.objects.acquire(capability.object);
        DONE
    }

    /// Creates a memory object of `pages` pages, paid for by the budget in
    /// `slot`, and gives it a capability with the read and write rights.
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
        let slot = self
            .process(i)
            .capabilities
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// A new endpoint, notification or reply object, paid for by the budget in
    /// `slot`: it costs no pages of its own, only its share of a chunk. A
    /// reply object's capability has no rights: it is held, not derived.
    fn create_object(&mut self, i: usize, slot: u64, kind: u64) -> Reply {
        let budget = self
            .capability(i, slot, rights::SPEND, is_budget::<H>)?
            .object;
        let (object, rights) = match kind {
            0 => (
                Object::endpoint(),
                rights::SEND | rights::RECEIVE | rights::GRANT,
            ),
            1 => (Object::notification(), rights::SIGNAL | rights::WAIT),
            2 => (Object::reply(), 0),
            _ => return Err(status::INVALID),
        };
        let object = self.create_charged(i, budget, 0, |_| Some(object))?;
        let capability = self.new_capability(object, rights, None);
        let slot = self
            .process(i)
            .capabilities
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// A new capability for the object of the one in `slot`, with the rights
    /// it has and are in `keep`, and `badge` if that is not zero; zero keeps
    /// the badge it has. It is the source's child, so revoking the source
    /// revokes it. A badge is set once: giving one to a capability that has
    /// one is not permitted.
    fn derive_capability(&mut self, i: usize, slot: u64, keep: Rights, badge: u64) -> Reply {
        let source = self.process(i).capabilities.get(slot).map_err(status_of)?;
        // A reply cannot be derived, so cannot be revoked apart from its object.
        if self.objects.get(source.object).is_some_and(is_reply::<H>) {
            return Err(status::NOT_PERMITTED);
        }
        if self.process(i).capabilities.is_full() {
            return Err(status::FULL);
        }
        let id = self.last_id + 1;
        let capability = source
            .derive_badged(id, keep, badge)
            .ok_or(status::NOT_PERMITTED)?;
        self.last_id = id;
        self.objects.acquire(source.object);
        let slot = self
            .process(i)
            .capabilities
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some(short([status::OK, slot as u64, 0, 0])))
    }

    /// Drops the capability in `slot`. What was derived from it stays, as if
    /// derived from its parent; the object goes if nothing else refers to it,
    /// and what it was charged goes back to its budget.
    fn delete(&mut self, i: usize, slot: u64) -> Reply {
        self.process(i).capabilities.get(slot).map_err(status_of)?;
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
        let slot = self
            .process(i)
            .capabilities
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
        if self.process(i).capabilities.is_full() {
            return Err(status::FULL);
        }
        self.objects
            .create_charged(budget, cost, make)
            .map_err(|ChargeError::NoMemory| status::NO_MEMORY)
    }

    /// Deletes every capability derived, directly or not, from the one in
    /// `slot`, wherever it is, and every mapping made through them.
    fn revoke(&mut self, i: usize, slot: u64) -> Reply {
        let root = self
            .process(i)
            .capabilities
            .get(slot)
            .map_err(status_of)?
            .id;
        let mut deleted = 0;
        while let Some((p, s)) = self.find_descendant(root) {
            self.delete_capability(p, s);
            deleted += 1;
        }
        Ok(Some(short([status::OK, deleted, 0, 0])))
    }

    fn capabilities(&self) -> impl Iterator<Item = (usize, usize, Capability)> + '_ {
        self.processes.iter().enumerate().flat_map(|(p, process)| {
            process
                .iter()
                .flat_map(move |process| process.capabilities.iter().map(move |(s, c)| (p, s, c)))
        })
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

    fn delete_capability(&mut self, p: usize, slot: usize) {
        let Some(capability) = self.process(p).capabilities.remove(slot) else {
            return;
        };
        self.unmap_through(p, capability.id);
        for process in self.processes.iter_mut().flatten() {
            process
                .capabilities
                .reparent(capability.id, capability.parent);
        }

        // A process waiting on an object it no longer holds would wait forever.
        // It leaves the queue before the object can go: a waiter holds a
        // capability, so the object outlives it until here.
        let process = self.process(p);
        if process.state.object() == Some(capability.object)
            && !process.capabilities.holds(capability.object)
        {
            self.stop_waiting(p);
            self.wake(p, short([status::GONE, 0, 0, 0]));
        }
        // The last capability to a reply object: whoever waits on it, to be
        // armed or answered, will wait for ever.
        if self.objects.references(capability.object) == 1
            && self
                .objects
                .get(capability.object)
                .is_some_and(is_reply::<H>)
        {
            self.drop_reply(capability.object);
        }
        self.release(capability.object);
    }

    /// Removes every mapping process `p` made through the capability `id`.
    fn unmap_through(&mut self, p: usize, id: u64) {
        for k in 0..MAX_MAPPINGS {
            let process = self.process(p);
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
    fn drop_reply(&mut self, reply: ObjectId) {
        let waiter = match self.reply_object(reply).state() {
            ReplyState::Idle => return,
            ReplyState::Armed(thread) | ReplyState::Bound(thread) => thread,
        };
        self.stop_waiting(waiter);
        self.wake(waiter, short([status::GONE, 0, 0, 0]));
    }

    /// Takes process `p`, which waits, out of what it waits in: the queue of
    /// an endpoint or notification, or its place at a reply object, which
    /// then answers no one.
    fn stop_waiting(&mut self, p: usize) {
        match self.process(p).state {
            State::Ready => {}
            State::Sending(object) | State::Receiving(object) => {
                match self.objects.get_mut(object) {
                    Some(Object::Endpoint(endpoint)) => endpoint.remove(&mut self.threads, p),
                    _ => unreachable!("a process sends or receives on an endpoint"),
                };
                self.process(p).flags = 0;
                if let Some(reply) = self.process(p).armed.take() {
                    self.reply_object(reply).clear();
                }
            }
            State::Waiting(object) => {
                match self.objects.get_mut(object) {
                    Some(Object::Notification(notification)) => {
                        notification.remove(&mut self.threads, p)
                    }
                    _ => unreachable!("a process waits on a notification"),
                };
            }
            State::Calling(reply) => {
                self.threads.release_hold(p);
                if let Some(Object::Reply(object)) = self.objects.get_mut(reply) {
                    if object.state() == ReplyState::Bound(p) {
                        object.clear();
                    }
                }
            }
        }
    }

    fn release(&mut self, object: ObjectId) {
        // Nobody waits on an object that goes: a waiter holds a capability to
        // it, so the last one is deleted only after the waiter has left.
        self.objects.release(object);
    }
}
