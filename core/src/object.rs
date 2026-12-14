//! Kernel objects, counted by the capabilities and mappings that refer to
//! them. An object is destroyed when the last one goes. Portable.
//!
//! There is no fixed table of objects for programs to fill. Objects live in
//! chunks, frames of `PER_CHUNK` entries, and every chunk is paid for by one
//! budget, a page from it, or by the kernel: an object a program has made sits
//! in a chunk its own budget paid for, so making many objects uses up that
//! budget and nothing anyone else depends on. A chunk is freed, and its page
//! refunded, when its last object goes.
//!
//! Chunks are found by number through a two-level directory with room for a
//! chunk per frame the frame allocator can hand out, so memory runs out before
//! the directory does. An object's id is its chunk number and its place there.
#![forbid(unsafe_code)]

use crate::arch::Arch;
use crate::cap::{Kind, ObjectId};
use crate::frames::{FrameBox, PageList};
use crate::mm::PAGE;

/// Objects in one chunk.
pub const PER_CHUNK: usize = 48;
/// Chunks one directory frame lists.
const PER_DIRECTORY: usize = PAGE / 8;
/// Directory frames; with `PER_DIRECTORY`, a chunk for every frame of 8 GiB.
const DIRECTORIES: usize = 4096;

/// Where an IPC object's state lives: its number in the kernel's table of
/// endpoints, notifications or reply objects, whose entries each have a lock
/// of their own. The object here is what is counted and paid for; the slot is
/// what the IPC path locks, found from a capability without looking here.
pub type Slot = u16;

/// The slot of an object not yet given one.
pub const UNASSIGNED: Slot = Slot::MAX;

pub enum Object<A: Arch> {
    /// A meeting point: a sender waits for a receiver, or the other way round.
    Endpoint(Slot),
    /// Bits that holders with the signal right set and a holder with the wait
    /// right collects, and the threads waiting for them.
    Notification(Slot),
    /// What a server answers one caller through: see `ipc::Reply`.
    Reply(Slot),
    /// A thread of a domain, named across time: the slot of its record and
    /// the generation of the use of the slot it is (see `ThreadId`). The
    /// thread's record is the scheduler's, not this object's; the object
    /// reads as dead once the record's generation or liveness differs, and
    /// stays until its last capability goes.
    Thread { slot: usize, generation: u64 },
    /// A domain, named across time as a thread is: its slot and which use of
    /// the slot it is. The domain's state is the scheduler's; `how` is how it
    /// ended (`abi::domain::how`), kept here so that it can still be asked
    /// after the slot has been used again.
    Domain {
        slot: usize,
        generation: u64,
        how: u64,
    },
    /// The authority to ask for devices: one, made at boot.
    DeviceControl,
    /// The registers of a device: `pages` pages at physical `base`, which are
    /// not RAM, so are never zeroed, charged or freed. `slot` is the claim
    /// that keeps anyone else from asking for them.
    DeviceMemory {
        base: usize,
        pages: usize,
        slot: Slot,
    },
    /// An interrupt line; `slot` is where the scheduler keeps its state.
    Interrupt { line: u32, slot: Slot },
    /// `count` I/O ports from `first`.
    Ports { first: u16, count: u16, slot: Slot },
    /// Pages that holders with the read right can map, and the budget they
    /// were charged to, if any.
    Memory {
        pages: PageList<A>,
        budget: Option<ObjectId>,
    },
    /// Pages of memory that holders with the spend right may have the kernel
    /// use for them: `left` of `total`. A budget split from a `parent` gives
    /// its total back to it when destroyed, by which time everything charged
    /// to it has been freed.
    Budget {
        left: usize,
        total: usize,
        parent: Option<ObjectId>,
    },
}

impl<A: Arch> Object<A> {
    /// An endpoint, whose slot the scheduler assigns when it takes it.
    pub fn endpoint() -> Self {
        Object::Endpoint(UNASSIGNED)
    }

    pub fn notification() -> Self {
        Object::Notification(UNASSIGNED)
    }

    pub fn reply() -> Self {
        Object::Reply(UNASSIGNED)
    }

    /// The thread in record `slot`, which is the `generation`-th to use it.
    pub fn thread(slot: usize, generation: u64) -> Self {
        Object::Thread { slot, generation }
    }

    /// The domain in slot `slot`, which is the `generation`-th to use it.
    pub fn domain(slot: usize, generation: u64) -> Self {
        Object::Domain {
            slot,
            generation,
            how: abi::domain::how::NONE,
        }
    }

