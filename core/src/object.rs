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
//! page table or a memory object's page list is charged to both,
//! and a page a program maps only to the first. Both are split down the tree
//! and come back together, so the pool frames held for programs never exceed
//! what their budgets were given of the pool (`docs/limits.md` 1.3).
//!
//! A chunk's number is its frame's number in the kernel pool, so finding an
//! object is arithmetic: there is no directory to lock or to pay for, and
//! nothing depends on how much memory there is. A bit a frame of the pool says
//! which frames are chunks (`FrameAllocator::tag`), so a number that names no
//! chunk finds nothing. An object's id is its chunk number and its place there.
//!
//! # References (`docs/review-2026-12-15.md` 12a, D4)
//!
//! An object lives while something **counts** it: a capability, a mapping, a
//! thread's or a domain's record, a chunk's pointer to its budget. Three types
//! say who holds what.
//!
//! * [`ObjectId`] (`cap.rs`) is a **weak** name: a place and a generation. It is
//!   `Copy`, counts nothing, and is what capabilities, mappings and records
//!   store. Every lookup (`get`, `get_mut`, `retain`, `reclaim`, the budget
//!   calls) compares the generation with that of the object in the place, so an
//!   id whose object has been destroyed finds nothing even once another object
//!   has taken its place; a stale id cannot reach, charge, release or destroy
//!   the newcomer. Generations come from one counter (`next_generation`, a
//!   relaxed `fetch_add` under the budget's lock when an object is made), which
//!   no object gets twice until 2^32 have been made, and are never 0, which
//!   `DEAD` has.
//! * [`Handle`] is an **owned** count: not `Copy`, not `Clone`, `#[must_use]`.
//!   Every call that makes an object returns the one `Handle` the object starts
//!   with (its count is 1 from the moment it is visible; nothing is ever
//!   reachable with none, as the old "0 until the first capability" objects
//!   were). A handle ends in exactly one of two ways, and the type system sees
//!   to it that it ends once:
//!   `Objects::release(handle)` gives the count back and may destroy the
//!   object (it consumes the handle, so a second release does not compile);
//!   `Handle::keep` passes the count to whatever stores the id next, which
//!   owes `reclaim` and `release` when it lets go. `retain` makes a further
//!   count from a handle or from a held id (a capability being copied).
//!   Dropping a handle unended is a leak: a debug assertion fires (not under
//!   another panic). `Drop` does not give the count back itself, because
//!   giving it back can destroy the object, which takes a budget's lock
//!   (`sync::rank::BUDGET`, the highest): a `Drop` runs wherever the handle
//!   goes out of scope, with whatever locks are held there, so the rank
//!   discipline would depend on every scope; the explicit `release` is at a
//!   place that was checked.
//! * What a holder keeps is therefore a weak id plus an **unwritten promise**
//!   of one count. That promise is the one reference rule the types do not
//!   state: a `reclaim` of an id gives back a count whoever stored it was owed,
//!   and a holder that reclaims twice is found only when the object's count
//!   would go below 0 (`release` asserts it) or the object is already gone (the
//!   generation check). Capabilities are the common holder and they are removed
//!   from their table exactly once, under the table's lock.
//!
//! Looking an object up through a weak id (`get`) reads the place without
//! counting. It is sound for what holds a count (the capability the id came
//! from, in a table whose lock is held, or a `Handle` the caller owns: `view`
//! borrows the object from the handle, so it cannot be released meanwhile) because that count keeps the object from
//! being destroyed: whoever drops the last one has the place to itself, and a
//! lookup with an id taken from a counted holder cannot meet that. The
//! generation check turns a stale id, which would otherwise read whatever
//! lives in the place now, into a refusal; it does not make a lookup with no
//! count behind it safe against a concurrent last release (nothing
//! does, short of never reusing the memory), and nothing here looks things up
//! that way.
//!
//! # Concurrency (`docs/locking.md` 3.2)
//!
//! Some calls hold the world lock only shared, so several cores are in here at
//! once. What they do is safe for these reasons.
//!
//! * **References** are atomic counts, as in `Arc`. An object is reached only
//!   through an id that some counted capability, mapping, chunk or handle
//!   holds, so nothing can look up an object whose last reference is being
//!   dropped, and whoever drops it has the entry to itself.
//! * **A budget's lock** guards its `left` and `kernel_left`, its list of the
//!   chunks it paid for, which of their places are taken, and where it has
//!   room. The kernel's own chunks have a lock of their own. It is a leaf: at
//!   most one is held, nothing ranked is taken under it (the rank checker sees
//!   to both), and each hold is a constant: a charge, a place in a chunk, at
//!   most with the one new chunk that takes, or a removal. No frames of an
//!   object are zeroed or freed under it.
//! * **A place in a chunk** is written only while its bit in the chunk's
//!   `occupied` is clear, under the owner's lock, and read only once the bit is
//!   seen set; it is set after the entry is written.
//! * Everything else about an object (`dying`, a domain's `how`, a context)
//!   changes only under the world lock held exclusively.
//!
//! The order in which a budget is paid back keeps the isolation guarantee
//! exact while other cores charge: frames are freed **before** the pages they
//! cost are refunded, so no core can be told it has pages of the pool that are
//! not yet free.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::sync::atomic::Ordering::{Acquire, Relaxed};
use core::sync::atomic::{AtomicBool, AtomicUsize as Count};

