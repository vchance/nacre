//! Hands out free 4 KiB frames of physical memory, zeroed. One bit per frame,
//! set while it is free; everything starts out as not free.
//!
//! The bitmap covers the machine's RAM as a short list of extents, so a hole
//! in the physical address space, however wide, costs nothing. No lock guards
//! it: every change is one atomic operation on one word.
//!
//! # Finding a free frame
//!
//! Above the bitmap are levels of counts. A count of level 1 is of the free
//! frames in `FAN` words of the bitmap, one of level 2 of those under `FAN`
//! counts of level 1, and so on, until a level has at most `FAN` entries; the
//! one count above that is of all free frames.
//!
//! Giving a frame back sets its bit and then adds one to its count at each
//! level, **bottom up**. Taking one first takes one off the total, which
//! reserves a frame and not yet a particular one, and then moves the
//! reservation **down**: one off a count below that is not zero, level by
//! level, and at last a set bit cleared. So at every moment a count is at most
//! the free frames under it, less the reservations waiting to move below it:
//! whoever holds a reservation at a count has something under it to take.
//! Hence:
//!
//! - no frame is handed out twice: only the core that clears a bit has it;
//! - no free frame is lost: there is no hint that can be stale, only counts
//!   that lag a `free` still in progress;
//! - `None` means the total was zero: there is no false "out of memory" for a
//!   frame whose `free` has returned.
//!
//! # Batches and cursors
//!
//! A core that wants several frames reserves them all on the total, then moves
//! the reservation down as one, taking at each count what it has of it, and
//! clears the bits of one word of the bitmap together (`claim_for`). It starts
//! where it last took from: each core has a **cursor**, a word of the bitmap,
//! and the cores start apart, so that until memory runs short two cores write
//! no word of the bitmap in common, and the counts they write are one write a
//! batch each. The cursor is only where to look first: the counts decide what
//! is there. A core takes from the group of words its cursor is in
//! (`GROUP`, 2 MiB of frames and one cache line) until it is empty, then from
//! the next with any. Without cursors (`set_cursors` not called) every search
//! starts at the bottom, so the lowest free frame is taken.
//!
//! # Bound
//!
//! One pass reads at most `FAN` entries at each level, however much memory
//! there is: for 32 GiB, 32 + 64 + 64 words; `LEVELS` * `FAN` = 512 at the
//! very most. A pass over a level finds nothing only if other cores moved what
//! was under it while it read, and then it reads again, so the allocator is
//! lock-free, not wait-free: a core can be made to repeat only by other cores
//! getting on with their own allocations and frees (`docs/realtime.md`).
//!
//! The storage is the caller's: the kernel takes it from RAM at boot, sized
//! for the machine (`Planner`).

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::NonZeroUsize;

use crate::arch::Arch;
use crate::cores::BootCell;
use crate::mm::{BLOCK, PAGE};
use crate::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicU64, AtomicUsize};
use crate::sync::spin_hint;
use core::ops::Range;

/// What a frame holds, which decides where it comes from and who may touch it.
/// A frame keeps its class for as long as it exists, and goes back to the pool
/// it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The kernel's own data: page tables, kernel objects. Drawn from the
    /// kernel pool, the **floor**, which the kernel keeps mapped; when the
    /// floor is empty, from sandbox memory, which the kernel then maps at its
    /// linear address until the frame is freed (`FrameAllocator::grow`).
    Kernel,
    /// What programs use: pages they map, shared memory. The kernel does not
    /// map these; it reaches one only through a core's window.
    Sandbox,
}

/// Sole ownership of one frame. Not `Copy`, so it can only be freed once.
///
/// One word, the class in the bits of the address that are always zero, and
/// never zero itself: an address space holds an array of these by value, and is
/// built on the stack.
#[derive(Debug)]
pub struct Frame(NonZeroUsize);

impl Frame {
    fn new(address: usize, class: Class) -> Self {
        debug_assert!(address % PAGE == 0, "a frame is page aligned");
        let tag = match class {
            Class::Kernel => 1,
            Class::Sandbox => 2,
        };
        Frame(NonZeroUsize::new(address | tag).expect("the tag is not zero"))
    }

    pub fn address(&self) -> usize {
        self.0.get() & !(PAGE - 1)
    }

    pub fn class(&self) -> Class {
        match self.0.get() & (PAGE - 1) {
            1 => Class::Kernel,
            _ => Class::Sandbox,
        }
    }
}

/// Gives `frame` back to the allocator it came from. A kernel frame of the
/// floor goes back to the floor; one that was taken from sandbox memory is
/// unmapped from the kernel's half, then goes back to sandbox memory, **before**
/// the caller refunds what it cost, so that the sandbox allocator holds every
/// page a budget is told it has (`docs/limits.md` section 3).
pub fn release<A: Arch>(frame: Frame) {
    match frame.class() {
        Class::Kernel => {
            let floor = A::kernel_frames();
            if floor.contains(frame.address()) {
                floor.free(frame);
            } else {
                let address = frame.address();
                A::kernel_unmap(address);
                A::frames().give_back(address);
            }
        }
        Class::Sandbox => A::frames().free(frame),
    }
}

/// `release` of the kernel frame at `address`, for a holder that kept only the
/// address (a chunk, whose frame the tag marked).
pub(crate) fn release_kernel<A: Arch>(address: usize) {
    release::<A>(Frame::new(address, Class::Kernel));
}

/// The most separate ranges of RAM an allocator covers. A map with more has
/// the ones closest together joined, which costs bitmap for the gap and loses
/// no memory.
pub const MAX_EXTENTS: usize = 32;
/// Ranges closer than this, in frames (64 MiB, 2 KiB of bitmap), are joined.
const JOIN: usize = 16384;
/// Levels, the bitmap's included: enough for 2^48 frames, more than any
/// address can name.
const LEVELS: usize = 8;
/// Entries of one level under one count of the next. Two under loom, so that
/// a model has several levels in a few words.
pub(crate) const FAN: usize = if cfg!(loom) { 2 } else { 64 };
/// Words of the bitmap a core takes from before it looks further: a cache
/// line, 512 frames, 2 MiB.
pub(crate) const GROUP: usize = if FAN < 8 { FAN } else { 8 };

/// Where one core last took frames from: a word of the bitmap. A hint and no
/// more, so relaxed, and the standard atomic even under loom, which has
/// nothing to explore in it. On a cache line of its own.
#[repr(align(64))]
#[derive(Default)]
pub struct Cursor(core::sync::atomic::AtomicUsize);

impl Cursor {
    pub const fn new() -> Self {
        Cursor(core::sync::atomic::AtomicUsize::new(0))
    }
}

