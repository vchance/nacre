//! A program's address space: the kernel's mappings, which the program cannot
//! touch, plus its own pages. Every frame it uses is freed when it is dropped.

use core::marker::PhantomData;
use core::sync::atomic::AtomicU8;
use core::sync::atomic::Ordering::Relaxed;

use crate::arch::Arch;
use crate::frames::{Frame, FrameAllocator, release};
use crate::mm::{Kind, PAGE, index};

/// Root entry for program memory. The kernel maps nothing there.
const USER_ENTRY: usize = 128;
/// Program memory: one root entry, 512 GiB.
pub const USER_BASE: usize = USER_ENTRY << 39;
pub const USER_END: usize = USER_BASE + (1 << 39);

const MAX_FRAMES: usize = 128;

/// Why a page could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// Something is mapped there already.
    Taken,
    /// A table was needed and the space may hold no more frames, or memory
    /// ran out.
    NoMemory,
}

pub struct AddressSpace<A: Arch> {
    root: usize,
    frames: [Option<Frame>; MAX_FRAMES],
    /// How many of them are page tables, which are from the kernel pool.
    tables: usize,
    /// How many frames it may hold; the owner raises it to what its budget
    /// allows before any change that may need more.
    limit: usize,
    machine: PhantomData<A>,
}

/// # Safety
/// `address` must be the physical address of a frame used as a page table,
/// from the kernel pool, with no other live mutable reference to it.
unsafe fn table<'a, A: Arch>(address: usize) -> &'a mut [u64; 512] {
    // SAFETY: the caller's promise; the kernel pool is mapped, page aligned.
    unsafe { &mut *(A::kernel_virt(address) as *mut [u64; 512]) }
}

impl<A: Arch> AddressSpace<A> {
    /// Call while the kernel's own tables are active. `None` if out of memory.
    pub fn new() -> Option<Self> {
        let mut space = AddressSpace {
            root: 0,
            frames: [const { None }; MAX_FRAMES],
            tables: 0,
            limit: MAX_FRAMES,
            machine: PhantomData,
        };
        space.root = space.allocate_table()?;
        // SAFETY: `root` is our new frame.
        let root = unsafe { table::<A>(space.root) };
        A::prepare_user_root(root);
        assert!(root[USER_ENTRY] == 0);
        Some(space)
    }

    /// How many frames it holds: its tables and its own pages.
    pub fn frame_count(&self) -> usize {
        self.frames.iter().flatten().count()
    }

    /// How many of them are page tables, frames of the kernel pool.
    pub fn table_count(&self) -> usize {
        self.tables
    }

    /// Lets it hold at most `limit` frames from now on.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    /// A page table frame, from the kernel pool.
    fn allocate_table(&mut self) -> Option<usize> {
        let table = self.allocate(A::kernel_frames())?;
        self.tables += 1;
        Some(table)
    }

    /// A frame for a program's page, from sandbox memory.
    fn allocate_page(&mut self) -> Option<usize> {
        self.allocate(A::frames())
    }

    fn allocate(&mut self, from: &FrameAllocator) -> Option<usize> {
        if self.frame_count() >= self.limit {
            return None;
        }
        let slot = self.frames.iter_mut().find(|f| f.is_none())?;
        let frame = from.allocate::<A>()?;
        let address = frame.address();
        *slot = Some(frame);
        Some(address)
    }

