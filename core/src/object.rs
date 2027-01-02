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
//! A budget counts one thing: its **pages**, what it may have the kernel use
//! for it, whether the frame is one a program maps or one the kernel uses for
//! the program (a chunk, a page table, the tree that lists a memory object's
//! pages). The kernel
//! pool is only where such a frame comes from first: when it is empty a kernel
//! object takes a frame of sandbox memory and maps it (`frames`,
//! `docs/limits.md` section 3). So the frames held for a budget, of either
//! kind, never exceed the pages it was given of the one pool of memory, and one
//! budget cannot take memory another was given.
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
//! # Memory being freed (`docs/limits.md` 4.4 step 3)
//!
//! A memory object has any number of pages (`frames::PageTree`), and no hold
//! of a lock may free more than a bounded number of them. So when the last
//! reference to one goes, its *identity* goes at once, as for any object (its
//! place is free, no id finds it), but a tree of more than one level is not
//! freed: it is put last on its budget's list of trees **being freed**
//! (`release_noting`, `enqueue`), still charged, holding the reference to
//! the budget that the object's chunk held for it. The kernel's own memory
//! has a list of its own. A list is first in, first out; each tree on it has
//! a ticket, from a counter that only grows, and `Owed` (a budget and a
//! ticket) is how a caller says "what I left there": `owed` is true while a
//! tree with that ticket or an earlier one is listed. `free_step` takes up
//! to so many pages off the end of the first tree, frees them and then
//! refunds them, and takes the tree off when it is empty. The list is linked
//! through three words of each tree's root, so listing a tree allocates
//! nothing and cannot fail. Who calls `free_step`, and when, is the
//! scheduler's business (`scheduler/mapping.rs` `drain`).
//!
//! A budget with a list is not whole (`left < total`) and is referred to by
//! its trees, so it is not destroyed with a list: `DESTROY` frees the list
//! first, a step at a time.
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
//! * **A budget's lock** guards its `left`, its list of the
//!   chunks it paid for, which of their places are taken, and where it has
//!   room. The kernel's own chunks have a lock of their own. It is a leaf: at
//!   most one is held, nothing ranked is taken under it (the rank checker sees
//!   to both), and each hold is a constant: a charge, a place in a chunk, at
//!   most with the one new chunk that takes, or a removal. No frames of an
//!   object are zeroed or freed under it. Its list of trees being freed is
//!   under it too: a tree is linked in or out in a constant (`enqueue`,
//!   which a shared section may do). `free_step`, which only exclusive
//!   holders of the world lock call, reads which tree is first under it,
//!   frees from that tree with no budget lock held (nobody else frees while
//!   the world is held exclusively, and nobody queues), and unlinks the
//!   tree under it when no page is left.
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
use crate::frames::{Class, FrameAllocator, PageTree};
use crate::metrics::Metrics;
use crate::mm::PAGE;
use crate::records::RecordId;
use crate::scheduler::ThreadId;
use crate::sync::atomic::Ordering::{AcqRel, Release};
use crate::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, fence};
use crate::sync::{Guard, SpinLock, rank};
use crate::tree::Holders;

/// Objects in one chunk. Fewer under loom, whose atomics are larger.
pub const PER_CHUNK: usize = if cfg!(loom) { 8 } else { 48 };
const _: () = assert!(PER_CHUNK < 64, "`occupied` has a bit per place");

/// Why `set_slots` refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitError {
    Gone,
    NotPermitted,
    NoMemory,
}

/// The fixed tables of the scheduler that a budget counts what it takes of
/// (`docs/design-program-limits.md`): a slot of one is not paid for in pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Domains = 0,
    Threads = 1,
    Dma = 2,
}

/// A budget's counts of the pools, in one word: a lane of 8 bits each, from
/// the low end `Table` by `Table`. The fourth lane of a budget's `slots_total` holds
/// `CUT` when its counts were taken from its parent's, which are given back
/// when it goes.
pub mod slots {
    use super::Table;
    /// What the lanes of the tables hold; the rest is not a count.
    pub const MASK: u32 = (1 << 24) - 1;
    /// In `slots_total`: the counts came out of the parent's.
    pub const CUT: u32 = 1 << 24;
    /// The most a lane holds.
    pub const MOST: u32 = 0xff;
    /// A word of counts.
    pub const fn pack(domains: u32, threads: u32, dma: u32) -> u32 {
        domains | threads << 8 | dma << 16
    }
    /// What a root budget has: the size of each table.
    pub const TABLES: u32 = pack(
        crate::scheduler::MAX_DOMAINS as u32,
        crate::scheduler::MAX_THREADS as u32,
        crate::dma::SPACES as u32,
    );
    #[cfg(not(any(loom, miri, all(test, feature = "domains-64"))))]
    const _: () = assert!(
        crate::scheduler::MAX_DOMAINS as u64 == abi::limits::DOMAINS
            && crate::scheduler::MAX_THREADS as u64 == abi::limits::THREADS
    );
    const _: () = assert!(
        crate::scheduler::MAX_DOMAINS <= MOST as usize
            && crate::scheduler::MAX_THREADS <= MOST as usize
            && crate::dma::SPACES <= MOST as usize,
        "a lane of counts holds a table"
    );
    /// The count of `table` in `word`.
    pub const fn of(word: u32, table: Table) -> u32 {
        word >> (8 * table as u32) & MOST
    }
    /// The word of one slot of `table`.
    pub const fn one(table: Table) -> u32 {
        1 << (8 * table as u32)
    }
    /// The lane-wise smaller of two words of counts.
    pub const fn least(a: u32, b: u32) -> u32 {
        let mut out = 0;
        let mut lane = 0;
        while lane < 3 {
            let (x, y) = (a >> (8 * lane) & MOST, b >> (8 * lane) & MOST);
            out |= (if x < y { x } else { y }) << (8 * lane);
            lane += 1;
        }
        out
    }
}

/// Where an IPC object's state lives: its number in the kernel's table of
/// endpoints, notifications or reply objects, whose entries each have a lock
/// of their own. The object here is what is counted and paid for; the slot is
/// what the IPC path locks, found from a capability without looking here.
pub type Slot = u16;

/// The slot of an object not yet given one.
pub const UNASSIGNED: Slot = Slot::MAX;

/// No domain pays for a context (`Object::Context::payer`).
pub const NO_PAYER: u8 = u8::MAX;

