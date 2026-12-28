//! Mapping records (`docs/limits.md` 4.2): what the kernel remembers of each
//! mapping, in pages the budget of the domain mapped into pays for. Portable.
//!
//! There is no table of mappings to fill. A record lives in a page of
//! `per_page` records that belongs to one domain's [`Pool`]; the page is taken
//! when a record needs it and freed when its last record goes, and whoever
//! calls `insert` and `remove` charges and refunds the domain's budget for it
//! (`needs_page`, and what `remove` returns).
//!
//! # Rings
//!
//! A record is on up to three rings at once, each a circle linked both ways
//! through the records themselves, so that taking a record out of any of
//! them is a constant amount of work and nothing is ever searched:
//!
//! * `DOMAIN`: the mappings of its domain, whose first the domain names;
//! * `OBJECT`: the mappings of its memory object, whose first the object names;
//! * `TIE`: the mappings that go with one capability, made through it or
//!   derived from it into another domain. Whoever keeps the first of such a
//!   ring (a *head*) gives the ring a tag, and **only the first record carries
//!   the tag**: the others do not name the capability at all. So handing a
//!   whole ring to another head (`splice`: a capability is deleted and what
//!   was mapped from it becomes its parent's, or it is moved and what was
//!   mapped through it stays behind) rewrites two records, however many the
//!   ring has. A ring whose head is gone has no tag, and its records are
//!   taken out one by one like any others.
//!
//! # Who may look
//!
//! Everything here changes under the world lock held exclusively, which is
//! what the `&mut` of every changing call stands for. A [`RecordId`] is the
//! record's page and place, and is good from `insert` to `remove`: the rings
//! and the heads are the only places ids are kept, and a record is taken out
//! of its rings before it is removed, so no id outlives its record. The
//! property tests (`tests/records.rs`) and `Scheduler::check_waits` check
//! exactly that.

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::NonZeroU64;

use crate::arch::Arch;
use crate::cap::ObjectId;
use crate::frames::release_kernel;
use crate::mm::PAGE;

/// The ring of a domain's mappings.
pub const DOMAIN: usize = 0;
/// The ring of a memory object's mappings.
pub const OBJECT: usize = 1;
/// The ring of the mappings that go with one capability.
pub const TIE: usize = 2;

/// No head: the record is not the first of a capability's ring.
const NO_TAG: u32 = u32::MAX;

/// A record, named: the physical address of its page and its place there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId(NonZeroU64);

impl RecordId {
    fn new(page: usize, index: usize) -> Self {
        debug_assert!(page % PAGE == 0 && page != 0 && index < MOST);
        RecordId(NonZeroU64::new((page | index) as u64).expect("no page is at 0"))
    }

    fn page(self) -> usize {
        self.0.get() as usize & !(PAGE - 1)
    }

    fn index(self) -> usize {
        self.0.get() as usize & (PAGE - 1)
    }
}

/// One mapping: `pages` pages of `object` at `address` of domain `domain`,
/// of which the first `mapped` are in the domain's page tables: a mapping is
/// made upwards from there and removed downwards, a bounded number of pages a
/// hold (`scheduler::mapping`), and this count is all that says how far.
#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub address: usize,
    pub pages: u32,
    /// How many pages, from the first, are mapped: 1 to `pages` for a record
    /// on its rings between holds. An unattached region reserves a range
    /// with zero mapped pages.
    pub mapped: u32,
    /// The memory or region object the record holds a reference to.
    pub object: ObjectId,
    /// The slot of the domain it is mapped in.
    pub domain: u8,
    /// A region's link on a source object's `OBJECT` ring: it maps no pages
    /// of its own, and `notice` names the region.
    pub source: bool,
    /// The thread whose `MAP` is still making it, as its slot and one, or 0:
    /// whoever else changes the record tells that thread first, which then
    /// does not name the record again.
    pub maker: u16,
    /// The unmap notice (`docs/ipc.md` 4.15): the bits the kernel sets in
    /// the notification `notice` when the mapping has been removed, by
    /// whatever removes it; zero for none, and then
    /// `notice` says nothing. A weak name: no reference is held, and a
    /// notification that has gone by then is not signalled.
    pub bits: u64,
    pub notice: ObjectId,
    /// The tag of the head whose ring this is the first of, or `NO_TAG`.
    tag: u32,
    /// The next and the previous record of each ring; itself, when alone or
    /// on no such ring.
    links: [[RecordId; 2]; 3],
}