    /// What kind of object this is to the IPC path, and its slot.
    pub fn ipc(&self) -> (Kind, Slot) {
        match self {
            Object::Endpoint(slot) => (Kind::Endpoint, *slot),
            Object::Notification(slot) => (Kind::Notification, *slot),
            Object::Reply(slot) => (Kind::Reply, *slot),
            Object::Thread { slot, .. } => (Kind::Thread, *slot as Slot),
            Object::Domain { slot, .. } => (Kind::Domain, *slot as Slot),
            Object::DeviceMemory { slot, .. } => (Kind::DeviceMemory, *slot),
            Object::Interrupt { slot, .. } => (Kind::Interrupt, *slot),
            Object::Ports { slot, .. } => (Kind::Ports, *slot),
            _ => (Kind::Other, 0),
        }
    }

    /// `count` zeroed pages, at most `PageList::<A>::MAX`; `None` if memory runs out.
    /// The caller charges `budget` for `memory_cost(count)` and acquires it.
    pub fn memory(count: usize, budget: Option<ObjectId>) -> Option<Self> {
        Some(Object::Memory {
            pages: PageList::<A>::allocate(count)?,
            budget,
        })
    }

    /// A memory object of the kernel's own, charged to nobody, holding
    /// `bytes` and zeroes after them; `None` if memory runs out or `bytes` need
    /// more than `PageList::<A>::MAX` pages or are empty.
    pub fn memory_holding(bytes: &[u8]) -> Option<Self> {
        let count = bytes.len().div_ceil(crate::mm::PAGE);
        if !(1..=PageList::<A>::MAX).contains(&count) {
            return None;
        }
        let mut pages = PageList::<A>::allocate(count)?;
        pages.fill(bytes);
        Some(Object::Memory {
            pages,
            budget: None,
        })
    }

    /// What a memory object of `count` pages costs: the pages and their list.
    pub fn memory_cost(count: usize) -> usize {
        count + 1
    }

    pub fn budget(pages: usize) -> Self {
        Object::Budget {
            left: pages,
            total: pages,
            parent: None,
        }
    }

    /// How many pages a memory object has; 0 for anything else.
    pub fn page_count(&self) -> usize {
        match self {
            Object::Memory { pages, .. } => pages.len(),
            Object::DeviceMemory { pages, .. } => *pages,
            _ => 0,
        }
    }

    /// The physical address of page `index` of a memory object.
    pub fn page_address(&self, index: usize) -> usize {
        match self {
            Object::Memory { pages, .. } => pages.address(index),
            Object::DeviceMemory { base, pages, .. } => {
                assert!(index < *pages, "past the end of device memory");
                base + index * PAGE
            }
            _ => panic!("not a memory object"),
        }
    }
}

struct Entry<A: Arch> {
    object: Object<A>,
    references: usize,
    /// For a budget: a chunk it paid for that may have room.
    room: Option<usize>,
}

struct Chunk<A: Arch> {
    /// The budget that paid for it; `None` for the kernel's own.
    owner: Option<ObjectId>,
    used: usize,
    entries: [Option<Entry<A>>; PER_CHUNK],
}

type Directory<A> = [Option<FrameBox<A, Chunk<A>>>; PER_DIRECTORY];

pub struct Objects<A: Arch> {
    directories: [Option<FrameBox<A, Directory<A>>>; DIRECTORIES],
    /// No chunk number below this one is free.
    lowest_free: usize,
    /// A kernel chunk that may have room.
    kernel_room: Option<usize>,
}

/// Why an object could not be created and paid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChargeError {
    /// The budget lacks the pages, or memory ran out.
    NoMemory,
}

impl<A: Arch> Objects<A> {
    pub const fn new() -> Self {
        Objects {
            directories: [const { None }; DIRECTORIES],
            lowest_free: 0,
            kernel_room: None,
        }
    }

    /// The kernel's own object, paid for by nobody; it must not be charged to
    /// a budget. Starts with no references. `None`, with `object` dropped, if
    /// memory runs out.
    pub fn create(&mut self, object: Object<A>) -> Option<ObjectId> {
        debug_assert!(
            matches!(
                object,
                Object::Memory { budget: None, .. }
                    | Object::Budget { parent: None, .. }
                    | Object::Endpoint(_)
                    | Object::Notification(_)
                    | Object::Reply(_)
                    | Object::DeviceControl
                    | Object::DeviceMemory { .. }
                    | Object::Interrupt { .. }
                    | Object::Ports { .. }
            ),
            "charged objects are made with create_charged"
        );
        self.place(None, object)
    }

