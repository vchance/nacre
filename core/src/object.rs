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
//! A budget counts two things. Its **pages** are what it may have the kernel
//! use for it. Its **kernel pages** are how many of those may come from the
//! kernel pool, which is much smaller than the rest of memory: a chunk, a
//! directory, a page table or a memory object's page list is charged to both,
//! and a page a program maps only to the first. Both are split down the tree
//! and come back together, so the pool frames held for programs never exceed
//! what their budgets were given of the pool (`docs/limits.md` 1.3).
//!
//! Chunks are found by number through a two-level directory with room for two
//! million, a chunk per frame of 8 GiB. A chunk is a frame of the kernel pool,
//! which is that large only on a machine of 1 TiB, so up to there the pool
//! runs out before the directory does; past it, creating fails with
//! `NO_MEMORY`. An object's id is its chunk number and its place there.
#![forbid(unsafe_code)]

use crate::arch::Arch;
use crate::cap::{Kind, ObjectId};
use crate::frames::{Blank, FrameBox, PageList};
use crate::mm::PAGE;
use crate::scheduler::ThreadId;

/// Objects in one chunk.
pub const PER_CHUNK: usize = 48;
/// Chunks one directory frame lists.
const PER_DIRECTORY: usize = PAGE / 8;
/// Directory frames; with `PER_DIRECTORY`, 2^21 chunks.
const DIRECTORIES: usize = if cfg!(miri) { 16 } else { 4096 };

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
    /// A scheduling context (`docs/realtime.md`): the priority (0 until set)
    /// and core a thread bound to it runs with, and that thread. The thread
    /// holds no reference: the context goes with its last capability, and the
    /// scheduler unbinds it then.
    Context {
        priority: u16,
        core: u32,
        thread: Option<ThreadId>,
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
    /// to it has been freed. `kernel_left` of `kernel_total` are the same for
    /// frames of the kernel pool, which are counted in both.
    Budget {
        left: usize,
        total: usize,
        kernel_left: usize,
        kernel_total: usize,
        parent: Option<ObjectId>,
        /// How many splits from a budget the kernel made: at most
        /// `abi::budget::MAX_DEPTH`.
        depth: u8,
        /// It is being destroyed (`DESTROY`): nothing more is charged to it or
        /// to a budget split from it.
        dying: bool,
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

    /// A scheduling context, not set and not bound.
    pub fn context() -> Self {
        Object::Context {
            priority: 0,
            core: 0,
            thread: None,
        }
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

    /// How many of `memory_cost` are from the kernel pool: the list.
    pub const MEMORY_KERNEL: usize = 1;

    /// A budget of `pages`, of which `kernel` may be frames of the kernel pool.
    pub fn budget(pages: usize, kernel: usize) -> Self {
        Object::Budget {
            left: pages,
            total: pages,
            kernel_left: kernel,
            kernel_total: kernel,
            parent: None,
            depth: 0,
            dying: false,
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
    /// For a budget: a chunk it paid for that may have room, or `NO_CHUNK`.
    room: u32,
    /// For a budget: the first of the chunks it paid for, a list, or
    /// `NO_CHUNK`.
    chunks: u32,
}

/// No chunk.
const NO_CHUNK: u32 = u32::MAX;
const _: () = assert!(DIRECTORIES * PER_DIRECTORY < NO_CHUNK as usize);

struct Chunk<A: Arch> {
    /// The budget that paid for it; `None` for the kernel's own.
    owner: Option<ObjectId>,
    used: usize,
    /// The next and previous chunk paid for by the same budget, or `NO_CHUNK`.
    next: u32,
    previous: u32,
    entries: [Option<Entry<A>>; PER_CHUNK],
}

impl<A: Arch> Blank for Chunk<A> {
    const BLANK: Self = Chunk {
        owner: None,
        used: 0,
        next: NO_CHUNK,
        previous: NO_CHUNK,
        entries: [const { None }; PER_CHUNK],
    };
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
            let (budget, pages, kernel) = match &object {
                Object::Memory { pages, budget } => (
                    *budget,
                    Object::<A>::memory_cost(pages.len()),
                    Object::<A>::MEMORY_KERNEL,
                ),
                Object::Budget {
                    left,
                    total,
                    kernel_left,
                    kernel_total,
                    parent,
                    ..
                } => {
                    // Everything charged to it holds a reference, directly or
                    // through its chunk, so has been freed and refunded by now.
                    assert_eq!(left, total, "budget destroyed with pages still charged");
                    assert_eq!(
                        kernel_left, kernel_total,
                        "budget destroyed with kernel pages still charged"
                    );
                    (*parent, *total, *kernel_total)
                }
                _ => (None, 0, 0),
            };
            // Dropping it frees its pages.
            drop(object);
            if let Some(budget) = budget {
                self.refund(budget, pages, kernel);
            }
            if let Some(owner) = emptied {
                self.refund(owner, 1, 1);
                next = Some(owner);
            }
        }
        gone
    }

    /// Charges `budget` for `cost` pages, `kernel` of them of the kernel pool,
    /// then creates the object `make` returns, in a chunk `budget` paid for,
    /// which keeps a reference to it. A new chunk costs `budget` a page more,
    /// of the pool. Everything is undone on failure.
    pub fn create_charged(
        &mut self,
        budget: ObjectId,
        cost: usize,
        kernel: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<ObjectId, ChargeError> {
        if !self.charge(budget, cost, kernel) {
            return Err(ChargeError::NoMemory);
        }
        let placed = make(budget).and_then(|object| self.place(Some(budget), object));
        placed.ok_or_else(|| {
            self.refund(budget, cost, kernel);
            ChargeError::NoMemory
        })
    }

    /// Whether `budget` is `ancestor` or was split, directly or not, from it.
    /// False for anything but a budget. At most `MAX_DEPTH` steps.
    pub fn within(&self, budget: ObjectId, ancestor: ObjectId) -> bool {
        let mut next = Some(budget);
        while let Some(id) = next {
            let Some(Object::Budget { parent, .. }) = self.get(id) else {
                return false;
            };
            if id == ancestor {
                return true;
            }
            next = *parent;
        }
        false
    }

    /// Whether `budget`, or one it was split from, is being destroyed. False
    /// for anything but a budget. At most `MAX_DEPTH` steps.
    pub fn doomed(&self, budget: ObjectId) -> bool {
        let mut next = Some(budget);
        while let Some(Object::Budget { parent, dying, .. }) = next.and_then(|id| self.get(id)) {
            if *dying {
                return true;
            }
            next = *parent;
        }
        false
    }

    /// The budget that paid for `id`, whose chunk it sits in; `None` for the
    /// kernel's own objects and for what is gone.
    pub fn owner(&self, id: ObjectId) -> Option<ObjectId> {
        self.chunk(id.0 / PER_CHUNK)?.owner
    }

    /// The objects `budget` paid for: the ones in its chunks, budgets split
    /// from it among them.
    pub fn children(&self, budget: ObjectId) -> impl Iterator<Item = ObjectId> + '_ {
        let mut next = self.entry(budget).map_or(NO_CHUNK, |entry| entry.chunks);
        core::iter::from_fn(move || {
            let number = next as usize;
            let chunk = (next != NO_CHUNK).then(|| self.chunk(number))??;
            next = chunk.next;
            Some((number, chunk))
        })
        .flat_map(|(number, chunk)| {
            (0..PER_CHUNK)
                .filter(|&slot| chunk.entries[slot].is_some())
                .map(move |slot| ObjectId(number * PER_CHUNK + slot))
        })
    }

    /// Takes `pages` from a budget, `kernel` of them from what it may have of
    /// the kernel pool. False, taking nothing, if it lacks either or is being
    /// destroyed.
    pub fn charge(&mut self, budget: ObjectId, pages: usize, kernel: usize) -> bool {
        debug_assert!(kernel <= pages, "a kernel page is a page");
        if self.doomed(budget) {
            return false;
        }
        match self.get_mut(budget) {
            Some(Object::Budget {
                left, kernel_left, ..
            }) if *left >= pages && *kernel_left >= kernel => {
                *left -= pages;
                *kernel_left -= kernel;
                true
            }
            _ => false,
        }
    }

    /// Gives back what `charge` took.
    pub fn refund(&mut self, budget: ObjectId, pages: usize, kernel: usize) {
        if let Some(Object::Budget {
            left, kernel_left, ..
        }) = self.get_mut(budget)
        {
            *left += pages;
            *kernel_left += kernel;
        }
    }

    /// Moves up to `kernel` of the kernel pages left in `parent` to `child`, a
    /// budget just split from it that has none: they come back when it is
    /// destroyed.
    pub fn grant_kernel(&mut self, parent: ObjectId, child: ObjectId, kernel: usize) {
        let kernel = kernel.min(self.kernel_left(parent));
        if let Some(Object::Budget {
            kernel_left,
            kernel_total,
            parent: of,
            ..
        }) = self.get_mut(child)
        {
            assert!(
                *of == Some(parent) && *kernel_total == 0,
                "not a budget just split from this one"
            );
            *kernel_left = kernel;
            *kernel_total = kernel;
        } else {
            panic!("not a budget");
        }
        if let Some(Object::Budget { kernel_left, .. }) = self.get_mut(parent) {
            *kernel_left -= kernel;
        }
    }

    /// What is left in a budget; 0 for anything else.
    pub fn left(&self, budget: ObjectId) -> usize {
        match self.get(budget) {
            Some(Object::Budget { left, .. }) => *left,
            _ => 0,
        }
    }

    /// How many kernel pages are left in a budget; 0 for anything else.
    pub fn kernel_left(&self, budget: ObjectId) -> usize {
        match self.get(budget) {
            Some(Object::Budget { kernel_left, .. }) => *kernel_left,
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

    fn room(&self, owner: Option<ObjectId>) -> Option<usize> {
        match owner {
            None => self.kernel_room,
            Some(budget) => {
                let room = self.entry(budget).expect("no such budget").room;
                (room != NO_CHUNK).then_some(room as usize)
            }
        }
    }

    fn set_room(&mut self, owner: Option<ObjectId>, room: Option<usize>) {
        match owner {
            None => self.kernel_room = room,
            Some(budget) => {
                self.entry_mut(budget).expect("no such budget").room =
                    room.map_or(NO_CHUNK, |n| n as u32);
            }
        }
    }

    /// Puts `object` in a chunk `owner` paid for, making one if none has room.
    /// `None`, with `object` dropped, if that fails.
    fn place(&mut self, owner: Option<ObjectId>, object: Object<A>) -> Option<ObjectId> {
        let hint = self.room(owner);
        let number = match hint.filter(|&n| {
            self.chunk(n)
                .is_some_and(|c| c.owner == owner && c.used < PER_CHUNK)
        }) {
            Some(number) => number,
            None => {
                let number = self.new_chunk(owner)?;
                self.set_room(owner, Some(number));
                number
            }
        };
        let chunk = self.chunk_mut(number).expect("chunk just found");
        let slot = chunk.entries.iter().position(Option::is_none)?;
        chunk.entries[slot] = Some(Entry {
            object,
            references: 0,
            room: NO_CHUNK,
            chunks: NO_CHUNK,
        });
        chunk.used += 1;
        Some(ObjectId(number * PER_CHUNK + slot))
    }

    /// Takes one kernel page, already charged to `budget`, off both totals of
    /// it and of every budget above it, since none of them will ever have it back.
    fn spend_for_good(&mut self, budget: Option<ObjectId>) {
        let mut next = budget;
        while let Some(Object::Budget {
            total,
            kernel_total,
            parent,
            ..
        }) = next.and_then(|b| self.get_mut(b))
        {
            *total -= 1;
            *kernel_total -= 1;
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
            if !self.charge(budget, cost, cost) {
                return None;
            }
        }
        if needs_directory {
            let directory = FrameBox::blank();
            let Some(directory) = directory else {
                if let Some(budget) = owner {
                    self.refund(budget, cost, cost);
                }
                return None;
            };
            self.directories[number / PER_DIRECTORY] = Some(directory);
            self.spend_for_good(owner);
        }
        let Some(mut chunk) = FrameBox::<A, Chunk<A>>::blank() else {
            // The directory, if one was just made, stays and stays paid for.
            if let Some(budget) = owner {
                self.refund(budget, 1, 1);
            }
            return None;
        };
        chunk.owner = owner;
        let directory = self.directories[number / PER_DIRECTORY]
            .as_mut()
            .expect("made above");
        directory[number % PER_DIRECTORY] = Some(chunk);
        self.lowest_free = number + 1;
        if let Some(budget) = owner {
            self.acquire(budget);
            self.link(budget, number);
        }
        Some(number)
    }

    /// Puts chunk `number`, new, first in the list of `budget`'s.
    fn link(&mut self, budget: ObjectId, number: usize) {
        let entry = self.entry_mut(budget).expect("no such budget");
        let head = core::mem::replace(&mut entry.chunks, number as u32);
        self.chunk_mut(number).expect("just made").next = head;
        if head != NO_CHUNK {
            self.chunk_mut(head as usize).expect("listed").previous = number as u32;
        }
    }

    /// Takes chunk `number` of `budget`'s out of its list.
    fn unlink(&mut self, budget: ObjectId, number: usize) {
        let chunk = self.chunk(number).expect("listed");
        let (previous, next) = (chunk.previous, chunk.next);
        if previous == NO_CHUNK {
            self.entry_mut(budget).expect("no such budget").chunks = next;
        } else {
            self.chunk_mut(previous as usize).expect("listed").next = next;
        }
        if next != NO_CHUNK {
            self.chunk_mut(next as usize).expect("listed").previous = previous;
        }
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
            self.set_room(owner, Some(number));
            return (entry.object, None);
        }
        if let Some(budget) = owner {
            self.unlink(budget, number);
        }
        let directory = self.directories[number / PER_DIRECTORY]
            .as_mut()
            .expect("chunk found above");
        directory[number % PER_DIRECTORY] = None;
        self.lowest_free = self.lowest_free.min(number);
        if self.room(owner) == Some(number) {
            self.set_room(owner, None);
        }
        (entry.object, owner)
    }
}