/// The kernel's own services that are capabilities, by the slot their
/// capabilities carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// The random number generator: `ENTROPY_READ`, `ENTROPY_ADD`.
    Entropy = 0,
    /// The wall clock: `TIME_READ`, `TIME_SET`, `TIME_SET_FROM`.
    WallClock = 1,
    /// The kernel's console, for text: `PRINT`.
    Print = 2,
}

pub enum Object<A: Arch> {
    /// The domain ring owns a reference until the reservation is removed.
    Region {
        mapped: Option<RecordId>,
        /// The domain it is in and where it starts there: fixed when it is
        /// made, so that a region call reads no record.
        domain: u8,
        start: usize,
        attachment: Option<crate::frames::FrameBox<A, crate::pager::Attachment>>,
    },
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
    /// and core a thread bound to it runs with, and that thread, if `bound`.
    /// The thread holds no reference: the context goes with its last
    /// capability, and the scheduler unbinds it then.
    ///
    /// Its CPU budget and period are in nanoseconds, 0 for none; a period is
    /// at most a second, so each fits 32 bits, and the object stays the size
    /// of the others. While a thread is bound, the account they make
    /// (`reserve`) is in the scheduler's table, under a lock of its own.
    /// While none is, `resume` says until when the budget counts as used up:
    /// the end of the period it was unbound in, if it had used any of it.
    Context {
        priority: u16,
        core: u32,
        bound: bool,
        thread: ThreadId,
        budget: u32,
        period: u32,
        resume: u64,
        /// The domain whose share of CPU pays for the budget, the last to
        /// set it: its slot (`NO_PAYER` for none) and, in 32 bits, which use
        /// of the slot it is.
        payer: u8,
        payer_generation: u32,
        /// Its numbers were waiting for their first period (the scheduler
        /// keeps what it knows of those before them).
        unstarted: bool,
    },
    /// The authority to ask for devices: one, made at boot.
    DeviceControl,
    /// A service of the kernel's own, made at boot
    /// (`docs/entropy-and-time.md`). It has no state here: the scheduler has.
    /// The object goes by its count like any other, when the last capability
    /// to it is deleted; the service then cannot be reached until reboot.
    Service(Service),
    /// The registers of a device: `pages` pages at physical `base`, which are
    /// not RAM, so are never zeroed, charged or freed. `slot` is the claim
    /// that keeps anyone else from asking for them.
    DeviceMemory {
        base: usize,
        pages: usize,
        slot: Slot,
        /// The first of its mappings (`records`, the `OBJECT` ring).
        mapped: Option<RecordId>,
    },
    /// An interrupt line; `slot` is where the scheduler keeps its state.
    Interrupt { line: u32, slot: Slot },
    /// `count` I/O ports from `first`.
    Ports { first: u16, count: u16, slot: Slot },
    /// A PCI function a program holds (`docs/iommu.md`): `address` is its
    /// segment, bus, device and function, and `slot` the claim on it.
    Function { address: u32, slot: Slot },
    /// A DMA space: what a device may reach. Its tables and windows are the
    /// scheduler's (`crate::dma`), in `slot`.
    Dma { slot: Slot },
    /// Pages that holders with the read right can map, and the budget they
    /// were charged to, if any.
    Memory {
        pages: PageTree<A>,
        regions: Option<RecordId>,
        budget: Option<ObjectId>,
        /// The first of its mappings (`records`, the `OBJECT` ring). Each
        /// holds a reference, so there is none when the object goes.
        mapped: Option<RecordId>,
    },
    /// Pages of memory that holders with the spend right may have the kernel
    /// use for them: `left` of `total`. A budget split from a `parent` gives
    /// its total back to it when destroyed, by which time everything charged
    /// to it has been freed.
    /// The counts change under the budget's lock (see the module comment);
    /// `account` reads them.
    Budget {
        left: Count,
        total: Count,
        parent: Option<ObjectId>,
        /// How many splits from a budget the kernel made: at most
        /// `abi::budget::MAX_DEPTH`.
        depth: u8,
        /// It is being destroyed (`DESTROY`): nothing more is charged to it or
        /// to a budget split from it. Set only with the world lock held
        /// exclusively.
        dying: AtomicBool,
        /// The last of the trees of memory it paid for that are **being
        /// freed** (the module comment), by its root's address, or 0. Under
        /// its lock.
        freeing: Count,
        /// What it may still take of the scheduler's fixed tables, and what it
        /// had (`slots`). Under its lock, as `left` and `total` are.
        slots_left: AtomicU32,
        slots_total: AtomicU32,
    },
    /// A range of blocks (`abi::call::RANGE_CREATE`). `origin` is 0 when this
    /// object is a root: `RANGE_INFO` then answers this object's own packed
    /// id. A derived range stores the root's packed id, so a driver can tell
    /// a range it handed out from one a caller made for itself. The fields do
    /// not change. The kernel does not know which device a root names.
    Range {
        start: u64,
        blocks: u64,
        write: bool,
        origin: u64,
    },
}