    pub fn get(&self, id: ObjectId) -> Option<&Object<A>> {
        Some(&self.entry(id)?.object)
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Option<&mut Object<A>> {
        Some(&mut self.entry_mut(id)?.object)
    }

    /// How many chunks there are; for tests and reports.
    pub fn chunk_count(&self) -> usize {
        self.directories
            .iter()
            .flatten()
            .map(|directory| directory.iter().flatten().count())
            .sum()
    }

    /// Frames holding chunks and directories; for tests and reports.
    pub fn frames_used(&self) -> usize {
        self.chunk_count() + self.directories.iter().flatten().count()
    }

    /// Chunks `budget` has paid for: a page each.
    pub fn chunks_paid_by(&self, budget: ObjectId) -> usize {
        self.directories
            .iter()
            .flatten()
            .flat_map(|directory| directory.iter().flatten())
            .filter(|chunk| chunk.owner == Some(budget))
            .count()
    }

    /// Destroys every object, references or not, and frees every chunk.
    pub fn clear(&mut self) {
        for directory in &mut self.directories {
            *directory = None;
        }
        self.lowest_free = 0;
        self.kernel_room = None;
    }

    /// How many capabilities and mappings refer to the object; 0 if it is gone.
    pub fn references(&self, id: ObjectId) -> usize {
        self.entry(id).map_or(0, |entry| entry.references)
    }

    pub fn acquire(&mut self, id: ObjectId) {
        self.entry_mut(id).expect("no such object").references += 1;
    }

    /// Returns true if that was the last reference and the object is gone.
    /// Destroying an object gives what it was charged back to its budget; if
    /// that empties its chunk, the chunk goes too, its page is refunded, and
    /// its reference to the budget is dropped, which may destroy that in turn.
    pub fn release(&mut self, id: ObjectId) -> bool {
        let mut next = Some(id);
        let (mut gone, mut first) = (false, true);
        while let Some(id) = next.take() {
            let entry = self.entry_mut(id).expect("no such object");
            entry.references -= 1;
            if entry.references > 0 {
                break;
            }
            gone |= first;
            first = false;
            let (object, emptied) = self.remove(id);
            let (budget, amount) = match &object {
                Object::Memory { pages, budget } => {
                    (*budget, Object::<A>::memory_cost(pages.len()))
                }
                Object::Budget {
                    left,
                    total,
                    parent,
                } => {
                    // Everything charged to it holds a reference, directly or
                    // through its chunk, so has been freed and refunded by now.
                    assert_eq!(left, total, "budget destroyed with pages still charged");
                    (*parent, *total)
                }
                _ => (None, 0),
            };
            // Dropping it frees its pages.
            drop(object);
            if let Some(budget) = budget {
                self.refund(budget, amount);
            }
            if let Some(owner) = emptied {
                self.refund(owner, 1);
                next = Some(owner);
            }
        }
        gone
    }

    /// Charges `budget` for `cost`, then creates the object `make` returns, in
    /// a chunk `budget` paid for, which keeps a reference to it. A new chunk
    /// costs `budget` a page more. Everything is undone on failure.
    pub fn create_charged(
        &mut self,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<ObjectId, ChargeError> {
        if !self.charge(budget, cost) {
            return Err(ChargeError::NoMemory);
        }
        let placed = make(budget).and_then(|object| self.place(Some(budget), object));
        placed.ok_or_else(|| {
            self.refund(budget, cost);
            ChargeError::NoMemory
        })
    }

    /// Takes `pages` from a budget. False, taking nothing, if it lacks them.
    pub fn charge(&mut self, budget: ObjectId, pages: usize) -> bool {
        match self.get_mut(budget) {
            Some(Object::Budget { left, .. }) if *left >= pages => {
                *left -= pages;
                true
            }
            _ => false,
        }
    }

    pub fn refund(&mut self, budget: ObjectId, pages: usize) {
        if let Some(Object::Budget { left, .. }) = self.get_mut(budget) {
            *left += pages;
        }
    }

    /// What is left in a budget; 0 for anything else.
    pub fn left(&self, budget: ObjectId) -> usize {
        match self.get(budget) {
            Some(Object::Budget { left, .. }) => *left,
            _ => 0,
        }
    }

    fn chunk(&self, number: usize) -> Option<&Chunk<A>> {
        let directory = self.directories.get(number / PER_DIRECTORY)?.as_ref()?;
        directory[number % PER_DIRECTORY].as_deref()
    }

    fn chunk_mut(&mut self, number: usize) -> Option<&mut Chunk<A>> {
        let directory = self.directories.get_mut(number / PER_DIRECTORY)?.as_mut()?;
        directory[number % PER_DIRECTORY].as_deref_mut()
    }

    fn entry(&self, id: ObjectId) -> Option<&Entry<A>> {
        self.chunk(id.0 / PER_CHUNK)?.entries[id.0 % PER_CHUNK].as_ref()
    }

    fn entry_mut(&mut self, id: ObjectId) -> Option<&mut Entry<A>> {
        self.chunk_mut(id.0 / PER_CHUNK)?.entries[id.0 % PER_CHUNK].as_mut()
    }

    fn room(&mut self, owner: Option<ObjectId>) -> &mut Option<usize> {
        match owner {
            None => &mut self.kernel_room,
            Some(budget) => &mut self.entry_mut(budget).expect("no such budget").room,
        }
    }

    /// Puts `object` in a chunk `owner` paid for, making one if none has room.
    /// `None`, with `object` dropped, if that fails.
    fn place(&mut self, owner: Option<ObjectId>, object: Object<A>) -> Option<ObjectId> {
        let hint = *self.room(owner);
        let number = match hint.filter(|&n| {
            self.chunk(n)
                .is_some_and(|c| c.owner == owner && c.used < PER_CHUNK)
        }) {
            Some(number) => number,
            None => {
                let number = self.new_chunk(owner)?;
                *self.room(owner) = Some(number);
                number
            }
        };
        let chunk = self.chunk_mut(number).expect("chunk just found");
        let slot = chunk.entries.iter().position(Option::is_none)?;
        chunk.entries[slot] = Some(Entry {
            object,
            references: 0,
            room: None,
        });
        chunk.used += 1;
        Some(ObjectId(number * PER_CHUNK + slot))
    }

    /// Takes one page, already charged to `budget`, off the total of it and of
    /// every budget above it, since none of them will ever have it back.
    fn spend_for_good(&mut self, budget: Option<ObjectId>) {
        let mut next = budget;
        while let Some(Object::Budget { total, parent, .. }) = next.and_then(|b| self.get_mut(b)) {
            *total -= 1;
            next = *parent;
        }
    }

    /// A new, empty chunk, paid for by `owner`, which it keeps a reference to.
    fn new_chunk(&mut self, owner: Option<ObjectId>) -> Option<usize> {
        let number = (self.lowest_free..DIRECTORIES * PER_DIRECTORY).find(|&n| {
            self.directories[n / PER_DIRECTORY]
                .as_ref()
                .is_none_or(|d| d[n % PER_DIRECTORY].is_none())
        })?;
        // A directory frame is kernel memory too, so the budget whose chunk
        // needs a new one pays for it, along with the chunk's own page. A
        // directory is never freed, so that page is spent for good: it comes
        // off the totals of the budget and of those above it as well as what is
        // left, which keeps their accounts balanced when they are destroyed. Budget teardown,
        // when it exists, is where directory frames can be freed and refunded.
        let needs_directory = self.directories[number / PER_DIRECTORY].is_none();
        let cost = 1 + usize::from(needs_directory);
        if let Some(budget) = owner {
            if !self.charge(budget, cost) {
                return None;
            }
        }
        if needs_directory {
            let directory = FrameBox::new([const { None }; PER_DIRECTORY]);
            let Some(directory) = directory else {
                if let Some(budget) = owner {
                    self.refund(budget, cost);
                }
                return None;
            };
            self.directories[number / PER_DIRECTORY] = Some(directory);
            self.spend_for_good(owner);
        }
        let chunk = FrameBox::new(Chunk {
            owner,
            used: 0,
            entries: [const { None }; PER_CHUNK],
        });
        let Some(chunk) = chunk else {
            // The directory, if one was just made, stays and stays paid for.
            if let Some(budget) = owner {
                self.refund(budget, 1);
            }
            return None;
        };
        let directory = self.directories[number / PER_DIRECTORY]
            .as_mut()
            .expect("made above");
        directory[number % PER_DIRECTORY] = Some(chunk);
        self.lowest_free = number + 1;
        if let Some(budget) = owner {
            self.acquire(budget);
        }
        Some(number)
    }

    /// Takes the object out of its chunk. If that empties the chunk, frees it
    /// and returns the budget that paid for it, which the caller refunds and
    /// releases.
    fn remove(&mut self, id: ObjectId) -> (Object<A>, Option<ObjectId>) {
        let number = id.0 / PER_CHUNK;
        let chunk = self.chunk_mut(number).expect("no such object");
        let entry = chunk.entries[id.0 % PER_CHUNK]
            .take()
            .expect("no such object");
        chunk.used -= 1;
        let owner = chunk.owner;
        if chunk.used > 0 {
            *self.room(owner) = Some(number);
            return (entry.object, None);
        }
        let directory = self.directories[number / PER_DIRECTORY]
            .as_mut()
            .expect("chunk found above");
        directory[number % PER_DIRECTORY] = None;
        self.lowest_free = self.lowest_free.min(number);
        if *self.room(owner) == Some(number) {
            *self.room(owner) = None;
        }
        (entry.object, owner)
    }
}
