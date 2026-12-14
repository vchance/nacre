//! Hands out free 4 KiB frames of physical memory, zeroed. One bit per frame,
//! set while it is free; everything starts out as not free.

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::NonZeroUsize;

use crate::arch::Arch;
use crate::mm::PAGE;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicU64, AtomicUsize};

/// What a frame holds, which decides where it comes from and who may touch it.
/// A frame keeps its class for as long as it exists, and goes back to the pool
/// it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The kernel's own data: page tables, kernel objects. Drawn from the
    /// fixed kernel pool, which the kernel keeps mapped.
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

/// Gives `frame` back to the allocator it came from.
pub fn release<A: Arch>(frame: Frame) {
    match frame.class() {
        Class::Kernel => A::kernel_frames().free(frame),
        Class::Sandbox => A::frames().free(frame),
    }
}

/// The `first` hint's word when nothing has been freed yet.
const NO_WORD: u64 = u32::MAX as u64;

/// The bitmap and the counts. The bitmap is the caller's, so the kernel can put
/// one sized for the largest memory it supports in a static, and a test can
/// make a small one.
pub struct FrameAllocator {
    free: &'static [AtomicU64],
    class: Class,
    /// The physical address of the first frame the bitmap covers; set once,
    /// before anything is added.
    base: AtomicUsize,
    /// The end of the highest range added.
    top: AtomicUsize,
    /// The fewest free frames there have been since the last `reset_low_water`.
    lowest: AtomicUsize,
    count: AtomicUsize,
    /// A lower bound on the first word of `free` with a bit set, so searches
    /// start there, packed with a version. The low 32 bits are the word, the
    /// high 32 the version, which every `free` advances. `allocate` raises the
    /// bound only if the version is still the one it read before searching,
    /// so a frame freed meanwhile in a word it skipped is never lost.
    first: AtomicU64,
}

impl FrameAllocator {
    /// How many frames a bitmap of `words` words covers.
    pub const fn frames_in(words: usize) -> usize {
        words * 64
    }

    /// Everything starts out as not free. `free` must be all zero.
    #[cfg(not(loom))]
    pub const fn new(free: &'static [AtomicU64], class: Class) -> Self {
        FrameAllocator {
            free,
            class,
            base: AtomicUsize::new(0),
            top: AtomicUsize::new(0),
            lowest: AtomicUsize::new(usize::MAX),
            count: AtomicUsize::new(0),
            first: AtomicU64::new(NO_WORD),
        }
    }

    #[cfg(loom)]
    pub fn new(free: &'static [AtomicU64], class: Class) -> Self {
        FrameAllocator {
            free,
            class,
            base: AtomicUsize::new(0),
            top: AtomicUsize::new(0),
            lowest: AtomicUsize::new(usize::MAX),
            count: AtomicUsize::new(0),
            first: AtomicU64::new(NO_WORD),
        }
    }

    /// Makes the bitmap cover memory from `base`, which is page aligned,
    /// instead of from 0. Only before anything is added.
    pub fn set_base(&self, base: usize) {
        assert!(base % PAGE == 0 && self.top.load(Relaxed) == 0, "base set late");
        self.base.store(base, Relaxed);
    }

    /// The physical address of the first frame it covers.
    pub fn base(&self) -> usize {
        self.base.load(Relaxed)
    }

    /// Memory at or above this address is not used.
    pub fn limit(&self) -> usize {
        self.base.load(Relaxed) + self.free.len() * 64 * PAGE
    }

    /// What the frames it hands out hold.
    pub fn class(&self) -> Class {
        self.class
    }

    /// Whether `address` is in memory this allocator was given: at or above
    /// its base and below the end of the highest range added.
    pub fn contains(&self, address: usize) -> bool {
        (self.base.load(Relaxed)..self.top.load(Relaxed)).contains(&address)
    }

    fn mark_free(&self, address: usize) {
        let index = (address - self.base.load(Relaxed)) / PAGE;
        let bit = 1 << (index % 64);
        // Release: the last owner's writes to the frame happen before whoever
        // claims it next (with Acquire, in `allocate`) zeroes and uses it.
        let old = self.free[index / 64].fetch_or(bit, Release);
        assert!(old & bit == 0, "frame freed twice: {address:#x}");
        self.top.fetch_max(address + PAGE, Relaxed);
        self.count.fetch_add(1, Relaxed);
        let word = (index / 64) as u64;
        self.first
            .fetch_update(Relaxed, Relaxed, |hint| {
                let version = (hint >> 32).wrapping_add(1) & u32::MAX as u64;
                Some(version << 32 | word.min(hint & u32::MAX as u64))
            })
            .expect("the update always succeeds");
    }

    /// Adds the whole frames inside `start..end`. Only for memory that is mapped as
    /// writable data and that nothing else uses; page 0 is skipped.
    pub fn add(&self, start: usize, end: usize) {
        let mut address = start
            .max(self.base.load(Relaxed))
            .max(PAGE)
            .next_multiple_of(PAGE);
        while address + PAGE <= end.min(self.limit()) {
            self.mark_free(address);
            address += PAGE;
        }
    }