/// Where the RAM is, in frame numbers: sorted ranges that do not touch.
#[derive(Clone, Copy, Debug)]
pub struct Extents {
    /// One more than `MAX_EXTENTS`, for the moment before two are joined.
    list: [(usize, usize); MAX_EXTENTS + 1],
    len: usize,
}

impl Extents {
    pub const fn new() -> Self {
        Extents {
            list: [(0, 0); MAX_EXTENTS + 1],
            len: 0,
        }
    }

    /// Adds the whole frames inside `start..end`, physical addresses. Page 0
    /// is left out. In any order; ranges may overlap.
    pub fn add(&mut self, start: usize, end: usize) {
        let (from, to) = (start.max(PAGE).div_ceil(PAGE), end / PAGE);
        if from >= to {
            return;
        }
        let at = self.list[..self.len].partition_point(|&(f, _)| f < from);
        self.list.copy_within(at..self.len, at + 1);
        self.list[at] = (from, to);
        self.len += 1;
        let mut i = at.saturating_sub(1);
        while i + 1 < self.len {
            if self.list[i + 1].0 <= self.list[i].1 + JOIN {
                self.join(i);
            } else if i >= at {
                break;
            } else {
                i += 1;
            }
        }
        if self.len > MAX_EXTENTS {
            let closest = (0..self.len - 1)
                .min_by_key(|&i| self.list[i + 1].0 - self.list[i].1)
                .expect("more than one");
            self.join(closest);
        }
    }

    /// Makes ranges `i` and `i + 1` one.
    fn join(&mut self, i: usize) {
        self.list[i].1 = self.list[i].1.max(self.list[i + 1].1);
        self.list.copy_within(i + 2..self.len, i + 1);
        self.len -= 1;
    }

    /// The ranges, in frame numbers, lowest first.
    pub fn ranges(&self) -> &[(usize, usize)] {
        &self.list[..self.len]
    }

    /// How many frames they cover.
    pub fn frames(&self) -> usize {
        self.ranges().iter().map(|&(from, to)| to - from).sum()
    }

    /// How many words of storage an allocator of these needs.
    pub fn words(&self) -> usize {
        Shape::of(self.frames()).words
    }

    /// How many further words the kernel pool needs, for a bit a frame that
    /// says which frames hold kernel objects (`FrameAllocator::tag`).
    pub fn tag_words(&self) -> usize {
        self.frames().div_ceil(64)
    }
}

impl Default for Extents {
    fn default() -> Self {
        Self::new()
    }
}

/// Where each level lies in the storage: level 0 is the bitmap, the others
/// are counts.
#[derive(Clone, Copy)]
struct Shape {
    offset: [usize; LEVELS],
    len: [usize; LEVELS],
    levels: usize,
    words: usize,
}

impl Shape {
    fn of(frames: usize) -> Shape {
        let mut shape = Shape {
            offset: [0; LEVELS],
            len: [0; LEVELS],
            levels: 0,
            words: 0,
        };
        let mut len = frames.div_ceil(64);
        while len > 0 {
            shape.offset[shape.levels] = shape.words;
            shape.len[shape.levels] = len;
            shape.words += len;
            shape.levels += 1;
            len = if len <= FAN { 0 } else { len.div_ceil(FAN) };
        }
        shape
    }
}

/// What `install` gives an allocator, and nothing changes afterwards.
struct Map {
    words: &'static [AtomicU64],
    extents: Extents,
    shape: Shape,
    /// A bit a frame, set by the frame's owner to say what it holds
    /// (`FrameAllocator::tag`); empty if `install` was given no room for it.
    tags: &'static [AtomicU64],
}

impl Map {
    fn level(&self, level: usize) -> &[AtomicU64] {
        &self.words[self.shape.offset[level]..][..self.shape.len[level]]
    }

    /// The bit of the frame at `address`.
    fn index(&self, address: usize) -> Option<usize> {
        let frame = address / PAGE;
        let mut before = 0;
        for &(from, to) in self.extents.ranges() {
            if (from..to).contains(&frame) {
                return Some(before + frame - from);
            }
            before += to - from;
        }
        None
    }

    /// The address of the frame of bit `index`.
    fn address(&self, mut index: usize) -> usize {
        for &(from, to) in self.extents.ranges() {
            if index < to - from {
                return (from + index) * PAGE;
            }
            index -= to - from;
        }
        unreachable!("a bit past the last extent is never set")
    }

    /// Adds `frames`, whose bits in word `word` of the bitmap have just been
    /// set, to the counts above it, bottom up.
    fn count_up(&self, word: usize, frames: u64) {
        let mut entry = word;
        for level in 1..self.shape.levels {
            entry /= FAN;
            // Release: after the bits, and the counts below, that it counts.
            self.level(level)[entry].fetch_add(frames, AcqRel);
        }
    }

    /// Clears the highest set bit, for a caller that holds a reservation on
    /// the total, so there is one for it. Returns its index.
    fn take_highest(&self) -> usize {
        let top = self.shape.levels - 1;
        // The entry the reservation is at; all of the top level, to begin.
        let mut under = 0..self.shape.len[top];
        for level in (1..=top).rev() {
            let counts = self.level(level);
            let entry = find(under, |i| {
                counts[i]
                    .fetch_update(AcqRel, Acquire, |n| n.checked_sub(1))
                    .ok()
                    .map(|_| i)
            });
            under = entry * FAN..((entry + 1) * FAN).min(self.shape.len[level - 1]);
        }
        let bitmap = self.level(0);
        find(under, |i| {
            let mut value = bitmap[i].load(Acquire);
            while value != 0 {
                let bit = 63 - value.leading_zeros();
                // Acquire: pairs with the Release in `give_back`, so the
                // previous owner's writes are done before this one zeroes.
                let old = bitmap[i].fetch_and(!(1 << bit), AcqRel);
                if old & 1 << bit != 0 {
                    return Some(i * 64 + bit as usize);
                }
                value = old;
            }
            None
        })
    }

