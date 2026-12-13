//! Processes, their system calls, and a round-robin scheduler shared by every
//! core. Portable.
//!
//! One lock covers all kernel work; programs themselves run on all cores at
//! once. The design's per-core run queues (ARCHITECTURE.md section 8) come later.
//!
//! Capabilities name three kinds of object (see `object.rs`). Endpoints carry a
//! word and, optionally, a capability. Bulk data goes through rings in shared
//! memory with a notification for each direction (`user::channel`), as
//! ARCHITECTURE.md section 9 describes. A capability given away is derived from
//! the giver's, so the giver can revoke it, and every mapping made through it.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};
use core::sync::atomic::AtomicBool;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::arch::{self, Context, Trap};
use crate::cap::{self, Capability, ObjectId, Rights, rights};
use crate::elf;
use crate::frames::PageList;
use crate::mm::{Kind, PAGE};
use crate::object::{Object, Objects};
use crate::space::{AddressSpace, USER_BASE, USER_END};
use crate::sync::SpinLock;

const MAX_PROCESSES: usize = 8;
const MAX_MAPPINGS: usize = 16;
/// Where every process finds a capability to its own budget, which pays for
/// its address space and anything it allocates.
pub const BUDGET_SLOT: usize = cap::SLOTS - 1;
const STACK_PAGES: usize = 4;
const STACK_TOP: usize = USER_BASE + (1 << 30);
const MAX_WRITE: usize = 256;

/// System calls: a number, up to four arguments, and three results, the first
/// of which is a status. They must match the `user` crate.
mod call {
    /// (address, length)
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    /// (endpoint, message, capability slot or NONE, rights to keep)
    pub const SEND: u64 = 2;
    /// (endpoint) -> (message, received slot or NONE)
    pub const RECEIVE: u64 = 3;
    /// (notification)
    pub const SIGNAL: u64 = 4;
    /// (notification) -> bits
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
}

mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
    /// The object or capability went away.
    pub const GONE: u64 = 4;
    pub const FULL: u64 = 5;
    pub const NO_MEMORY: u64 = 6;
    pub const INVALID: u64 = 7;
}

/// No capability, in SEND's and RECEIVE's slot fields.
const NONE: u64 = u64::MAX;

fn status_of(error: cap::Error) -> u64 {
    match error {
        cap::Error::NoCapability => status::NO_CAPABILITY,
        cap::Error::Full => status::FULL,
    }
}

/// Results now, or `None` if the caller now waits and is answered later.
type Reply = Result<Option<[u64; 3]>, u64>;

const DONE: Reply = Ok(Some([status::OK, 0, 0]));

#[derive(Clone, Copy)]
struct Transfer {
    slot: u64,
    /// The capability that was in `slot` when the send began.
    id: u64,
    rights: Rights,
}

#[derive(Clone, Copy)]
enum State {
    Ready,
    Receiving(ObjectId),
    /// `since` orders waiting senders, so the longest waiting goes first.
    Sending {
        endpoint: ObjectId,
        message: u64,
        transfer: Option<Transfer>,
        since: u64,
    },
    Waiting(ObjectId),
}

impl State {
    fn object(self) -> Option<ObjectId> {
        match self {
            State::Ready => None,
            State::Receiving(object) | State::Waiting(object) => Some(object),
            State::Sending { endpoint, .. } => Some(endpoint),
        }
    }
}

/// Shared memory mapped through a capability, removed when it is deleted.
#[derive(Clone, Copy)]
struct Mapping {
    address: usize,
    pages: usize,
    object: ObjectId,
    capability: u64,
}

struct Process {
    name: &'static str,
    /// Pays for its address space; holds a reference.
    budget: ObjectId,
    /// How much of the budget its address space uses.
    charged: usize,
    space: AddressSpace,
    /// Taken out while the process runs on a core.
    context: Option<Context>,
    /// The core running it, if any.
    core: Option<usize>,
    /// Every core it has run on, one bit each.
    cores: u64,
    capabilities: cap::Table,
    mappings: [Option<Mapping>; MAX_MAPPINGS],
    state: State,
    preemptions: u64,
}

