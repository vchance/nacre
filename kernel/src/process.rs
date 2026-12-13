//! Processes, their system calls, and a round-robin scheduler, on one core.
//! Portable.
//!
//! Capabilities name three kinds of object (see `object.rs`). Endpoints carry a
//! word and, optionally, a capability. Bulk data goes through rings in shared
//! memory with a notification for each direction (`user::channel`), as
//! ARCHITECTURE.md section 9 describes. A capability given away is derived from
//! the giver's, so the giver can revoke it, and every mapping made through it.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};

use crate::arch::{self, Context, Trap};
use crate::cap::{self, Capability, ObjectId, Rights, rights};
use crate::elf;
use crate::mm::{Kind, PAGE};
use crate::object::{Object, Objects};
use crate::space::{AddressSpace, USER_BASE, USER_END};

const MAX_PROCESSES: usize = 8;
const MAX_MAPPINGS: usize = 4;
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
}

mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
    /// The object or capability went away.
    pub const GONE: u64 = 4;
    pub const FULL: u64 = 5;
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
    space: AddressSpace,
    context: Context,
    capabilities: cap::Table,
    mappings: [Option<Mapping>; MAX_MAPPINGS],
    state: State,
    preemptions: u64,
}

fn is_endpoint(object: &Object) -> bool {
    matches!(object, Object::Endpoint)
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
}

impl Scheduler {
    pub fn new() -> Self {
        Scheduler {
            processes: [const { None }; MAX_PROCESSES],
            objects: Objects::new(),
            last_id: 0,
            clock: 0,
        }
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

    /// Loads `image`, gives it `capabilities` in its first slots, and makes it
    /// ready to start with `argument` in its first argument register.
    pub fn spawn(
        &mut self,
        name: &'static str,
        image: &[u8],
        argument: usize,
        capabilities: &[(ObjectId, Rights)],
    ) -> Result<(), &'static str> {
        let index = self
            .processes
            .iter()
            .position(Option::is_none)
            .ok_or("too many processes")?;
        let mut space = AddressSpace::new().ok_or("out of memory")?;
        let entry = elf::load(image, &mut space)?;
        for i in 1..=STACK_PAGES {
            space
                .map(STACK_TOP - i * PAGE, Kind::Data, |_| {})
                .ok_or("out of memory")?;
        }
        if capabilities.len() > cap::SLOTS {
            return Err("too many capabilities");
        }
        let mut table = cap::Table::new();
        for &(object, rights) in capabilities {
            let capability = self.new_capability(object, rights, None);
            table
                .insert(capability)
                .map_err(|_| "too many capabilities")?;
        }
        self.processes[index] = Some(Process {
            name,
            space,
            context: Context::new(entry, STACK_TOP, argument),
            capabilities: table,
            mappings: [None; MAX_MAPPINGS],
            state: State::Ready,
            preemptions: 0,
        });
        Ok(())
    }

    /// Runs until no process is ready. Processes still waiting then can never
    /// continue, and are stopped.
    pub fn run(&mut self) {
        let kernel = arch::paging::active_root();
        let mut next = 0;
        while let Some(i) = self.next_ready(next) {
            next = i + 1;
            let process = self.process(i);
            arch::paging::switch(process.space.root());
            let trap = arch::run(&mut process.context);
            arch::paging::switch(kernel);
            match trap {
                Trap::Timer => self.process(i).preemptions += 1,
                Trap::Fault(fault) => self.end(i, format_args!("killed: {fault:x?}")),
                Trap::Syscall { number, args } => self.syscall(i, number, args),
            }
        }
        for i in 0..MAX_PROCESSES {
            if self.processes[i].is_some() {
                self.end(
                    i,
                    format_args!("stopped: waiting for something that cannot come"),
                );
            }
        }
    }

    fn next_ready(&self, from: usize) -> Option<usize> {
        (0..MAX_PROCESSES)
            .map(|k| (from + k) % MAX_PROCESSES)
            .find(|&i| matches!(self.state(i), Some(State::Ready)))
    }

    fn process(&mut self, i: usize) -> &mut Process {
        self.processes[i].as_mut().expect("no such process")
    }

    fn state(&self, i: usize) -> Option<State> {
        self.processes[i].as_ref().map(|p| p.state)
    }

    fn reply(&mut self, i: usize, values: [u64; 3]) {
        self.process(i).context.set_result(values);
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
        }
    }

    fn syscall(&mut self, i: usize, number: u64, [a, b, c, d]: [u64; 4]) {
        let reply = match number {
            call::WRITE => self.write(i, a, b),
            call::EXIT => {
                let preemptions = self.process(i).preemptions;
                return self.end(i, format_args!("exited, preempted {preemptions} times"));
            }
            call::SEND => self.send(i, a, b, c, d),
            call::RECEIVE => self.receive(i, a),
            call::SIGNAL => self.signal(i, a),
            call::WAIT => self.wait(i, a),
            call::MAP => self.map(i, a, b),
            call::REVOKE => self.revoke(i, a),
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
        let mut frames = [0; crate::object::MAX_PAGES];
        let mut pages = 0;
        for (frame, address) in frames.iter_mut().zip(object.page_addresses()) {
            *frame = address;
            pages += 1;
        }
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

        let process = self.process(i);
        let free = process
            .mappings
            .iter()
            .position(Option::is_none)
            .ok_or(status::FULL)?;
        for (k, &frame) in frames[..pages].iter().enumerate() {
            if process
                .space
                .map_shared(address + k * PAGE, frame, kind)
                .is_none()
            {
                for done in 0..k {
                    process.space.unmap(address + done * PAGE);
                }
                return Err(status::BAD_ADDRESS);
            }
        }
        process.mappings[free] = Some(Mapping {
            address,
            pages,
            object: capability.object,
            capability: capability.id,
        });
        self.objects.acquire(capability.object);
        DONE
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
            if let Some(mapping) = process.mappings[k].filter(|m| m.capability == capability.id) {
                for page in 0..mapping.pages {
                    process.space.unmap(mapping.address + page * PAGE);
                }
                process.mappings[k] = None;
                self.release(mapping.object);
            }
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