impl Record {
    /// The region a source link belongs to; `None` for any other record.
    pub(crate) fn source_region(&self) -> Option<ObjectId> {
        self.source.then_some(self.notice)
    }
}

const NEXT: usize = 0;
const PREVIOUS: usize = 1;

/// What a frame of records begins with.
#[repr(C)]
struct Header {
    /// A bit for each place that holds a record.
    used: u64,
    /// The next and previous page of the same pool that has room, or 0.
    next: usize,
    previous: usize,
}

/// A frame of records.
#[repr(C)]
struct Page {
    header: Header,
    records: [MaybeUninit<Record>; MOST],
}

/// The most records a page can hold: a bit of `used` each.
pub const MOST: usize = {
    let fit = (PAGE - size_of::<Header>()) / size_of::<Record>();
    if fit < 64 { fit } else { 64 }
};
const _: () = assert!(size_of::<Page>() <= PAGE && align_of::<Page>() <= PAGE && MOST >= 32);
const _: () = assert!(size_of::<Record>() == 96, "a record grew: fewer fit a page");

/// A domain's mapping records and the pages they are in. It names the first
/// record (of the `DOMAIN` ring, which holds them all) and the pages with
/// room; a full page is found again through its records.
pub struct Pool<A: Arch> {
    /// The first of the domain's mappings.
    pub first: Option<RecordId>,
    /// The first page with room, or 0.
    room: usize,
    pages: usize,
    records: usize,
    machine: PhantomData<A>,
}

impl<A: Arch> Pool<A> {
    pub const fn new() -> Self {
        Pool {
            first: None,
            room: 0,
            pages: 0,
            records: 0,
            machine: PhantomData,
        }
    }

    /// How many pages it holds: what its domain's budget is charged for it.
    pub fn pages(&self) -> usize {
        self.pages
    }

    /// How many records it holds.
    pub fn len(&self) -> usize {
        self.records
    }

    pub fn is_empty(&self) -> bool {
        self.records == 0
    }
}

impl<A: Arch> Default for Pool<A> {
    fn default() -> Self {
        Self::new()
    }
}

/// Frees its pages with whatever records are left, in one go. The paths that
/// must stay bounded have removed every record before; this is for the end of
/// everything (`Scheduler::clear`), where the other rings the records were on
/// are thrown away with the objects and capabilities that named them.
impl<A: Arch> Drop for Pool<A> {
    fn drop(&mut self) {
        let mut records = Records::<A>::new();
        while let Some(id) = self.first {
            records.unlink(DOMAIN, &mut self.first, id);
            // SAFETY: the page of a record that is there; the one reference
            // to its header.
            let header = unsafe { Records::<A>::header(id.page()) };
            header.used &= !(1 << id.index());
            if header.used == 0 {
                release_kernel::<A>(id.page());
                self.pages -= 1;
            }
        }
        #[cfg(any(test, feature = "fake"))]
        if std::thread::panicking() {
            return;
        }
        debug_assert!(self.pages == 0, "a page of mapping records had none of its domain's");
    }
}

/// Every mapping record there is. It holds no memory itself: the pages are
/// the pools'. Under the world lock, exclusively for every change.
pub struct Records<A: Arch> {
    /// How many records a page holds: `MOST`, or fewer where a test wants
    /// many pages for few records.
    pub per_page: usize,
    machine: PhantomData<A>,
}

impl<A: Arch> Default for Records<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Arch> Records<A> {
    pub const fn new() -> Self {
        Records {
            per_page: MOST,
            machine: PhantomData,
        }
    }

    /// The header of the page at physical `address`.
    ///
    /// # Safety
    /// `address` must be a page of some pool, taken by `insert` and not yet
    /// freed by `remove`, and no other reference to its header may be live.
    /// (References to its records may be: they do not overlap the header.)
    unsafe fn header<'a>(address: usize) -> &'a mut Header {
        let page = A::kernel_ptr(address).cast::<Page>();
        // SAFETY: the caller's promise; kernel frames are mapped, page aligned.
        unsafe { &mut (*page).header }
    }