fn is_endpoint(object: &Object) -> bool {
    matches!(object, Object::Endpoint)
}

fn is_budget(object: &Object) -> bool {
    matches!(object, Object::Budget { .. })
}

fn is_notification(object: &Object) -> bool {
    matches!(object, Object::Notification { .. })
}

fn is_memory(object: &Object) -> bool {
    matches!(object, Object::Memory { .. })
}

pub struct Scheduler {
    processes: [Option<Process>; MAX_PROCESSES],
    objects: Objects,
    last_id: u64,
    clock: u64,
    /// Where the round-robin search starts.
    next: usize,
}

/// Cores in a program right now. Cleared only after the core has switched back
/// to the kernel's tables, so it then holds no stale entries for that program.
static IN_USER: [AtomicBool; arch::MAX_CORES] = [const { AtomicBool::new(false) }; arch::MAX_CORES];

struct Run {
    index: usize,
    root: usize,
    context: Context,
}

enum Next {
    Run(Run),
    /// Nothing is ready, but programs run elsewhere and may wake others.
    Idle,
    Done,
}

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
pub fn run_core(scheduler: &SpinLock<Scheduler>, core: usize) {
    let kernel = arch::paging::active_root();
    loop {
        let next = scheduler.lock().take_next(core);
        let Run {
            index,
            root,
            mut context,
        } = match next {
            Next::Run(run) => run,
            Next::Idle => {
                for _ in 0..256 {
                    core::hint::spin_loop();
                }
                continue;
            }
            Next::Done => return,
        };
        arch::paging::switch(root);
        let trap = arch::run(&mut context);
        arch::paging::switch(kernel);
        IN_USER[core].store(false, Release);
        scheduler.lock().finish(index, context, trap);
    }
}

impl Scheduler {
    /// Constant, so the scheduler, which is large, can be a static: built on
    /// the stack, it would overflow it.
    pub const fn new() -> Self {
        Scheduler {
            processes: [const { None }; MAX_PROCESSES],
            objects: Objects::new(),
            last_id: 0,
            clock: 0,
            next: 0,
        }
    }

    /// Ends every process and destroys every object, in place.
    pub fn clear(&mut self) {
        for process in &mut self.processes {
            *process = None;
        }
        self.objects.clear();
    }

    /// Only boot code creates objects for now, so a full table is a bug.
    pub fn create(&mut self, object: Object) -> ObjectId {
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
        self.processes[index] = Some(Process {
            name,
            budget,
            charged,
            space,
            context: Some(Context::new(entry, STACK_TOP, argument)),
            core: None,
            cores: 0,
            capabilities: table,
            mappings: [None; MAX_MAPPINGS],
            state: State::Ready,
            preemptions: 0,
        });
        Ok(())
    }

    fn take_next(&mut self, core: usize) -> Next {
        if let Some(i) = self.next_ready(self.next) {
            self.next = i + 1;
            let process = self.process(i);
            process.core = Some(core);
            process.cores |= 1 << core;
            let context = process
                .context
                .take()
                .expect("a ready process has its context");
            let root = process.space.root();
            IN_USER[core].store(true, Relaxed);
            return Next::Run(Run {
                index: i,
                root,
                context,
            });
        }
        if self.processes.iter().flatten().any(|p| p.core.is_some()) {
            return Next::Idle;
        }
        // Nothing runs and nothing is ready: whatever still waits never continues.
        for i in 0..MAX_PROCESSES {
            if self.processes[i].is_some() {
                self.end(
                    i,
                    format_args!("stopped: waiting for something that cannot come"),
                );
            }
        }
        Next::Done
    }