    pub fn free_count(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// The fewest frames that have been free at once since the memory was
    /// added, or `usize::MAX` if none has been taken: how close it came to
    /// running out.
    pub fn low_water(&self) -> usize {
        self.lowest.load(Relaxed)
    }

    /// A zeroed frame.
    pub fn allocate<A: Arch>(&self) -> Option<Frame> {
        let hint = self.first.load(Relaxed);
        let start = (hint & u32::MAX as u64) as usize;
        for (word, bits) in self.free.iter().enumerate().skip(start) {
            let mut value = bits.load(Relaxed);
            while value != 0 {
                let bit = value.trailing_zeros() as usize;
                // Acquire: pairs with the Release in `mark_free`, so the previous
                // owner's writes are done before this one zeroes the frame.
                let old = bits.fetch_and(!(1 << bit), Acquire);
                if old & (1 << bit) != 0 {
                    // May wrap if a free is between its bit and its count; harmless.
                    let left = self.count.fetch_sub(1, Relaxed).wrapping_sub(1);
                    self.lowest.fetch_min(left, Relaxed);
                    // Every word below this one was empty when we passed it.
                    // Raise the bound only if nothing was freed since `hint`
                    // was read; otherwise leave it, which is merely slower.
                    let raised = (hint & !(u32::MAX as u64)) | word as u64;
                    let _ = self.first.compare_exchange(hint, raised, Relaxed, Relaxed);
                    let address = self.base.load(Relaxed) + (word * 64 + bit) * PAGE;
                    // So that nothing leaks from one owner to the next.
                    match self.class {
                        // SAFETY: the frame was free, so nothing refers to it,
                        // and the kernel pool is mapped, writable memory.
                        Class::Kernel => unsafe {
                            core::ptr::write_bytes(A::kernel_virt(address) as *mut u8, 0, PAGE)
                        },
                        // SAFETY: the frame was free, so nothing refers to it;
                        // the window maps all of it, writable.
                        Class::Sandbox => A::with_window(0, address, |page| unsafe {
                            core::ptr::write_bytes(page, 0, PAGE)
                        }),
                    }
                    return Some(Frame::new(address, self.class));
                }
                value = old;
            }
        }
        None
    }

    pub fn free(&self, frame: Frame) {
        assert!(frame.class() == self.class, "frame freed to the wrong allocator");
        self.mark_free(frame.address());
    }
}

/// Up to `PageList::MAX` sandbox frames, whose addresses are listed in one more
/// frame, a kernel one. Owns them all, and frees them when dropped.
pub struct PageList<A: Arch> {
    list: Frame,
    count: usize,
    machine: PhantomData<A>,
}

impl<A: Arch> PageList<A> {
    pub const MAX: usize = PAGE / 8;

    /// `count` zeroed sandbox frames, or `None`, with nothing kept, if memory runs out.
    pub fn allocate(count: usize) -> Option<Self> {
        let mut pages = Self::empty()?;
        pages.extend(count).then_some(pages)
    }

    /// A list of no frames yet, or `None` if the kernel pool is out.
    pub fn empty() -> Option<Self> {
        Some(PageList {
            list: A::kernel_frames().allocate::<A>()?,
            count: 0,
            machine: PhantomData,
        })
    }

    /// Takes and zeroes `more` frames, which the list then owns: at most `MAX`
    /// in all. False if memory runs out; the list keeps what it got.
    pub fn extend(&mut self, more: usize) -> bool {
        let count = self.count + more;
        assert!(count <= Self::MAX);
        while self.count < count {
            let Some(frame) = A::frames().allocate::<A>() else {
                return false;
            };
            // SAFETY: the list frame is the kernel's own, identity mapped, and
            // `count` stays within it.
            unsafe {
                (A::kernel_virt(self.list.address()) as *mut usize)
                    .add(self.count)
                    .write(frame.address())
            };
            self.count += 1;
        }
        true
    }

    /// Writes `bytes` from the start of the pages, which nothing maps yet.
    /// What does not fit is left out.
    pub fn fill(&mut self, bytes: &[u8]) {
        for (index, chunk) in bytes.chunks(PAGE).take(self.count).enumerate() {
            A::with_window(0, self.address(index), |page| {
                // SAFETY: the window maps the whole frame at `page`, which this
                // list owns and nothing else can reach yet, and `chunk` is no
                // longer than a page and elsewhere.
                unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), page, chunk.len()) }
            });
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn address(&self, index: usize) -> usize {
        assert!(index < self.count);
        // SAFETY: as in `extend`; entries below `count` are written.
        unsafe { (A::kernel_virt(self.list.address()) as *const usize).add(index).read() }
    }
}

impl<A: Arch> Drop for PageList<A> {
    fn drop(&mut self) {
        for index in 0..self.count {
            A::frames().free(Frame::new(self.address(index), Class::Sandbox));
        }
        A::kernel_frames().free(Frame::new(self.list.address(), Class::Kernel));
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
        // The pool is mapped linearly, so the offset from its first frame is
        // the same in both.
        let base = A::kernel_frames().base();
        base + (self.at.as_ptr() as usize - A::kernel_virt(base))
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
        A::kernel_frames().free(Frame::new(self.physical(), Class::Kernel));
    }
}

// SAFETY: a `FrameBox` owns its value as a `Box` does, so it may move between
// cores, or be shared, exactly when the value may.
unsafe impl<A: Arch, T: Send> Send for FrameBox<A, T> {}
// SAFETY: as above.
unsafe impl<A: Arch, T: Sync> Sync for FrameBox<A, T> {}