    /// Where record `id` is, after checking that its place holds one.
    fn place(id: RecordId) -> *mut MaybeUninit<Record> {
        // SAFETY: an id is good from `insert` to `remove` (the module
        // comment), so its page is a pool's; no reference to a header
        // outlives the call that made it.
        let used = unsafe { Self::header(id.page()) }.used;
        assert!(used & (1 << id.index()) != 0, "no such mapping record");
        let page = A::kernel_ptr(id.page()).cast::<Page>();
        // SAFETY: as above; the place is inside the page, and no reference is
        // made here.
        unsafe { &raw mut (*page).records[id.index()] }
    }

    /// The record `id` names.
    pub fn get(&self, id: RecordId) -> &Record {
        // SAFETY: the place was written by `insert` (its bit is set, checked
        // by `place`), and `&self` means nothing is changing any record.
        unsafe { (*Self::place(id)).assume_init_ref() }
    }

    pub(crate) fn get_mut(&mut self, id: RecordId) -> &mut Record {
        // SAFETY: as in `get`, and `&mut self` means nothing else looks at
        // any record.
        unsafe { (*Self::place(id)).assume_init_mut() }
    }

    /// Whether `insert` into `pool` takes a new page: the caller charges the
    /// pool's budget a page first.
    pub fn needs_page(&self, pool: &Pool<A>) -> bool {
        pool.room == 0
    }

    /// A new record in `pool`, on no ring. `None` if a page was needed and
    /// memory ran out.
    pub fn insert(
        &mut self,
        pool: &mut Pool<A>,
        domain: usize,
        object: ObjectId,
        address: usize,
        pages: usize,
    ) -> Option<RecordId> {
        let per_page = self.per_page.clamp(1, MOST);
        if pool.room == 0 {
            let frame = A::kernel_frames().allocate::<A>()?;
            // Kept by its address: in the pool's list while it has room, and
            // in the ids of its records. A new frame is zeroed, which is an
            // empty page: no bit used, no neighbours.
            pool.room = frame.address();
            core::mem::forget(frame);
            pool.pages += 1;
        }
        let at = pool.room;
        // SAFETY: a page of this pool, in its list; the one reference to its
        // header.
        let header = unsafe { Self::header(at) };
        let index = header.used.trailing_ones() as usize;
        assert!(index < per_page, "a page with room is full");
        let id = RecordId::new(at, index);
        let record = Record {
            address,
            pages: u32::try_from(pages).expect("a mapping of more pages than memory has"),
            mapped: 0,
            object,
            domain: domain as u8,
            source: false,
            maker: 0,
            bits: 0,
            notice: object,
            tag: NO_TAG,
            links: [[id; 2]; 3],
        };
        let page = A::kernel_ptr(at).cast::<Page>();
        // SAFETY: the place is in a page of this pool and holds no record
        // (its bit is clear), so nothing refers to it.
        unsafe { (&raw mut (*page).records[index]).write(MaybeUninit::new(record)) };
        header.used |= 1 << index;
        if header.used.trailing_ones() as usize >= per_page {
            // Full: out of the list of those with room, of which it is first.
            let next = core::mem::take(&mut header.next);
            header.previous = 0;
            pool.room = next;
            if next != 0 {
                // SAFETY: another page of this pool, in its list.
                unsafe { Self::header(next) }.previous = 0;
            }
        }
        pool.records += 1;
        Some(id)
    }

    /// Removes record `id` of `pool`, which is on no ring any more. True if
    /// its page went with it: the caller refunds the pool's budget a page,
    /// now that the frame is free.
    pub fn remove(&mut self, pool: &mut Pool<A>, id: RecordId) -> bool {
        let per_page = self.per_page.clamp(1, MOST);
        let record = self.get(id);
        debug_assert!(
            record.tag == NO_TAG && record.links == [[id; 2]; 3],
            "a mapping record removed while on a ring"
        );
        // SAFETY: the page of a record that is there; the one reference to
        // its header.
        let header = unsafe { Self::header(id.page()) };
        let was_full = header.used.trailing_ones() as usize >= per_page;
        header.used &= !(1 << id.index());
        pool.records -= 1;
        if header.used != 0 {
            if was_full {
                // It has room again: first in the list.
                (header.next, header.previous) = (pool.room, 0);
                if pool.room != 0 {
                    // SAFETY: another page of this pool, in its list.
                    unsafe { Self::header(pool.room) }.previous = id.page();
                }
                pool.room = id.page();
            }
            return false;
        }
        // Empty: out of the list, if it was in it, and freed.
        let (next, previous) = (header.next, header.previous);
        if !was_full {
            if previous != 0 {
                // SAFETY: another page of this pool, in its list.
                unsafe { Self::header(previous) }.next = next;
            } else {
                pool.room = next;
            }
            if next != 0 {
                // SAFETY: as above.
                unsafe { Self::header(next) }.previous = previous;
            }
        }
        pool.pages -= 1;
        release_kernel::<A>(id.page());
        true
    }