/// What a budget holds, as read at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    pub left: usize,
    pub total: usize,
    pub parent: Option<ObjectId>,
    pub depth: u8,
    pub dying: bool,
    /// Its counts of the fixed tables, `left` and `total` (`slots`).
    pub slots_left: u32,
    pub slots_total: u32,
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
            bound: false,
            thread: ThreadId {
                slot: 0,
                generation: 0,
            },
            budget: 0,
            period: 0,
            resume: 0,
            payer: NO_PAYER,
            payer_generation: 0,
            unstarted: false,
        }
    }

    /// The thread a scheduling context is bound to, if this is one and it is.
    pub fn bound_thread(&self) -> Option<ThreadId> {
        match *self {
            Object::Context { bound: true, thread, .. } => Some(thread),
            _ => None,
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
            Object::Function { slot, .. } => (Kind::Function, *slot),
            Object::Dma { slot } => (Kind::Dma, *slot),
            Object::Service(which) => (Kind::Service, *which as Slot),
            _ => (Kind::Other, 0),
        }
    }

    /// `count` zeroed pages, taken in one go; `None` if memory runs out or
    /// `count` is more than a tree holds. The caller charges `budget` for
    /// `memory_cost(count)` and acquires it.
    pub fn memory(count: usize, budget: Option<ObjectId>) -> Option<Self> {
        Some(Object::Memory {
            regions: None,
            pages: PageTree::<A>::allocate(count)?,
            budget,
            mapped: None,
        })
    }

    /// A memory object of the kernel's own, charged to nobody, holding
    /// `bytes` and zeroes after them, made in one go (at boot); `None` if
    /// memory runs out or `bytes` are empty.
    pub fn memory_holding(bytes: &[u8]) -> Option<Self> {
        let count = bytes.len().div_ceil(crate::mm::PAGE);
        if count == 0 {
            return None;
        }
        let mut pages = PageTree::<A>::allocate(count)?;
        pages.fill(bytes);
        Some(Object::Memory {
            regions: None,
            pages,
            budget: None,
            mapped: None,
        })
    }

    /// A memory object over `count` pages of the kernel's own at physical
    /// `base` ([`PageTree::over`]), charged to nobody: the log. The kernel
    /// keeps a reference for ever, so that it is never dropped.
    pub fn memory_over(base: usize, count: usize) -> Option<Self> {
        Some(Object::Memory {
            regions: None,
            pages: PageTree::<A>::over(base, count)?,
            budget: None,
            mapped: None,
        })
    }

    /// What a memory object of `count` pages costs: the pages and the frames
    /// that list them (`PageTree::cost`). Panics past what a tree holds.
    pub fn memory_cost(count: usize) -> usize {
        PageTree::<A>::cost(count, PageTree::<A>::FAN_LOG).expect("more pages than a memory object has")
    }

    /// A budget of `pages`.
    pub fn budget(pages: usize) -> Self {
        Object::Budget {
            left: Count::new(pages),
            total: Count::new(pages),
            parent: None,
            depth: 0,
            dying: AtomicBool::new(false),
            freeing: Count::new(0),
            slots_left: AtomicU32::new(slots::TABLES),
            slots_total: AtomicU32::new(slots::TABLES),
        }
    }

    /// A budget of `pages` pages, a child of `parent`, at `depth`: for tests that make one by hand.
    #[cfg(any(test, feature = "fake"))]
    pub fn child_budget(pages: usize, parent: ObjectId, depth: u8) -> Self {
        Object::Budget {
            left: Count::new(pages),
            total: Count::new(pages),
            parent: Some(parent),
            depth,
            dying: AtomicBool::new(false),
            freeing: Count::new(0),
            slots_left: AtomicU32::new(slots::TABLES),
            slots_total: AtomicU32::new(slots::TABLES),
        }
    }

    /// A budget's counts; `None` for anything else.
    pub fn account(&self) -> Option<Account> {
        match self {
            Object::Budget {
                left,
                total,
                parent,
                depth,
                dying,
                slots_left,
                slots_total,
                ..
            } => Some(Account {
                left: left.load(Relaxed),
                total: total.load(Relaxed),
                parent: *parent,
                depth: *depth,
                dying: dying.load(Relaxed),
                slots_left: slots_left.load(Relaxed),
                slots_total: slots_total.load(Relaxed),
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

    /// The first of a memory or region object's mappings; `None` for anything else.
    pub fn mapped(&self) -> Option<RecordId> {
        match self {
            Object::Region { mapped, .. } | Object::Memory { mapped, .. } | Object::DeviceMemory { mapped, .. } => *mapped,
            _ => None,
        }
    }

    /// Where a memory object names the first of its mappings.
    pub fn mapped_mut(&mut self) -> Option<&mut Option<RecordId>> {
        match self {
            Object::Region { mapped, .. } | Object::Memory { mapped, .. } | Object::DeviceMemory { mapped, .. } => Some(mapped),
            _ => None,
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
    /// Capabilities to it in tables that are neither being deleted nor dead,
    /// in the low half, and those of them with `CONTROL` in the high one
    /// (`count_capability`).
    held: AtomicU32,
    /// For a budget: a chunk it paid for that may have room, or `NO_CHUNK`.
    /// Under its lock.
    room: AtomicU32,
    /// For a budget: the first of the chunks it paid for, a list, or
    /// `NO_CHUNK`. Under its lock.
    chunks: AtomicU32,
    /// A budget's lock; unused for anything else.
    lock: SpinLock<()>,
}

/// What a budget uses of what it does not pay for in pages.
#[cfg(feature = "slots-report")]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Use {
    /// Of the scheduler's fixed tables: a word of counts (`slots`).
    pub tables: u32,
    /// Endpoints, notifications, reply objects and pager places.
    pub pools: [u16; 4],
}

/// Which of `Use::pools` a pager place is in.
#[cfg(feature = "slots-report")]
pub const PAGER_POOL: usize = 3;

/// A budget's use of the fixed tables and pools, at most.
#[cfg(feature = "slots-report")]
#[derive(Clone, Copy)]
struct Peak {
    id: ObjectId,
    name: Option<crate::name::Name>,
    total: u32,
    /// What it has of the pools now.
    pools: [u16; 4],
    most: Use,
    /// What `most` was when the row was last said.
    said: Option<Use>,
    /// The budget is gone: once said, the row is another's.
    gone: bool,
}

/// `default_share` that copies the parent's counts and takes none.
const NOT_CUT: u32 = u32::MAX;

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
    /// Per place: the capabilities in tables that name the object there, those
    /// being deleted among them (`Objects::holders`). Beside the entries, where
    /// the page has room for it and an entry has not.
    holders: [Holders; PER_CHUNK],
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

/// Memory that is being freed and that somebody means to see freed: the list
/// it is on (a budget's, or the kernel's own) and its ticket there
/// (`Objects::owed`). It names nothing that can dangle: a budget that is gone
/// has no list, and a ticket is never given twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owed {
    pub budget: Option<ObjectId>,
    pub ticket: u64,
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
    /// The last of the kernel's own trees of memory that are being freed, as
    /// a budget's `freeing`; under `kernel`.
    kernel_freeing: Count,
    /// The ticket the next tree to be freed is given: they only grow.
    next_ticket: core::sync::atomic::AtomicU64,
    /// What a budget split from another takes of the fixed tables when the
    /// caller says nothing: `slots::MASK` and over, the whole of what the
    /// parent has *without taking it* (a copy: nothing is limited more than
    /// by the tables), else counts cut from the parent's, as pages are.
    default_share: AtomicU32,
    /// What budgets took of the fixed tables, at most (`slots-report`).
    #[cfg(feature = "slots-report")]
    peaks: SpinLock<[Option<Peak>; 32]>,
    /// Uses that found every row of `peaks` taken, not yet said.
    #[cfg(feature = "slots-report")]
    unnoted: core::sync::atomic::AtomicU32,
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
            kernel_freeing: Count::new(0),
            next_ticket: core::sync::atomic::AtomicU64::new(1),
            default_share: AtomicU32::new(NOT_CUT),
            #[cfg(feature = "slots-report")]
            peaks: SpinLock::new([None; 32]),
            #[cfg(feature = "slots-report")]
            unnoted: core::sync::atomic::AtomicU32::new(0),
            machine: PhantomData,
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        Objects {
            kernel: SpinLock::new(()),
            kernel_room: AtomicU32::new(NO_CHUNK),
            next_generation: AtomicU32::new(1),
            kernel_freeing: Count::new(0),
            next_ticket: core::sync::atomic::AtomicU64::new(1),
            default_share: AtomicU32::new(NOT_CUT),
            #[cfg(feature = "slots-report")]
            peaks: SpinLock::new([None; 32]),
            #[cfg(feature = "slots-report")]
            unnoted: core::sync::atomic::AtomicU32::new(0),
            machine: PhantomData,
        }
    }

    /// A generation no object of any place has had lately, never 0.
    ///
    /// "Lately" is 2^32 objects. A capability's id is checked while the
    /// capability holds its object, so the wrap never mattered to one. An
    /// unmap notice names its notification weakly for as long as the
    /// mapping lives (`records::Record::notice`): after 2^32 more objects
    /// have been made, a notification in the same place could have the
    /// generation again and be signalled in the old one's stead, one bit
    /// for hours of work (`docs/review-recover-3-6.md`, R-10). Nothing is
    /// done about it; a wider generation in the record is the fix if it
    /// comes to matter.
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
                    | Object::Service(_)
                    | Object::DeviceMemory { .. }
                    | Object::Interrupt { .. }
                    | Object::Ports { .. }
                    | Object::Function { .. }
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
                    let entry = unsafe { (*chunk.places[slot].get()).assume_init_read() };
                    if let Object::Budget { freeing, .. } = &entry.object {
                        Self::drop_list(freeing);
                    }
                    drop(entry);
                }
            }
            self.free_chunk(number);
        }
        self.kernel_room.store(NO_CHUNK, Relaxed);
        Self::drop_list(&self.kernel_freeing);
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

    /// The list of the capabilities in tables that name `id` (`Tree::join`),
    /// being deleted or not; `None` if it is gone or dead. What the kernel
    /// itself holds, a fault handler or a pager, is not on it.
    pub fn holders(&self, id: ObjectId) -> Option<&Holders> {
        self.entry(id)?;
        Some(&self.chunk(id.index() / PER_CHUNK)?.holders[id.index() % PER_CHUNK])
    }

    /// How many capabilities and mappings refer to the object; 0 if it is
    /// gone, or `id` is stale.
    pub fn references(&self, id: ObjectId) -> usize {
        self.entry(id).map_or(0, |e| e.references.load(Acquire))
    }

    /// A capability to `id` can now be used from a table: it was put there.
    /// Atomic, as a call that holds the world lock shared makes capabilities.
    /// Nothing for a dead one.
    pub fn count_capability(&self, id: ObjectId, control: bool) {
        if let Some(entry) = self.entry(id) {
            let before = entry.held.fetch_add(Self::one_held(control), Relaxed);
            // `cap::SLOTS` a domain: far from the sixteen bits.
            debug_assert!(before & 0xffff < 0xffff, "too many capabilities to count");
        }
    }

    /// One counted by `count_capability` can no longer be used: it left its
    /// table, is being deleted, or is made dead.
    pub fn uncount_capability(&self, id: ObjectId, control: bool) {
        if let Some(entry) = self.entry(id) {
            let before = entry.held.fetch_sub(Self::one_held(control), Relaxed);
            debug_assert!(before & 0xffff > 0, "a capability was counted");
            debug_assert!(!control || before >> 16 > 0, "one with CONTROL was counted");
        }
    }

    fn one_held(control: bool) -> u32 {
        1 | u32::from(control) << 16
    }

    /// How many capabilities that can be used name `id`, and how many of
    /// them have `CONTROL`.
    pub fn held(&self, id: ObjectId) -> (u32, u32) {
        let held = self.entry(id).map_or(0, |e| e.held.load(Relaxed));
        (held & 0xffff, held >> 16)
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
        self.release_noting(meter, handle, &mut None)
    }

    /// `release_counted`, for a caller that frees what it drops: if the object
    /// was memory in a tree too large to free in one hold, the tree is now
    /// last on its budget's list of trees **being freed**, and `queued` says
    /// which list and with what ticket (`free_step`, `owed`).
    pub fn release_noting(
        &self,
        meter: Option<Meter>,
        handle: Handle,
        queued: &mut Option<Owed>,
    ) -> bool {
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
            // the chunk once its frames are free: now, unless its frames are
            // freed later, in steps, and refunded as they go.
            let refunds = paid_by(&entry.object).is_some();
            debug_assert!(
                paid_by(&entry.object).is_none_or(|b| Some(b) == owner),
                "charged to another than paid for its chunk"
            );
            let large = matches!(&entry.object, Object::Memory { pages, .. } if pages.is_large());
            let pages = if refunds && !large { cost_of(&entry.object) } else { 0 };
            // Counts of the fixed tables that were cut from the owner's go back with them.
            let counts = if refunds { slots_of(&entry.object) } else { 0 };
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
                #[cfg(feature = "slots-report")]
                {
                    self.note_object(owner, entry.object.ipc().0, false);
                    if matches!(entry.object, Object::Budget { .. }) {
                        let mut rows = self.peaks.lock_rank(rank::BUDGET | 1);
                        for row in rows.iter_mut().flatten().filter(|row| row.id == id) {
                            row.gone = true;
                        }
                    }
                }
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
                let owes = emptied || pages != 0 || counts != 0;
                if !emptied && owes {
                    if let Some(budget) = owner {
                        self.hold(budget);
                    }
                }
                let object = match entry.object {
                    // Nothing names it any more; its frames stay charged, on
                    // the list, which holds a reference to the budget.
                    Object::Memory { pages, .. } if large => {
                        *queued = Some(self.enqueue(owner, pages));
                        None
                    }
                    object => Some(object),
                };
                (object, emptied, owner.filter(|_| owes))
            };
            if let Some(Object::Budget { left, total, freeing, slots_left, slots_total, .. }) = &object {
                assert_eq!(
                    slots_left.load(Relaxed) & slots::MASK,
                    slots_total.load(Relaxed) & slots::MASK,
                    "budget destroyed with slots of the fixed tables still taken"
                );
                // Everything charged to it holds a reference, directly or
                // through its chunk, so has been freed and refunded by now.
                assert_eq!(
                    left.load(Relaxed),
                    total.load(Relaxed),
                    "budget destroyed with pages still charged"
                );
                assert_eq!(freeing.load(Relaxed), 0, "budget destroyed with memory being freed");
            }
            // Dropping it frees its pages, and the frame goes, **before**
            // either is refunded.
            drop(object);
            if emptied {
                self.free_chunk(number);
            }
            if let Some(budget) = held_owner {
                let chunk_page = usize::from(emptied);
                if pages != 0 || emptied {
                    self.refund_with(meter, budget, pages + chunk_page);
                }
                if counts != 0 {
                    if let Some(_held) = self.lock_budget(budget, meter) {
                        self.put_back_slots(budget, counts);
                    }
                }
                next = Some(budget);
            }
        }
        gone
    }

    /// Where `owner` (a budget, or the kernel) names the last of its trees
    /// being freed. `None` if `owner` is not a budget any more.
    fn freeing_cell(&self, owner: Option<ObjectId>) -> Option<&Count> {
        match owner {
            None => Some(&self.kernel_freeing),
            Some(budget) => match self.get(budget) {
                Some(Object::Budget { freeing, .. }) => Some(freeing),
                _ => None,
            },
        }
    }

    /// Puts `tree` last on `owner`'s list of trees being freed, with
    /// `owner`'s lock held. Constant work; nothing is allocated. The list
    /// holds a reference to the budget from now until the tree is freed.
    fn enqueue(&self, owner: Option<ObjectId>, tree: PageTree<A>) -> Owed {
        let ticket = self.next_ticket.fetch_add(1, Relaxed);
        // Alone, it is its own next.
        let root = tree.list(ticket);
        let cell = self.freeing_cell(owner).expect("locked, so there");
        let last = cell.load(Relaxed);
        if last != 0 {
            let first = PageTree::<A>::listed_next(last);
            PageTree::<A>::set_listed_next(root, first);
            PageTree::<A>::set_listed_next(last, root);
        }
        cell.store(root, Relaxed);
        if let Some(budget) = owner {
            self.hold(budget);
        }
        Owed { budget: owner, ticket }
    }

    /// Puts `tree`, memory that nothing names any more and that `owner` (a
    /// budget, or the kernel for `None`) is still charged for, frame for
    /// frame, on `owner`'s list of trees being freed. The caller holds a
    /// reference to the budget. May be called in a shared section.
    pub fn queue(&self, meter: Option<Meter>, owner: Option<ObjectId>, tree: PageTree<A>) -> Owed {
        let _held = self.lock(owner, meter);
        self.enqueue(owner, tree)
    }

    /// The tickets of the first and the last tree on `owner`'s list of trees
    /// being freed; `None` if it has none, or is no budget any more.
    pub fn freeing(&self, meter: Option<Meter>, owner: Option<ObjectId>) -> Option<(u64, u64)> {
        if let Some(budget) = owner {
            matches!(self.get(budget), Some(Object::Budget { .. })).then_some(())?;
        }
        let _held = self.lock(owner, meter);
        let last = self.freeing_cell(owner)?.load(Relaxed);
        (last != 0).then(|| {
            let first = PageTree::<A>::listed_next(last);
            (PageTree::<A>::listed_ticket(first), PageTree::<A>::listed_ticket(last))
        })
    }

    /// Whether what `owed` names is still to be freed: the list it is on has
    /// a tree with its ticket or an older one. Tickets only grow and the list
    /// is first in, first out, so this is one look at the first tree.
    pub fn owed(&self, owed: Owed) -> bool {
        self.freeing(None, owed.budget).is_some_and(|(first, _)| first <= owed.ticket)
    }

    /// One step of freeing `owner`'s trees: gives back up to `most` pages
    /// from the end of the first one, with the frames of the tree that then
    /// list nothing, and refunds the budget what was freed, after it is free.
    /// A tree left with no page leaves the list, its root goes, and so does
    /// its reference to the budget. Returns how many frames were freed; 0 if
    /// there was no tree.
    ///
    /// Only for a holder of the world lock exclusively: no two cores may take
    /// steps on one list at once, and the caller holds no `&Object` of the
    /// budget from `get` (its last reference may go here).
    pub fn free_step(&self, owner: Option<ObjectId>, most: usize) -> usize {
        let first = {
            if let Some(budget) = owner {
                if !matches!(self.get(budget), Some(Object::Budget { .. })) {
                    return 0;
                }
            }
            let _held = self.lock(owner, None);
            let last = self.freeing_cell(owner).expect("locked").load(Relaxed);
            if last == 0 {
                return 0;
            }
            PageTree::<A>::listed_next(last)
        };
        // With no lock: the first tree is this caller's alone (see above); a
        // tree queued meanwhile touches the last tree's link, not this.
        let mut tree = PageTree::<A>::listed(first);
        let mut freed = tree.free(most);
        if !tree.is_empty() {
            tree.keep_listed();
            if let Some(budget) = owner {
                self.refund(budget, freed);
            }
            return freed;
        }
        {
            let _held = self.lock(owner, None);
            let cell = self.freeing_cell(owner).expect("locked");
            let last = cell.load(Relaxed);
            if last == first {
                cell.store(0, Relaxed);
            } else {
                PageTree::<A>::set_listed_next(last, PageTree::<A>::listed_next(first));
            }
        }
        // The root, the last frame it was charged for.
        drop(tree);
        freed += 1;
        if let Some(budget) = owner {
            self.refund(budget, freed);
            self.release_counted(None, self.reclaim(budget));
        }
        freed
    }

    /// How many frames the trees on `owner`'s list still hold, which `owner`
    /// is still charged for. Walks the list: for tests and reports, by the
    /// exclusive holder.
    pub fn freeing_frames(&self, owner: Option<ObjectId>) -> usize {
        let Some(last) = self.freeing_cell(owner).map(|cell| cell.load(Relaxed)) else {
            return 0;
        };
        if last == 0 {
            return 0;
        }
        let (mut at, mut frames) = (last, 0);
        loop {
            at = PageTree::<A>::listed_next(at);
            let tree = PageTree::<A>::listed(at);
            frames += tree.frames();
            tree.keep_listed();
            if at == last {
                return frames;
            }
        }
    }

    /// Frees every tree on the list whose last is in `cell`, in one go: for
    /// the end of everything.
    fn drop_list(cell: &Count) {
        let last = cell.swap(0, Relaxed);
        if last == 0 {
            return;
        }
        let mut at = PageTree::<A>::listed_next(last);
        loop {
            let next = PageTree::<A>::listed_next(at);
            drop(PageTree::<A>::listed(at));
            if at == last {
                return;
            }
            at = next;
        }
    }

    /// Charges `budget` for `cost` pages, then creates the object `make`
    /// returns, in a chunk `budget` paid for, which keeps a reference to it. A
    /// new chunk costs `budget` a page more. Everything is undone on failure. `make` runs under the
    /// budget's lock, so does nothing that takes long.
    pub fn create_charged(
        &self,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<Handle, ChargeError> {
        self.create_charged_with(None, budget, cost, make)
    }

    pub fn create_charged_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        cost: usize,
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<Handle, ChargeError> {
        let held = self.lock_budget(budget, meter).ok_or(ChargeError::NoMemory)?;
        if !self.take(budget, cost) {
            return Err(ChargeError::NoMemory);
        }
        let Some(object) = make(budget) else {
            self.put_back(budget, cost);
            return Err(ChargeError::NoMemory);
        };
        match self.place(Some(budget), object) {
            Ok(id) => Ok(Handle::new(id)),
            Err(object) => {
                drop(held);
                // Frees its frames before they are refunded.
                drop(object);
                self.refund_with(meter, budget, cost);
                Err(ChargeError::NoMemory)
            }
        }
    }

    /// As `create_charged`, for an object that `budget` has been charged for
    /// already (an `ALLOCATE`'s): in one hold of the lock, so that no other
    /// charge comes between. On failure (no chunk has room and the budget
    /// cannot pay for one, or it is going) the object is given back, still
    /// charged: the caller frees it and refunds.
    pub fn place_charged(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        object: Object<A>,
    ) -> Result<Handle, Object<A>> {
        let Some(_held) = self.lock_budget(budget, meter) else {
            return Err(object);
        };
        self.place(Some(budget), object).map(Handle::new)
    }

    /// `SPLIT`: moves `pages` of budget `parent` to a new budget split from it.
    /// One hold of the parent's lock, so no other charge sees the pages half
    /// moved.
    pub fn split(
        &self,
        meter: Option<Meter>,
        parent: ObjectId,
        pages: usize,
    ) -> Result<Handle, ChargeError> {
        let _held = self.lock_budget(parent, meter).ok_or(ChargeError::NoMemory)?;
        let account = self.get(parent).and_then(Object::account).expect("locked");
        if !self.take(parent, pages) {
            return Err(ChargeError::NoMemory);
        }
        // Its counts: a copy of the parent's, or a share cut from them.
        let share = self.default_share.load(Relaxed);
        let (cut, slots) = if share == NOT_CUT {
            // Of the parent's total, not what it has left now: a kernel that copies
            // limits no program more than the tables do.
            (0, account.slots_total & slots::MASK)
        } else {
            let cut = slots::least(share, account.slots_left);
            (slots::CUT, cut)
        };
        let child = Object::Budget {
            left: Count::new(pages),
            total: Count::new(pages),
            parent: Some(parent),
            depth: account.depth + 1,
            dying: AtomicBool::new(false),
            freeing: Count::new(0),
            slots_left: AtomicU32::new(slots),
            slots_total: AtomicU32::new(slots | cut),
        };
        match self.place(Some(parent), child) {
            Ok(id) => {
                if cut != 0 {
                    self.take_slots(parent, slots);
                }
                Ok(Handle::new(id))
            }
            Err(_) => {
                self.put_back(parent, pages);
                Err(ChargeError::NoMemory)
            }
        }
    }

    /// `LIMITS` of a budget `child` with a share of its own: sets its totals to
    /// `new` (words of counts), moving the difference between it and its
    /// parent. With the world lock held exclusively: no charge or split changes
    /// a count meanwhile, so no budget lock is taken (the rule that a budget's
    /// lock is the only one held stays).
    pub fn set_slots(&self, child: ObjectId, new: u32) -> Result<(), LimitError> {
        if self.doomed(child) {
            return Err(LimitError::Gone);
        }
        let Some(Object::Budget { parent: Some(parent), slots_left, slots_total, .. }) = self.get(child) else {
            return Err(LimitError::NotPermitted);
        };
        let Some(Object::Budget { slots_left: parents, .. }) = self.get(*parent) else {
            return Err(LimitError::NotPermitted);
        };
        let total = slots_total.load(Relaxed);
        if total & slots::CUT == 0 {
            return Err(LimitError::NotPermitted);
        }
        let (mut left, mut above) = (slots_left.load(Relaxed), parents.load(Relaxed));
        for lane in 0..3 {
            let shift = 8 * lane;
            let (t, l, n, p) = (total >> shift & 0xff, left >> shift & 0xff, new >> shift & 0xff, above >> shift & 0xff);
            let used = t - l;
            if n < used {
                return Err(LimitError::NoMemory);
            }
            let (l, p) = if n >= t {
                if p < n - t {
                    return Err(LimitError::NoMemory);
                }
                (l + (n - t), p - (n - t))
            } else {
                (l - (t - n), p + (t - n))
            };
            left = left & !(0xff << shift) | l << shift;
            above = above & !(0xff << shift) | p << shift;
        }
        slots_left.store(left, Relaxed);
        parents.store(above, Relaxed);
        slots_total.store(new & slots::MASK | slots::CUT, Relaxed);
        Ok(())
    }

    /// What a budget split from another gets of the fixed tables when nothing
    /// says otherwise: `None` for a copy of what the parent has left, which
    /// takes none of it, else `Some(counts)` cut from the parent's. Before any
    /// budget is split.
    pub fn set_default_share(&self, share: Option<u32>) {
        self.default_share.store(share.map_or(NOT_CUT, |s| s & slots::MASK), Relaxed);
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

    /// Takes `pages` from a budget. False, taking nothing, if it lacks them or
    /// is being destroyed.
    pub fn charge(&self, budget: ObjectId, pages: usize) -> bool {
        self.charge_with(None, budget, pages)
    }

    pub fn charge_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        pages: usize,
    ) -> bool {
        let Some(_held) = self.lock_budget(budget, meter) else {
            return false;
        };
        self.take(budget, pages)
    }

    /// Charges as many of `most` pages as the budget has, and says how many:
    /// none if it is being destroyed. Under one hold of its lock.
    pub fn charge_up_to(&self, meter: Option<Meter>, budget: ObjectId, most: usize) -> usize {
        let Some(_held) = self.lock_budget(budget, meter) else {
            return 0;
        };
        let pages = most.min(self.left(budget));
        if pages != 0 && self.take(budget, pages) { pages } else { 0 }
    }

    /// Gives back what `charge` took.
    pub fn refund(&self, budget: ObjectId, pages: usize) {
        self.refund_with(None, budget, pages);
    }

    pub fn refund_with(
        &self,
        meter: Option<Meter>,
        budget: ObjectId,
        pages: usize,
    ) {
        if let Some(_held) = self.lock_budget(budget, meter) {
            self.put_back(budget, pages);
        }
    }

    /// What is left in a budget; 0 for anything else.
    pub fn left(&self, budget: ObjectId) -> usize {
        self.get(budget)
            .and_then(Object::account)
            .map_or(0, |a| a.left)
    }

    fn chunk(&self, number: usize) -> Option<&Chunk<A>> {
        let pool = Self::pool();
        if !pool.is_tagged(number) {
            return None;
        }
        let at = A::kernel_ptr(pool.address_of(number)).cast_const().cast::<Chunk<A>>();
        // SAFETY: a tagged frame of the pool is a chunk, initialized before it
        // was tagged, and it is untagged before the frame is freed, which is
        // only when it has no object, so no caller with a live id, and no
        // exclusive holder, can still be reading it.
        Some(unsafe { &*at })
    }

    fn entry(&self, id: ObjectId) -> Option<&Entry<A>> {
        crate::tally::objects(1);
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
    fn take(&self, budget: ObjectId, pages: usize) -> bool {
        if self.doomed(budget) {
            return false;
        }
        let Some(Object::Budget { left, .. }) = self.get(budget) else {
            return false;
        };
        let l = left.load(Relaxed);
        if l < pages {
            return false;
        }
        left.store(l - pages, Relaxed);
        true
    }

    /// `refund`, with the budget's lock held.
    fn put_back(&self, budget: ObjectId, pages: usize) {
        if let Some(Object::Budget { left, .. }) = self.get(budget) {
            left.store(left.load(Relaxed) + pages, Relaxed);
        }
    }

    /// Takes one slot of `pool` from a budget, with its lock held. False,
    /// taking nothing, if it has none or is being destroyed.
    fn take_slot(&self, budget: ObjectId, pool: Table) -> bool {
        if self.doomed(budget) {
            return false;
        }
        let Some(Object::Budget { slots_left, .. }) = self.get(budget) else {
            return false;
        };
        let word = slots_left.load(Relaxed);
        if slots::of(word, pool) == 0 {
            return false;
        }
        slots_left.store(word - slots::one(pool), Relaxed);
        true
    }

    /// Takes the counts in `counts` from a budget that has them, with its lock held.
    fn take_slots(&self, budget: ObjectId, counts: u32) {
        if let Some(Object::Budget { slots_left, .. }) = self.get(budget) {
            let word = slots_left.load(Relaxed);
            debug_assert_eq!(slots::least(word, counts), counts, "a share the parent lacked");
            slots_left.store(word - counts, Relaxed);
        }
    }

    /// Gives back counts, with the budget's lock held.
    fn put_back_slots(&self, budget: ObjectId, counts: u32) {
        if let Some(Object::Budget { slots_left, .. }) = self.get(budget) {
            slots_left.store(slots_left.load(Relaxed) + counts, Relaxed);
        }
    }

    /// Takes a slot of `pool` from a budget: the scheduler's, for a domain,
    /// thread or DMA space it makes. False if it has none left or is being
    /// destroyed.
    pub fn charge_slot(&self, budget: ObjectId, pool: Table) -> bool {
        let taken = {
            let Some(_held) = self.lock_budget(budget, None) else {
                return false;
            };
            self.take_slot(budget, pool)
        };
        #[cfg(feature = "slots-report")]
        if taken {
            self.note_peak(budget, None);
        }
        taken
    }

    /// Notes `budget`'s use of the fixed tables, and a name for it if it has none.
    #[cfg(feature = "slots-report")]
    pub fn note_peak(&self, budget: ObjectId, name: Option<crate::name::Name>) {
        let Some(account) = self.get(budget).and_then(Object::account) else {
            return;
        };
        let used = (account.slots_total & slots::MASK) - (account.slots_left & slots::MASK);
        self.with_peak(budget, |row| {
            row.total = account.slots_total & slots::MASK;
            row.name = row.name.or(name);
            let most = row.most.tables;
            for lane in 0..3 {
                let (a, b) = (most >> (8 * lane) & 0xff, used >> (8 * lane) & 0xff);
                row.most.tables = row.most.tables & !(0xff << (8 * lane)) | a.max(b) << (8 * lane);
            }
        });
    }

    /// `budget`'s row, or a new one; nothing if every row is in use.
    #[cfg(feature = "slots-report")]
    fn with_peak(&self, budget: ObjectId, change: impl FnOnce(&mut Peak)) {
        let mut rows = self.peaks.lock_rank(rank::BUDGET | 1);
        let at = rows
            .iter()
            .position(|r| r.is_some_and(|r| r.id == budget))
            .or_else(|| rows.iter().position(|r| r.is_none_or(|r| r.gone && r.said == Some(r.most))));
        let Some(at) = at else {
            self.unnoted.fetch_add(1, Relaxed);
            return;
        };
        let share = || self.get(budget).and_then(Object::account).map_or(0, |a| a.slots_total & slots::MASK);
        let mut row = rows[at].filter(|r| r.id == budget).unwrap_or_else(|| Peak {
            id: budget,
            name: None,
            total: share(),
            pools: [0; 4],
            most: Use::default(),
            said: None,
            gone: false,
        });
        change(&mut row);
        rows[at] = Some(row);
    }

    /// Notes that `budget` has one more (`made`) or one fewer of pool `pool`
    /// of `Use::pools`.
    #[cfg(feature = "slots-report")]
    pub fn note_pool(&self, budget: ObjectId, pool: usize, made: bool) {
        self.with_peak(budget, |row| {
            let now = &mut row.pools[pool];
            *now = if made { *now + 1 } else { now.saturating_sub(1) };
            row.most.pools[pool] = row.most.pools[pool].max(*now);
        });
    }

    /// Notes that `object` was made or is gone, if its kind is in a pool.
    #[cfg(feature = "slots-report")]
    fn note_object(&self, owner: Option<ObjectId>, kind: Kind, made: bool) {
        let pool = match kind {
            Kind::Endpoint => 0,
            Kind::Notification => 1,
            Kind::Reply => 2,
            _ => return,
        };
        if let Some(budget) = owner {
            self.note_pool(budget, pool, made);
        }
    }

    /// Calls `say` for each budget whose use of the fixed tables and pools at
    /// most has changed since it was last said: its name, what it used, and
    /// its share of the tables as a word of counts (`slots`). Answers how many
    /// uses found no row since the last report: those are in no line.
    #[cfg(feature = "slots-report")]
    pub fn report_slots(&self, mut say: impl FnMut(Option<crate::name::Name>, usize, Use, u32)) -> u32 {
        // Said with the lock let go: saying takes locks of lower rank.
        let mut changed = [None; 32];
        {
            let mut rows = self.peaks.lock_rank(rank::BUDGET | 1);
            for (row, slot) in rows.iter_mut().flatten().filter(|row| row.said != Some(row.most)).zip(changed.iter_mut()) {
                row.said = Some(row.most);
                *slot = Some((row.name, row.id.index(), row.most, row.total));
            }
        }
        for (name, index, most, total) in changed.into_iter().flatten() {
            say(name, index, most, total);
        }
        self.unnoted.swap(0, Relaxed)
    }

    /// Gives back what `charge_slot` took, when the slot is free.
    pub fn refund_slot(&self, budget: ObjectId, pool: Table) {
        if let Some(_held) = self.lock_budget(budget, None) {
            self.put_back_slots(budget, slots::one(pool));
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
        #[cfg(feature = "slots-report")]
        self.note_object(owner, object.ipc().0, true);
        let generation = self.new_generation();
        let entry = Entry {
            object,
            generation,
            // The one `Handle` the caller is given counts for it.
            references: AtomicUsize::new(1),
            held: AtomicU32::new(0),
            room: AtomicU32::new(NO_CHUNK),
            chunks: AtomicU32::new(NO_CHUNK),
            lock: SpinLock::new(()),
        };
        // SAFETY: the place is empty (its bit is clear), so nobody reads it,
        // and only a holder of the owner's lock, as the caller is, writes it.
        unsafe { (*chunk.places[slot].get()).write(entry) };
        // Before anything can name it. The last object here left none.
        chunk.holders[slot].clear();
        chunk.occupied.fetch_or(1 << slot, AcqRel);
        Ok(ObjectId::new(number * PER_CHUNK + slot, generation))
    }

    /// A new, empty chunk, paid for by `owner`, which it keeps a reference to.
    /// With `owner`'s lock held.
    fn new_chunk(&self, owner: Option<ObjectId>) -> Option<usize> {
        if let Some(budget) = owner {
            if !self.take(budget, 1) {
                return None;
            }
        }
        const {
            assert!(size_of::<Chunk<A>>() <= PAGE, "a chunk is a frame");
        }
        let pool = Self::pool();
        let Some(frame) = pool.allocate::<A>() else {
            if let Some(budget) = owner {
                self.put_back(budget, 1);
            }
            return None;
        };
        assert!(frame.class() == Class::Kernel);
        let number = pool.index_of(frame.address()).expect("a frame of the pool");
        // The place of an object is a chunk's number times `PER_CHUNK`, which
        // must fit an `ObjectId`: the number is a frame's index in all of RAM.
        if (number + 1) * PER_CHUNK >= DEAD.index() {
            crate::frames::release::<A>(frame);
            if let Some(budget) = owner {
                self.put_back(budget, 1);
            }
            return None;
        }
        let at = A::kernel_ptr(frame.address()).cast::<Chunk<A>>();
        // SAFETY: the frame is ours alone, mapped at `at`, zeroed, and large and
        // aligned enough for a chunk (checked above). The places need no
        // value: they are `MaybeUninit`. The tag, set after, is what lets
        // anyone else look.
        unsafe {
            (&raw mut (*at).occupied).write(AtomicU64::new(0));
            (&raw mut (*at).owner).write(owner.unwrap_or(NO_OWNER));
            (&raw mut (*at).next).write(AtomicU32::new(NO_CHUNK));
            (&raw mut (*at).previous).write(AtomicU32::new(NO_CHUNK));
            (&raw mut (*at).holders).write([const { Holders::new() }; PER_CHUNK]);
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
        let at = A::kernel_ptr(address).cast::<Chunk<A>>();
        // SAFETY: the chunk is empty and untagged, so it is the caller's alone.
        unsafe { core::ptr::drop_in_place(&raw mut (*at).occupied) };
        crate::frames::release_kernel::<A>(address);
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

/// The pages an object was charged for, apart from its place in a chunk.
fn cost_of<A: Arch>(object: &Object<A>) -> usize {
    match object {
        Object::Memory { pages, .. } => pages.frames(),
        Object::Budget { total, .. } => total.load(Relaxed),
        _ => 0,
    }
}

/// The counts of the fixed tables `object` took from the budget that paid for
/// it, which go back to it: a budget's, if they were cut from its parent's.
fn slots_of<A: Arch>(object: &Object<A>) -> u32 {
    match object {
        Object::Budget { slots_total, .. } => {
            let total = slots_total.load(Relaxed);
            if total & slots::CUT != 0 { total & slots::MASK } else { 0 }
        }
        _ => 0,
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
        make: impl FnOnce(ObjectId) -> Option<Object<A>>,
    ) -> Result<ObjectId, ChargeError> {
        self.create_charged(budget, cost, make)
            .map(|handle| self.forget_count(handle))
    }

    /// As `split`, with no reference counted.
    pub fn split_unowned(
        &self,
        parent: ObjectId,
        pages: usize,
    ) -> Result<ObjectId, ChargeError> {
        self.split(None, parent, pages)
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