use crate::arch::Arch;
use crate::cap::{DEAD, Kind, ObjectId};
use crate::frames::{Class, FrameAllocator, PageList};
use crate::metrics::Metrics;
use crate::mm::PAGE;
use crate::scheduler::ThreadId;
use crate::sync::atomic::Ordering::{AcqRel, Release};
use crate::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, fence};
use crate::sync::{Guard, SpinLock, rank};

/// Objects in one chunk. Fewer under loom, whose atomics are larger.
pub const PER_CHUNK: usize = if cfg!(loom) { 8 } else { 48 };
const _: () = assert!(PER_CHUNK < 64, "`occupied` has a bit per place");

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
    /// The counts change under the budget's lock (see the module comment);
    /// `account` reads them.
    Budget {
        left: Count,
        total: Count,
        kernel_left: Count,
        kernel_total: Count,
        parent: Option<ObjectId>,
        /// How many splits from a budget the kernel made: at most
        /// `abi::budget::MAX_DEPTH`.
        depth: u8,
        /// It is being destroyed (`DESTROY`): nothing more is charged to it or
        /// to a budget split from it. Set only with the world lock held
        /// exclusively.
        dying: AtomicBool,
    },
}

/// What a budget holds, as read at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    pub left: usize,
    pub total: usize,
    pub kernel_left: usize,
    pub kernel_total: usize,
    pub parent: Option<ObjectId>,
    pub depth: u8,
    pub dying: bool,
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
            left: Count::new(pages),
            total: Count::new(pages),
            kernel_left: Count::new(kernel),
            kernel_total: Count::new(kernel),
            parent: None,
            depth: 0,
            dying: AtomicBool::new(false),
        }
    }

    /// A budget of `pages` pages and no kernel pages, a child of `parent`, at
    /// `depth`: for tests that make one by hand.
    #[cfg(any(test, feature = "fake"))]
    pub fn child_budget(pages: usize, parent: ObjectId, depth: u8) -> Self {
        Object::Budget {
            left: Count::new(pages),
            total: Count::new(pages),
            kernel_left: Count::new(0),
            kernel_total: Count::new(0),
            parent: Some(parent),
            depth,
            dying: AtomicBool::new(false),
        }
    }

    /// A budget's counts; `None` for anything else.
    pub fn account(&self) -> Option<Account> {
        match self {
            Object::Budget {
                left,
                total,
                kernel_left,
                kernel_total,
                parent,
                depth,
                dying,
            } => Some(Account {
                left: left.load(Relaxed),
                total: total.load(Relaxed),
                kernel_left: kernel_left.load(Relaxed),
                kernel_total: kernel_total.load(Relaxed),
                parent: *parent,
                depth: *depth,
                dying: dying.load(Relaxed),
            }),
            _ => None,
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
    /// Which object of this place it is: the one an `ObjectId` names has this
    /// generation, and no other has (`Objects::next_generation`). Written
    /// before the entry is seen (the `occupied` bit), never changed.
    generation: u32,
    references: AtomicUsize,
    /// For a budget: a chunk it paid for that may have room, or `NO_CHUNK`.
    /// Under its lock.
    room: AtomicU32,
    /// For a budget: the first of the chunks it paid for, a list, or
    /// `NO_CHUNK`. Under its lock.
    chunks: AtomicU32,
    /// A budget's lock; unused for anything else.
    lock: SpinLock<()>,
}

/// No chunk.
const NO_CHUNK: u32 = u32::MAX;
/// No budget paid for a chunk: it is the kernel's own.
const NO_OWNER: ObjectId = DEAD;

/// A frame of objects, in the kernel pool.
struct Chunk<A: Arch> {
    /// A bit for each place that has an object.
    occupied: AtomicU64,
    /// The budget that paid for it, or `NO_OWNER`. Never changes.
    owner: ObjectId,
    /// The next and previous chunk paid for by the same budget, or `NO_CHUNK`.
    /// Under its lock.
    next: AtomicU32,
    previous: AtomicU32,
    places: [UnsafeCell<MaybeUninit<Entry<A>>>; PER_CHUNK],
}

impl<A: Arch> Chunk<A> {
    fn owner(&self) -> Option<ObjectId> {
        (self.owner != NO_OWNER).then_some(self.owner)
    }

    /// The entry in place `slot`, if it has one.
    fn entry(&self, slot: usize) -> Option<&Entry<A>> {
        if self.occupied.load(Acquire) & (1 << slot) == 0 {
            return None;
        }
        // SAFETY: the bit is set after the entry is written (Release), and
        // cleared before the entry is taken out, which happens only when
        // nothing refers to the object, so no caller asks for it then.
        Some(unsafe { (*self.places[slot].get()).assume_init_ref() })
    }
}

/// What the scheduler counts of budget locks taken by shared calls.
#[derive(Clone, Copy)]
pub struct Meter<'a> {
    pub metrics: &'a Metrics,
    pub core: usize,
    pub now: fn() -> u64,
}

/// A budget's lock, held; counted when let go, if metered.
struct Held<'a> {
    _guard: Guard<'a, ()>,
    counted: Option<(Meter<'a>, Option<u64>, u64)>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some((meter, waited, since)) = self.counted {
            let held = (meter.now)().saturating_sub(since);
            meter.metrics.budget_lock(meter.core, waited, held);
        }
    }
}