    /// The page table and index of the entry for `address`, creating tables
    /// on the way. Fails if out of memory or if `address` is already mapped.
    fn leaf(&mut self, address: usize) -> Result<(usize, usize), MapError> {
        assert!((USER_BASE..USER_END).contains(&address) && address % PAGE == 0);
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table belonging to this space, borrowed only here.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            current = if entry == 0 {
                let next = self.allocate_table().ok_or(MapError::NoMemory)?;
                // A walker that finds the link must find the table zeroed.
                A::publish_tables();
                // SAFETY: as above.
                unsafe { table::<A>(current)[index(address, depth)] = A::user_table_entry(next) };
                next
            } else {
                A::table_address(entry)
            };
        }
        let slot = index(address, 3);
        // SAFETY: as above.
        let free = unsafe { table::<A>(current)[slot] } == 0;
        free.then_some((current, slot)).ok_or(MapError::Taken)
    }

    /// Maps a new zeroed page at `address`, and lets `fill` write its first
    /// contents, which it reaches through the core's window. A code page is made
    /// runnable once `fill` returns. `None` if out of memory or if `address` is
    /// already mapped.
    pub fn map(
        &mut self,
        address: usize,
        kind: Kind,
        fill: impl FnOnce(&mut [u8]),
    ) -> Option<()> {
        let (leaf, slot) = self.leaf(address).ok()?;
        let page = self.allocate_page()?;
        A::with_window(0, page, |bytes| {
            // SAFETY: `page` is a fresh, zeroed frame that only this space
            // owns, mapped by the window at `bytes` for `PAGE` bytes.
            fill(unsafe { core::slice::from_raw_parts_mut(bytes, PAGE) });
            if matches!(kind, Kind::Code) {
                A::sync_code(bytes as usize, PAGE);
            }
        });
        // SAFETY: a table of this space.
        unsafe { table::<A>(leaf)[slot] = A::user_leaf_entry(page, kind) };
        A::publish_tables();
        Some(())
    }

    /// Maps `frame`, which this space does not own, at `address`. Fails if out
    /// of memory or if `address` is already mapped, and says which.
    pub fn map_shared(&mut self, address: usize, frame: usize, kind: Kind) -> Result<(), MapError> {
        self.write_shared(address, frame, kind)?;
        A::publish_tables();
        Ok(())
    }

    /// `map_shared`, without the barrier that lets other cores' walks see the
    /// entry: for a range of pages, followed by one `publish`. (A new table is
    /// published before it is linked, as always.)
    pub fn write_shared(&mut self, address: usize, frame: usize, kind: Kind) -> Result<(), MapError> {
        let (leaf, slot) = self.leaf(address)?;
        // SAFETY: a table of this space.
        unsafe { table::<A>(leaf)[slot] = A::user_leaf_entry(frame, kind) };
        Ok(())
    }

    /// Orders the entries written and cleared before this ahead of what comes.
    pub fn publish(&self) {
        A::publish_tables();
    }

    /// Removes a page put there by `map_shared`. A core switching to this
    /// space flushes its TLB; a core running it must be interrupted first.
    pub fn unmap(&mut self, address: usize) {
        self.clear(address);
        // Before any core is told to forget the translation.
        A::publish_tables();
    }

    /// `unmap` of `pages` pages from `address`, with one barrier for them all:
    /// a barrier a page is most of the time it takes.
    pub fn unmap_range(&mut self, address: usize, pages: usize) {
        for page in 0..pages {
            self.clear(address + page * PAGE);
        }
        A::publish_tables();
    }

    fn clear(&mut self, address: usize) {
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table of this space.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        unsafe { table::<A>(current)[index(address, 3)] = 0 };
    }

    /// The frame behind the program page at `address`, if the program can read it.
    fn lookup(&self, address: usize) -> Option<usize> {
        if !(USER_BASE..USER_END).contains(&address) {
            return None;
        }
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: tables of this space, read only.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return None;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        A::user_frame(unsafe { table::<A>(current)[index(address, 3)] })
    }

    /// The entry mapping the program page at `address`, if there is one: for
    /// tests to see how it was mapped.
    #[cfg(any(test, feature = "fake"))]
    pub fn entry(&self, address: usize) -> Option<u64> {
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: tables of this space, read only.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return None;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        let entry = unsafe { table::<A>(current)[index(address, 3)] };
        (entry != 0).then_some(entry)
    }

    /// Copies program memory at `address` into `out`. False, with `out` partly
    /// written, if any of it is not readable by the program.
    pub fn read(&self, address: usize, out: &mut [u8]) -> bool {
        let mut done = 0;
        while done < out.len() {
            let Some(at) = address.checked_add(done) else {
                return false;
            };
            let Some(frame) = self.lookup(at - at % PAGE) else {
                return false;
            };
            let offset = at % PAGE;
            let length = (PAGE - offset).min(out.len() - done);
            // The frame may be a shared memory object that a program on another
            // core writes while we read, so no reference to it may exist: a
            // `&[u8]` over memory that changes underneath is undefined
            // behaviour. Read it one relaxed atomic byte at a time: a plain or
            // volatile read racing a write is a data race, and so undefined
            // behaviour too, whereas an atomic read of memory another core
            // writes is defined, and compiles to the same plain load. We may see
            // a mix of old and new bytes, which is the program's own doing;
            // nothing here relies on them.
            A::with_window(0, frame, |page| {
                for (k, byte) in out[done..done + length].iter_mut().enumerate() {
                    // SAFETY: the window maps all of `frame`, and `offset + k`
                    // is below `offset + length`, which stays inside it; a byte
                    // is always aligned for `AtomicU8`, and every access to
                    // the frame from the kernel is atomic like this one, or
                    // made while no program can reach it.
                    let cell = unsafe { AtomicU8::from_ptr(page.add(offset + k)) };
                    *byte = cell.load(Relaxed);
                }
            });
            done += length;
        }
        true
    }

    pub fn root(&self) -> usize {
        self.root
    }
}

/// The space must not be active.
impl<A: Arch> Drop for AddressSpace<A> {
    fn drop(&mut self) {
        for frame in self.frames.iter_mut().filter_map(Option::take) {
            release::<A>(frame);
        }
    }
}