    /// The record after `id` on ring `ring`; `id` itself if it is alone.
    pub fn next(&self, ring: usize, id: RecordId) -> RecordId {
        self.get(id).links[ring][NEXT]
    }

    /// Puts `id`, which is not on ring `ring`, last on the one whose first is
    /// `first`.
    pub fn link(&mut self, ring: usize, first: &mut Option<RecordId>, id: RecordId) {
        debug_assert!(self.get(id).links[ring] == [id; 2], "already on the ring");
        let Some(head) = *first else {
            *first = Some(id);
            return;
        };
        let last = self.get(head).links[ring][PREVIOUS];
        self.get_mut(id).links[ring] = [head, last];
        self.get_mut(last).links[ring][NEXT] = id;
        self.get_mut(head).links[ring][PREVIOUS] = id;
    }

    /// Takes `id` out of ring `ring`, leaving it alone, and returns the
    /// record that came after it, if it was not alone.
    fn leave(&mut self, ring: usize, id: RecordId) -> Option<RecordId> {
        let [next, previous] = self.get(id).links[ring];
        if next == id {
            return None;
        }
        self.get_mut(previous).links[ring][NEXT] = next;
        self.get_mut(next).links[ring][PREVIOUS] = previous;
        self.get_mut(id).links[ring] = [id; 2];
        Some(next)
    }

    /// Takes `id` out of ring `ring`, whose first is `first`.
    pub fn unlink(&mut self, ring: usize, first: &mut Option<RecordId>, id: RecordId) {
        let next = self.leave(ring, id);
        if *first == Some(id) {
            *first = next;
        }
    }

    /// Puts `id`, which goes with no capability yet, last on the ring of the
    /// head tagged `tag`, whose first is `first`.
    pub fn tie(&mut self, first: &mut Option<RecordId>, tag: u32, id: RecordId) {
        debug_assert!(tag != NO_TAG);
        if first.is_none() {
            self.get_mut(id).tag = tag;
        }
        self.link(TIE, first, id);
    }

    /// The tag of the head whose ring `id` is the first of, if it is.
    pub fn tag(&self, id: RecordId) -> Option<u32> {
        let tag = self.get(id).tag;
        (tag != NO_TAG).then_some(tag)
    }

    /// Takes `id` out of the ring of the capability it goes with, if it goes
    /// with one. If it was the first of a head's ring, returns that head's
    /// tag and what the head's first is now: the caller tells the head.
    pub fn untie(&mut self, id: RecordId) -> Option<(u32, Option<RecordId>)> {
        let tag = core::mem::replace(&mut self.get_mut(id).tag, NO_TAG);
        let next = self.leave(TIE, id);
        if tag == NO_TAG {
            return None;
        }
        if let Some(next) = next {
            self.get_mut(next).tag = tag;
        }
        Some((tag, next))
    }

    /// Hands the whole ring whose first is `from` to the head tagged `tag`
    /// whose first is `to`, behind what that one has; with no such head, the
    /// ring is left without one. Constant work, whatever the rings hold.
    pub fn splice(&mut self, from: &mut Option<RecordId>, to: Option<(&mut Option<RecordId>, u32)>) {
        let Some(a) = from.take() else {
            return;
        };
        self.get_mut(a).tag = NO_TAG;
        let Some((to, tag)) = to else {
            return;
        };
        let Some(b) = *to else {
            self.get_mut(a).tag = tag;
            *to = Some(a);
            return;
        };
        let a_last = self.get(a).links[TIE][PREVIOUS];
        let b_last = self.get(b).links[TIE][PREVIOUS];
        self.get_mut(b_last).links[TIE][NEXT] = a;
        self.get_mut(a).links[TIE][PREVIOUS] = b_last;
        self.get_mut(a_last).links[TIE][NEXT] = b;
        self.get_mut(b).links[TIE][PREVIOUS] = a_last;
    }
}