/// Why an object could not be created and paid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChargeError {
    /// The budget lacks the pages, or memory ran out.
    NoMemory,
}

/// A reference to an object that its holder **owns**: one count of the
/// object's `references`, which keeps it alive. It is not `Copy` or `Clone`
/// (`Objects::retain` makes another, counted), and it must be given back, or
/// handed on:
///
/// * `Objects::release(handle)` gives the count back and may destroy the
///   object; it consumes the handle, so a handle cannot be released twice.
/// * `Handle::keep` hands the count to what stores the id from then on, a
///   capability, a mapping, a chunk, an object's own record: the id it returns
///   is weak, and whoever stores it owes one `Objects::reclaim` and `release`
///   when it lets go.
///
/// Dropping a handle that was neither is a leak, a count nothing will give
/// back, and a debug assertion fires. It is not given back on `Drop` because
/// giving one back can destroy the object, and that takes a budget's lock, the
/// highest of the ranks (`sync::rank`), which no `Drop` may be trusted to be
/// run under (a drop in the middle of a call holding a table lock would be a
/// rank violation found only when it ran); the explicit call stands where the
/// rank is known.
#[must_use = "a handle owns a reference: `Objects::release` it, or `keep` it where its count belongs"]
pub struct Handle {
    id: ObjectId,
    owned: bool,
}

impl Handle {
    /// A handle to the reference just counted for `id`.
    fn new(id: ObjectId) -> Handle {
        Handle { id, owned: true }
    }

    /// The object it names, weakly: for looking it up while the handle is held.
    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// Hands the count to whatever stores the id from now on. See the type.
    pub fn keep(mut self) -> ObjectId {
        self.owned = false;
        self.id
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Not while another assertion is already unwinding: that one is the
        // report, and a second panic would abort.
        #[cfg(any(test, feature = "fake"))]
        if std::thread::panicking() {
            return;
        }
        debug_assert!(
            !self.owned,
            "a Handle to {:?} was dropped, neither released nor kept: a leaked reference",
            self.id
        );
    }
}

pub struct Objects<A: Arch> {
    /// The lock of the kernel's own chunks, as a budget's is of the ones it
    /// paid for.
    kernel: SpinLock<()>,
    /// A kernel chunk that may have room, or `NO_CHUNK`; under `kernel`.
    kernel_room: AtomicU32,
    /// The generation the next object made is given: counts up, skipping 0,
    /// so an id is not matched by an object made after its own was destroyed
    /// until 2^32 objects have been made in between.
    next_generation: AtomicU32,
    machine: PhantomData<A>,
}

// SAFETY: what several cores do to an `Objects` at once is what the module comment
// describes: it counts references and locks budgets, and the places it writes
// are written under a lock and read only after a bit says they are there. It is
// sound for them to use it so on condition that each looks up only objects it
// has a count for, through a `Handle` it owns or an id its table (whose lock it
// holds) counts (a stale id is refused by its generation, but a lookup with no
// count behind it is not safe against a concurrent last release), which is how
// the scheduler uses it, and borrows nothing from `get` across a
// `release_counted`.
unsafe impl<A: Arch> Sync for Objects<A> {}
// SAFETY: it owns frames of the pool, as a `Box` owns memory, and holds no thread-bound data.
unsafe impl<A: Arch> Send for Objects<A> {}