    fn finish(&mut self, i: usize, context: Context, trap: Trap) {
        let process = self.process(i);
        process.context = Some(context);
        process.core = None;
        match trap {
            Trap::Interrupt => process.preemptions += 1,
            Trap::Fault(fault) => self.end(i, format_args!("killed: {fault:x?}")),
            Trap::Syscall { number, args } => self.syscall(i, number, args),
        }
    }

    /// Makes sure no core can still reach pages just unmapped from process `p`.
    /// Its core leaves the program at once and holds no stale entries after.
    fn shootdown(&self, p: usize) {
        if let Some(core) = self.processes[p].as_ref().and_then(|p| p.core) {
            arch::interrupt_core(core);
            while IN_USER[core].load(Acquire) {
                core::hint::spin_loop();
            }
        }
    }

    fn next_ready(&self, from: usize) -> Option<usize> {
        (0..MAX_PROCESSES)
            .map(|k| (from + k) % MAX_PROCESSES)
            .find(|&i| matches!(&self.processes[i], Some(p) if matches!(p.state, State::Ready) && p.context.is_some()))
    }

    fn process(&mut self, i: usize) -> &mut Process {
        self.processes[i].as_mut().expect("no such process")
    }

    fn state(&self, i: usize) -> Option<State> {
        self.processes[i].as_ref().map(|p| p.state)
    }

    fn reply(&mut self, i: usize, values: [u64; 3]) {
        self.process(i)
            .context
            .as_mut()
            .expect("process is running")
            .set_result(values);
    }

    fn wake(&mut self, i: usize, values: [u64; 3]) {
        self.process(i).state = State::Ready;
        self.reply(i, values);
    }

    fn end(&mut self, i: usize, why: fmt::Arguments) {
        for slot in 0..cap::SLOTS {
            self.delete_capability(i, slot);
        }
        if let Some(process) = self.processes[i].take() {
            // A failed console write has nowhere to be reported.
            let _ = writeln!(arch::Console, "[kernel] {} {why}", process.name);
            let (budget, charged) = (process.budget, process.charged);
            // Frees its address space.
            drop(process);
            self.objects.refund(budget, charged);
            self.objects.release(budget);
        }
    }

    fn syscall(&mut self, i: usize, number: u64, [a, b, c, d]: [u64; 4]) {
        let reply = match number {
            call::WRITE => self.write(i, a, b),
            call::EXIT => {
                let process = self.process(i);
                let (preemptions, cores) = (process.preemptions, Cores(process.cores));
                return self.end(
                    i,
                    format_args!("exited, preempted {preemptions} times, ran on cores {cores}"),
                );
            }
            call::SEND => self.send(i, a, b, c, d),
            call::RECEIVE => self.receive(i, a),
            call::SIGNAL => self.signal(i, a),
            call::WAIT => self.wait(i, a),
            call::MAP => self.map(i, a, b),
            call::REVOKE => self.revoke(i, a),
            call::ALLOCATE => self.allocate(i, a, b),
            call::SPLIT => self.split(i, a, b),
            _ => return self.end(i, format_args!("killed: no system call {number}")),
        };
        match reply {
            Ok(Some(values)) => self.reply(i, values),
            Ok(None) => {}
            Err(status) => self.reply(i, [status, 0, 0]),
        }
    }

    /// The capability in `slot`, if it names the right kind of object and has
    /// every right in `needed`.
    fn capability(
        &self,
        i: usize,
        slot: u64,
        needed: Rights,
        kind: fn(&Object) -> bool,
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
        for &byte in text.iter() {
            let _ = arch::Console.write_char(char::from(byte));
        }
        DONE
    }