    /// Clears `want` set bits under the entries `under` of `level`, for a
    /// caller that holds that many reservations on them, so they are there.
    /// Looks first where `word` of the bitmap is, and onwards from it. Gives
    /// each bit's index to `taken`. As deep as there are levels.
    fn take_batch(
        &self,
        level: usize,
        under: Range<usize>,
        word: usize,
        mut want: usize,
        taken: &mut dyn FnMut(usize),
    ) {
        let near = if level == 0 {
            word & !(GROUP - 1)
        } else {
            word / FAN.pow(level as u32)
        };
        let first = if under.contains(&near) {
            near
        } else {
            under.start
        };
        loop {
            for i in (first..under.end).chain(under.start..first) {
                if level == 0 {
                    want -= self.take_bits(i, want, taken);
                } else {
                    // As much of the reservation as this count has.
                    let had = self.level(level)[i].fetch_update(AcqRel, Acquire, |n| {
                        (n > 0).then(|| n - n.min(want as u64))
                    });
                    if let Ok(had) = had {
                        let some = had.min(want as u64) as usize;
                        let below = i * FAN..((i + 1) * FAN).min(self.shape.len[level - 1]);
                        self.take_batch(level - 1, below, word, some, taken);
                        want -= some;
                    }
                }
                if want == 0 {
                    return;
                }
            }
            // Other cores moved what was under it while this one read.
            spin_hint();
        }
    }

    /// Clears up to `want` set bits of word `i` of the bitmap, the lowest
    /// ones, several at a time. How many it got.
    fn take_bits(&self, i: usize, want: usize, taken: &mut dyn FnMut(usize)) -> usize {
        let word = &self.level(0)[i];
        let mut value = word.load(Acquire);
        let mut got = 0;
        while value != 0 && got < want {
            let mut mask = 0u64;
            let mut rest = value;
            for _ in got..want {
                mask |= rest & rest.wrapping_neg();
                rest &= rest.wrapping_sub(1);
                if rest == 0 {
                    break;
                }
            }
            // Acquire, as in `take_highest`. What it got is what was still set.
            let old = word.fetch_and(!mask, AcqRel);
            let mut mine = old & mask;
            while mine != 0 {
                taken(i * 64 + mine.trailing_zeros() as usize);
                mine &= mine - 1;
                got += 1;
            }
            value = old & !mask;
        }
        got
    }

    /// Sets the bits `mask` of word `word` of the bitmap, then counts them,
    /// bottom up. `total` is the count above the levels.
    fn put_bits(&self, word: usize, mask: u64, total: &AtomicUsize) {
        // Release: the last owner's writes to the frames happen before whoever
        // claims them next zeroes and uses them.
        let old = self.level(0)[word].fetch_or(mask, AcqRel);
        assert!(old & mask == 0, "frame freed twice: in bitmap word {word}");
        self.count_up(word, u64::from(mask.count_ones()));
        total.fetch_add(mask.count_ones() as usize, AcqRel);
    }
}

/// The first of `entries`, from the high end, that `take` takes from. The
/// caller's reservation says one will: a pass that finds none raced with
/// other cores, and is made again.
fn find(entries: Range<usize>, mut take: impl FnMut(usize) -> Option<usize>) -> usize {
    loop {
        if let Some(found) = entries.clone().rev().find_map(&mut take) {
            return found;
        }
        spin_hint();
    }
}

/// A `Map` written once and then only read.
struct Once {
    /// 0, then `WRITING` while the one writer writes, then `READY`.
    state: AtomicUsize,
    map: UnsafeCell<Option<Map>>,
}

const WRITING: usize = 1;
const READY: usize = 2;

// SAFETY: `map` is written by the one caller that moved `state` from 0, before
// it stores `READY`, and read only after `READY` is seen, after which nothing
// writes it. `Map` holds only shared references and plain values.
unsafe impl Sync for Once {}

impl Once {
    fn set(&self, map: Map) {
        let first = self.state.compare_exchange(0, WRITING, Relaxed, Relaxed);
        assert!(first.is_ok(), "bitmap installed twice");
        // SAFETY: only this caller moved `state` from 0, and nobody reads until
        // `READY`.
        unsafe { *self.map.get() = Some(map) };
        self.state.store(READY, Release);
    }

    fn get(&self) -> Option<&Map> {
        if self.state.load(Acquire) != READY {
            return None;
        }
        // SAFETY: `READY` was seen, so the write is done and there is no other.
        unsafe { (*self.map.get()).as_ref() }
    }
}

/// The bitmap and the counts.
pub struct FrameAllocator {
    map: Once,
    class: Class,
    /// The physical address of the first frame it covers.
    base: AtomicUsize,
    /// The start of the lowest range added, and the end of the highest: for
    /// the kernel pool, the floor.
    bottom: AtomicUsize,
    top: AtomicUsize,
    /// The fewest free frames there have been since the memory was added. A
    /// statistic, so the standard atomic even under loom.
    lowest: core::sync::atomic::AtomicUsize,
    /// A cursor for each core, once `set_cursors` has given them.
    cursors: BootCell<&'static [Cursor]>,
    /// All free frames that nobody has reserved: the count above the levels.
    count: AtomicUsize,
    /// The kernel pool may not take frames from sandbox memory: what it was
    /// before `docs/limits.md` section 3, kept for tests of what that fixed.
    /// A plain atomic: nothing is explored in it.
    fixed: core::sync::atomic::AtomicBool,
}