impl<A: Arch> Default for Objects<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Arch> Objects<A> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Objects {
            kernel: SpinLock::new(()),
            kernel_room: AtomicU32::new(NO_CHUNK),
            next_generation: AtomicU32::new(1),
            machine: PhantomData,
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Objects {
            kernel: SpinLock::new(()),
            kernel_room: AtomicU32::new(NO_CHUNK),
            next_generation: AtomicU32::new(1),
            machine: PhantomData,
        }
    }

    /// A generation no object of any place has had lately, never 0.
    fn new_generation(&self) -> u32 {
        loop {
            let generation = self.next_generation.fetch_add(1, Relaxed);
            if generation != 0 {
                return generation;
            }
        }
    }

    fn pool() -> &'static FrameAllocator {
        A::kernel_frames()
    }

    /// The kernel's own object, paid for by nobody; it must not be charged to
    /// a budget. The [`Handle`] returned is its one reference. `None`, with
    /// `object` dropped, if memory runs out.
    pub fn create(&self, object: Object<A>) -> Option<Handle> {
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
        let held = self.lock(None, None);
        let placed = self.place(None, object);
        drop(held);
        // Dropped, with what it holds, outside the lock.
        placed.ok().map(Handle::new)
    }

    pub fn get(&self, id: ObjectId) -> Option<&Object<A>> {
        Some(&self.entry(id)?.object)
    }

    /// The object `handle` owns a reference to. Borrowed from the handle, so the
    /// reference cannot be given back (`release` takes the handle) while the
    /// object is looked at: the one lookup whose soundness the borrow checker
    /// states.
    pub fn view<'h>(&'h self, handle: &'h Handle) -> &'h Object<A> {
        self.get(handle.id()).expect("a handle's object is alive")
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Option<&mut Object<A>> {
        let chunk = self.chunk(id.index() / PER_CHUNK)?;
        let slot = id.index() % PER_CHUNK;
        (chunk.entry(slot)?.generation == id.generation()).then_some(())?;
        // SAFETY: the entry is there (above), and `&mut self` means nothing
        // else is looking at any object.
        Some(unsafe { &mut (*chunk.places[slot].get()).assume_init_mut().object })
    }

    /// How many chunks there are; for tests and reports. Nothing may be making
    /// or removing objects meanwhile.
    pub fn chunk_count(&self) -> usize {
        Self::pool().tagged().count()
    }

    /// Frames holding objects; for tests and reports.
    pub fn frames_used(&self) -> usize {
        self.chunk_count()
    }

    /// Chunks `budget` has paid for: a page each. As `chunk_count`.
    pub fn chunks_paid_by(&self, budget: ObjectId) -> usize {
        Self::pool()
            .tagged()
            .filter(|&n| self.chunk(n).is_some_and(|c| c.owner() == Some(budget)))
            .count()
    }

    /// Destroys every object, references or not, and frees every chunk.
    pub fn clear(&mut self) {
        while let Some(number) = Self::pool().tagged().next() {
            let chunk = self.chunk(number).expect("tagged");
            for slot in 0..PER_CHUNK {
                if chunk.entry(slot).is_some() {
                    chunk.occupied.fetch_and(!(1 << slot), AcqRel);
                    // SAFETY: it was there, `&mut self` means nothing else
                    // looks at it, and its bit is now clear.
                    drop(unsafe { (*chunk.places[slot].get()).assume_init_read() });
                }
            }
            self.free_chunk(number);
        }
        self.kernel_room.store(NO_CHUNK, Relaxed);
    }

    /// Counts one more reference to the object `id` names, and returns it as a
    /// [`Handle`]: give it back with `release`, or `keep` it where the count
    /// belongs (a capability's, a mapping's).
    ///
    /// Panics if `id` is stale, or the object has no reference left (it is
    /// being destroyed). That the caller holds a reference of its own, or that
    /// what holds one cannot let go meanwhile (a capability in a table whose
    /// lock the caller holds), is the caller's: the one thing here that no
    /// type states (`docs/locking.md` 3.2).
    pub fn retain(&self, id: ObjectId) -> Handle {
        let entry = self.entry(id).expect("no such object: a stale or dead id");
        // Relaxed, as `Arc`'s clone: a new reference is made from one that
        // exists, so the object cannot go meanwhile, and whoever is handed the
        // new one synchronizes by what hands it over.
        let before = entry.references.fetch_add(1, Relaxed);
        // Tests make objects with no count (`create_unowned`) and count them
        // one by one; nothing in the kernel does, where a count of 0 is an
        // object being destroyed.
        #[cfg(not(any(test, feature = "fake")))]
        assert!(before > 0, "retained an object with no references");
        #[cfg(any(test, feature = "fake"))]
        let _ = before;
        Handle::new(id)
    }

    /// The reference that a capability, a mapping or another object counted for
    /// `id`, as a [`Handle`] to give back with `release`: what a holder does
    /// when it lets go. Panics if `id` is stale or nothing counts it; a
    /// reference given back twice is found here, or in the `release` that
    /// follows, while any other reference keeps the object, and by this check
    /// once it is gone.
    pub fn reclaim(&self, id: ObjectId) -> Handle {
        let entry = self.entry(id).expect("no such object: a stale or dead id");
        assert!(entry.references.load(Acquire) > 0, "no reference to give back");
        Handle::new(id)
    }

    /// How many capabilities and mappings refer to the object; 0 if it is
    /// gone, or `id` is stale.
    pub fn references(&self, id: ObjectId) -> usize {
        self.entry(id).map_or(0, |e| e.references.load(Acquire))
    }

    /// `retain`, for a holder that stores the id: counts a reference for it and
    /// returns the id it keeps (a thread's budget, a domain's, a capability
    /// copy's). The holder owes `reclaim` and `release` when it lets go.
    pub fn hold(&self, id: ObjectId) -> ObjectId {
        self.retain(id).keep()
    }

    /// Gives back the reference `handle` owns. Returns true if that was the
    /// last and the object is gone. Destroying an object gives what it was
    /// charged back to its budget; if that empties its chunk, the chunk goes
    /// too, its page is refunded, and its reference to the budget is dropped,
    /// which may destroy that in turn.
    pub fn release(&mut self, handle: Handle) -> bool {
        self.release_counted(None, handle)
    }

    /// `release` where other cores may be using other objects, so `&self`: the
    /// borrow checker no longer says that nothing borrowed from `get` outlives
    /// the object. The caller owns the reference it drops and holds no `&Object`
    /// from `get` of `handle` (dropping the last reference destroys the object)
    /// or of the budget that paid for it (its chunk's reference goes then).
    pub fn release_counted(&self, meter: Option<Meter>, handle: Handle) -> bool {
        let mut next = Some(handle.keep());
        let (mut gone, mut first) = (false, true);
        while let Some(id) = next.take() {
            let entry = self.entry(id).expect("no such object");
            // Release, so that everything done with this reference is seen by
            // whoever destroys the object; Acquire, for that one (as `Arc`).
            let before = entry.references.fetch_sub(1, Release);
            assert!(before > 0, "a reference given back twice");
            if before > 1 {
                break;
            }
            fence(Acquire);
            gone |= first;
            first = false;
            let (number, slot) = (id.index() / PER_CHUNK, id.index() % PER_CHUNK);
            let chunk = self.chunk(number).expect("has the object");
            let owner = chunk.owner();
            // What it was charged, which goes back to the budget that paid for
            // the chunk once its frames are free.
            let refunds = paid_by(&entry.object).is_some();
            debug_assert!(
                paid_by(&entry.object).is_none_or(|b| Some(b) == owner),
                "charged to another than paid for its chunk"
            );
            let (pages, kernel) = if refunds { cost_of(&entry.object) } else { (0, 0) };
            // Take the entry out, under the owner's lock. The owner is kept
            // alive until it has been paid back: by the chunk's reference to it
            // if that goes with the chunk, else by one more taken here.
            let (object, emptied, held_owner) = {
                let _held = self.lock(owner, meter);
                chunk.occupied.fetch_and(!(1 << slot), AcqRel);
                // SAFETY: the bit was set, and no reference is left, so nobody
                // else reads or writes the place; it is not filled again until
                // the lock is let go.
                let entry = unsafe { (*chunk.places[slot].get()).assume_init_read() };
                let emptied = chunk.occupied.load(Acquire) == 0;
                if emptied {
                    if let Some(budget) = owner {
                        self.unlink(budget, number);
                    }
                    if self.room(owner) == Some(number) {
                        self.set_room(owner, None);
                    }
                } else {
                    self.set_room(owner, Some(number));
                }
                let owes = emptied || (pages, kernel) != (0, 0);
                if !emptied && owes {
                    if let Some(budget) = owner {
                        self.hold(budget);
                    }
                }
                (entry.object, emptied, owner.filter(|_| owes))
            };
            if let Some(Account {
                left,
                total,
                kernel_left,
                kernel_total,
                ..
            }) = object.account()
            {
                // Everything charged to it holds a reference, directly or
                // through its chunk, so has been freed and refunded by now.
                assert_eq!(left, total, "budget destroyed with pages still charged");
                assert_eq!(
                    kernel_left, kernel_total,
                    "budget destroyed with kernel pages still charged"
                );
            }
            // Dropping it frees its pages, and the frame goes, **before**
            // either is refunded.
            drop(object);
            if emptied {
                self.free_chunk(number);
            }
            if let Some(budget) = held_owner {
                let chunk_page = usize::from(emptied);
                if (pages, kernel) != (0, 0) || emptied {
                    self.refund_with(meter, budget, pages + chunk_page, kernel + chunk_page);
                }
                next = Some(budget);
            }
        }
        gone
    }

    /// Charges `budget` for `cost` pages, `kernel` of them of the kernel pool,
    /// then creates the object `make` returns, in a chunk `budget` paid for,
    /// which keeps a reference to it. A new chunk costs `budget` a page more,
    /// of the pool. Everything is undone on failure. `make` runs under the
    /// budget's lock, so does nothing that takes long.
    pub fn create_charged(
        &self,
        budget: ObjectId,
        cost: usize,
        kernel: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<Handle, ChargeError> {
        self.create_charged_with(None, budget, cost, kernel, make)
    }

    pub fn create_charged_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        cost: usize,
        kernel: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<Handle, ChargeError> {
        let held = self.lock_budget(budget, meter).ok_or(ChargeError::NoMemory)?;
        if !self.take(budget, cost, kernel) {
            return Err(ChargeError::NoMemory);
        }
        let Some(object) = make(budget) else {
            self.put_back(budget, cost, kernel);
            return Err(ChargeError::NoMemory);
        };
        match self.place(Some(budget), object) {
            Ok(id) => Ok(Handle::new(id)),
            Err(object) => {
                drop(held);
                // Frees its frames before they are refunded.
                drop(object);
                self.refund_with(meter, budget, cost, kernel);
                Err(ChargeError::NoMemory)
            }
        }
    }

    /// As `create_charged`, for an object whose `cost` and `kernel` `budget`
    /// has been charged already (an `ALLOCATE`'s): in one hold of the lock, so
    /// that no other charge comes between. On failure they are refunded.
    pub fn place_charged(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        cost: usize,
        kernel: usize,
        object: Object<A>,
    ) -> Result<Handle, ChargeError> {
        let held = self.lock_budget(budget, meter).ok_or(ChargeError::NoMemory)?;
        match self.place(Some(budget), object) {
            Ok(id) => Ok(Handle::new(id)),
            Err(object) => {
                drop(held);
                drop(object);
                self.refund_with(meter, budget, cost, kernel);
                Err(ChargeError::NoMemory)
            }
        }
    }

    /// `SPLIT`: moves `pages` of budget `parent` to a new budget split from it,
    /// and `share(left, kernel_left)` of its kernel pages (of what it had
    /// before the split), at most what it has left after. One hold of the
    /// parent's lock, so the two counts move together and no other charge sees
    /// them half moved.
    pub fn split(
        &self,
        meter: Option<Meter>,
        parent: ObjectId,
        pages: usize,
        share: impl FnOnce(usize, usize) -> usize,
    ) -> Result<Handle, ChargeError> {
        let _held = self.lock_budget(parent, meter).ok_or(ChargeError::NoMemory)?;
        let account = self.get(parent).and_then(Object::account).expect("locked");
        let share = share(account.left, account.kernel_left);
        if !self.take(parent, pages, 0) {
            return Err(ChargeError::NoMemory);
        }
        let child = Object::Budget {
            left: Count::new(pages),
            total: Count::new(pages),
            kernel_left: Count::new(0),
            kernel_total: Count::new(0),
            parent: Some(parent),
            depth: account.depth + 1,
            dying: AtomicBool::new(false),
        };
        match self.place(Some(parent), child) {
            Ok(id) => {
                // After the chunk the new budget may have needed, so that the
                // split itself never fails for want of what it gives away.
                self.grant_locked(parent, id, share);
                Ok(Handle::new(id))
            }
            Err(_) => {
                self.put_back(parent, pages, 0);
                Err(ChargeError::NoMemory)
            }
        }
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
            if dying.load(Relaxed) {
                return true;
            }
            next = *parent;
        }
        false
    }

    /// The budget that paid for `id`, whose chunk it sits in; `None` for the
    /// kernel's own objects and for what is gone.
    pub fn owner(&self, id: ObjectId) -> Option<ObjectId> {
        self.entry(id)?;
        self.chunk(id.index() / PER_CHUNK)?.owner()
    }

    /// The objects `budget` paid for: the ones in its chunks, budgets split
    /// from it among them. Nothing may be making or removing objects
    /// meanwhile (teardown, which holds the world lock exclusively).
    pub fn children(&self, budget: ObjectId) -> impl Iterator<Item = ObjectId> + '_ {
        let mut next = self
            .entry(budget)
            .map_or(NO_CHUNK, |e| e.chunks.load(Relaxed));
        core::iter::from_fn(move || {
            let number = next as usize;
            let chunk = (next != NO_CHUNK).then(|| self.chunk(number))??;
            next = chunk.next.load(Relaxed);
            Some((number, chunk))
        })
        .flat_map(|(number, chunk)| {
            (0..PER_CHUNK)
                .filter(|&slot| chunk.entry(slot).is_some())
                .map(move |slot| {
                    let place = chunk.entry(slot).expect("found above");
                    ObjectId::new(number * PER_CHUNK + slot, place.generation)
                })
        })
    }

    /// Takes `pages` from a budget, `kernel` of them from what it may have of
    /// the kernel pool. False, taking nothing, if it lacks either or is being
    /// destroyed.
    pub fn charge(&self, budget: ObjectId, pages: usize, kernel: usize) -> bool {
        self.charge_with(None, budget, pages, kernel)
    }

    pub fn charge_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        pages: usize,
        kernel: usize,
    ) -> bool {
        let Some(_held) = self.lock_budget(budget, meter) else {
            return false;
        };
        self.take(budget, pages, kernel)
    }

    /// Gives back what `charge` took.
    pub fn refund(&self, budget: ObjectId, pages: usize, kernel: usize) {
        self.refund_with(None, budget, pages, kernel);
    }

    pub fn refund_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        pages: usize,
        kernel: usize,
    ) {
        if let Some(_held) = self.lock_budget(budget, meter) {
            self.put_back(budget, pages, kernel);
        }
    }

    /// Moves up to `kernel` of the kernel pages left in `parent` to `child`, a
    /// budget just split from it that has none: they come back when it is
    /// destroyed.
    pub fn grant_kernel(&self, parent: ObjectId, child: ObjectId, kernel: usize) {
        let _held = self.lock_budget(parent, None).expect("not a budget");
        self.grant_locked(parent, child, kernel);
    }

    /// What is left in a budget; 0 for anything else.
    pub fn left(&self, budget: ObjectId) -> usize {
        self.get(budget)
            .and_then(Object::account)
            .map_or(0, |a| a.left)
    }

    /// How many kernel pages are left in a budget; 0 for anything else.
    pub fn kernel_left(&self, budget: ObjectId) -> usize {
        self.get(budget)
            .and_then(Object::account)
            .map_or(0, |a| a.kernel_left)
    }

    fn chunk(&self, number: usize) -> Option<&Chunk<A>> {
        let pool = Self::pool();
        if !pool.is_tagged(number) {
            return None;
        }
        let at = A::kernel_virt(pool.address_of(number)) as *const Chunk<A>;
        // SAFETY: a tagged frame of the pool is a chunk, initialized before it
        // was tagged, and it is untagged before the frame is freed, which is
        // only when it has no object, so no caller with a live id, and no
        // exclusive holder, can still be reading it.
        Some(unsafe { &*at })
    }

    fn entry(&self, id: ObjectId) -> Option<&Entry<A>> {
        let entry = self.chunk(id.index() / PER_CHUNK)?.entry(id.index() % PER_CHUNK)?;
        // A stale id: the object it named is gone, and another is in its place.
        (entry.generation == id.generation()).then_some(entry)
    }

    /// The lock of budget `owner`, or of the kernel's chunks. `owner` must be
    /// there.
    fn lock<'a>(&'a self, owner: Option<ObjectId>, meter: Option<Meter<'a>>) -> Held<'a> {
        let lock = match owner {
            None => &self.kernel,
            Some(budget) => &self.entry(budget).expect("no such budget").lock,
        };
        let Some(meter) = meter else {
            return Held {
                _guard: lock.lock_rank(rank::BUDGET),
                counted: None,
            };
        };
        let (guard, waited) = lock.lock_rank_timed(rank::BUDGET, meter.now);
        Held {
            _guard: guard,
            counted: Some((meter, waited, (meter.now)())),
        }
    }

    /// As `lock`, for what may not be a budget.
    fn lock_budget<'a>(&'a self, budget: ObjectId, meter: Option<Meter<'a>>) -> Option<Held<'a>> {
        matches!(self.get(budget), Some(Object::Budget { .. }))
            .then(|| self.lock(Some(budget), meter))
    }

    /// `charge`, with the budget's lock held: the dying flags are read under
    /// it, so a charge either finished before a `DESTROY` looked for what the
    /// budget paid for, or sees the flag.
    fn take(&self, budget: ObjectId, pages: usize, kernel: usize) -> bool {
        debug_assert!(kernel <= pages, "a kernel page is a page");
        if self.doomed(budget) {
            return false;
        }
        let Some(Object::Budget {
            left, kernel_left, ..
        }) = self.get(budget)
        else {
            return false;
        };
        let (l, k) = (left.load(Relaxed), kernel_left.load(Relaxed));
        if l < pages || k < kernel {
            return false;
        }
        left.store(l - pages, Relaxed);
        kernel_left.store(k - kernel, Relaxed);
        true
    }

    /// `refund`, with the budget's lock held.
    fn put_back(&self, budget: ObjectId, pages: usize, kernel: usize) {
        if let Some(Object::Budget {
            left, kernel_left, ..
        }) = self.get(budget)
        {
            left.store(left.load(Relaxed) + pages, Relaxed);
            kernel_left.store(kernel_left.load(Relaxed) + kernel, Relaxed);
        }
    }

    /// `grant_kernel`, with the parent's lock held.
    fn grant_locked(&self, parent: ObjectId, child: ObjectId, kernel: usize) {
        let kernel = kernel.min(self.kernel_left(parent));
        if let Some(Object::Budget {
            kernel_left,
            kernel_total,
            parent: of,
            ..
        }) = self.get(child)
        {
            assert!(
                *of == Some(parent) && kernel_total.load(Relaxed) == 0,
                "not a budget just split from this one"
            );
            // Nobody else has the child's id yet.
            kernel_left.store(kernel, Relaxed);
            kernel_total.store(kernel, Relaxed);
        } else {
            panic!("not a budget");
        }
        if let Some(Object::Budget { kernel_left, .. }) = self.get(parent) {
            kernel_left.store(kernel_left.load(Relaxed) - kernel, Relaxed);
        }
    }

    fn room(&self, owner: Option<ObjectId>) -> Option<usize> {
        let room = match owner {
            None => &self.kernel_room,
            Some(budget) => &self.entry(budget).expect("no such budget").room,
        }
        .load(Relaxed);
        (room != NO_CHUNK).then_some(room as usize)
    }

    fn set_room(&self, owner: Option<ObjectId>, room: Option<usize>) {
        match owner {
            None => &self.kernel_room,
            Some(budget) => &self.entry(budget).expect("no such budget").room,
        }
        .store(room.map_or(NO_CHUNK, |n| n as u32), Relaxed);
    }

    /// Puts `object` in a chunk `owner` paid for, making one if none has room,
    /// with `owner`'s lock held. `object` back if that fails.
    fn place(&self, owner: Option<ObjectId>, object: Object<A>) -> Result<ObjectId, Object<A>> {
        let full = (1u64 << PER_CHUNK) - 1;
        let hint = self.room(owner).filter(|&n| {
            self.chunk(n)
                .is_some_and(|c| c.owner() == owner && c.occupied.load(Acquire) != full)
        });
        let number = match hint {
            Some(number) => number,
            None => {
                let Some(number) = self.new_chunk(owner) else {
                    return Err(object);
                };
                self.set_room(owner, Some(number));
                number
            }
        };
        let chunk = self.chunk(number).expect("chunk just found");
        let slot = chunk.occupied.load(Acquire).trailing_ones() as usize;
        assert!(slot < PER_CHUNK, "a chunk with room is full");
        let generation = self.new_generation();
        let entry = Entry {
            object,
            generation,
            // The one `Handle` the caller is given counts for it.
            references: AtomicUsize::new(1),
            room: AtomicU32::new(NO_CHUNK),
            chunks: AtomicU32::new(NO_CHUNK),
            lock: SpinLock::new(()),
        };
        // SAFETY: the place is empty (its bit is clear), so nobody reads it,
        // and only a holder of the owner's lock, as the caller is, writes it.
        unsafe { (*chunk.places[slot].get()).write(entry) };
        chunk.occupied.fetch_or(1 << slot, AcqRel);
        Ok(ObjectId::new(number * PER_CHUNK + slot, generation))
    }

    /// A new, empty chunk, paid for by `owner`, which it keeps a reference to.
    /// With `owner`'s lock held.
    fn new_chunk(&self, owner: Option<ObjectId>) -> Option<usize> {
        if let Some(budget) = owner {
            if !self.take(budget, 1, 1) {
                return None;
            }
        }
        const {
            assert!(size_of::<Chunk<A>>() <= PAGE, "a chunk is a frame");
        }
        let pool = Self::pool();
        let Some(frame) = pool.allocate::<A>() else {
            if let Some(budget) = owner {
                self.put_back(budget, 1, 1);
            }
            return None;
        };
        assert!(frame.class() == Class::Kernel);
        let number = pool.index_of(frame.address()).expect("a frame of the pool");
        let at = A::kernel_virt(frame.address()) as *mut Chunk<A>;
        // SAFETY: the frame is ours alone, mapped at `at`, zeroed, and large and
        // aligned enough for a chunk (checked above). The places need no
        // value: they are `MaybeUninit`. The tag, set after, is what lets
        // anyone else look.
        unsafe {
            (&raw mut (*at).occupied).write(AtomicU64::new(0));
            (&raw mut (*at).owner).write(owner.unwrap_or(NO_OWNER));
            (&raw mut (*at).next).write(AtomicU32::new(NO_CHUNK));
            (&raw mut (*at).previous).write(AtomicU32::new(NO_CHUNK));
        }
        pool.tag(number);
        // The frame has no `Drop`; the tag holds it now.
        let _ = frame;
        if let Some(budget) = owner {
            self.hold(budget);
            self.link(budget, number);
        }
        Some(number)
    }

    /// Frees the frame of chunk `number`, which has no object and is in no
    /// budget's list.
    fn free_chunk(&self, number: usize) {
        let pool = Self::pool();
        let address = pool.address_of(number);
        pool.untag(number);
        let at = A::kernel_virt(address) as *mut Chunk<A>;
        // SAFETY: the chunk is empty and untagged, so it is the caller's alone.
        unsafe { core::ptr::drop_in_place(&raw mut (*at).occupied) };
        pool.give_back(address);
    }

    /// Puts chunk `number`, new, first in the list of `budget`'s, whose lock is
    /// held.
    fn link(&self, budget: ObjectId, number: usize) {
        let entry = self.entry(budget).expect("no such budget");
        let head = entry.chunks.load(Relaxed);
        entry.chunks.store(number as u32, Relaxed);
        self.chunk(number).expect("just made").next.store(head, Relaxed);
        if head != NO_CHUNK {
            let head = self.chunk(head as usize).expect("listed");
            head.previous.store(number as u32, Relaxed);
        }
    }

    /// Takes chunk `number` of `budget`'s, whose lock is held, out of its list.
    fn unlink(&self, budget: ObjectId, number: usize) {
        let chunk = self.chunk(number).expect("listed");
        let (previous, next) = (
            chunk.previous.load(Relaxed),
            chunk.next.load(Relaxed),
        );
        if previous == NO_CHUNK {
            let entry = self.entry(budget).expect("no such budget");
            entry.chunks.store(next, Relaxed);
        } else {
            let previous = self.chunk(previous as usize).expect("listed");
            previous.next.store(next, Relaxed);
        }
        if next != NO_CHUNK {
            let next = self.chunk(next as usize).expect("listed");
            next.previous.store(previous, Relaxed);
        }
    }
}