    fn send(&mut self, i: usize, slot: u64, message: u64, give: u64, keep: Rights) -> Reply {
        let endpoint = self.capability(i, slot, rights::SEND, is_endpoint)?.object;
        let transfer = if give == NONE {
            None
        } else {
            let given = self.process(i).capabilities.get(give).map_err(status_of)?;
            Some(Transfer {
                slot: give,
                id: given.id,
                rights: given.rights & keep,
            })
        };
        let receiver = (0..MAX_PROCESSES)
            .find(|&j| matches!(self.state(j), Some(State::Receiving(e)) if e == endpoint));
        if let Some(j) = receiver {
            return self.deliver(i, j, message, transfer).map(Some);
        }
        self.clock += 1;
        self.process(i).state = State::Sending {
            endpoint,
            message,
            transfer,
            since: self.clock,
        };
        Ok(None)
    }

    fn receive(&mut self, i: usize, slot: u64) -> Reply {
        let endpoint = self
            .capability(i, slot, rights::RECEIVE, is_endpoint)?
            .object;
        loop {
            let sender = (0..MAX_PROCESSES)
                .filter_map(|j| match self.state(j)? {
                    State::Sending {
                        endpoint: e,
                        message,
                        transfer,
                        since,
                    } if e == endpoint => Some((since, j, message, transfer)),
                    _ => None,
                })
                .min_by_key(|waiting| waiting.0);
            let Some((_, j, message, transfer)) = sender else {
                break;
            };
            let result = self
                .deliver(j, i, message, transfer)
                .unwrap_or_else(|s| [s, 0, 0]);
            self.wake(j, result);
            if result[0] == status::OK {
                // `deliver` has already answered this process.
                return Ok(None);
            }
        }
        self.process(i).state = State::Receiving(endpoint);
        Ok(None)
    }

    /// Gives `receiver`, which is waiting, `message` and a capability derived
    /// from the one in `transfer`, and wakes it. Returns the sender's results.
    /// On failure the receiver keeps waiting.
    fn deliver(
        &mut self,
        sender: usize,
        receiver: usize,
        message: u64,
        transfer: Option<Transfer>,
    ) -> Result<[u64; 3], u64> {
        let received = match transfer {
            None => NONE,
            Some(transfer) => self.derive(sender, transfer, receiver)? as u64,
        };
        self.wake(receiver, [status::OK, message, received]);
        Ok([status::OK, 0, 0])
    }

    fn derive(&mut self, from: usize, transfer: Transfer, to: usize) -> Result<usize, u64> {
        let source = self
            .process(from)
            .capabilities
            .get(transfer.slot)
            .map_err(status_of)?;
        if source.id != transfer.id {
            return Err(status::GONE);
        }
        if self.process(to).capabilities.is_full() {
            return Err(status::FULL);
        }
        let capability = self.new_capability(
            source.object,
            source.rights & transfer.rights,
            Some(source.id),
        );
        self.process(to)
            .capabilities
            .insert(capability)
            .map_err(status_of)
    }

    fn signal(&mut self, i: usize, slot: u64) -> Reply {
        let object = self
            .capability(i, slot, rights::SIGNAL, is_notification)?
            .object;
        let waiter = (0..MAX_PROCESSES)
            .find(|&j| matches!(self.state(j), Some(State::Waiting(o)) if o == object));
        if let Some(j) = waiter {
            self.wake(j, [status::OK, 1, 0]);
        } else if let Some(Object::Notification { bits }) = self.objects.get_mut(object) {
            *bits |= 1;
        }
        DONE
    }

    fn wait(&mut self, i: usize, slot: u64) -> Reply {
        let object = self
            .capability(i, slot, rights::WAIT, is_notification)?
            .object;
        if let Some(Object::Notification { bits }) = self.objects.get_mut(object) {
            if *bits != 0 {
                return Ok(Some([status::OK, core::mem::take(bits), 0]));
            }
        }
        self.process(i).state = State::Waiting(object);
        Ok(None)
    }