impl FrameAllocator {
    /// An allocator of nothing, until `install` gives it its bitmap.
    #[cfg(not(loom))]
    pub const fn new(class: Class) -> Self {
        FrameAllocator {
            map: Once {
                state: AtomicUsize::new(0),
                map: UnsafeCell::new(None),
            },
            class,
            base: AtomicUsize::new(0),
            bottom: AtomicUsize::new(usize::MAX),
            top: AtomicUsize::new(0),
            lowest: core::sync::atomic::AtomicUsize::new(usize::MAX),
            cursors: BootCell::new(),
            count: AtomicUsize::new(0),
            fixed: core::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(loom)]
    pub fn new(class: Class) -> Self {
        FrameAllocator {
            map: Once {
                state: AtomicUsize::new(0),
                map: UnsafeCell::new(None),
            },
            class,
            base: AtomicUsize::new(0),
            bottom: AtomicUsize::new(usize::MAX),
            top: AtomicUsize::new(0),
            lowest: core::sync::atomic::AtomicUsize::new(usize::MAX),
            cursors: BootCell::new(),
            count: AtomicUsize::new(0),
            fixed: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Makes it cover `extents`, with `words` for the bitmap and counts: at
    /// least `extents.words()` of them, in any state. All of it starts as not
    /// free. If there are `extents.tag_words()` more after those, the frames
    /// can be tagged (`tag`). Once.
    pub fn install(&self, extents: &Extents, words: &'static [AtomicU64]) {
        let shape = Shape::of(extents.frames());
        let (words, rest) = words.split_at(shape.words);
        let tags = rest.get(..extents.tag_words()).unwrap_or(&[]);
        for word in words.iter().chain(tags) {
            word.store(0, Relaxed);
        }
        let base = extents.ranges().first().map_or(0, |r| r.0 * PAGE);
        self.base.store(base, Relaxed);
        self.map.set(Map {
            words,
            extents: *extents,
            shape,
            tags,
        });
    }

    /// The number of the frame at `address` in this allocator, holes not
    /// counted; `None` if it is not one it covers.
    pub(crate) fn index_of(&self, address: usize) -> Option<usize> {
        self.map.get()?.index(address)
    }

    /// The physical address of frame `index`, which `index_of` gave.
    pub(crate) fn address_of(&self, index: usize) -> usize {
        self.map.get().expect("no bitmap").address(index)
    }

    /// Marks frame `index`, which the caller owns, as holding what the tags
    /// are for. Release: what the caller wrote to the frame before this is
    /// seen by whoever finds the tag.
    pub(crate) fn tag(&self, index: usize) {
        let map = self.map.get().expect("no bitmap");
        map.tags[index / 64].fetch_or(1 << (index % 64), Release);
    }

    /// Takes the mark off, before the owner gives the frame back.
    pub(crate) fn untag(&self, index: usize) {
        let map = self.map.get().expect("no bitmap");
        map.tags[index / 64].fetch_and(!(1 << (index % 64)), Release);
    }

    /// Whether frame `index` is tagged; false for any number past the frames.
    pub(crate) fn is_tagged(&self, index: usize) -> bool {
        let word = self.map.get().and_then(|map| map.tags.get(index / 64));
        word.is_some_and(|word| word.load(Acquire) & (1 << (index % 64)) != 0)
    }

    /// The tagged frames, lowest first. Those tagged or untagged while this
    /// runs may or may not be given.
    pub(crate) fn tagged(&self) -> impl Iterator<Item = usize> + '_ {
        let tags: &[AtomicU64] = self.map.get().map_or(&[], |map| map.tags);
        tags.iter().enumerate().flat_map(|(at, word)| {
            let mut bits = word.load(Acquire);
            core::iter::from_fn(move || {
                let bit = (bits != 0).then(|| bits.trailing_zeros() as usize)?;
                bits &= bits - 1;
                Some(at * 64 + bit)
            })
        })
    }

    /// Gives each core a cursor, spread over the bitmap, in groups. After
    /// `install`, once; only when `Arch::core` may be asked.
    pub fn set_cursors(&self, cursors: &'static [Cursor]) {
        let words = self.map.get().map_or(0, |map| map.shape.len[0]);
        for (core, cursor) in cursors.iter().enumerate() {
            let word = words * core / cursors.len() / GROUP * GROUP;
            cursor.0.store(word, Relaxed);
        }
        self.cursors.set(cursors);
    }

    /// The physical address of the first frame it covers.
    pub fn base(&self) -> usize {
        self.base.load(Relaxed)
    }

    /// What the frames it hands out hold.
    pub fn class(&self) -> Class {
        self.class
    }

    /// Whether `address` is between the start of the lowest range added and
    /// the end of the highest: for the kernel pool, whether a frame is of the
    /// floor, which is always mapped, and not one taken from sandbox memory.
    pub fn contains(&self, address: usize) -> bool {
        (self.bottom.load(Relaxed)..self.top.load(Relaxed)).contains(&address)
    }

    /// Adds the whole frames inside `start..end` that the bitmap covers. Only for
    /// memory that is mapped as writable data and that nothing else uses;
    /// page 0 is skipped.
    pub fn add(&self, start: usize, end: usize) {
        let Some(map) = self.map.get() else { return };
        let (first, last) = (start.max(PAGE).div_ceil(PAGE), end / PAGE);
        let mut before = 0;
        for &(from, to) in map.extents.ranges() {
            let (low, high) = (first.max(from), last.min(to));
            if low < high {
                let (low_bit, high_bit) = (before + low - from, before + high - from);
                self.top.fetch_max(high * PAGE, Relaxed);
                self.bottom.fetch_min(low * PAGE, Relaxed);
                for word in low_bit / 64..=(high_bit - 1) / 64 {
                    let l = low_bit.max(word * 64) % 64;
                    let h = (high_bit - 1).min(word * 64 + 63) % 64;
                    let mask = (u64::MAX >> (63 - h)) & (u64::MAX << l);
                    map.put_bits(word, mask, &self.count);
                }
            }
            before += to - from;
        }
    }

    pub fn free_count(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// Stops the kernel pool taking frames from sandbox memory when it is
    /// empty, as it did before it could: for tests that show what that
    /// fixed.
    #[cfg(any(test, feature = "fake"))]
    pub fn forbid_growth(&self, forbid: bool) {
        self.fixed.store(forbid, Relaxed);
    }

    /// The fewest frames that have been free at once since the memory was
    /// added, or `usize::MAX` if none has been taken: how close it came to
    /// running out.
    pub fn low_water(&self) -> usize {
        self.lowest.load(Relaxed)
    }

    /// A zeroed frame: from where this core last took one, or, without
    /// cursors, the lowest free one, if nobody else is taking or giving back
    /// frames meanwhile.
    pub fn allocate<A: Arch>(&self) -> Option<Frame> {
        self.take::<A>(false)
    }

    /// A zeroed frame: the highest free one, for the boot check that all of
    /// memory can be reached.
    pub fn allocate_highest<A: Arch>(&self) -> Option<Frame> {
        self.take::<A>(true)
    }

    fn take<A: Arch>(&self, highest: bool) -> Option<Frame> {
        let address = if highest {
            self.claim(true)?
        } else {
            let mut found = None;
            self.claim_for(self.cursor::<A>(), 1, |address| found = Some(address));
            match found {
                Some(address) => address,
                None if self.class == Class::Kernel => self.grow::<A>()?,
                None => return None,
            }
        };
        self.zero::<A>(address);
        Some(Frame::new(address, self.class))
    }

    /// A zeroed frame for the kernel taken from sandbox memory whether or not
    /// the floor has any, mapped in the kernel's half: for the boot check of
    /// that path. Free it with `release`.
    pub fn allocate_grown<A: Arch>(&self) -> Option<Frame> {
        assert!(self.class == Class::Kernel);
        let address = self.grow::<A>()?;
        self.zero::<A>(address);
        Some(Frame::new(address, Class::Kernel))
    }

    /// A frame for the kernel from sandbox memory, because the floor is
    /// empty: claimed from the sandbox allocator (one reservation on its one
    /// count, so the budgets' pages stay exact: the page this frame costs was
    /// charged before it was asked for) and mapped at its linear address,
    /// where the kernel's tables have a table ready for it. Not zeroed. It is
    /// freed with `release`, which unmaps it again.
    fn grow<A: Arch>(&self) -> Option<usize> {
        if self.fixed.load(Relaxed) {
            return None;
        }
        let sandbox = A::frames();
        let mut found = None;
        sandbox.claim_for(sandbox.cursor::<A>(), 1, |address| found = Some(address));
        let address = found?;
        A::kernel_map(address);
        Some(address)
    }

    /// Zeroes the frame at `address`, just claimed and nobody else's, so that
    /// nothing leaks from one owner to the next.
    fn zero<A: Arch>(&self, address: usize) {
        match self.class {
            // SAFETY: the frame was free, so nothing refers to it, and the
            // kernel pool is mapped, writable memory.
            Class::Kernel => unsafe {
                core::ptr::write_bytes(A::kernel_virt(address) as *mut u8, 0, PAGE)
            },
            // SAFETY: the frame was free, so nothing refers to it; the window
            // maps all of it, writable.
            Class::Sandbox => A::with_window(0, address, |page| unsafe {
                core::ptr::write_bytes(page, 0, PAGE)
            }),
        }
    }

    /// This core's cursor, if the cores have them.
    fn cursor<A: Arch>(&self) -> Option<&Cursor> {
        let cursors: &[Cursor] = self.cursors.get()?;
        cursors.get(A::core() % cursors.len().max(1))
    }

    /// Marks the lowest free frame, or the highest, as taken, whatever any
    /// cursor says.
    pub(crate) fn claim(&self, highest: bool) -> Option<usize> {
        if highest {
            let map = self.map.get()?;
            self.reserve(1)?;
            return Some(map.address(map.take_highest()));
        }
        let mut found = None;
        self.claim_for(None, 1, |address| found = Some(address));
        found
    }

    /// Takes up to `want` off the total, which reserves that many frames and
    /// not yet particular ones. How many, or `None` if none is free.
    fn reserve(&self, want: usize) -> Option<usize> {
        // Acquire: sees the counts, and bits, of every frame the total counts.
        let before = self
            .count
            .fetch_update(AcqRel, Acquire, |n| (n > 0).then(|| n - n.min(want)))
            .ok()?;
        let got = before.min(want);
        // Written only when it falls, so that cores do not pass the line
        // between them for nothing.
        if before - got < self.lowest.load(Relaxed) {
            self.lowest.fetch_min(before - got, Relaxed);
        }
        Some(got)
    }

    /// Marks up to `want` free frames as taken, from where `cursor` says
    /// onwards, or from the bottom, and gives each one's address to `taken`.
    /// How many it got: fewer than `want` only if no more were free. They are
    /// not zeroed.
    pub(crate) fn claim_for(
        &self,
        cursor: Option<&Cursor>,
        want: usize,
        mut taken: impl FnMut(usize),
    ) -> usize {
        let Some(map) = self.map.get() else { return 0 };
        if want == 0 {
            return 0;
        }
        let Some(got) = self.reserve(want) else {
            return 0;
        };
        let top = map.shape.levels - 1;
        let word = cursor.map_or(0, |c| c.0.load(Relaxed));
        let mut last = word;
        map.take_batch(top, 0..map.shape.len[top], word, got, &mut |index| {
            last = index / 64;
            taken(map.address(index));
        });
        if let Some(cursor) = cursor {
            if last != word {
                cursor.0.store(last, Relaxed);
            }
        }
        got
    }

    pub fn free(&self, frame: Frame) {
        assert!(frame.class() == self.class, "frame freed to the wrong allocator");
        assert!(
            self.class != Class::Kernel || self.contains(frame.address()),
            "a frame grown from sandbox memory is freed with `release`"
        );
        self.give_back(frame.address());
    }

    pub(crate) fn give_back(&self, address: usize) {
        self.give_back_all(core::iter::once(address));
    }

    /// Gives back the frames at `addresses`, those of one word of the bitmap
    /// that follow each other with one write of it and one of each count.
    pub(crate) fn give_back_all(&self, addresses: impl Iterator<Item = usize>) {
        let map = self.map.get().expect("no bitmap");
        let (mut word, mut mask) = (0, 0u64);
        for address in addresses {
            let index = map.index(address).expect("frame outside the bitmap");
            let bit = 1 << (index % 64);
            if mask != 0 && (index / 64 != word || mask & bit != 0) {
                map.put_bits(word, mask, &self.count);
                mask = 0;
            }
            word = index / 64;
            mask |= bit;
        }
        if mask != 0 {
            map.put_bits(word, mask, &self.count);
        }
    }
}

/// The least the kernel pool may be: 4 MiB, unless the machine has less than
/// 8 MiB free, and then half of that.
pub const POOL_MIN: usize = 4 << 20;
/// The most the kernel pool is on a machine of up to 32 GiB; a larger one may
/// have a 128th of its RAM, as page tables and page lists grow with it.
pub const POOL_MAX: usize = 256 << 20;

/// Plans the kernel's own memory, from the ranges of RAM nobody uses: the
/// kernel pool, a sixteenth of them between `POOL_MIN` and `POOL_MAX` (see
/// there), taken from the start of the largest range, aligned to 2 MiB so it
/// is mapped in blocks, and after it the bitmaps of both allocators, sized for
/// this machine.
pub struct Planner {
    extents: Extents,
    total: usize,
    /// The largest range the kernel can map, from a 2 MiB boundary.
    best: (usize, usize),
}

/// What `Planner` chose, by physical address: the pool, then the bitmaps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reservation {
    pub pool_start: usize,
    pub pool_end: usize,
    /// The end of the bitmaps, which start at `pool_end`.
    pub end: usize,
}

impl Planner {
    pub const fn new() -> Self {
        Planner {
            extents: Extents::new(),
            total: 0,
            best: (0, 0),
        }
    }

    /// One range of unused RAM. `mappable` is the lowest address the kernel
    /// cannot map: the pool and bitmaps go below it.
    pub fn see(&mut self, start: usize, end: usize, mappable: usize) {
        if start >= end {
            return;
        }
        self.total += end - start;
        self.extents.add(start, end);
        let (from, to) = (
            start.max(PAGE).next_multiple_of(BLOCK),
            end.min(mappable) & !(PAGE - 1),
        );
        if from < to && to - from > self.best.1 - self.best.0 {
            self.best = (from, to);
        }
    }

    /// Panics if no range can hold the pool and the bitmaps. `extra` bytes are
    /// added to the pool: what the kernel will take from it at boot for each
    /// core but the first, so that more cores do not leave less for the rest.
    pub fn choose(&self, extra: usize) -> Reservation {
        // The tables that let the kernel map any frame of sandbox memory
        // (`kernel_map`), made at boot for all of RAM: a table of 512 entries
        // for each 2 MiB, and one more for each 512 of those. Twice as much
        // as that is asked for, for the root and rounding.
        let extra = extra.saturating_add(self.total / 256);
        let most = POOL_MAX.max((self.total / 128) & !(BLOCK - 1));
        let want = (self.total / 16)
            .next_multiple_of(BLOCK)
            .clamp(POOL_MIN, most)
            .min((self.total / 2) & !(BLOCK - 1))
            .max(BLOCK);
        let want = (want + extra.next_multiple_of(BLOCK)).min((self.total / 2) & !(BLOCK - 1)).max(want);
        let mut pool = Extents::new();
        pool.add(PAGE, PAGE + want);
        // The sandbox bitmap, and the kernel's, which covers all RAM too so
        // that it can take frames from the sandbox, with a tag a frame.
        let words = self.extents.words() * 2 + self.extents.tag_words();
        let bitmaps = (words * 8).next_multiple_of(PAGE);
        let (from, to) = self.best;
        let room = to.saturating_sub(from).saturating_sub(bitmaps) & !(BLOCK - 1);
        assert!(room > 0, "no range of free memory holds the kernel pool and bitmaps");
        let pool_end = from + want.min(room);
        Reservation {
            pool_start: from,
            pool_end,
            end: pool_end + bitmaps,
        }
    }
}

impl Default for Planner {
    fn default() -> Self {
        Self::new()
    }
}

impl Reservation {
    /// Takes it out of `start..end`, unused RAM, and passes what is left, in up
    /// to two pieces, to `add`.
    pub fn without(&self, start: usize, end: usize, mut add: impl FnMut(usize, usize)) {
        if end <= self.pool_start || self.end <= start {
            add(start, end);
            return;
        }
        if start < self.pool_start {
            add(start, self.pool_start);
        }
        if self.end < end {
            add(self.end, end);
        }
    }
}

/// Words in a frame: the most entries a frame of a [`PageTree`] can list.
const WORDS: usize = PAGE / 8;
/// The words of the root of a tree of more than one level that are not
/// entries: how many pages it has, its ticket and the next tree, while it is on
/// a list of trees being freed (`object`). The last three of the frame,
/// whatever the fan.
const KEPT: usize = 3;
const KEPT_COUNT: usize = WORDS - 3;
const KEPT_TICKET: usize = WORDS - 2;
const KEPT_NEXT: usize = WORDS - 1;

/// Word `index` of the kernel frame at `frame`, which a tree owns.
fn word<A: Arch>(frame: usize, index: usize) -> usize {
    assert!(index < WORDS && frame % PAGE == 0);
    // SAFETY: a frame of a tree is a kernel frame that the tree owns, mapped
    // at its linear address, and `index` is inside it (checked).
    unsafe { (A::kernel_virt(frame) as *const usize).add(index).read() }
}

/// Writes word `index` of the kernel frame at `frame`, which a tree owns.
fn set_word<A: Arch>(frame: usize, index: usize, value: usize) {
    assert!(index < WORDS && frame % PAGE == 0);
    // SAFETY: as in `word`; whoever holds the tree (by `&mut`, or by the lock
    // of the list it is on) is the only one to write it.
    unsafe { (A::kernel_virt(frame) as *mut usize).add(index).write(value) }
}

/// Sandbox frames, listed in a tree of kernel frames (`docs/limits.md` 4.1).
/// Owns them all.
///
/// A frame of the tree has `fan` entries (512; a test may ask for fewer, so
/// that a few pages make three levels). A tree of one level is one frame
/// listing pages: up to `fan` of them. A tree of two levels is a root listing
/// such frames, and one of three a root listing frames that list them; the
/// root of those keeps `KEPT` entries back, so it has `fan - KEPT` children.
/// The level is chosen when the tree is made, from how many pages it is to
/// hold, and never changes.
///
/// Pages are added at the end (`extend`) and taken from the end (`free`), so
/// the tree holds pages 0 to `len() - 1` at every moment, and a list frame is
/// there exactly while a page under it is: `frames()` is what `cost` says for
/// `len()` pages. Dropping it frees everything in one go; where a hold must
/// stay bounded, `free` is called first, as often as it takes.
pub struct PageTree<A: Arch> {
    /// The root's address; below a page, the levels (two bits) and the log2
    /// of the fan (above them).
    root: usize,
    count: usize,
    machine: PhantomData<A>,
}

impl<A: Arch> PageTree<A> {
    /// The log2 of the entries a frame of a tree has, unless a test asks for
    /// fewer.
    pub const FAN_LOG: u32 = WORDS.trailing_zeros();
    /// The most pages a tree of one level holds: what is freed in one hold.
    pub const MAX: usize = WORDS;
    /// The fewest entries a test may ask for: more than `KEPT`.
    pub const MIN_FAN_LOG: u32 = 3;

    /// The most pages a tree of `levels` levels holds.
    pub const fn capacity(levels: usize, fan_log: u32) -> usize {
        let fan = 1usize << fan_log;
        match levels {
            1 => fan,
            2 => (fan - KEPT) * fan,
            _ => (fan - KEPT) * fan * fan,
        }
    }

    /// The most pages any tree holds: 509 GiB with the usual fan.
    pub const fn most(fan_log: u32) -> usize {
        Self::capacity(3, fan_log)
    }

    /// How many levels a tree for `count` pages has; `None` past `most`.
    pub const fn levels_for(count: usize, fan_log: u32) -> Option<usize> {
        let mut levels = 1;
        while levels <= 3 {
            if count <= Self::capacity(levels, fan_log) {
                return Some(levels);
            }
            levels += 1;
        }
        None
    }

    /// The frames of the tree itself when a tree of `levels` holds `count`.
    const fn list_frames(count: usize, levels: usize, fan_log: u32) -> usize {
        match levels {
            1 => 1,
            2 => 1 + count.div_ceil(1 << fan_log),
            _ => 1 + count.div_ceil(1 << (2 * fan_log)) + count.div_ceil(1 << fan_log),
        }
    }

    /// What a memory object of `count` pages costs: the pages and the frames
    /// that list them. `None` past `most`.
    pub const fn cost(count: usize, fan_log: u32) -> Option<usize> {
        match Self::levels_for(count, fan_log) {
            Some(levels) => Some(count + Self::list_frames(count, levels, fan_log)),
            None => None,
        }
    }

    /// The frames a tree of `levels` levels holds when it has `count` pages.
    pub const fn frames_of(count: usize, levels: usize, fan_log: u32) -> usize {
        count + Self::list_frames(count, levels, fan_log)
    }

    /// `count` zeroed sandbox frames, or `None`, with nothing kept, if memory
    /// runs out or `count` is past `most`. In one go.
    pub fn allocate(count: usize) -> Option<Self> {
        Self::allocate_with(count, Self::FAN_LOG)
    }

    /// As `allocate`, with frames of `1 << fan_log` entries.
    pub fn allocate_with(count: usize, fan_log: u32) -> Option<Self> {
        let mut pages = Self::empty(count, fan_log)?;
        pages.extend(count).then_some(pages)
    }

    /// A tree over the `count` pages from physical `base`, which are no
    /// allocator's: memory of the kernel's image. It must never be dropped or
    /// shrunk, for its pages cannot be given back. `None` if the kernel is out
    /// of memory or `count` is past `most`.
    pub fn over(base: usize, count: usize) -> Option<Self> {
        // An address within a page would map the pages around it.
        assert!(base % PAGE == 0, "not a page's address");
        let mut pages = Self::empty(count, Self::FAN_LOG)?;
        while pages.count < count {
            let Some((leaf, at)) = pages.leaf(pages.count, true) else {
                // Nothing of it is to be given back.
                core::mem::forget(pages);
                return None;
            };
            set_word::<A>(leaf, at, base + pages.count * PAGE);
            pages.count += 1;
        }
        Some(pages)
    }

    /// A tree of no frames yet, to hold up to `count`; `None` if the kernel is
    /// out of memory or `count` is past `most`.
    pub fn empty(count: usize, fan_log: u32) -> Option<Self> {
        assert!((Self::MIN_FAN_LOG..=Self::FAN_LOG).contains(&fan_log));
        let levels = Self::levels_for(count, fan_log)?;
        let root = A::kernel_frames().allocate::<A>()?;
        let address = root.address();
        // Kept by its address from here on, and freed when the tree is dropped.
        core::mem::forget(root);
        Some(PageTree {
            root: address | levels | (fan_log as usize) << 2,
            count: 0,
            machine: PhantomData,
        })
    }

    fn root(&self) -> usize {
        self.root & !(PAGE - 1)
    }

    /// How many levels it has: 1 to 3.
    pub fn levels(&self) -> usize {
        self.root & 3
    }

    fn fan_log(&self) -> u32 {
        ((self.root & (PAGE - 1)) >> 2) as u32
    }

    fn fan(&self) -> usize {
        1 << self.fan_log()
    }

    /// Whether freeing it is more than one hold may do (`free` in steps, or a
    /// list of trees being freed): it has more than one level.
    pub fn is_large(&self) -> bool {
        self.levels() > 1
    }

    /// The most pages it can hold.
    pub fn room(&self) -> usize {
        Self::capacity(self.levels(), self.fan_log())
    }

    /// How many frames it holds: its pages and the frames that list them,
    /// which is what `cost` says for `len()` pages in a tree of its levels.
    pub fn frames(&self) -> usize {
        self.count + Self::list_frames(self.count, self.levels(), self.fan_log())
    }

    /// The entry for page `index` in the frame `level` levels above the one
    /// that lists it (0: the entry of the page itself).
    fn entry(&self, index: usize, level: usize) -> usize {
        let entry = index >> (self.fan_log() * level as u32);
        if level + 1 == self.levels() {
            // The root: `index` is within `room()`, so this is too.
            entry
        } else {
            entry & (self.fan() - 1)
        }
    }

    /// The frame that lists page `index`, and the entry there; with `make`,
    /// the frames on the way are taken if they are not there (they are not
    /// exactly when `index` is the first page under them). `None` if one was
    /// needed and the kernel is out of memory, or, without `make`, is not
    /// there.
    fn leaf(&mut self, index: usize, make: bool) -> Option<(usize, usize)> {
        let mut frame = self.root();
        for level in (1..self.levels()).rev() {
            let entry = self.entry(index, level);
            let mut below = word::<A>(frame, entry);
            if below == 0 {
                if !make {
                    return None;
                }
                let new = A::kernel_frames().allocate::<A>()?;
                below = new.address();
                // Kept by its address in the frame above it.
                core::mem::forget(new);
                set_word::<A>(frame, entry, below);
            }
            frame = below;
        }
        Some((frame, self.entry(index, 0)))
    }

    /// Frees the frames of the tree that list no page: those on the way to
    /// the page after the last, if it would be the first under them. The root
    /// stays.
    fn trim(&mut self) {
        let index = self.count;
        if index >= self.room() {
            // Full: no frame lies past the last page.
            return;
        }
        let mut frame = self.root();
        for level in (1..self.levels()).rev() {
            let entry = self.entry(index, level);
            let mut below = word::<A>(frame, entry);
            if below == 0 {
                return;
            }
            if index & ((1 << (self.fan_log() * level as u32)) - 1) == 0 {
                // `index` would be the first page under `below`: it lists
                // nothing, and neither does the one frame it may list.
                set_word::<A>(frame, entry, 0);
                for _ in 1..level {
                    let first = word::<A>(below, 0);
                    release_kernel::<A>(below);
                    below = first;
                    if below == 0 {
                        return;
                    }
                }
                release_kernel::<A>(below);
                return;
            }
            frame = below;
        }
    }

    /// Takes and zeroes `more` frames, which the tree then owns, and the
    /// frames that list them: at most `room()` in all. False if memory runs
    /// out; the tree keeps what it got.
    pub fn extend(&mut self, more: usize) -> bool {
        assert!(self.count + more <= self.room());
        let frames = A::frames();
        let fan = self.fan();
        let mut left = more;
        while left > 0 {
            let Some((leaf, at)) = self.leaf(self.count, true) else {
                self.trim();
                return false;
            };
            let want = left.min(fan - at);
            let mut next = at;
            let got = frames.claim_for(frames.cursor::<A>(), want, |address| {
                set_word::<A>(leaf, next, address);
                next += 1;
            });
            // Zeroed before the tree counts them, so that nothing reads one
            // that is not.
            for k in at..next {
                frames.zero::<A>(word::<A>(leaf, k));
                self.count += 1;
            }
            left -= got;
            if got < want {
                self.trim();
                return false;
            }
        }
        true
    }

    /// Gives back up to `most` pages from the end, and the frames of the tree
    /// that then list nothing (never the root). How many frames that was, of
    /// both kinds: what whoever was charged for them is owed.
    pub fn free(&mut self, most: usize) -> usize {
        let fan = self.fan();
        let before = self.frames();
        let mut left = most;
        while left > 0 && self.count > 0 {
            let last = self.count - 1;
            let (leaf, at) = self.leaf(last, false).expect("a page has its frames");
            let take = left.min(at + 1);
            debug_assert!(at < fan);
            A::frames().give_back_all((at + 1 - take..=at).map(|k| word::<A>(leaf, k)));
            self.count -= take;
            left -= take;
            self.trim();
        }
        before - self.frames()
    }

    /// Writes `bytes` from the start of the pages, which nothing maps yet.
    /// What does not fit is left out.
    pub fn fill(&mut self, bytes: &[u8]) {
        for (index, chunk) in bytes.chunks(PAGE).take(self.count).enumerate() {
            A::with_window(0, self.address(index), |page| {
                // SAFETY: the window maps the whole frame at `page`, which this
                // tree owns and nothing else can reach yet, and `chunk` is no
                // longer than a page and elsewhere.
                unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), page, chunk.len()) }
            });
        }
    }

    /// Lets `write` write each page, given its index, which nothing maps yet.
    pub fn fill_each(&mut self, mut write: impl FnMut(usize, &mut [u8])) {
        for index in 0..self.count {
            A::with_window(0, self.address(index), |page| {
                // SAFETY: the window maps the whole frame at `page`, which this
                // tree owns and nothing else can reach yet.
                write(index, unsafe { core::slice::from_raw_parts_mut(page, PAGE) })
            });
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The physical address of page `index`: a read a level.
    pub fn address(&self, index: usize) -> usize {
        assert!(index < self.count);
        let mut frame = self.root();
        for level in (1..self.levels()).rev() {
            frame = word::<A>(frame, self.entry(index, level));
        }
        word::<A>(frame, self.entry(index, 0))
    }

    /// Makes a large tree a member of a list of trees: it is from now on
    /// named by its root's address, which is returned, and its count and
    /// `ticket` are in the root (`KEPT`). `listed` makes it a tree again.
    pub(crate) fn list(self, ticket: u64) -> usize {
        assert!(self.is_large(), "only a tree with a root of its own is listed");
        let root = self.root();
        set_word::<A>(root, KEPT_COUNT, self.count);
        set_word::<A>(root, KEPT_TICKET, ticket as usize);
        set_word::<A>(root, KEPT_NEXT, self.root);
        core::mem::forget(self);
        root
    }

    /// The tree whose root is at `root`, which `list` returned and which has
    /// not been made a tree again since: the caller is the one holder of the
    /// list it was on, and has taken it out or will `list` it again.
    pub(crate) fn listed(root: usize) -> Self {
        let meta = word::<A>(root, KEPT_NEXT) & (PAGE - 1);
        PageTree {
            root: root | meta,
            count: word::<A>(root, KEPT_COUNT),
            machine: PhantomData,
        }
    }

    /// Puts a tree that `listed` made back where it was, with the pages it
    /// has now.
    pub(crate) fn keep_listed(self) {
        set_word::<A>(self.root(), KEPT_COUNT, self.count);
        core::mem::forget(self);
    }

    /// The ticket of the listed tree at `root`.
    pub(crate) fn listed_ticket(root: usize) -> u64 {
        word::<A>(root, KEPT_TICKET) as u64
    }

    /// The root of the tree after the listed tree at `root`.
    pub(crate) fn listed_next(root: usize) -> usize {
        word::<A>(root, KEPT_NEXT) & !(PAGE - 1)
    }

    /// Makes `next` the tree after the listed tree at `root`.
    pub(crate) fn set_listed_next(root: usize, next: usize) {
        let meta = word::<A>(root, KEPT_NEXT) & (PAGE - 1);
        set_word::<A>(root, KEPT_NEXT, next | meta);
    }

}

impl<A: Arch> Drop for PageTree<A> {
    fn drop(&mut self) {
        self.free(usize::MAX);
        release_kernel::<A>(self.root());
    }
}

/// A value's empty state, as a constant: what `FrameBox::blank` copies into a
/// frame without building it on the stack, where a frame's worth of value
/// would take most of a kernel stack.
pub trait Blank {
    const BLANK: Self;
}

impl<T, const N: usize> Blank for [Option<T>; N] {
    const BLANK: Self = [const { None }; N];
}

/// A value kept in a frame of its own, like a `Box` whose memory is a frame.
/// Dropping it drops the value and frees the frame.
pub struct FrameBox<A: Arch, T> {
    at: core::ptr::NonNull<T>,
    machine: PhantomData<A>,
}

impl<A: Arch, T> FrameBox<A, T> {
    /// `None`, with `value` dropped, if memory runs out.
    pub fn new(value: T) -> Option<Self> {
        let at = Self::frame()?;
        // SAFETY: the frame is ours alone, mapped at `at`, and large and
        // aligned enough for a `T`, as `frame` checks.
        unsafe { at.write(value) };
        Some(Self::of(at))
    }

    /// As `new(T::BLANK)`, copied straight from the constant.
    pub fn blank() -> Option<Self>
    where
        T: Blank,
    {
        let at = Self::frame()?;
        // SAFETY: as in `new`. Assigning a `MaybeUninit` drops nothing that
        // was in the frame.
        unsafe {
            *at.cast::<MaybeUninit<T>>() = const { MaybeUninit::new(T::BLANK) };
        }
        Some(Self::of(at))
    }

    fn of(at: *mut T) -> Self {
        FrameBox {
            at: core::ptr::NonNull::new(at).expect("frames are never at address 0"),
            machine: PhantomData,
        }
    }

    /// A kernel frame for a `T`, at its address.
    fn frame() -> Option<*mut T> {
        const {
            assert!(
                size_of::<T>() <= PAGE && align_of::<T>() <= PAGE,
                "does not fit a frame"
            );
        }
        let frame = A::kernel_frames().allocate::<A>()?;
        Some(A::kernel_virt(frame.address()) as *mut T)
    }

    fn physical(&self) -> usize {
        // Kernel frames are mapped linearly, floor and grown alike.
        self.at.as_ptr() as usize - A::linear(0)
    }
}

impl<A: Arch, T> core::ops::Deref for FrameBox<A, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: written in `new`, and only reached through this box.
        unsafe { self.at.as_ref() }
    }
}

impl<A: Arch, T> core::ops::DerefMut for FrameBox<A, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as for `deref`, and `&mut self` makes it exclusive.
        unsafe { self.at.as_mut() }
    }
}

impl<A: Arch, T> Drop for FrameBox<A, T> {
    fn drop(&mut self) {
        // SAFETY: the value is valid, and is not used again.
        unsafe { core::ptr::drop_in_place(self.at.as_ptr()) };
        release::<A>(Frame::new(self.physical(), Class::Kernel));
    }
}

// SAFETY: a `FrameBox` owns its value as a `Box` does, so it may move between
// cores, or be shared, exactly when the value may.
unsafe impl<A: Arch, T: Send> Send for FrameBox<A, T> {}
// SAFETY: as above.
unsafe impl<A: Arch, T: Sync> Sync for FrameBox<A, T> {}