/// The pages, and kernel pages, an object was charged for, apart from its place
/// in a chunk.
fn cost_of<A: Arch>(object: &Object<A>) -> (usize, usize) {
    match object {
        Object::Memory { pages, .. } => (
            Object::<A>::memory_cost(pages.len()),
            Object::<A>::MEMORY_KERNEL,
        ),
        Object::Budget {
            total,
            kernel_total,
            ..
        } => (total.load(Relaxed), kernel_total.load(Relaxed)),
        _ => (0, 0),
    }
}

/// The budget that `cost_of` was charged to.
fn paid_by<A: Arch>(object: &Object<A>) -> Option<ObjectId> {
    match object {
        Object::Memory { budget, .. } => *budget,
        Object::Budget { parent, .. } => *parent,
        _ => None,
    }
}

/// What tests and the fuzzers use, written for objects counted by hand: an
/// object that starts with no references, one reference at a time added and
/// given back by id. Not in the kernel, where a count passes through a
/// [`Handle`].
#[cfg(any(test, feature = "fake"))]
impl<A: Arch> Objects<A> {
    /// As `create`, with no reference counted: the object stays until one is
    /// counted (`acquire_id`) and given back.
    pub fn create_unowned(&self, object: Object<A>) -> Option<ObjectId> {
        self.create(object).map(|handle| self.forget_count(handle))
    }