    /// Maps every page of a memory object, writable only with the write right.
    fn map(&mut self, i: usize, slot: u64, address: u64) -> Reply {
        let capability = self.capability(i, slot, rights::READ, is_memory)?;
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
            if process
                .space
                .map_shared(address + k * PAGE, frame, kind)
                .is_none()
            {
                for done in 0..k {
                    process.space.unmap(address + done * PAGE);
                }
                let full = process.space.frame_count() == before + left;
                failed = Some(if full {
                    status::NO_MEMORY
                } else {
                    status::BAD_ADDRESS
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
        let budget = self.capability(i, slot, rights::SPEND, is_budget)?.object;
        let pages = usize::try_from(pages)
            .ok()
            .filter(|p| (1..=PageList::MAX).contains(p))
            .ok_or(status::INVALID)?;
        let cost = Object::memory_cost(pages);
        let object = self.create_charged(i, budget, cost, |budget| {
            Object::memory(pages, Some(budget))
        })?;
        let capability = self.new_capability(object, rights::READ | rights::WRITE, None);
        let slot = self
            .process(i)
            .capabilities
            .insert(capability)
            .map_err(status_of)?;
        Ok(Some([status::OK, slot as u64, 0]))
    }

    /// Moves `pages` from the budget in `slot` to a new budget, given back
    /// when the new one is destroyed.
    fn split(&mut self, i: usize, slot: u64, pages: u64) -> Reply {
        let capability = self.capability(i, slot, rights::SPEND, is_budget)?;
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
        Ok(Some([status::OK, slot as u64, 0]))
    }

    /// Charges `budget` for `cost`, then creates the object `make` returns,
    /// which keeps a reference to the budget. Everything is undone on failure.
    fn create_charged(
        &mut self,
        i: usize,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object>,
    ) -> Result<ObjectId, u64> {
        if self.process(i).capabilities.is_full() {
            return Err(status::FULL);
        }
        if !self.objects.charge(budget, cost) {
            return Err(status::NO_MEMORY);
        }
        let Some(object) = make(budget) else {
            self.objects.refund(budget, cost);
            return Err(status::NO_MEMORY);
        };
        let Some(id) = self.objects.create(object) else {
            self.objects.refund(budget, cost);
            return Err(status::FULL);
        };
        self.objects.acquire(budget);
        Ok(id)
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
        Ok(Some([status::OK, deleted, 0]))
    }

    fn capabilities(&self) -> impl Iterator<Item = (usize, usize, Capability)> + '_ {
        self.processes.iter().enumerate().flat_map(|(p, process)| {
            process
                .iter()
                .flat_map(move |process| process.capabilities.iter().map(move |(s, c)| (p, s, c)))
        })
    }

    /// Deleting a capability moves its children to its parent, so every parent
    /// still exists and ancestry is a walk upwards.
    fn find_descendant(&self, root: u64) -> Option<(usize, usize)> {
        self.capabilities().find_map(|(p, s, capability)| {
            let mut parent = capability.parent;
            while let Some(id) = parent {
                if id == root {
                    return Some((p, s));
                }
                parent = self
                    .capabilities()
                    .find(|(_, _, c)| c.id == id)
                    .and_then(|(_, _, c)| c.parent);
            }
            None
        })
    }

    fn delete_capability(&mut self, p: usize, slot: usize) {
        let Some(capability) = self.process(p).capabilities.remove(slot) else {
            return;
        };
        for k in 0..MAX_MAPPINGS {
            let process = self.process(p);
            let Some(mapping) = process.mappings[k].filter(|m| m.capability == capability.id)
            else {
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
        for process in self.processes.iter_mut().flatten() {
            process
                .capabilities
                .reparent(capability.id, capability.parent);
        }
        self.release(capability.object);

        // A process waiting on an object it no longer holds would wait forever.
        let process = self.process(p);
        if process.state.object() == Some(capability.object)
            && !process.capabilities.holds(capability.object)
        {
            self.wake(p, [status::GONE, 0, 0]);
        }
    }

    fn release(&mut self, object: ObjectId) {
        if self.objects.release(object) {
            for j in 0..MAX_PROCESSES {
                if self.state(j).and_then(State::object) == Some(object) {
                    self.wake(j, [status::GONE, 0, 0]);
                }
            }
        }
    }
}