    /// As `create_charged`, with no reference counted.
    pub fn create_charged_unowned(
        &self,
        budget: ObjectId,
        cost: usize,
        kernel: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<ObjectId, ChargeError> {
        self.create_charged(budget, cost, kernel, make)
            .map(|handle| self.forget_count(handle))
    }

    /// As `split`, with no reference counted.
    pub fn split_unowned(
        &self,
        parent: ObjectId,
        pages: usize,
        share: impl FnOnce(usize, usize) -> usize,
    ) -> Result<ObjectId, ChargeError> {
        self.split(None, parent, pages, share)
            .map(|handle| self.forget_count(handle))
    }

    /// Gives up the count `handle` owns without giving it back: the object is
    /// left with one reference fewer, possibly none.
    pub fn forget_count(&self, handle: Handle) -> ObjectId {
        let id = handle.keep();
        self.entry(id).expect("just made").references.store(0, Relaxed);
        id
    }

    /// Counts one reference, even to an object with none.
    pub fn acquire_id(&self, id: ObjectId) {
        let entry = self.entry(id).expect("no such object");
        entry.references.fetch_add(1, Relaxed);
    }

    /// Gives back one reference. True if that destroyed the object.
    pub fn release_id(&mut self, id: ObjectId) -> bool {
        let handle = self.reclaim(id);
        self.release(handle)
    }

    /// As `release_id`, for `&self`.
    pub fn release_counted_id(&self, meter: Option<Meter>, id: ObjectId) -> bool {
        self.release_counted(meter, self.reclaim(id))
    }
}
